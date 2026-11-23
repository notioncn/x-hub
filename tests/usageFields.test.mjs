/**
 * AI 用量观测（M3）的前后端字段对齐单测。
 *
 *   node --test tests/usageFields.test.mjs
 *
 * ## 为什么需要它
 *
 * Rust 侧的 `repo/usage.rs` 用 `#[serde(rename_all = "camelCase")]` 把结构体序列化给前端，
 * 而 TS 侧的类型是**手抄**的（TS 无法 import Rust 结构体）。两边靠约定对齐，
 * 抄错时**编译期与运行期都不报错**，只表现为「界面上那个字段永远是 undefined」。
 *
 * 写这份类型时真实踩到一次：`UsageRow` 里把 `sessionId` 写成了 `session_id`
 * （其余字段都是驼峰）。vue-tsc 零错误通过，而前端按 `session_id` 取值永远是 undefined
 * —— 用户的直接后果是「明细表里所有行都显示成非会话记录」。
 * M1-G 的 `issue_keys_are_the_frontend_contract` 钉的是同一类风险（14 个 camelCase 字面串），
 * 那条靠人记着「改 Rust 枚举要同步前端」；这条把整个字段集合做成集合比较，
 * **加字段、改名字、漏名字都会被抓住**，不需要人记着。
 *
 * ## 断言方向
 *
 * 用集合比较而不是逐字段硬编码期望值：硬编码期望值会在两侧同时改错时仍然通过，
 * 而集合比较只关心「两边是否一致」——这正是我们要的性质（一致性，不是某个特定形状）。
 * 另外补一条方向性断言：TS 侧**多出**字段也要报（后端没给，前端永远拿到 undefined）。
 */
import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const root = join(dirname(fileURLToPath(import.meta.url)), '..')
const RUST = readFileSync(join(root, 'src-tauri/src/repo/usage.rs'), 'utf8')
const TS = readFileSync(join(root, 'src/api/tauri.ts'), 'utf8')

const toCamel = (s) => s.replace(/_([a-z0-9])/g, (_, c) => c.toUpperCase())

/**
 * 从 Rust 源码里取一个 struct 的字段名（已按 serde 的 camelCase 口径转换）。
 *
 * 只认 `pub name: Type` 形状：本文件里所有跨 IPC 的结构体字段都是 pub
 * （M3-C 踩过一次——私有字段 serde 能序列化、编译不报错，但口径不一致，
 * 与底座既有 CitationView 的写法割裂）。
 */
function rustFields(structName) {
  const start = RUST.indexOf(`pub struct ${structName} {`)
  assert.notEqual(start, -1, `Rust 侧找不到 struct ${structName}`)
  const body = RUST.slice(start).split('\n').slice(1)
  const out = []
  for (const line of body) {
    if (line.trimStart().startsWith('}')) break
    const m = line.match(/^\s*pub\s+([a-z0-9_]+)\s*:\s*\S/)
    if (m) out.push(toCamel(m[1]))
  }
  assert.ok(out.length > 0, `struct ${structName} 没解析出字段（写法变了？正则要跟着改）`)
  return out
}

/** 从 TS 源码里取一个 interface 的字段名。 */
function tsFields(ifaceName) {
  const start = TS.indexOf(`export interface ${ifaceName} {`)
  assert.notEqual(start, -1, `TS 侧找不到 interface ${ifaceName}`)
  const body = TS.slice(start).split('\n').slice(1)
  const out = []
  for (const line of body) {
    if (line.trimStart().startsWith('}')) break
    // 支持可选标记 `?` 与注释行（注释以 // 或 /** 开头，不匹配字段形状）
    const m = line.match(/^\s{2}([A-Za-z_][A-Za-z0-9_]*)\??\s*:/)
    if (m) out.push(m[1])
  }
  assert.ok(out.length > 0, `interface ${ifaceName} 没解析出字段`)
  return out
}

/** 两侧字段集合必须完全相同；差异要指名道姓地报出来。 */
function assertSameFields(label, rs, ts) {
  const onlyRust = rs.filter((f) => !ts.includes(f))
  const onlyTs = ts.filter((f) => !rs.includes(f))
  assert.deepEqual(
    { onlyRust, onlyTs },
    { onlyRust: [], onlyTs: [] },
    `${label} 前后端字段不一致：\n` +
      (onlyRust.length ? `  Rust 有而 TS 缺（前端拿不到）：${onlyRust.join(', ')}\n` : '') +
      (onlyTs.length ? `  TS 有而 Rust 没给（永远是 undefined）：${onlyTs.join(', ')}` : ''),
  )
}

const PAIRS = [
  ['UsageSummary', 'UsageSummary'],
  ['BreakdownRow', 'UsageBreakdownRow'],
  ['Overview', 'UsageOverview'],
  ['UsageRow', 'UsageRow'],
  ['DetailPage', 'UsageDetailPage'],
]

test('M3 用量类型：Rust 结构体与 TS interface 的字段集合逐一对齐', () => {
  for (const [rs, ts] of PAIRS) assertSameFields(`${rs} ↔ ${ts}`, rustFields(rs), tsFields(ts))
})

test('UsageRow.sessionId 是驼峰（真实踩过的错：写成 session_id 后前端永远是 undefined）', () => {
  const ts = tsFields('UsageRow')
  assert.ok(ts.includes('sessionId'), '必须是 sessionId，不是 session_id')
  assert.ok(!ts.includes('session_id'), 'TS 侧不该出现蛇形字段名')
  // 后端确实有这个字段（serde 会转成 sessionId）
  assert.ok(rustFields('UsageRow').includes('sessionId'))
})

/**
 * 「TS 侧不允许蛇形」这条规则**只适用于 M3 的五个 interface**，不是全仓约定。
 *
 * 既有的 `ChatMessage.session_id` / `ChatSession.tokens_input` 等就是蛇形，
 * 而且它们是**正确**的：对应的 Rust 结构体（`models.rs`）没有
 * `#[serde(rename_all = "camelCase")]`，序列化保持字段原名。
 * 反过来 M3 的结构体都带了 camelCase，所以那边必须驼峰。
 *
 * 把这点写明的原因：若不说明边界，后来的人看到这条测试会以为全仓该禁蛇形，
 * 进而去「修」`ChatMessage` —— 那会真的把前后端弄不一致（前端改驼峰取值、
 * 后端仍发蛇形），把一个正确的既有代码改坏。
 */
test('M3 用量类型：TS 侧不允许任何蛇形字段名', () => {
  for (const [, ts] of PAIRS) {
    const snake = tsFields(ts).filter((f) => f.includes('_'))
    assert.deepEqual(snake, [], `${ts} 里有蛇形字段（serde 是 camelCase，取值会 miss）：${snake.join(', ')}`)
  }
})

/**
 * 从 tauri.ts 里取某个命令 invoke 的**参数对象**文本（按括号配对截到匹配的 `}`）。
 *
 * 初版用固定 400 字窗口，结果 `prune_usage` 的窗口越界到了后面 `create_report` 的参数，
 * 报出「TS 有而 Rust 没给：title, template, config, materials, id」——
 * 那是**测试自身的缺陷**，不是前后端不一致。按括号配对取才只拿到本命令的参数。
 */
function invokeArgObject(cmd) {
  const i = TS.indexOf(`'${cmd}'`)
  assert.notEqual(i, -1, `tauri.ts 里找不到命令 ${cmd}`)
  const open = TS.indexOf('{', i)
  assert.notEqual(open, -1, `${cmd} 的 invoke 没有参数对象`)
  let depth = 0
  for (let j = open; j < TS.length; j++) {
    if (TS[j] === '{') depth++
    else if (TS[j] === '}') {
      depth--
      if (depth === 0) return TS.slice(open, j + 1)
    }
  }
  assert.fail(`${cmd} 的参数对象括号不配对`)
}

const USAGE_CMDS = ['get_usage_overview', 'list_usage_detail', 'prune_usage']

test('M3 用量 API：invoke 的参数名也是驼峰（Tauri 按 camelCase 映射 Rust 的 snake_case 形参）', () => {
  for (const cmd of USAGE_CMDS) {
    const seg = invokeArgObject(cmd)
    const keys = [...seg.matchAll(/([A-Za-z_][A-Za-z0-9_]*)\s*:/g)].map((m) => m[1])
    assert.ok(keys.length > 0, `${cmd} 的参数对象没解析出 key`)
    const snake = keys.filter((k) => k.includes('_'))
    assert.deepEqual(snake, [], `${cmd} 的参数名用了蛇形（后端收不到，会当 null）：${snake.join(', ')}`)
  }
})

test('M3 用量 API：Rust 命令形参与 TS 传参名一一对应（漏传等于后端拿 null）', () => {
  const CMDS = readFileSync(join(root, 'src-tauri/src/commands.rs'), 'utf8')
  /** 取命令的形参名（跳过 state：它由 Tauri 注入，前端不传） */
  const paramNames = (fnName) => {
    const start = CMDS.indexOf(`pub fn ${fnName}(`)
    assert.notEqual(start, -1, `commands.rs 里找不到 ${fnName}`)
    const seg = CMDS.slice(start).split('\n').slice(1)
    const out = []
    for (const line of seg) {
      if (line.includes(') ->')) break
      const m = line.match(/^\s{4}([a-z_]+)\s*:\s*\S/)
      if (m && m[1] !== 'state') out.push(toCamel(m[1]))
    }
    assert.ok(out.length > 0, `${fnName} 没解析出形参（写法变了？正则要跟着改）`)
    return out
  }
  const tsParamKeys = (cmd) => {
    const seg = invokeArgObject(cmd)
    return [...seg.matchAll(/([A-Za-z_][A-Za-z0-9_]*)\s*:/g)].map((m) => m[1])
  }
  for (const cmd of USAGE_CMDS) {
    assertSameFields(`命令 ${cmd} 的形参`, paramNames(cmd), tsParamKeys(cmd))
  }
})
