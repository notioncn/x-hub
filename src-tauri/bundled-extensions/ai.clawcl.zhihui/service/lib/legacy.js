'use strict'

/**
 * 旧数据迁移。
 *
 * 两个来源，都只读：
 *  1. ClawclAI / DeskLinkAI 桌面版 SQLite（schema v37，user_task + capture + tag）
 *  2. desklinkai-rebuilt 原型导出的 JSON（localStorage 快照：captures + projects[].tasks）
 *
 * 幂等靠 external_id：旧主键写进 external_id，重复导入只更新不新增。
 */

const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')
const { DatabaseSync } = require('node:sqlite')

const LEGACY_TASK_STATUS = {
  todo: 'open',
  pending: 'open',
  open: 'open',
  doing: 'doing',
  in_progress: 'doing',
  active: 'doing',
  done: 'done',
  completed: 'done',
  archived: 'archived',
  cancelled: 'archived',
}

/** 桌面版可能的数据库位置（按优先级）。 */
function candidateDbPaths() {
  const home = os.homedir()
  const base = path.join(home, 'Library', 'Application Support')
  return [
    path.join(base, 'clawclai', 'desklinkai.db'),
    path.join(base, 'DeskLinkAI', 'desklinkai.db'),
    path.join(base, 'clawclai', 'clawclai.db'),
    path.join(base, '@desklinkai', 'electron', 'desklinkai.db'),
  ]
}

/** 旧库时间形如 "2026-10-14 08:43:21.207"（本地/UTC 混杂），统一转成 ISO-8601。 */
function parseTime(value) {
  if (!value) return null
  const text = String(value).trim()
  // 旧库有 "2026-10-14 08:43:21.207" 这类无时区写法，按本地时间解释（与原客户端一致）
  const ms = Date.parse(text.includes('T') ? text : text.replace(' ', 'T'))
  return Number.isNaN(ms) ? null : new Date(ms).toISOString()
}

function tableExists(db, name) {
  return Boolean(db.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name=?").get(name))
}

/** 扫描候选库，返回可用列表（只读，不动原文件）。 */
function discover() {
  return candidateDbPaths().map((file) => {
    if (!fs.existsSync(file)) return { path: file, exists: false }
    let result = { path: file, exists: true, size: fs.statSync(file).size }
    try {
      const db = new DatabaseSync(file, { readOnly: true })
      try {
        const meta = tableExists(db, 'app_meta') ? db.prepare('SELECT * FROM app_meta LIMIT 1').get() : null
        result.schemaVersion = meta ? String(meta.schema_version) : null
        result.tables = ['user_task', 'capture', 'tag'].filter((t) => tableExists(db, t))
        result.tasks = tableExists(db, 'user_task') ? db.prepare('SELECT COUNT(*) AS n FROM user_task').get().n : 0
        result.captures = tableExists(db, 'capture') ? db.prepare('SELECT COUNT(*) AS n FROM capture').get().n : 0
      } finally {
        db.close()
      }
    } catch (error) {
      result.error = error.message
    }
    return result
  })
}

/** 从桌面版 SQLite 读出规范化后的 todo / capture（纯读取）。 */
function readLegacyDb(file) {
  if (!fs.existsSync(file)) {
    const error = new Error(`数据库不存在: ${file}`)
    error.code = 'NOT_FOUND'
    throw error
  }
  const db = new DatabaseSync(file, { readOnly: true })
  try {
    const todos = []
    if (tableExists(db, 'user_task')) {
      const tagNames = new Map()
      if (tableExists(db, 'tag')) {
        for (const row of db.prepare('SELECT tag_id, name FROM tag').all()) tagNames.set(row.tag_id, row.name)
      }
      const rows = db.prepare('SELECT * FROM user_task').all()
      for (const row of rows) {
        const created = parseTime(row.created_at) ?? new Date().toISOString()
        let tags = []
        try {
          const parsed = JSON.parse(row.tags_json || '[]')
          tags = Array.isArray(parsed) ? parsed.map((t) => tagNames.get(t) ?? t).filter(Boolean) : []
        } catch {
          tags = []
        }
        todos.push({
          externalId: row.task_id,
          title: (row.title || '').trim() || '(无标题任务)',
          notes: [row.description, row.completion_notes].filter(Boolean).join('\n\n'),
          status: LEGACY_TASK_STATUS[String(row.status || '').toLowerCase()] || 'open',
          dueAt: parseTime(row.scheduled_date),
          createdAt: created,
          updatedAt: parseTime(row.updated_at) ?? created,
          deletedAt: parseTime(row.deleted_at),
          tags,
        })
      }
    }

    const captures = []
    if (tableExists(db, 'capture')) {
      for (const row of db.prepare('SELECT * FROM capture').all()) {
        const created = parseTime(row.created_at) ?? new Date().toISOString()
        captures.push({
          externalId: row.capture_id,
          kind: row.type === 'link' || row.source_url ? 'link' : 'text',
          title: (row.title || '').trim(),
          content: row.content || '',
          url: row.source_url || null,
          status: row.inbox_status || 'new',
          tags: [],
          createdAt: created,
          updatedAt: parseTime(row.updated_at) ?? created,
          deletedAt: parseTime(row.deleted_at),
          source: 'clawclai',
        })
      }
    }

    const meta = tableExists(db, 'app_meta') ? db.prepare('SELECT * FROM app_meta LIMIT 1').get() : null
    return {
      schemaVersion: meta ? String(meta.schema_version) : null,
      todos,
      captures,
    }
  } finally {
    db.close()
  }
}

/** 从原型导出的 JSON 快照里取 captures 与 projects[].tasks。 */
function readBrowserState(state) {
  if (!state || typeof state !== 'object') {
    const error = new Error('state 必须是对象')
    error.code = 'INVALID_ARGUMENT'
    throw error
  }
  const todos = []
  for (const project of Array.isArray(state.projects) ? state.projects : []) {
    for (const task of Array.isArray(project.tasks) ? project.tasks : []) {
      const created = parseTime(task.createdAt) ?? parseTime(project.createdAt) ?? new Date().toISOString()
      todos.push({
        externalId: `project:${project.id}:task:${task.id}`,
        title: String(task.title || '(无标题任务)').trim() || '(无标题任务)',
        notes: `来自项目「${project.name || project.id}」`,
        status: task.done ? 'done' : 'open',
        dueAt: null,
        createdAt: created,
        updatedAt: parseTime(task.updatedAt) ?? created,
        deletedAt: null,
        tags: [project.name].filter(Boolean),
      })
    }
  }

  const captures = []
  for (const item of Array.isArray(state.captures) ? state.captures : []) {
    const created = parseTime(item.createdAt) ?? new Date().toISOString()
    captures.push({
      externalId: item.id,
      kind: ['text', 'link', 'image', 'audio'].includes(item.kind) ? item.kind : 'text',
      title: String(item.title || '').trim(),
      content: String(item.content || ''),
      url: item.url || null,
      status: item.status || 'new',
      tags: Array.isArray(item.tags) ? item.tags.map(String) : [],
      createdAt: created,
      updatedAt: parseTime(item.updatedAt) ?? created,
      deletedAt: null,
      source: 'prototype',
    })
  }
  return { schemaVersion: String(state.version ?? ''), todos, captures }
}

module.exports = {
  candidateDbPaths,
  discover,
  readLegacyDb,
  readBrowserState,
}
