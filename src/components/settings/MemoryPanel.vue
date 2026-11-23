<script setup lang="ts">
// AI 记忆内容管理（M1 收尾）：用户要能看见 AI 记住了什么，并且能删。
//
// 为什么单独成组件而不塞进 AiPanel：AiPanel 已经承载「助手 / 面板 / 额度 / 记忆配置 / 供应商」
// 五个子项，再把四层列表 + 单删 + 清空塞进去会让它失控。底座同类做法是 AiProviders 独立成件。
//
// 隐私口径：这一屏是用户审视「AI 对我了解多少」的唯一入口，所以
//   - 过期情景记忆也要列出来（召回路径已排除它们，但用户得看得见才能删）；
//   - embedding 向量不进列表（后端就不序列化，二进制对用户无意义且每条 ≈4KB）；
//   - 清空是两段式确认 + 超时回退（与 DataPanel 的「恢复」同款），不用 window.confirm：
//     WebView 里原生 confirm 会阻塞事件循环，且样式与整页割裂。
import { computed, inject, onBeforeUnmount, onMounted, ref } from 'vue';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import {
  isTauri,
  tauriApi,
  type MemoryListView,
  type MemoryKind,
  type MemoryCounts,
  type ConsolidationResult,
} from '../../api/tauri';
import MemoryDiagnostics from './MemoryDiagnostics.vue';

const showToast = inject<(msg: string) => void>('showToast', () => {})

const EMPTY_COUNTS: MemoryCounts = {
  working: 0,
  episodic: 0,
  semantic: 0,
  profile: 0,
  jobsPending: 0,
}

const view = ref<MemoryListView>({
  working: [],
  episodic: [],
  semantic: [],
  profile: [],
  counts: { ...EMPTY_COUNTS },
})
const loading = ref(false)
const query = ref('')
// 各层展开态：默认只展开有内容的层，避免一屏四堆空列表
const open = ref<Record<MemoryKind, boolean>>({
  semantic: true,
  profile: true,
  episodic: false,
  working: false,
})

const totalCount = computed(
  () =>
    view.value.counts.working +
    view.value.counts.episodic +
    view.value.counts.semantic +
    view.value.counts.profile,
)

async function reload() {
  if (!isTauri()) return
  loading.value = true
  try {
    view.value = await tauriApi.listMemories(query.value.trim() || undefined, 200)
  } catch (e) {
    showToast(`记忆列表读取失败：${e instanceof Error ? e.message : String(e)}`)
  } finally {
    loading.value = false
  }
}

// 关键词过滤走后端：LIKE 已转义 % 与 _，用户搜「100%」得到的是字面量而不是通配
let searchTimer: ReturnType<typeof setTimeout> | null = null
function onQueryInput() {
  if (searchTimer) clearTimeout(searchTimer)
  searchTimer = setTimeout(reload, 250)
}

async function removeOne(kind: MemoryKind, id: string) {
  if (!isTauri()) return
  try {
    const removed = await tauriApi.deleteMemory(kind, id)
    // 后端未找到时返回 false：不谎报成功，否则用户以为记忆被清掉了、实际还在
    if (removed) {
      showToast('已删除该条记忆')
    } else {
      showToast('该条记忆已不存在，列表已刷新')
    }
    await reload()
  } catch (e) {
    showToast(`删除失败：${e instanceof Error ? e.message : String(e)}`)
  }
}

// ---- 会话固化（consolidation）：把一段对话的临时上下文沉淀成长期记忆 ----
// working 层按 50 条滚动淘汰、只进不出；没有固化，用户上周定的约定、这次讨论的结论
// 过 50 条就被无声删掉。这里给用户一个主动「记住这段对话」的入口。
// 按 sessionId 分组：条数多的通常是聊得最久、最值得沉淀的那段。
const workingBySession = computed(() => {
  const m = new Map<string, typeof view.value.working>()
  for (const row of view.value.working) {
    const list = m.get(row.sessionId) ?? []
    list.push(row)
    m.set(row.sessionId, list)
  }
  return [...m.entries()]
    .map(([sessionId, rows]) => ({ sessionId, rows }))
    .sort((a, b) => b.rows.length - a.rows.length)
})

// 同一时刻只跑一个固化：后端按会话防重入，但界面也别同时转多个圈让用户分不清
const consolidating = ref<string | null>(null)

async function consolidateSession(sessionId: string) {
  if (!isTauri() || consolidating.value !== null) return
  consolidating.value = sessionId
  try {
    const r: ConsolidationResult = await tauriApi.consolidateMemorySession(sessionId)
    // 四种结果分开报，不能一律「成功」——尤其模型不可用时必须说清数据没被吃掉
    if (r.skipped === null) {
      const parts: string[] = []
      if (r.episodicCreated) parts.push('会话摘要')
      if (r.semanticStored) parts.push(`${r.semanticStored} 条长期事实`)
      showToast(
        parts.length
          ? `已固化：沉淀了${parts.join(' + ')}，清掉 ${r.workingCleared} 条临时上下文`
          : `已固化：这段对话没有值得长期保留的事实，临时上下文已清理（${r.workingCleared} 条）`,
      )
    } else if (r.skipped === 'no_working') {
      showToast('这段会话已经没有临时上下文可固化')
    } else if (r.skipped === 'already_running') {
      showToast('这段对话正在固化中，请稍候')
    } else {
      // summary_unavailable：模型不可用，working 原样保留（后端保证），稍后可重试
      showToast(`固化没能完成（${r.reason ?? '模型不可用'}）；这段对话的上下文已原样保留，稍后可重试`)
    }
    await reload()
  } catch (e) {
    // 写入子开关关闭时后端返回 Err，消息本身已指明去哪开启，直接透出
    showToast(`固化失败：${e instanceof Error ? e.message : String(e)}`)
  } finally {
    consolidating.value = null
  }
}

// ---- 清空：两段式确认 + 10s 超时回退 ----
const confirmClear = ref(false)
let clearTimer: ReturnType<typeof setTimeout> | null = null

function armClear() {
  if (!confirmClear.value) {
    confirmClear.value = true
    if (clearTimer) clearTimeout(clearTimer)
    clearTimer = setTimeout(() => {
      confirmClear.value = false
    }, 10_000)
    return
  }
  if (clearTimer) clearTimeout(clearTimer)
  confirmClear.value = false
  void doClear()
}

async function doClear() {
  if (!isTauri()) return
  loading.value = true
  try {
    const r = await tauriApi.clearMemories()
    const parts = [
      r.working && `工作 ${r.working}`,
      r.episodic && `情景 ${r.episodic}`,
      r.semantic && `语义 ${r.semantic}`,
      r.profile && `档案 ${r.profile}`,
      r.jobs && `待向量化 ${r.jobs}`,
    ].filter(Boolean)
    // 如实报告删了多少，而不是只说「已清空」
    showToast(parts.length ? `已清空：${parts.join('、')}` : '本来就没有记忆')
    await reload()
  } catch (e) {
    showToast(`清空失败：${e instanceof Error ? e.message : String(e)}`)
  } finally {
    loading.value = false
  }
}

function toggle(kind: MemoryKind) {
  open.value[kind] = !open.value[kind]
}

/** 语义记忆的向量化状态：pending 的用户不该以为它已经能被语义检索 */
function statusLabel(s: string): { text: string; cls: string } {
  switch (s) {
    case 'ready':
      return { text: '已向量化', cls: 'ok' }
    case 'pending':
      return { text: '待向量化', cls: 'warn' }
    case 'failed':
      return { text: '向量化失败', cls: 'bad' }
    default:
      return { text: s, cls: '' }
  }
}

function fmtTime(s: string): string {
  // 后端时间列是 '%Y-%m-%d %H:%M:%S%.6f'（UTC 纳秒）；界面只到天，够用户辨认新旧
  return s.slice(0, 10)
}

// AI 在对话里写记忆后即时刷新（后端 domain_of 已把 save_memory 接到这个事件）
let unlisten: UnlistenFn | null = null

onMounted(async () => {
  await reload()
  if (!isTauri()) return
  unlisten = await listen('memory-changed', () => {
    void reload()
  })
})

onBeforeUnmount(() => {
  unlisten?.()
  if (clearTimer) clearTimeout(clearTimer)
  if (searchTimer) clearTimeout(searchTimer)
})
</script>

<template>
  <div class="mem-panel">
    <div class="mem-toolbar">
      <input
        v-model="query"
        class="field-input mem-search"
        type="search"
        placeholder="搜索记忆内容…"
        @input="onQueryInput"
      />
      <span class="mem-total">
        共 {{ totalCount }} 条
        <template v-if="view.counts.jobsPending">（{{ view.counts.jobsPending }} 条待向量化）</template>
      </span>
      <button
        v-if="totalCount > 0"
        class="ghost-btn danger"
        :class="{ confirm: confirmClear }"
        :disabled="loading"
        @click="armClear"
      >
        {{ confirmClear ? '确认清空全部？' : '全部删除' }}
      </button>
    </div>

    <p v-if="query.trim()" class="mem-filter-hint">
      正在按关键词筛选，各层计数仍是全量数字。
    </p>

    <!-- 语义记忆 -->
    <div class="mem-group">
      <button class="mem-group-head" type="button" @click="toggle('semantic')">
        <span class="mem-chevron" :class="{ open: open.semantic }">›</span>
        <span class="mem-group-title">语义记忆</span>
        <span class="mem-group-desc">通用事实与偏好，后台向量化后可被语义检索命中</span>
        <span class="mem-group-count">{{ view.counts.semantic }}</span>
      </button>
      <div v-show="open.semantic" class="mem-list">
        <div v-for="row in view.semantic" :key="row.id" class="mem-item">
          <div class="mem-item-body">
            <span class="mem-item-content">{{ row.content }}</span>
            <span class="mem-item-meta">
              <span class="mem-badge" :class="statusLabel(row.embeddingStatus).cls">
                {{ statusLabel(row.embeddingStatus).text }}
              </span>
              <span v-if="row.embeddingDim">{{ row.embeddingDim }} 维</span>
              <span>重要度 {{ row.importance.toFixed(2) }}</span>
              <span>{{ fmtTime(row.createdAt) }}</span>
              <span v-if="row.accessCount">被用 {{ row.accessCount }} 次</span>
            </span>
          </div>
          <button class="ghost-btn mem-del" title="删除这条记忆" @click="removeOne('semantic', row.id)">
            删除
          </button>
        </div>
        <p v-if="!view.semantic.length" class="mem-empty">
          {{ loading ? '加载中…' : query.trim() ? '没有匹配的记忆' : '还没有语义记忆' }}
        </p>
      </div>
    </div>

    <!-- 用户档案 -->
    <div class="mem-group">
      <button class="mem-group-head" type="button" @click="toggle('profile')">
        <span class="mem-chevron" :class="{ open: open.profile }">›</span>
        <span class="mem-group-title">用户档案</span>
        <span class="mem-group-desc">键值形式的固定事实，如城市、偏好语言；同键会被覆盖</span>
        <span class="mem-group-count">{{ view.counts.profile }}</span>
      </button>
      <div v-show="open.profile" class="mem-list">
        <div v-for="row in view.profile" :key="row.key" class="mem-item">
          <div class="mem-item-body">
            <span class="mem-item-content">
              <b>{{ row.key }}</b> = {{ row.value }}
            </span>
            <span class="mem-item-meta">
              <span>置信度 {{ row.confidence.toFixed(2) }}</span>
              <span>来源 {{ row.source }}</span>
              <span>{{ fmtTime(row.updatedAt) }}</span>
            </span>
          </div>
          <!-- profile 的主键是 key：后端按 key 删，传 id 会删不到 -->
          <button class="ghost-btn mem-del" title="删除这条档案" @click="removeOne('profile', row.key)">
            删除
          </button>
        </div>
        <p v-if="!view.profile.length" class="mem-empty">
          {{ loading ? '加载中…' : query.trim() ? '没有匹配的档案' : '还没有用户档案' }}
        </p>
      </div>
    </div>

    <!-- 情景记忆 -->
    <div class="mem-group">
      <button class="mem-group-head" type="button" @click="toggle('episodic')">
        <span class="mem-chevron" :class="{ open: open.episodic }">›</span>
        <span class="mem-group-title">情景记忆</span>
        <span class="mem-group-desc">过往会话的要点摘要；过期后不再被召回，但仍在此可见可删</span>
        <span class="mem-group-count">{{ view.counts.episodic }}</span>
      </button>
      <div v-show="open.episodic" class="mem-list">
        <div v-for="row in view.episodic" :key="row.id" class="mem-item">
          <div class="mem-item-body">
            <span class="mem-item-content">{{ row.summary }}</span>
            <span class="mem-item-meta">
              <span v-if="row.expiresAt" class="mem-badge bad">已过期</span>
              <span>重要度 {{ row.importance.toFixed(2) }}</span>
              <span>{{ fmtTime(row.createdAt) }}</span>
            </span>
          </div>
          <button class="ghost-btn mem-del" title="删除这条记忆" @click="removeOne('episodic', row.id)">
            删除
          </button>
        </div>
        <p v-if="!view.episodic.length" class="mem-empty">
          {{ loading ? '加载中…' : query.trim() ? '没有匹配的记忆' : '还没有情景记忆' }}
        </p>
      </div>
    </div>

    <!-- 工作记忆 -->
    <div class="mem-group">
      <button class="mem-group-head" type="button" @click="toggle('working')">
        <span class="mem-chevron" :class="{ open: open.working }">›</span>
        <span class="mem-group-title">会话工作记忆</span>
        <span class="mem-group-desc">按会话隔离的临时上下文；每个会话只保留最近 50 条，会自动淘汰</span>
        <span class="mem-group-count">{{ view.counts.working }}</span>
      </button>
      <div v-show="open.working" class="mem-list">
        <!-- 按会话分组：每组一个「固化这段对话」按钮，把临时上下文沉淀成长期记忆 -->
        <div v-for="grp in workingBySession" :key="grp.sessionId" class="mem-session">
          <div class="mem-session-head">
            <span class="mem-session-id">会话 {{ grp.sessionId }}</span>
            <span class="mem-session-count">{{ grp.rows.length }} 条</span>
            <button
              class="ghost-btn mem-consolidate"
              type="button"
              :disabled="consolidating !== null"
              :title="consolidating === grp.sessionId ? '正在固化…' : '把这段对话总结成长期记忆并清掉临时上下文'"
              @click="consolidateSession(grp.sessionId)"
            >
              {{ consolidating === grp.sessionId ? '固化中…' : '固化这段对话' }}
            </button>
          </div>
          <div v-for="row in grp.rows" :key="row.id" class="mem-item">
            <div class="mem-item-body">
              <span class="mem-item-content">{{ row.content }}</span>
              <span class="mem-item-meta">
                <span>重要度 {{ row.importance.toFixed(2) }}</span>
                <span>{{ fmtTime(row.createdAt) }}</span>
              </span>
            </div>
            <button class="ghost-btn mem-del" title="删除这条记忆" @click="removeOne('working', row.id)">
              删除
            </button>
          </div>
        </div>
        <p v-if="!view.working.length" class="mem-empty">
          {{ loading ? '加载中…' : query.trim() ? '没有匹配的记忆' : '还没有工作记忆' }}
        </p>
      </div>
    </div>

    <!-- 诊断区：自检 / 带标注评估 / 埋点聚合。独立成件，理由见组件头部注释 -->
    <MemoryDiagnostics />
  </div>
</template>

<style scoped>
.mem-panel {
  display: flex;
  flex-direction: column;
  gap: 8px;
  margin-top: 4px;
}
.mem-toolbar {
  display: flex;
  align-items: center;
  gap: 10px;
}
.mem-search {
  flex: 1;
  min-width: 0;
}
.mem-total {
  font-size: 0.74rem;
  opacity: 0.66;
  white-space: nowrap;
}
.mem-filter-hint {
  margin: 0;
  font-size: 0.72rem;
  opacity: 0.6;
}
/* 分组头：整行可点，chevron 指示展开态 */
.mem-group {
  border-top: 1px solid var(--border-soft);
  padding-top: 6px;
}
.mem-group-head {
  display: flex;
  align-items: center;
  gap: 8px;
  width: 100%;
  background: none;
  border: none;
  padding: 4px 0;
  cursor: pointer;
  text-align: left;
  color: inherit;
  font: inherit;
}
.mem-chevron {
  transition: transform 0.15s ease;
  opacity: 0.55;
  font-size: 0.9rem;
}
.mem-chevron.open {
  transform: rotate(90deg);
}
.mem-group-title {
  font-size: 0.8rem;
  font-weight: 600;
  flex-shrink: 0;
}
.mem-group-desc {
  flex: 1;
  min-width: 0;
  font-size: 0.72rem;
  opacity: 0.6;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.mem-group-count {
  font-size: 0.74rem;
  opacity: 0.7;
  flex-shrink: 0;
  font-variant-numeric: tabular-nums;
}
.mem-list {
  padding: 2px 0 6px 18px;
}
.mem-item {
  display: flex;
  align-items: flex-start;
  gap: 10px;
  padding: 6px 0;
  border-top: 1px solid var(--border-soft);
}
.mem-item-body {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 3px;
}
/* 内容不折行截断：用户要能读完整条记忆才知道它该不该删。
   但保留 whitespace-pre-wrap，让模型写入时带的换行不被吞掉 */
.mem-item-content {
  font-size: 0.78rem;
  line-height: 1.5;
  word-break: break-word;
  white-space: pre-wrap;
}
.mem-item-meta {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  font-size: 0.7rem;
  opacity: 0.58;
}
.mem-badge {
  padding: 0 5px;
  border-radius: 4px;
  border: 1px solid var(--border-soft);
}
.mem-badge.ok {
  opacity: 0.85;
}
.mem-badge.warn {
  border-color: rgba(214, 158, 46, 0.55);
}
.mem-badge.bad {
  border-color: rgba(208, 84, 84, 0.6);
}
.mem-del {
  flex-shrink: 0;
  font-size: 0.72rem;
}
.mem-empty {
  margin: 6px 0 2px;
  font-size: 0.74rem;
  opacity: 0.55;
}
/* 会话分组（consolidation 入口）：每组一个头部条 + 该组的 working 列表 */
.mem-session {
  border-top: 1px solid var(--border-soft);
  padding-top: 8px;
  margin-top: 8px;
}
.mem-session:first-child {
  border-top: none;
  margin-top: 0;
  padding-top: 0;
}
.mem-session-head {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-bottom: 6px;
  font-size: 0.74rem;
}
.mem-session-id {
  flex: 1;
  min-width: 0;
  opacity: 0.7;
  font-weight: 560;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.mem-session-count {
  opacity: 0.6;
  flex-shrink: 0;
}
.mem-consolidate {
  flex-shrink: 0;
  font-size: 0.72rem;
  border-color: color-mix(in srgb, var(--accent, #5b5bf5) 45%, transparent);
}
.mem-consolidate:disabled {
  opacity: 0.5;
  cursor: not-allowed;
}
</style>
