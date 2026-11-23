'use strict'

/**
 * 智汇舱 service 后端。
 *
 * 宿主契约（以 src-tauri/src/service.rs 为准）：
 *  - 宿主用系统 Node 执行本文件，cwd = service/，注入 PORT / XHUB_EXT_ID / XHUB_LISTEN_HOST；
 *  - 只监听 127.0.0.1，端口由宿主动态分配；
 *  - 前端不直连端口，走 window.xhub.service.request('/api/x')；
 *  - 后端 stdout/stderr 落盘到 <数据根>/logs/service/ai.clawcl.zhihui.log；
 *  - 没有 node_modules，只能用 Node 内置模块（所以是 node:sqlite，不是 better-sqlite3）。
 */

// Node 24 对 node:sqlite 的 ExperimentalWarning 会无条件打印一次（有监听器也不抑制），
// 这里只拦其它类型的告警，避免宿主日志被无关内容刷屏。
process.on('warning', (warning) => {
  if (warning.name !== 'ExperimentalWarning') {
    process.stderr.write(`[warn] ${warning.message}\n`)
  }
})

const http = require('node:http')
const crypto = require('node:crypto')

const db = require('./lib/db')
const { TODO_STATUSES, TodoValidationError, validateTodo, mergeTodoSets, isDeleted } = require('./lib/todo')
const webclip = require('./lib/webclip')
const legacy = require('./lib/legacy')

const PROTOCOL_VERSION = 1
const MAX_BODY_BYTES = 1024 * 1024
const STARTED_AT = Date.now()

const LOOPBACK_ORIGIN = /^http:\/\/(127\.0\.0\.1|localhost|\[::1\])(:\d+)?$/

function send(res, status, payload, headers = {}) {
  const body = JSON.stringify(payload)
  res.writeHead(status, {
    'Content-Type': 'application/json; charset=utf-8',
    'Content-Length': Buffer.byteLength(body),
    'Cache-Control': 'no-store',
    ...headers,
  })
  res.end(body)
}

function fail(res, status, code, message) {
  send(res, status, { error: { code, message } })
}

function corsHeaders(req) {
  const origin = req.headers.origin
  if (!origin || !LOOPBACK_ORIGIN.test(origin)) return {}
  return {
    'Access-Control-Allow-Origin': origin,
    'Access-Control-Allow-Methods': 'GET,POST,PATCH,DELETE,OPTIONS',
    'Access-Control-Allow-Headers': 'Content-Type',
    Vary: 'Origin',
  }
}

function readBody(req) {
  return new Promise((resolve, reject) => {
    let size = 0
    const chunks = []
    req.on('data', (chunk) => {
      size += chunk.length
      if (size > MAX_BODY_BYTES) {
        reject(Object.assign(new Error(`请求体超过 ${MAX_BODY_BYTES} 字节`), { code: 'TOO_LARGE', status: 413 }))
        req.destroy()
        return
      }
      chunks.push(chunk)
    })
    req.on('end', () => {
      if (!chunks.length) return resolve({})
      try {
        resolve(JSON.parse(Buffer.concat(chunks).toString('utf8')))
      } catch {
        reject(Object.assign(new Error('请求体不是合法 JSON'), { code: 'INVALID_ARGUMENT', status: 400 }))
      }
    })
    req.on('error', reject)
  })
}

function newId(prefix) {
  return `${prefix}_${crypto.randomUUID().replace(/-/g, '').slice(0, 20)}`
}

function statusOfError(error) {
  if (error && error.code === 'INVALID_ARGUMENT') return 400
  if (error && error.code === 'NOT_FOUND') return 404
  if (error && error.code === 'TOO_LARGE') return 413
  if (error && error.code === 'INVALID_URL') return 400
  if (error && error.code === 'BLOCKED_HOST') return 400
  if (error && error.code === 'TIMEOUT') return 504
  if (error && error.code === 'DNS_FAILED') return 502
  if (error && error.code === 'FETCH_FAILED') return 502
  if (error && error.code === 'UNSUPPORTED_CONTENT') return 415
  if (error && error.code === 'TOO_MANY_REDIRECTS') return 502
  return 500
}

// ---------- 待办 ----------

function listTodos(url) {
  const since = url.searchParams.get('since') || ''
  const todos = db.listTodos(since)
  return {
    protocolVersion: PROTOCOL_VERSION,
    todos: todos.filter((todo) => !isDeleted(todo)),
  }
}

function createTodo(body) {
  const now = new Date().toISOString()
  const todo = validateTodo({
    ...body,
    id: body.id || newId('todo'),
    createdAt: body.createdAt ?? now,
    updatedAt: now,
    rev: 0,
  })
  db.upsertTodo(todo, null)
  return todo
}

function patchTodo(id, body) {
  const existing = db.getTodo(id)
  if (!existing) throw Object.assign(new Error(`待办不存在: ${id}`), { code: 'NOT_FOUND' })
  const patch = { ...body }
  delete patch.id
  delete patch.createdAt
  const merged = validateTodo({
    ...existing,
    ...patch,
    id,
    createdAt: existing.createdAt,
    updatedAt: new Date().toISOString(),
    rev: existing.rev + 1,
  })
  db.upsertTodo(merged, null)
  return merged
}

function deleteTodo(id) {
  const existing = db.getTodo(id)
  if (!existing) throw Object.assign(new Error(`待办不存在: ${id}`), { code: 'NOT_FOUND' })
  const now = new Date().toISOString()
  const tombstone = { ...existing, deletedAt: existing.deletedAt ?? now, updatedAt: now, rev: existing.rev + 1 }
  db.upsertTodo(tombstone, null)
  return tombstone
}

// ---------- 同步（仅 todo，协议见 packages/sync） ----------

function syncPull(body) {
  const deviceId = String(body.deviceId || '').trim()
  if (!deviceId) throw Object.assign(new Error('缺少 deviceId'), { code: 'INVALID_ARGUMENT' })
  return {
    protocolVersion: PROTOCOL_VERSION,
    serverTime: new Date().toISOString(),
    deviceId,
    todos: db.listTodos(String(body.since || '')),
  }
}

function syncPush(body) {
  const deviceId = String(body.deviceId || '').trim()
  if (!deviceId) throw Object.assign(new Error('缺少 deviceId'), { code: 'INVALID_ARGUMENT' })
  const incoming = body.todos
  if (!Array.isArray(incoming)) throw Object.assign(new Error('todos 必须是数组'), { code: 'INVALID_ARGUMENT' })
  if (incoming.length > 5000) throw Object.assign(new Error('单次推送超过 5000 条'), { code: 'INVALID_ARGUMENT' })

  const accepted = []
  const rejected = []
  for (const raw of incoming) {
    try {
      accepted.push(validateTodo(raw))
    } catch (error) {
      rejected.push({ id: raw && raw.id, reason: error.message })
    }
  }

  const current = db.listTodos('')
  const { todos: merged, conflicts } = mergeTodoSets(current, accepted)
  const byId = new Map(merged.map((todo) => [todo.id, todo]))
  const written = []
  for (const todo of accepted) {
    const winner = byId.get(todo.id)
    if (winner && winner === todo) {
      db.upsertTodo(winner, null)
      written.push(winner.id)
    }
  }

  return {
    protocolVersion: PROTOCOL_VERSION,
    serverTime: new Date().toISOString(),
    accepted: written.length,
    rejected,
    conflicts,
    todos: Array.from(byId.values()),
  }
}

// ---------- 导入 ----------

function importResolved(sourceName, resolved, dryRun) {
  let todoInserted = 0
  let todoUpdated = 0
  let captureInserted = 0
  let captureUpdated = 0

  for (const item of resolved.todos) {
    const existing = db.findTodoByExternalId(item.externalId)
    if (!dryRun) {
      const todo = validateTodo({
        id: existing ? existing.id : newId('todo'),
        title: item.title,
        notes: item.notes || '',
        status: item.status,
        dueAt: item.dueAt ?? undefined,
        createdAt: item.createdAt,
        updatedAt:
          existing && Date.parse(existing.updatedAt) > Date.parse(item.updatedAt)
            ? existing.updatedAt
            : item.updatedAt,
        rev: existing ? existing.rev : 0,
        deletedAt: item.deletedAt ?? undefined,
      })
      db.upsertTodo(todo, item.externalId)
    }
    if (existing) todoUpdated += 1
    else todoInserted += 1
  }

  for (const item of resolved.captures) {
    const existing = db.open().prepare('SELECT id FROM capture WHERE external_id = ?').get(item.externalId)
    if (!dryRun) {
      db.upsertCapture(
        {
          id: existing ? existing.id : newId('cap'),
          kind: item.kind,
          title: item.title,
          content: item.content,
          url: item.url,
          status: item.status,
          tags: item.tags,
          createdAt: item.createdAt,
          updatedAt: item.updatedAt,
          deletedAt: item.deletedAt,
          source: item.source,
        },
        item.externalId,
      )
    }
    if (existing) captureUpdated += 1
    else captureInserted += 1
  }

  return {
    source: sourceName,
    dryRun: Boolean(dryRun),
    schemaVersion: resolved.schemaVersion,
    todo: { inserted: todoInserted, updated: todoUpdated },
    capture: { inserted: captureInserted, updated: captureUpdated },
  }
}

// ---------- 路由 ----------

async function route(req, res) {
  const url = new URL(req.url, 'http://127.0.0.1')
  const method = req.method || 'GET'
  const cors = corsHeaders(req)

  if (method === 'OPTIONS') {
    res.writeHead(204, cors)
    res.end()
    return
  }

  if (url.pathname === '/healthz') {
    db.open()
    send(res, 200, {
      ok: true,
      extId: process.env.XHUB_EXT_ID || null,
      version: '0.1.0',
      protocolVersion: PROTOCOL_VERSION,
      node: process.version,
      uptimeMs: Date.now() - STARTED_AT,
      db: { path: db.dbPath(), schemaVersion: db.SCHEMA_VERSION, todos: db.countTodos(), captures: db.countCaptures() },
    }, cors)
    return
  }

  if (url.pathname === '/api/todos' && method === 'GET') {
    send(res, 200, listTodos(url), cors)
    return
  }
  if (url.pathname === '/api/todos' && method === 'POST') {
    send(res, 201, { todo: createTodo(await readBody(req)) }, cors)
    return
  }

  const todoMatch = /^\/api\/todos\/([A-Za-z0-9_.-]+)$/.exec(url.pathname)
  if (todoMatch && method === 'PATCH') {
    send(res, 200, { todo: patchTodo(todoMatch[1], await readBody(req)) }, cors)
    return
  }
  if (todoMatch && method === 'DELETE') {
    send(res, 200, { todo: deleteTodo(todoMatch[1]) }, cors)
    return
  }
  if (todoMatch && method === 'GET') {
    const todo = db.getTodo(todoMatch[1])
    if (!todo) fail(res, 404, 'NOT_FOUND', `待办不存在: ${todoMatch[1]}`)
    else send(res, 200, { todo }, cors)
    return
  }

  if (url.pathname === '/api/captures' && method === 'GET') {
    const limit = Math.min(Number(url.searchParams.get('limit') || 100) || 100, 500)
    send(res, 200, { captures: db.listCaptures(limit) }, cors)
    return
  }

  if (url.pathname === '/api/sync/pull' && method === 'POST') {
    send(res, 200, syncPull(await readBody(req)), cors)
    return
  }
  if (url.pathname === '/api/sync/push' && method === 'POST') {
    send(res, 200, syncPush(await readBody(req)), cors)
    return
  }

  if (url.pathname === '/api/webclip/fetch' && method === 'POST') {
    const body = await readBody(req)
    const target = body.url || url.searchParams.get('url')
    if (!target) {
      fail(res, 400, 'INVALID_ARGUMENT', '缺少 url')
      return
    }
    const page = await webclip.fetchPage(target, {
      timeoutMs: Number(body.timeoutMs) || webclip.REQUEST_TIMEOUT_MS,
      maxChars: Number(body.maxChars) || webclip.MAX_CHARS_DEFAULT,
    })
    send(res, 200, { page }, cors)
    return
  }

  if (url.pathname === '/api/import/legacy/discover' && method === 'GET') {
    send(res, 200, { candidates: legacy.discover() }, cors)
    return
  }

  if (url.pathname === '/api/import/legacy' && method === 'POST') {
    const body = await readBody(req)
    const file = body.path || legacy.candidateDbPaths()[0]
    const resolved = legacy.readLegacyDb(file)
    send(res, 200, { result: importResolved(file, resolved, body.dryRun), db: { todos: db.countTodos(), captures: db.countCaptures() } }, cors)
    return
  }

  if (url.pathname === '/api/import/browser' && method === 'POST') {
    const body = await readBody(req)
    const resolved = legacy.readBrowserState(body.state)
    send(res, 200, { result: importResolved('browser-state', resolved, body.dryRun), db: { todos: db.countTodos(), captures: db.countCaptures() } }, cors)
    return
  }

  if (url.pathname === '/api/state' && method === 'GET') {
    send(res, 200, {
      protocolVersion: PROTOCOL_VERSION,
      statuses: TODO_STATUSES,
      counts: { todos: db.countTodos(), tombstones: db.countTodos(true) - db.countTodos(), captures: db.countCaptures() },
      db: { path: db.dbPath(), schemaVersion: db.SCHEMA_VERSION },
    }, cors)
    return
  }

  fail(res, 404, 'NOT_FOUND', `未知路由 ${method} ${url.pathname}`)
}

const server = http.createServer((req, res) => {
  route(req, res).catch((error) => {
    if (res.headersSent) {
      res.end()
      return
    }
    const code = error.code || 'INTERNAL'
    if (code === 'INTERNAL') process.stderr.write(`[error] ${req.method} ${req.url} ${error.stack || error.message}\n`)
    fail(res, statusOfError(error), code, error.message)
  })
})

server.on('clientError', (_error, socket) => {
  if (socket.writable) socket.end('HTTP/1.1 400 Bad Request\r\n\r\n')
})

function shutdown(signal) {
  process.stdout.write(`收到 ${signal}，关闭数据库与端口\n`)
  server.close(() => {
    db.close()
    process.exit(0)
  })
  setTimeout(() => {
    db.close()
    process.exit(0)
  }, 2000).unref()
}

process.on('SIGTERM', () => shutdown('SIGTERM'))
process.on('SIGINT', () => shutdown('SIGINT'))

const port = Number(process.env.PORT || 0)
const host = process.env.XHUB_LISTEN_HOST || '127.0.0.1'
if (!Number.isInteger(port) || port < 0) {
  process.stderr.write(`PORT 非法: ${process.env.PORT}\n`)
  process.exit(2)
}

try {
  db.open()
} catch (error) {
  process.stderr.write(`数据库初始化失败: ${error.stack || error.message}\n`)
  process.exit(1)
}

server.listen(port, host, () => {
  const address = server.address()
  process.stdout.write(
    `zhihui service listening http://${host}:${address.port} ext=${process.env.XHUB_EXT_ID || '-'} ` +
      `node=${process.version} db=${db.dbPath()}\n`,
  )
})

module.exports = { server }
