'use strict'

/**
 * 待办领域逻辑（service 侧，纯函数）。
 *
 * 规范实现是 packages/core/src/todo.ts + merge.ts；这里必须逐字段一致，
 * 由 apps/desktop/test/parity 与 packages/core/test/parity.test.ts 双向比对。
 * 时间一律 ISO-8601 UTC 字符串（与前端 UI、同步协议同一约定）。
 */

const TODO_STATUSES = ['open', 'doing', 'done', 'archived']

class TodoValidationError extends Error {
  constructor(message) {
    super(message)
    this.name = 'TodoValidationError'
    this.code = 'INVALID_ARGUMENT'
  }
}

function requireString(value, field) {
  if (typeof value !== 'string' || value.trim() === '') {
    throw new TodoValidationError(`${field} 必须是非空字符串`)
  }
  return value
}

function optionalString(value, field) {
  if (value === undefined || value === null) return undefined
  if (typeof value !== 'string') throw new TodoValidationError(`${field} 必须是字符串`)
  return value
}

function requireIso(value, field) {
  const text = requireString(value, field)
  if (Number.isNaN(Date.parse(text))) throw new TodoValidationError(`${field} 不是合法时间`)
  return text
}

function isTodoStatus(value) {
  return typeof value === 'string' && TODO_STATUSES.includes(value)
}

/** 只取已知字段并校验，避免外部 JSON 注入额外属性。 */
function validateTodo(input) {
  if (typeof input !== 'object' || input === null) {
    throw new TodoValidationError('待办必须是对象')
  }
  const status = input.status ?? 'open'
  if (!isTodoStatus(status)) throw new TodoValidationError(`status 不合法：${String(status)}`)
  const rev = input.rev ?? 0
  if (!Number.isInteger(rev) || rev < 0) throw new TodoValidationError('rev 必须是非负整数')

  const todo = {
    id: requireString(input.id, 'id'),
    title: requireString(input.title, 'title'),
    status,
    createdAt: requireIso(input.createdAt, 'createdAt'),
    updatedAt: requireIso(input.updatedAt, 'updatedAt'),
    rev,
  }
  const notes = optionalString(input.notes, 'notes')
  if (notes !== undefined) todo.notes = notes
  const dueAt = optionalString(input.dueAt, 'dueAt')
  if (dueAt !== undefined) todo.dueAt = requireIso(dueAt, 'dueAt')
  const deletedAt = optionalString(input.deletedAt, 'deletedAt')
  if (deletedAt !== undefined) todo.deletedAt = requireIso(deletedAt, 'deletedAt')
  return todo
}

function isDeleted(todo) {
  return typeof todo.deletedAt === 'string'
}

function contentKey(todo) {
  return JSON.stringify([todo.title, todo.notes ?? null, todo.status, todo.dueAt ?? null, todo.deletedAt ?? null])
}

/** 版本比较：updatedAt 优先，其次 rev，最后墓碑优先。返回正数表示 a 更新。 */
function compareTodoVersion(a, b) {
  const timeDelta = Date.parse(a.updatedAt) - Date.parse(b.updatedAt)
  if (timeDelta !== 0) return timeDelta
  const revDelta = a.rev - b.rev
  if (revDelta !== 0) return revDelta
  if (isDeleted(a) !== isDeleted(b)) return isDeleted(a) ? 1 : -1
  return 0
}

function pickWinner(local, remote) {
  return compareTodoVersion(local, remote) >= 0 ? 'local' : 'remote'
}

/** 合并两端待办：同 ID 取较新版本；内容不同则记录冲突。 */
function mergeTodoSets(local, remote) {
  const byId = new Map()
  for (const todo of local) {
    const slot = byId.get(todo.id) ?? {}
    slot.local = todo
    byId.set(todo.id, slot)
  }
  for (const todo of remote) {
    const slot = byId.get(todo.id) ?? {}
    slot.remote = todo
    byId.set(todo.id, slot)
  }

  const todos = []
  const conflicts = []
  for (const [id, slot] of byId) {
    if (slot.local && slot.remote) {
      const winner = pickWinner(slot.local, slot.remote)
      if (contentKey(slot.local) !== contentKey(slot.remote)) {
        conflicts.push({
          id,
          winner,
          localUpdatedAt: slot.local.updatedAt,
          remoteUpdatedAt: slot.remote.updatedAt,
        })
      }
      todos.push(winner === 'local' ? slot.local : slot.remote)
      continue
    }
    const only = slot.local ?? slot.remote
    if (only) todos.push(only)
  }

  todos.sort((a, b) => {
    const delta = Date.parse(b.updatedAt) - Date.parse(a.updatedAt)
    return delta !== 0 ? delta : a.id.localeCompare(b.id)
  })

  return { todos, conflicts }
}

/** 清理过期墓碑（保留 30 天，避免删除被旧副本复活）。 */
function compactTombstones(todos, olderThan) {
  const threshold = Date.parse(olderThan)
  if (Number.isNaN(threshold)) throw new Error('olderThan 不是合法时间')
  return todos.filter((todo) => {
    if (!isDeleted(todo)) return true
    return Date.parse(todo.deletedAt) >= threshold
  })
}

module.exports = {
  TODO_STATUSES,
  TodoValidationError,
  validateTodo,
  isTodoStatus,
  isDeleted,
  contentKey,
  compareTodoVersion,
  pickWinner,
  mergeTodoSets,
  compactTombstones,
}
