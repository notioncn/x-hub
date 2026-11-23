<script setup lang="ts">
// AI 报告工作台（M2-D）：一级视图，与待办/速记同级。
//
// 为什么是一级视图而不是插件或挂在 AI 助手下：报告是底座的**原生**能力
// （7 张表、16 个命令、引文溯源、版本快照、证据缺口），不是一个可选扩展。
// 塞进插件 iframe 会让它拿不到宿主的笔记/待办/记忆作为材料，
// 而「基于自己的工作数据写报告」正是这个功能的全部意义。
//
// 产品核心是**引文可追溯**：AI 生成的每一段都要能回查到出处。
// 所以界面上三处必须显式呈现，而不是藏在数据里：
//   1. 未核验的引文（confidence 0.3）要标红——那是模型可能编造的出处；
//   2. 证据缺口要列出来——那是 AI 自己承认「这段我证据不够」；
//   3. 材料清单要可见可改——报告写得对不对，取决于喂进去的材料对不对。

import { computed, inject, onBeforeUnmount, onMounted, ref } from 'vue'
import {
  ChevronLeft, Download, FileText, ListTodo, Plus,
  RotateCcw, Sparkles, Trash2, X,
} from 'lucide-vue-next'
import {
  isTauri, tauriApi,
  type Report, type ReportDetail, type ReportSection, type ReportCitation,
  type ReportStats, type ReportVersion, type ReportOperation, type ReportStyle,
  type GenerateSectionResult, type Note, type Todo, type ChatStreamEvent,
} from '../api/tauri'

// toast 走底座的 inject 口径（index.vue:1343 provide('showToast', …)）。
// 不要自造全局事件：底座没有 xh-toast 的监听者，那样写所有提示都会**静默失效**——
// 用户点了「生成」「保存材料」看不到任何反馈，看起来像功能坏了。
// 签名与 TodoView 一致带上 action?：底座 showToast 支持操作按钮，
// 只声明 (msg) 虽能通过类型检查，但会把「带操作的提示」这个能力悄悄丢掉。
const showToast = inject<(msg: string, action?: { label: string; onClick: () => void }) => void>(
  'showToast',
  () => {},
)

// ---------------------------------------------------------------------------
// 模板：15 个，与后端 repo::report::TEMPLATE_SECTIONS 同源
// ---------------------------------------------------------------------------
// 章节文本不在前端重复一份：后端建报告时已经按模板把章节种子进库了。
// 这里只放展示用的名称与说明，避免两处清单漂移（曾经因为照抄 schema.sql 的
// 过时注释以为只有 4 个模板，实际 15 个）。
const TEMPLATES: Array<{ key: string; name: string; desc: string }> = [
  { key: 'weekly', name: '周报', desc: '复盘本周进展、问题与下周计划' },
  { key: 'monthly', name: '月报', desc: '月度成果、问题改进与下月目标' },
  { key: 'quarterly', name: '季报', desc: '季度目标完成度与下季度规划' },
  { key: 'annual', name: '年终总结', desc: '年度业绩、能力成长与来年规划' },
  { key: 'meeting', name: '会议纪要', desc: '议程、讨论要点、决议与行动项' },
  { key: 'proposal', name: '方案汇报', desc: '背景、方案、实施路径与预期成效' },
  { key: 'industry_research', name: '行业研究', desc: '市场趋势、竞争格局与机会判断' },
  { key: 'data_analysis', name: '数据分析', desc: '核心指标、深度拆解与数据驱动结论' },
  { key: 'market_research', name: '市场调研', desc: '市场概况、用户洞察与切入机会' },
  { key: 'user_research', name: '用户研究', desc: '用户画像、行为痛点与优化建议' },
  { key: 'project_initiation', name: '项目立项', desc: '立项动因、目标范围、资源与风险' },
  { key: 'feasibility_analysis', name: '可行性分析', desc: '技术、商业与运营可行性判断' },
  { key: 'review', name: '复盘', desc: '过程执行、经验教训与行动建议' },
  { key: 'competitor', name: '竞品分析', desc: '功能对比、优劣势与差异化策略' },
  { key: 'custom', name: '自定义', desc: '通用三段结构，自由发挥' },
]
const templateName = (key: string) => TEMPLATES.find(t => t.key === key)?.name ?? key

const STATUS_LABEL: Record<string, string> = { drafting: '起草中', reviewing: '审阅中', done: '已完成' }

const OPERATIONS: Array<{ key: ReportOperation; label: string }> = [
  { key: 'generate', label: '生成' },
  { key: 'rewrite', label: '重写' },
  { key: 'expand', label: '扩写' },
  { key: 'compress', label: '压缩' },
  { key: 'polish', label: '润色' },
  { key: 'formal', label: '转正式' },
  { key: 'casual', label: '转轻松' },
]
const STYLES: Array<{ key: ReportStyle; label: string }> = [
  { key: 'business', label: '商务' },
  { key: 'academic', label: '学术' },
  { key: 'simple', label: '简洁' },
  { key: 'detailed', label: '详尽' },
]

// ---------------------------------------------------------------------------
// 列表态
// ---------------------------------------------------------------------------
const reports = ref<Report[]>([])
const stats = ref<ReportStats>({ drafting: 0, reviewing: 0, done: 0, total: 0 })
const loading = ref(false)
const statusFilter = ref<string>('') // '' = 全部

async function reloadList() {
  if (!isTauri()) return
  loading.value = true
  try {
    const statuses = statusFilter.value ? [statusFilter.value] : undefined
    reports.value = await tauriApi.listReports(statuses, undefined, 200, 0)
    stats.value = await tauriApi.reportStats()
  } catch (e) {
    showToast(`报告列表加载失败：${errMsg(e)}`)
  } finally {
    loading.value = false
  }
}

// ---------------------------------------------------------------------------
// 详情态
// ---------------------------------------------------------------------------
const detail = ref<ReportDetail | null>(null)
const saving = ref(false)
/** 正在生成的章节 id（同时只允许一个：并发生成会让模型各写各的、引文位置互相踩） */
const generatingId = ref<number | null>(null)
/** 生成中的增量正文（流式 Chunk 累积，只用于「正在写」的视觉反馈） */
const streamingText = ref('')

async function openReport(id: number) {
  if (!isTauri()) return
  loading.value = true
  try {
    const d = await tauriApi.getReport(id)
    if (!d) {
      showToast('报告已不存在，列表已刷新')
      detail.value = null
      void reloadList()
      return
    }
    detail.value = d
  } catch (e) {
    showToast(`报告加载失败：${errMsg(e)}`)
  } finally {
    loading.value = false
  }
}

function backToList() {
  detail.value = null
  void reloadList()
}

/** 章节按 orderIndex 排；同级再按 id，保证与后端 sections() 的次序一致 */
const sortedSections = computed<ReportSection[]>(() => {
  if (!detail.value) return []
  return [...detail.value.sections].sort((a, b) => a.orderIndex - b.orderIndex || a.id - b.id)
})

/** 引文按章节归组，供「这一章有哪些出处」展示 */
const citationsBySection = computed<Map<number, ReportCitation[]>>(() => {
  const m = new Map<number, ReportCitation[]>()
  for (const c of detail.value?.citations ?? []) {
    const list = m.get(c.sectionId) ?? []
    list.push(c)
    m.set(c.sectionId, list)
  }
  return m
})

/** 报告级引文（sectionId=0）：不属于某一章、整份报告通用的出处 */
const reportLevelCitations = computed(() => citationsBySection.value.get(0) ?? [])

/**
 * 未核验引文总数。
 *
 * 这是报告可信度的**头号指标**：confidence 0.3 意味着模型声称引自某材料、
 * 但那句话在材料里找不到——多半是编的。用户看报告前必须先看到这个数字。
 */
const unverifiedCount = computed(() =>
  (detail.value?.citations ?? []).filter(c => (c.confidence ?? 0) < 0.9).length,
)

/** 全部章节的证据缺口（AI 自己承认「这里证据不够」） */
const totalGaps = computed(() =>
  sortedSections.value.reduce((n, s) => n + (s.evidenceGaps?.length ?? 0), 0),
)

// ---------------------------------------------------------------------------
// 新建报告
// ---------------------------------------------------------------------------
const showCreate = ref(false)
const newTitle = ref('')
const newTemplate = ref('weekly')

async function createReport() {
  if (!isTauri() || !newTitle.value.trim()) return
  saving.value = true
  try {
    const id = await tauriApi.createReport(newTitle.value.trim(), newTemplate.value)
    showCreate.value = false
    newTitle.value = ''
    await openReport(id)
    showToast('报告已创建，去挑选材料然后逐章生成')
  } catch (e) {
    showToast(`创建失败：${errMsg(e)}`)
  } finally {
    saving.value = false
  }
}

// ---------------------------------------------------------------------------
// 材料选择
// ---------------------------------------------------------------------------
const showMaterials = ref(false)
const candidateNotes = ref<Note[]>([])
const candidateTodos = ref<Todo[]>([])
/** 已选材料：key = `${type}:${id}` */
const selected = ref<Set<string>>(new Set())

/**
 * materials JSON 的构造口径。
 *
 * 后端 collect_report_materials 按「分组名 → 数组」遍历，每组元素带
 * title / summary / content / source_type / source_id 五个字段；
 * source_type 必须落在 citation 的 CHECK 枚举里（note/todo/…），
 * 填分组名会被直接拒（这是 M2-C 修过的一个坑）。
 *
 * 表格笔记（kind==='sheet'）的 content 是 xhub-sheet:// 协议 URL、不是正文，
 * 喂给模型只会让它读到一串协议地址——所以排除掉，不给用户选。
 */
function materialKey(type: string, id: number | string) {
  return `${type}:${id}`
}

async function openMaterialPicker() {
  if (!isTauri() || !detail.value) return
  showMaterials.value = true
  try {
    const [notes, todos] = await Promise.all([tauriApi.listNotes(), tauriApi.listTodos()])
    // 回收站里的笔记不是材料；表格笔记的 content 是协议 URL，也不能当正文
    candidateNotes.value = notes.filter(n => !n.deleted_at && n.kind !== 'sheet')
    candidateTodos.value = todos
    // 回填已选：从报告现有 materials 里读出 key
    const next = new Set<string>()
    for (const list of Object.values(detail.value.report.materials ?? {})) {
      if (!Array.isArray(list)) continue
      for (const m of list) {
        const o = m as Record<string, unknown>
        if (typeof o.source_type === 'string' && o.source_id != null) {
          next.add(materialKey(o.source_type, String(o.source_id)))
        }
      }
    }
    selected.value = next
  } catch (e) {
    showToast(`材料载入失败：${errMsg(e)}`)
  }
}

function toggleMaterial(key: string) {
  const next = new Set(selected.value)
  if (next.has(key)) next.delete(key)
  else next.add(key)
  selected.value = next
}

async function saveMaterials() {
  if (!isTauri() || !detail.value) return
  saving.value = true
  try {
    const notes: unknown[] = []
    const todos: unknown[] = []
    for (const n of candidateNotes.value) {
      if (!selected.value.has(materialKey('note', n.id))) continue
      notes.push({
        title: n.title,
        // 笔记正文就是材料内容；summary 留空让后端用 content
        summary: '',
        content: n.content,
        source_type: 'note',
        source_id: String(n.id),
      })
    }
    for (const t of candidateTodos.value) {
      if (!selected.value.has(materialKey('todo', t.id))) continue
      todos.push({
        title: t.title,
        summary: t.description || t.title,
        content: t.description || '',
        source_type: 'todo',
        source_id: String(t.id),
      })
    }
    await tauriApi.updateReport(detail.value.report.id, { materials: { notes, todos } })
    showMaterials.value = false
    await openReport(detail.value.report.id)
    showToast(`材料已保存（${notes.length + todos.length} 条）`)
  } catch (e) {
    showToast(`材料保存失败：${errMsg(e)}`)
  } finally {
    saving.value = false
  }
}

/** 材料条数（报告头展示） */
const materialCount = computed(() => {
  const mats = detail.value?.report.materials ?? {}
  let n = 0
  for (const v of Object.values(mats)) if (Array.isArray(v)) n += v.length
  return n
})

// ---------------------------------------------------------------------------
// 章节生成（流式）
// ---------------------------------------------------------------------------
const genOperation = ref<ReportOperation>('generate')
const genStyle = ref<ReportStyle>('business')

async function generateSection(section: ReportSection) {
  if (!isTauri() || !detail.value || generatingId.value !== null) return
  if (materialCount.value === 0) {
    showToast('还没有选材料——没有出处可引的报告，AI 只能编。请先在右上角「材料」里挑选')
    return
  }
  generatingId.value = section.id
  streamingText.value = ''
  try {
    const res: GenerateSectionResult = await tauriApi.generateReportSection(
      detail.value.report.id,
      section.id,
      // 按 type 判别（底座范式，见 ChatPanel）而不是 `'content' in e`：
      // ChatStreamEvent 是判别联合，只有 `type: 'chunk'` 才收窄出 content；
      // 用 in 判定既拿不到类型收窄，也可能把别的带 content 字段的事件误当正文累积。
      // error 事件要显式提示：本地模型超时/无材料时用户必须看到原因，
      // 否则界面只是「生成中…」一直转，看起来像卡死。
      (e: ChatStreamEvent) => {
        if (e.type === 'chunk') {
          streamingText.value += e.content
        } else if (e.type === 'error') {
          showToast(`生成出错：${e.message}`)
        }
      },
      { operation: genOperation.value, style: genStyle.value },
    )
    await openReport(detail.value.report.id)
    // 三种结果要分开说，不能一律报「成功」：
    //   未结构化 = 模型没按格式输出，引文为空（正文仍在）
    //   有未核验引文 = 出处对不上材料，需要人工复核
    //   质量不达标 = 字数或引用有问题
    const unverified = res.citations.filter(c => !c.verified).length
    if (!res.structured) {
      showToast('正文已写入，但模型未按引用格式输出——本章没有可核验的出处，建议重试或换更强的模型')
    } else if (unverified > 0) {
      showToast(`已生成，但有 ${unverified} 条引文在材料里找不到对应原文，已标红待复核`)
    } else if (!res.quality.passed) {
      showToast(`已生成，但质量未达标：${res.quality.issues.join('；')}`)
    } else {
      showToast(`已生成（${res.quality.charCount} 字，${res.citations.length} 条已核验引文）`)
    }
  } catch (e) {
    showToast(`章节生成失败：${errMsg(e)}`)
  } finally {
    generatingId.value = null
    streamingText.value = ''
  }
}

// ---------------------------------------------------------------------------
// 章节编辑 / 增删
// ---------------------------------------------------------------------------
const editing = ref<{ id: number; title: string; content: string } | null>(null)

function startEdit(s: ReportSection) {
  editing.value = { id: s.id, title: s.title, content: s.content }
}

async function saveEdit() {
  if (!isTauri() || !detail.value || !editing.value) return
  saving.value = true
  try {
    await tauriApi.updateReportSection(detail.value.report.id, editing.value.id, {
      title: editing.value.title,
      content: editing.value.content,
    })
    editing.value = null
    await openReport(detail.value.report.id)
    showToast('章节已保存')
  } catch (e) {
    showToast(`保存失败：${errMsg(e)}`)
  } finally {
    saving.value = false
  }
}

const newSectionTitle = ref('')
async function addSection() {
  if (!isTauri() || !detail.value || !newSectionTitle.value.trim()) return
  try {
    await tauriApi.addReportSection(detail.value.report.id, newSectionTitle.value.trim())
    newSectionTitle.value = ''
    await openReport(detail.value.report.id)
  } catch (e) {
    showToast(`添加章节失败：${errMsg(e)}`)
  }
}

async function removeSection(s: ReportSection) {
  if (!isTauri() || !detail.value) return
  try {
    await tauriApi.deleteReportSection(detail.value.report.id, s.id)
    await openReport(detail.value.report.id)
    showToast('章节已删除（其子章节已升为顶级，内容未丢）')
  } catch (e) {
    showToast(`删除失败：${errMsg(e)}`)
  }
}

// ---------------------------------------------------------------------------
// 版本
// ---------------------------------------------------------------------------
const showVersions = ref(false)
const versions = ref<ReportVersion[]>([])
const versionDesc = ref('')

async function openVersions() {
  if (!isTauri() || !detail.value) return
  showVersions.value = true
  try {
    versions.value = await tauriApi.listReportVersions(detail.value.report.id)
  } catch (e) {
    showToast(`版本载入失败：${errMsg(e)}`)
  }
}

async function snapshot() {
  if (!isTauri() || !detail.value) return
  try {
    await tauriApi.createReportVersion(detail.value.report.id, versionDesc.value.trim() || undefined)
    versionDesc.value = ''
    versions.value = await tauriApi.listReportVersions(detail.value.report.id)
    showToast('已存版本快照')
  } catch (e) {
    showToast(`存版本失败：${errMsg(e)}`)
  }
}

/**
 * 恢复版本。
 *
 * 后端在同一事务里**先自动备份当前状态**再恢复，所以这一步不丢数据——
 * 界面上要把这点说清楚，否则用户不敢点（恢复旧版本最怕的就是把现在的改动吃掉）。
 */
async function restore(v: ReportVersion) {
  if (!isTauri() || !detail.value) return
  try {
    await tauriApi.restoreReportVersion(detail.value.report.id, v.id)
    await openReport(detail.value.report.id)
    showVersions.value = false
    showToast(`已恢复到 v${v.versionNo}；恢复前的状态已自动备份为新版本`)
  } catch (e) {
    showToast(`恢复失败：${errMsg(e)}`)
  }
}

// ---------------------------------------------------------------------------
// 导出
// ---------------------------------------------------------------------------
const EXPORT_FORMATS: Array<{ key: 'markdown' | 'html' | 'pdf'; label: string; ext: string }> = [
  { key: 'markdown', label: 'Markdown', ext: '.md' },
  { key: 'html', label: 'HTML', ext: '.html' },
  { key: 'pdf', label: 'PDF', ext: '.pdf' },
]

async function exportAs(fmt: 'markdown' | 'html' | 'pdf') {
  if (!isTauri() || !detail.value) return
  const name = sanitizeFilename(detail.value.report.title)
  let path: string
  try {
    const picked = await tauriApi.pickSavePath(`${name}${extOf(fmt)}`)
    if (!picked) return
    path = picked
  } catch {
    showToast('另存为对话框不可用')
    return
  }
  saving.value = true
  try {
    const written = await tauriApi.exportReport(detail.value.report.id, fmt, path)
    showToast(`已导出：${written}`)
  } catch (e) {
    showToast(`导出失败：${errMsg(e)}`)
  } finally {
    saving.value = false
  }
}

function extOf(fmt: string) {
  return fmt === 'markdown' ? '.md' : fmt === 'html' ? '.html' : '.pdf'
}

/** 文件名里的非法字符要清掉，否则另存为会失败（复用底座的清洗口径） */
function sanitizeFilename(s: string) {
  const cleaned = s.replace(/[\\/:*?"<>|\u0000-\u001f]/g, '_').trim()
  return cleaned || 'report'
}

// ---------------------------------------------------------------------------
// 状态切换
// ---------------------------------------------------------------------------
async function setStatus(status: string) {
  if (!isTauri() || !detail.value) return
  try {
    await tauriApi.updateReport(detail.value.report.id, { status })
    await openReport(detail.value.report.id)
  } catch (e) {
    showToast(`状态更新失败：${errMsg(e)}`)
  }
}

async function removeReport() {
  if (!isTauri() || !detail.value) return
  try {
    await tauriApi.deleteReport(detail.value.report.id)
    backToList()
    showToast('报告已删除')
  } catch (e) {
    showToast(`删除失败：${errMsg(e)}`)
  }
}

// ---------------------------------------------------------------------------
// 引文展示辅助
// ---------------------------------------------------------------------------
/**
 * 引文是否可信。
 * 0.9 = snippet 真在材料里找到；0.3 = 对不上（模型可能编造了出处）。
 * 阈值口径与后端 verify_citations 一致，不在前端另定一套。
 */
function citationVerified(c: ReportCitation) {
  return (c.confidence ?? 0) >= 0.9
}

function gapDesc(g: unknown): string {
  if (typeof g === 'string') return g
  if (g && typeof g === 'object') {
    const o = g as Record<string, unknown>
    const d = typeof o.description === 'string' ? o.description : ''
    const pri = typeof o.priority === 'string' ? o.priority : ''
    return pri ? `${d}（优先级 ${pri}）` : d
  }
  return String(g)
}

function errMsg(e: unknown) {
  return e instanceof Error ? e.message : String(e)
}

/** 相对时间：报告列表里显示「3 天前」比时间戳好读 */
function relTime(s: string) {
  const t = Date.parse(s.replace(' ', 'T'))
  if (Number.isNaN(t)) return s.slice(0, 10)
  const diff = Date.now() - t
  const day = Math.floor(diff / 86400000)
  if (day <= 0) return '今天'
  if (day === 1) return '昨天'
  if (day < 30) return `${day} 天前`
  if (day < 365) return `${Math.floor(day / 30)} 个月前`
  return `${Math.floor(day / 365)} 年前`
}

// 后端在 AI 写完记忆/报告时广播这两个事件
let unlisten: (() => void) | null = null

onMounted(async () => {
  await reloadList()
  if (!isTauri()) return
  const { listen } = await import('@tauri-apps/api/event')
  unlisten = await listen('report-changed', () => {
    // 生成/编辑后后端已广播；这里只刷列表，详情由各自的显式 reload 处理，
    // 避免用户在编辑正文时被后台刷新打断输入
    if (!detail.value) void reloadList()
  })
})

onBeforeUnmount(() => unlisten?.())
</script>

<template>
  <section class="view view-reports" tabindex="-1" aria-label="AI 报告">
    <!-- ============ 列表态 ============ -->
    <div v-if="!detail" class="rp-page">
      <header class="rp-head">
        <h2 class="rp-title">
          <Sparkles :size="18" />
          AI 报告
        </h2>
        <div class="rp-head-actions">
          <button class="pill-btn" type="button" @click="showCreate = true">
            <Plus :size="14" /> 新建报告
          </button>
        </div>
      </header>

      <div class="rp-filters">
        <button
          v-for="f in [{ k: '', l: `全部 ${stats.total}` }, { k: 'drafting', l: `起草中 ${stats.drafting}` }, { k: 'reviewing', l: `审阅中 ${stats.reviewing}` }, { k: 'done', l: `已完成 ${stats.done}` }]"
          :key="f.k"
          type="button"
          class="rp-chip"
          :class="{ on: statusFilter === f.k }"
          @click="statusFilter = f.k; reloadList()"
        >{{ f.l }}</button>
      </div>

      <p v-if="loading && !reports.length" class="rp-muted">加载中…</p>
      <div v-else-if="!reports.length" class="rp-empty">
        <p>还没有报告。新建一份，挑好材料与笔记待办作为依据，再让 AI 逐章写。</p>
        <button class="pill-btn" type="button" @click="showCreate = true">
          <Plus :size="14" /> 新建第一份
        </button>
      </div>

      <ul v-else class="rp-list">
        <li v-for="r in reports" :key="r.id" class="rp-item" @click="openReport(r.id)">
          <div class="rp-item-main">
            <span class="rp-item-title">{{ r.title }}</span>
            <span class="rp-item-meta">
              <span class="rp-badge">{{ templateName(r.template) }}</span>
              <span class="rp-badge" :class="`rp-badge-${r.status}`">{{ STATUS_LABEL[r.status] ?? r.status }}</span>
              <span>{{ relTime(r.updatedAt) }}</span>
            </span>
          </div>
          <ChevronLeft class="rp-item-arrow" :size="16" />
        </li>
      </ul>
    </div>

    <!-- ============ 详情态 ============ -->
    <div v-else class="rp-page rp-detail">
      <header class="rp-head">
        <button class="ghost-btn rp-back" type="button" @click="backToList">
          <ChevronLeft :size="14" /> 返回列表
        </button>
        <h2 class="rp-title">{{ detail.report.title }}</h2>
        <div class="rp-head-actions">
          <button class="ghost-btn" type="button" @click="openMaterialPicker">
            <FileText :size="14" /> 材料 {{ materialCount }}
          </button>
          <button class="ghost-btn" type="button" @click="openVersions">
            <RotateCcw :size="14" /> 版本
          </button>
          <!-- 三种格式都由 EXPORT_FORMATS 驱动：后端 export_report 支持 markdown/html/pdf，
               少接一个就是功能缺口（曾只接 MD/PDF，HTML 无处可达） -->
          <button
            v-for="f in EXPORT_FORMATS"
            :key="f.key"
            class="ghost-btn"
            type="button"
            :disabled="saving"
            @click="exportAs(f.key)"
          >
            <Download :size="14" /> {{ f.key === 'markdown' ? 'MD' : f.label }}
          </button>
        </div>
      </header>

      <!-- 可信度横幅：这是报告的头等信息，放在最上面而不是藏在章节里 -->
      <div v-if="unverifiedCount > 0 || totalGaps > 0" class="rp-alert">
        <span v-if="unverifiedCount > 0" class="rp-alert-bad">
          {{ unverifiedCount }} 条引文在材料里找不到对应原文，可能为 AI 编造，请人工复核
        </span>
        <span v-if="totalGaps > 0" class="rp-alert-warn">
          AI 声明了 {{ totalGaps }} 处证据缺口（它自己承认这些地方材料不足）
        </span>
      </div>
      <div v-else-if="materialCount === 0" class="rp-alert rp-alert-warn">
        还没有材料：AI 无据可引，生成的内容不会有可追溯的出处
      </div>

      <div class="rp-subhead">
        <span class="rp-badge">{{ detail.templateName }}</span>
        <select
          class="rp-select"
          :value="detail.report.status"
          @change="setStatus(($event.target as HTMLSelectElement).value)"
        >
          <option value="drafting">起草中</option>
          <option value="reviewing">审阅中</option>
          <option value="done">已完成</option>
        </select>
        <span class="rp-muted">更新于 {{ relTime(detail.report.updatedAt) }}</span>
      </div>

      <!-- 生成参数：一次选定，逐章套用 -->
      <div class="rp-gen-opts">
        <span class="rp-muted">AI 操作</span>
        <select class="rp-select" :value="genOperation" @change="genOperation = ($event.target as HTMLSelectElement).value as ReportOperation">
          <option v-for="o in OPERATIONS" :key="o.key" :value="o.key">{{ o.label }}</option>
        </select>
        <span class="rp-muted">文风</span>
        <select class="rp-select" :value="genStyle" @change="genStyle = ($event.target as HTMLSelectElement).value as ReportStyle">
          <option v-for="s in STYLES" :key="s.key" :value="s.key">{{ s.label }}</option>
        </select>
        <span class="rp-muted rp-gen-hint">
          {{ generatingId !== null ? '正在生成…' : '逐章点击生成；同一时刻只跑一个章节' }}
        </span>
      </div>

      <!-- 章节 -->
      <div class="rp-sections">
        <article v-for="s in sortedSections" :key="s.id" class="rp-section">
          <div class="rp-section-head">
            <h3 class="rp-section-title">{{ s.title }}</h3>
            <div class="rp-section-actions">
              <button
                class="ghost-btn rp-btn-gen"
                type="button"
                :disabled="generatingId !== null"
                @click="generateSection(s)"
              >
                <Sparkles :size="13" />
                {{ generatingId === s.id ? '生成中…' : (s.content ? '重新生成' : '生成') }}
              </button>
              <button class="ghost-btn" type="button" @click="startEdit(s)">编辑</button>
              <button class="ghost-btn rp-btn-del" type="button" title="删除章节（子章节升为顶级）" @click="removeSection(s)">
                <Trash2 :size="13" />
              </button>
            </div>
          </div>
          <p v-if="s.outline" class="rp-outline-hint">大纲：{{ s.outline }}</p>

          <!-- 编辑态 -->
          <div v-if="editing?.id === s.id" class="rp-edit">
            <input v-model="editing.title" class="field-input" placeholder="章节标题" />
            <textarea v-model="editing.content" class="field-input rp-edit-body" rows="12" placeholder="章节正文"></textarea>
            <div class="rp-edit-actions">
              <button class="pill-btn" type="button" :disabled="saving" @click="saveEdit">保存</button>
              <button class="ghost-btn" type="button" @click="editing = null">
                <X :size="13" /> 取消
              </button>
            </div>
          </div>

          <!-- 生成中的流式反馈：模型慢（本地推理十几秒），没有进度看起来像卡死 -->
          <div v-else-if="generatingId === s.id" class="rp-streaming">
            <pre class="rp-stream-text">{{ streamingText || '等待模型首字…' }}</pre>
          </div>

          <!-- 只读正文 -->
          <div v-else class="rp-body">
            <p v-if="!s.content.trim()" class="rp-muted">尚未生成内容。</p>
            <pre v-else class="rp-pre">{{ s.content }}</pre>
          </div>

          <!-- 证据缺口 -->
          <div v-if="s.evidenceGaps?.length" class="rp-gaps">
            <span class="rp-gaps-label">证据缺口</span>
            <ul class="rp-gaps-list">
              <li v-for="(g, i) in s.evidenceGaps" :key="i">{{ gapDesc(g) }}</li>
            </ul>
          </div>

          <!-- 本章引文 -->
          <details v-if="(citationsBySection.get(s.id)?.length ?? 0) > 0" class="rp-cites">
            <summary>本章出处 {{ citationsBySection.get(s.id)!.length }} 条</summary>
            <ul class="rp-cites-list">
              <li
                v-for="c in citationsBySection.get(s.id)"
                :key="c.id"
                class="rp-cite"
                :class="{ 'rp-cite-bad': !citationVerified(c) }"
              >
                <span class="rp-cite-pos">[M{{ c.position }}]</span>
                <span class="rp-cite-src">
                  <a v-if="c.sourceUrl" :href="c.sourceUrl" target="_blank" rel="noopener">{{ c.sourceTitle }}</a>
                  <template v-else>{{ c.sourceTitle }}</template>
                  <span class="rp-cite-type">{{ c.sourceType }}</span>
                  <span v-if="c.locator" class="rp-cite-loc">{{ c.locator }}</span>
                </span>
                <span class="rp-cite-snip">{{ c.snippet }}</span>
                <span v-if="!citationVerified(c)" class="rp-cite-flag">未在材料中找到，疑为编造</span>
              </li>
            </ul>
          </details>
        </article>
      </div>

      <!-- 报告级出处 -->
      <details v-if="reportLevelCitations.length" class="rp-cites rp-cites-report">
        <summary>报告级出处 {{ reportLevelCitations.length }} 条（不特定于某一章）</summary>
        <ul class="rp-cites-list">
          <li v-for="c in reportLevelCitations" :key="c.id" class="rp-cite" :class="{ 'rp-cite-bad': !citationVerified(c) }">
            <span class="rp-cite-src">
              <a v-if="c.sourceUrl" :href="c.sourceUrl" target="_blank" rel="noopener">{{ c.sourceTitle }}</a>
              <template v-else>{{ c.sourceTitle }}</template>
              <span class="rp-cite-type">{{ c.sourceType }}</span>
            </span>
            <span class="rp-cite-snip">{{ c.snippet }}</span>
            <span v-if="!citationVerified(c)" class="rp-cite-flag">未在材料中找到</span>
          </li>
        </ul>
      </details>

      <!-- 加章节 -->
      <div class="rp-add-section">
        <input v-model="newSectionTitle" class="field-input" placeholder="新章节标题" @keydown.enter="addSection" />
        <button class="ghost-btn" type="button" @click="addSection"><Plus :size="13" /> 添加</button>
        <button class="ghost-btn rp-btn-del" type="button" title="删除整份报告" @click="removeReport">
          <Trash2 :size="13" /> 删除报告
        </button>
      </div>
    </div>

    <!-- ============ 新建弹窗 ============ -->
    <div v-if="showCreate" class="modal-mask" @click.self="showCreate = false">
      <div class="modal-card" role="dialog" aria-modal="true" aria-label="新建报告">
        <h2 class="modal-title">新建报告</h2>
        <label class="rp-field">
          <span>标题</span>
          <input v-model="newTitle" class="field-input" placeholder="如 Q3 产品复盘" @keydown.enter="createReport" />
        </label>
        <label class="rp-field">
          <span>模板</span>
          <select v-model="newTemplate" class="field-input">
            <option v-for="t in TEMPLATES" :key="t.key" :value="t.key">{{ t.name }} — {{ t.desc }}</option>
          </select>
        </label>
        <p class="rp-muted">模板会预置章节结构（后端按模板种子进库），建好后可增删改。</p>
        <div class="modal-actions">
          <button class="pill-btn" type="button" :disabled="saving || !newTitle.trim()" @click="createReport">
            {{ saving ? '创建中…' : '创建' }}
          </button>
          <button class="ghost-btn" type="button" @click="showCreate = false">取消</button>
        </div>
      </div>
    </div>

    <!-- ============ 材料选择弹窗 ============ -->
    <div v-if="showMaterials" class="modal-mask" @click.self="showMaterials = false">
      <div class="modal-card rp-mat-card" role="dialog" aria-modal="true" aria-label="选择材料">
        <h2 class="modal-title">选择材料（{{ selected.size }}）</h2>
        <p class="rp-muted">
          报告只能引用这里选的内容。AI 写的每段都会标注出自哪条材料，
          出处对不上的会被标红——所以别选太多无关的，那只会稀释写作质量。
        </p>
        <div class="rp-mat-body">
          <div class="rp-mat-col">
            <h4 class="rp-mat-h"><FileText :size="13" /> 笔记 {{ candidateNotes.length }}</h4>
            <p v-if="!candidateNotes.length" class="rp-muted">没有可选笔记（表格笔记与回收站内容已排除：它们的正文不是文本）。</p>
            <label v-for="n in candidateNotes" :key="n.id" class="rp-mat-row">
              <input
                type="checkbox"
                :checked="selected.has(materialKey('note', n.id))"
                @change="toggleMaterial(materialKey('note', n.id))"
              />
              <span class="rp-mat-title">{{ n.title || '（无标题）' }}</span>
              <span class="rp-mat-sub">{{ n.content.slice(0, 40) }}</span>
            </label>
          </div>
          <div class="rp-mat-col">
            <h4 class="rp-mat-h"><ListTodo :size="13" /> 待办 {{ candidateTodos.length }}</h4>
            <p v-if="!candidateTodos.length" class="rp-muted">没有待办。</p>
            <label v-for="t in candidateTodos" :key="t.id" class="rp-mat-row">
              <input
                type="checkbox"
                :checked="selected.has(materialKey('todo', t.id))"
                @change="toggleMaterial(materialKey('todo', t.id))"
              />
              <span class="rp-mat-title">{{ t.title }}</span>
              <span v-if="t.description" class="rp-mat-sub">{{ t.description.slice(0, 40) }}</span>
            </label>
          </div>
        </div>
        <div class="modal-actions">
          <button class="pill-btn" type="button" :disabled="saving" @click="saveMaterials">保存材料</button>
          <button class="ghost-btn" type="button" @click="showMaterials = false">取消</button>
        </div>
      </div>
    </div>

    <!-- ============ 版本弹窗 ============ -->
    <div v-if="showVersions" class="modal-mask" @click.self="showVersions = false">
      <div class="modal-card" role="dialog" aria-modal="true" aria-label="版本历史">
        <h2 class="modal-title">版本历史</h2>
        <p class="rp-muted">
          恢复旧版本时，系统会**先把当前状态自动备份**再恢复——所以恢复不会吃掉你现在的改动。
        </p>
        <div class="rp-ver-new">
          <input v-model="versionDesc" class="field-input" placeholder="本次快照说明（可空）" @keydown.enter="snapshot" />
          <button class="ghost-btn" type="button" @click="snapshot"><Plus :size="13" /> 存快照</button>
        </div>
        <ul class="rp-ver-list">
          <li v-if="!versions.length" class="rp-muted">还没有版本快照。</li>
          <li v-for="v in versions" :key="v.id" class="rp-ver-row">
            <span class="rp-ver-no">v{{ v.versionNo }}</span>
            <span class="rp-ver-desc">{{ v.description || '（无说明）' }}</span>
            <span class="rp-muted">{{ relTime(v.createdAt) }}</span>
            <button class="ghost-btn" type="button" @click="restore(v)">
              <RotateCcw :size="12" /> 恢复
            </button>
          </li>
        </ul>
        <div class="modal-actions">
          <button class="ghost-btn" type="button" @click="showVersions = false">关闭</button>
        </div>
      </div>
    </div>
  </section>
</template>

<style scoped>
.view-reports {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
  overflow: hidden;
}
.rp-page {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 0 20px 24px;
  display: flex;
  flex-direction: column;
  gap: 12px;
}
.rp-head {
  position: sticky;
  top: 0;
  z-index: 2;
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 12px 0 10px;
  background: var(--bg-1, transparent);
  flex-wrap: wrap;
}
.rp-title {
  margin: 0;
  font-size: 1.05rem;
  font-weight: 650;
  display: flex;
  align-items: center;
  gap: 7px;
  flex: 1;
  min-width: 0;
}
.rp-head-actions {
  display: flex;
  gap: 6px;
  flex-wrap: wrap;
}
.rp-back { flex-shrink: 0; }
.rp-filters { display: flex; gap: 6px; flex-wrap: wrap; }
.rp-chip {
  border: 1px solid var(--border-soft);
  background: none;
  border-radius: 999px;
  padding: 3px 11px;
  font-size: 0.76rem;
  cursor: pointer;
  color: inherit;
}
.rp-chip.on {
  border-color: var(--accent, #5b5bf5);
  background: color-mix(in srgb, var(--accent, #5b5bf5) 14%, transparent);
}
.rp-muted { font-size: 0.76rem; opacity: 0.6; }
.rp-empty {
  margin: 30px auto;
  text-align: center;
  display: flex;
  flex-direction: column;
  gap: 12px;
  align-items: center;
  opacity: 0.8;
  font-size: 0.85rem;
}
.rp-list { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 2px; }
.rp-item {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 10px 12px;
  border-radius: 8px;
  cursor: pointer;
  border: 1px solid transparent;
}
.rp-item:hover {
  background: color-mix(in srgb, var(--accent, #5b5bf5) 8%, transparent);
  border-color: var(--border-soft);
}
.rp-item-main { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 4px; }
.rp-item-title { font-size: 0.88rem; font-weight: 560; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.rp-item-meta { display: flex; gap: 8px; font-size: 0.72rem; opacity: 0.62; align-items: center; flex-wrap: wrap; }
.rp-item-arrow { opacity: 0.4; transform: rotate(180deg); flex-shrink: 0; }
.rp-badge {
  padding: 1px 7px;
  border-radius: 5px;
  border: 1px solid var(--border-soft);
  font-size: 0.7rem;
}
.rp-badge-done { border-color: color-mix(in srgb, #3fae6a 55%, transparent); }
.rp-badge-reviewing { border-color: color-mix(in srgb, #d69e2e 55%, transparent); }

.rp-subhead { display: flex; gap: 10px; align-items: center; flex-wrap: wrap; }
.rp-select {
  background: none;
  border: 1px solid var(--border-soft);
  border-radius: 6px;
  padding: 2px 6px;
  font-size: 0.76rem;
  color: inherit;
}
.rp-alert {
  display: flex;
  gap: 14px;
  padding: 9px 13px;
  border-radius: 8px;
  font-size: 0.79rem;
  border: 1px solid var(--border-soft);
  flex-wrap: wrap;
  background: color-mix(in srgb, var(--warn, #d69e2e) 9%, transparent);
}
.rp-alert-bad { color: #d05454; font-weight: 560; }
.rp-alert-warn { opacity: 0.85; }
.rp-gen-opts {
  display: flex;
  gap: 8px;
  align-items: center;
  padding: 8px 12px;
  border: 1px solid var(--border-soft);
  border-radius: 8px;
  flex-wrap: wrap;
  font-size: 0.78rem;
}
.rp-gen-hint { margin-left: auto; }

.rp-sections { display: flex; flex-direction: column; gap: 12px; }
.rp-section {
  border: 1px solid var(--border-soft);
  border-radius: 10px;
  padding: 12px 14px;
  display: flex;
  flex-direction: column;
  gap: 8px;
}
.rp-section-head { display: flex; gap: 10px; align-items: center; }
.rp-section-title { margin: 0; font-size: 0.92rem; font-weight: 620; flex: 1; min-width: 0; }
.rp-section-actions { display: flex; gap: 5px; flex-shrink: 0; }
.rp-btn-gen { border-color: color-mix(in srgb, var(--accent, #5b5bf5) 45%, transparent); }
.rp-btn-del { opacity: 0.6; }
.rp-btn-del:hover { opacity: 1; color: #d05454; }
.rp-outline-hint { margin: 0; font-size: 0.74rem; opacity: 0.6; }
.rp-body { min-height: 40px; }
/* 正文保留模型写的换行，但不渲染 Markdown：报告正文是散文，完整 MD 支持要拉 note 那套
   Milkdown 进来，对只读展示是过重依赖；要完整保真就导 Markdown 文件 */
.rp-pre {
  margin: 0;
  font-family: inherit;
  font-size: 0.84rem;
  line-height: 1.75;
  white-space: pre-wrap;
  word-break: break-word;
}
.rp-streaming { min-height: 60px; }
.rp-stream-text {
  margin: 0;
  font-family: inherit;
  font-size: 0.82rem;
  line-height: 1.7;
  white-space: pre-wrap;
  opacity: 0.75;
  max-height: 320px;
  overflow: hidden;
}
.rp-edit { display: flex; flex-direction: column; gap: 8px; }
.rp-edit-body { resize: vertical; font-family: inherit; font-size: 0.84rem; line-height: 1.7; }
.rp-edit-actions { display: flex; gap: 8px; }

.rp-gaps {
  border-left: 3px solid color-mix(in srgb, #d69e2e 65%, transparent);
  padding: 6px 10px;
  background: color-mix(in srgb, #d69e2e 8%, transparent);
  border-radius: 0 6px 6px 0;
  font-size: 0.77rem;
}
.rp-gaps-label { opacity: 0.75; font-weight: 560; }
.rp-gaps-list { margin: 4px 0 0; padding-left: 18px; display: flex; flex-direction: column; gap: 2px; }

.rp-cites { font-size: 0.78rem; }
.rp-cites summary { cursor: pointer; opacity: 0.75; }
.rp-cites-list { list-style: none; margin: 8px 0 0; padding: 0; display: flex; flex-direction: column; gap: 6px; }
.rp-cite {
  display: flex;
  flex-direction: column;
  gap: 3px;
  padding: 7px 10px;
  border: 1px solid var(--border-soft);
  border-radius: 7px;
}
/* 未核验的引文要显眼：这是「AI 可能编了出处」的警报，不是普通样式差异 */
.rp-cite-bad {
  border-color: color-mix(in srgb, #d05454 60%, transparent);
  background: color-mix(in srgb, #d05454 8%, transparent);
}
.rp-cite-pos { font-size: 0.72rem; opacity: 0.6; }
.rp-cite-src { display: flex; gap: 7px; align-items: center; flex-wrap: wrap; font-size: 0.79rem; }
.rp-cite-src a { color: var(--accent, #5b5bf5); text-decoration: none; }
.rp-cite-src a:hover { text-decoration: underline; }
.rp-cite-type { font-size: 0.68rem; opacity: 0.55; padding: 0 5px; border: 1px solid var(--border-soft); border-radius: 4px; }
.rp-cite-loc { font-size: 0.7rem; opacity: 0.6; }
.rp-cite-snip { font-size: 0.77rem; opacity: 0.85; word-break: break-word; }
.rp-cite-flag { font-size: 0.72rem; color: #d05454; font-weight: 560; }
.rp-cites-report { border-top: 1px solid var(--border-soft); padding-top: 10px; }

.rp-add-section { display: flex; gap: 8px; align-items: center; margin-top: 4px; }
.rp-add-section .field-input { flex: 1; min-width: 0; }

.rp-field { display: flex; flex-direction: column; gap: 5px; font-size: 0.8rem; margin-bottom: 10px; }
.rp-mat-card { max-width: 720px; width: 92vw; }
.rp-mat-body {
  display: flex;
  gap: 16px;
  max-height: 46vh;
  overflow-y: auto;
  margin: 10px 0;
}
.rp-mat-col { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 4px; }
.rp-mat-h { margin: 0 0 4px; font-size: 0.79rem; opacity: 0.8; display: flex; gap: 5px; align-items: center; }
.rp-mat-row {
  display: flex;
  gap: 7px;
  align-items: baseline;
  font-size: 0.78rem;
  padding: 3px 0;
  cursor: pointer;
  border-top: 1px solid var(--border-soft);
}
.rp-mat-title { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.rp-mat-sub { opacity: 0.5; font-size: 0.7rem; flex-shrink: 0; max-width: 40%; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }

.rp-ver-new { display: flex; gap: 8px; margin: 10px 0; }
.rp-ver-new .field-input { flex: 1; min-width: 0; }
.rp-ver-list { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 4px; max-height: 40vh; overflow-y: auto; }
.rp-ver-row { display: flex; gap: 9px; align-items: center; font-size: 0.79rem; padding: 5px 0; border-top: 1px solid var(--border-soft); }
.rp-ver-no { font-weight: 620; flex-shrink: 0; }
.rp-ver-desc { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
</style>
