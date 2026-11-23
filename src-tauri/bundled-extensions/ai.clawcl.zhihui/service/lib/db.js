'use strict'

/**
 * SQLite 存储层。
 *
 * 用 Node 24 内置的 node:sqlite（DatabaseSync），不依赖 better-sqlite3：
 * service 后端由宿主以「只带代码、不带 node_modules」的方式启动，原生模块装不进来。
 *
 * 数据落在扩展目录内的 .data/（宿主的热重载与打包都会跳过点开头的目录）。
 * 时间列一律 ISO-8601 UTC 字符串：同一格式下字典序即时间序，索引与 > 比较都成立。
 */

const fs = require('node:fs')
const path = require('node:path')
const { DatabaseSync } = require('node:sqlite')

const SCHEMA_VERSION = 1

/** 扩展根目录：service/ 的上一级。不要用宿主数据根反推。 */
function extensionDir() {
  return path.resolve(__dirname, '..', '..')
}

function dataDir() {
  const dir = path.join(extensionDir(), '.data')
  fs.mkdirSync(dir, { recursive: true })
  return dir
}

function dbPath() {
  return process.env.ZHIHUI_DB_PATH || path.join(dataDir(), 'zhihui.db')
}

let handle = null

function migrate(db) {
  db.exec(`
    CREATE TABLE IF NOT EXISTS meta (
      k TEXT PRIMARY KEY,
      v TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS todo (
      id          TEXT PRIMARY KEY,
      title       TEXT NOT NULL,
      notes       TEXT,
      status      TEXT NOT NULL DEFAULT 'open',
      due_at      TEXT,
      created_at  TEXT NOT NULL,
      updated_at  TEXT NOT NULL,
      rev         INTEGER NOT NULL DEFAULT 0,
      deleted_at  TEXT,
      external_id TEXT
    );
    CREATE INDEX IF NOT EXISTS idx_todo_updated ON todo(updated_at);
    CREATE UNIQUE INDEX IF NOT EXISTS idx_todo_external
      ON todo(external_id) WHERE external_id IS NOT NULL;
    CREATE TABLE IF NOT EXISTS capture (
      id          TEXT PRIMARY KEY,
      kind        TEXT NOT NULL DEFAULT 'text',
      title       TEXT NOT NULL DEFAULT '',
      content     TEXT NOT NULL DEFAULT '',
      url         TEXT,
      status      TEXT NOT NULL DEFAULT 'new',
      tags        TEXT NOT NULL DEFAULT '[]',
      created_at  TEXT NOT NULL,
      updated_at  TEXT NOT NULL,
      deleted_at  TEXT,
      source      TEXT NOT NULL DEFAULT 'local',
      external_id TEXT
    );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_capture_external
      ON capture(external_id) WHERE external_id IS NOT NULL;
    CREATE INDEX IF NOT EXISTS idx_capture_created ON capture(created_at);
  `)
  const current = Number(db.prepare('PRAGMA user_version').get().user_version || 0)
  if (current < SCHEMA_VERSION) db.exec(`PRAGMA user_version = ${SCHEMA_VERSION}`)
}

function open() {
  if (handle) return handle
  const file = dbPath()
  fs.mkdirSync(path.dirname(file), { recursive: true })
  const db = new DatabaseSync(file)
  db.exec('PRAGMA journal_mode = WAL')
  db.exec('PRAGMA busy_timeout = 5000')
  db.exec('PRAGMA foreign_keys = ON')
  migrate(db)
  handle = db
  return db
}

function close() {
  if (!handle) return
  try {
    handle.exec('PRAGMA wal_checkpoint(TRUNCATE)')
  } catch {
    /* 关闭阶段的 checkpoint 失败不影响数据正确性 */
  }
  try {
    handle.close()
  } finally {
    handle = null
  }
}

function getMeta(key) {
  const row = open().prepare('SELECT v FROM meta WHERE k = ?').get(key)
  return row ? row.v : null
}

function setMeta(key, value) {
  open()
    .prepare('INSERT INTO meta(k, v) VALUES(?, ?) ON CONFLICT(k) DO UPDATE SET v = excluded.v')
    .run(key, String(value))
}

/** 行 → 领域对象：只映射白名单字段，缺省字段不出现（与 core 的 optional 语义一致）。 */
function rowToTodo(row) {
  const todo = {
    id: row.id,
    title: row.title,
    status: row.status,
    createdAt: row.created_at,
    updatedAt: row.updated_at,
    rev: row.rev,
  }
  if (row.notes !== null && row.notes !== undefined) todo.notes = row.notes
  if (row.due_at) todo.dueAt = row.due_at
  if (row.deleted_at) todo.deletedAt = row.deleted_at
  return todo
}

function listTodos(since = '') {
  return open()
    .prepare('SELECT * FROM todo WHERE updated_at > ? ORDER BY updated_at ASC')
    .all(since || '')
    .map(rowToTodo)
}

function getTodo(id) {
  const row = open().prepare('SELECT * FROM todo WHERE id = ?').get(id)
  return row ? rowToTodo(row) : null
}

function upsertTodo(todo, externalId) {
  open()
    .prepare(
      `INSERT INTO todo(id, title, notes, status, due_at, created_at, updated_at, rev, deleted_at, external_id)
       VALUES(:id, :title, :notes, :status, :due_at, :created_at, :updated_at, :rev, :deleted_at, :external_id)
       ON CONFLICT(id) DO UPDATE SET
         title = excluded.title,
         notes = excluded.notes,
         status = excluded.status,
         due_at = excluded.due_at,
         updated_at = excluded.updated_at,
         rev = excluded.rev,
         deleted_at = excluded.deleted_at,
         external_id = COALESCE(excluded.external_id, todo.external_id)`,
    )
    .run({
      id: todo.id,
      title: todo.title,
      notes: todo.notes ?? null,
      status: todo.status,
      due_at: todo.dueAt ?? null,
      created_at: todo.createdAt,
      updated_at: todo.updatedAt,
      rev: todo.rev,
      deleted_at: todo.deletedAt ?? null,
      external_id: externalId ?? null,
    })
  return todo
}

function countTodos(includeDeleted = false) {
  const sql = includeDeleted
    ? 'SELECT COUNT(*) AS n FROM todo'
    : 'SELECT COUNT(*) AS n FROM todo WHERE deleted_at IS NULL'
  return open().prepare(sql).get().n
}

function findTodoByExternalId(externalId) {
  const row = open().prepare('SELECT * FROM todo WHERE external_id = ?').get(externalId)
  return row ? rowToTodo(row) : null
}

function rowToCapture(row) {
  let tags = []
  try {
    tags = JSON.parse(row.tags || '[]')
  } catch {
    tags = []
  }
  return {
    id: row.id,
    kind: row.kind,
    title: row.title,
    content: row.content,
    url: row.url,
    status: row.status,
    tags,
    createdAt: row.created_at,
    updatedAt: row.updated_at,
    deletedAt: row.deleted_at,
    source: row.source,
  }
}

function upsertCapture(capture, externalId) {
  open()
    .prepare(
      `INSERT INTO capture(id, kind, title, content, url, status, tags, created_at, updated_at, deleted_at, source, external_id)
       VALUES(:id, :kind, :title, :content, :url, :status, :tags, :created_at, :updated_at, :deleted_at, :source, :external_id)
       ON CONFLICT(id) DO UPDATE SET
         kind = excluded.kind,
         title = excluded.title,
         content = excluded.content,
         url = excluded.url,
         status = excluded.status,
         tags = excluded.tags,
         updated_at = excluded.updated_at,
         deleted_at = excluded.deleted_at,
         external_id = COALESCE(excluded.external_id, capture.external_id)`,
    )
    .run({
      id: capture.id,
      kind: capture.kind,
      title: capture.title,
      content: capture.content,
      url: capture.url ?? null,
      status: capture.status,
      tags: JSON.stringify(capture.tags || []),
      created_at: capture.createdAt,
      updated_at: capture.updatedAt,
      deleted_at: capture.deletedAt ?? null,
      source: capture.source,
      external_id: externalId ?? null,
    })
  return capture
}

function listCaptures(limit = 100) {
  return open()
    .prepare('SELECT * FROM capture WHERE deleted_at IS NULL ORDER BY created_at DESC LIMIT ?')
    .all(limit)
    .map(rowToCapture)
}

function countCaptures() {
  return open().prepare('SELECT COUNT(*) AS n FROM capture WHERE deleted_at IS NULL').get().n
}

module.exports = {
  SCHEMA_VERSION,
  extensionDir,
  dataDir,
  dbPath,
  open,
  close,
  getMeta,
  setMeta,
  rowToTodo,
  listTodos,
  getTodo,
  upsertTodo,
  countTodos,
  findTodoByExternalId,
  rowToCapture,
  upsertCapture,
  listCaptures,
  countCaptures,
}
