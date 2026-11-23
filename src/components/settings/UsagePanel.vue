<script setup lang="ts">
// AI 用量观测（M3-C）：把「这个月 AI 花了多少、花在哪」变成一眼能看完的一屏。
//
// 为什么做进设置而不是做一级视图：报告（M2-D）是一级视图，因为用户要**创作**它；
// 用量是**诊断**——用户不会天天来，来了是想查一件事（额度掉得快 / 哪个模型费）。
// 底座把诊断类内容放在设置里（记忆诊断 MemoryDiagnostics 同理），且「额度」分区
// 已经在显示剩余积分，用量统计与它同屏才构成完整答案：「还剩多少」+「都花在哪了」。
//
// ## 三条界面诚实底线
//
// 1. **估算行必须看得见**。isEstimated=1 的 token 数是本地按字符估的，
//    与上游账单可能有出入。若把它与真值行混在一起显示，用户会拿估算当账单做决策
//    （比如「额度用得比预期快，是不是被盗了」），那是这份统计最危险的误用。
//    所以：总量区直接标出「其中 N 次为估算」，明细表每行带「估」标记。
// 2. **reasoningTokens 在本地模型上是「未提供」而不是 0**。M3-B 实测：Ollama 的
//    OpenAI 兼容层不返回 completion_tokens_details.reasoning_tokens，思维链全额
//    算进了 output（实测 output=4640 而正文仅 51 字、reasoning=0）。
//    所以这里**不显示推理 token 这一项**——显示 0 会让用户以为「这次没用推理」，
//    而真相是我们不知道。宁可少一个维度，也不给一个会误导的数。
// 3. **cacheReadTokens 同理要谨慎**。它是 input 的子集（不是额外消耗），
//    所以只作为「input 里有多少命中缓存」的说明展示，绝不与 input 相加。
//
// ## 不引图表库
//
// 底座没有图表依赖（package.json 里无 echarts/chart.js），既有同类做法是
// SysMonitorCard 的纯 div + linear-gradient 宽度条。用量趋势沿用同一范式：
// 三个分布是横向占比条、趋势是竖条列。引一个 500KB 的图表库来看七个数字是过重依赖
// （M2-C 为「HTML 不引 Markdown 渲染器」定的同一条原则）。
import { computed, inject, onMounted, ref } from 'vue';
import { isTauri, tauriApi, type UsageOverview, type UsageDetailPage, type UsageBreakdownRow } from '../../api/tauri';

const showToast = inject<(msg: string) => void>('showToast', () => {});

// ---------------------------------------------------------------------------
// 时间范围
// ---------------------------------------------------------------------------
// days=0 是「全部时间」的后端编码（见 repo/usage.rs::from_days 的注释：
// 0 若被当成「0 天」，用户选全部就永远看到空表，而「没有用量」与「条件错了」无法区分）
const RANGES = [
  { days: 7, label: '近 7 天' },
  { days: 30, label: '近 30 天' },
  { days: 90, label: '近 90 天' },
  { days: 0, label: '全部' },
];
const days = ref(30);
const overview = ref<UsageOverview | null>(null);
const loading = ref(false);
const loadError = ref('');

async function load() {
  if (!isTauri() || loading.value) return;
  loading.value = true;
  loadError.value = '';
  try {
    overview.value = await tauriApi.getUsageOverview(days.value || undefined);
  } catch (e) {
    // 失败要说清原因而不是只留个空界面：用户会以为「没有用量」，
    // 而实际是查询失败了——两者在界面上必须能区分。
    loadError.value = String(e);
    overview.value = null;
  } finally {
    loading.value = false;
  }
}

onMounted(load);

// ---------------------------------------------------------------------------
// 派生展示值
// ---------------------------------------------------------------------------

const fmt = (n: number) => n.toLocaleString('zh-CN');

/** token 数的紧凑显示：12.3K 而不是 12345（表格里长数字会挤爆列宽） */
function fmtTokens(n: number) {
  if (n < 1000) return String(n);
  if (n < 1_000_000) return `${(n / 1000).toFixed(1)}K`;
  return `${(n / 1_000_000).toFixed(2)}M`;
}

const failRate = computed(() => {
  const s = overview.value?.summary;
  if (!s || s.calls === 0) return null;
  return (s.failedCalls / s.calls) * 100;
});

/** 估算占比：>0 就要在界面上显眼提示（见头部诚实底线 1） */
const estimatedShare = computed(() => {
  const s = overview.value?.summary;
  if (!s || s.calls === 0) return null;
  return { calls: s.estimatedCalls, tokens: s.estimatedTokens, pct: (s.estimatedCalls / s.calls) * 100 };
});

const rangeLabel = computed(() => {
  const d = overview.value?.daysApplied;
  if (!d) return '全部时间';
  // 回显的是后端**实际生效**的天数：用户传 9999 时后端夹到 365，
  // 界面该说「近 365 天」而不是「近 9999 天」——后者会让用户以为查了那么久却没数据
  return `近 ${d} 天`;
});

/** 分组条形的归一化：按组内最大值算百分比，最大那条占满 */
// 参数用导入的 UsageBreakdownRow 而不是手写结构字面量：手写那份与后端字段名
// 一旦不一致（比如把 totalTokens 写成 total_tokens），TS 的结构子类型仍可能通过，
// 而取到的值是 undefined —— 条形宽度会变成 NaN%，界面上一根都看不见。
function bars(rows: UsageBreakdownRow[]) {
  const max = rows.reduce((m, r) => Math.max(m, r.totalTokens), 0);
  return rows.map((r) => ({
    ...r,
    pct: max > 0 ? (r.totalTokens / max) * 100 : 0,
  }));
}

const modelBars = computed(() => bars(overview.value?.byModel ?? []));
const callerBars = computed(() => bars(overview.value?.byCaller ?? []));
const billingBars = computed(() => bars(overview.value?.byBilling ?? []));

/** caller / operation 的机器码 → 人话。映射不到的原样显示而不是丢掉：
 *  漏一个码时用户还能拿去反馈，静默吞掉就什么线索都没有（同 M1-G 的 REASON_LABEL）。 */
const CALLER_LABEL: Record<string, string> = {
  'chat-service': 'AI 对话',
  'report-ai': '报告生成',
  'memory-consolidate': '记忆固化',
  embedding: '向量化',
};
const OPERATION_LABEL: Record<string, string> = {
  chat: '普通对话',
  agent: '智能体回合',
  'section-generate': '章节生成',
  consolidate: '会话固化',
  'note-transform': '笔记整理',
  embed: '批量向量化',
};
const callerLabel = (k: string) => CALLER_LABEL[k] ?? k;
const operationLabel = (k: string) => OPERATION_LABEL[k] ?? k;
const billingLabel = (k: string) => (k === 'platform' ? '平台额度' : k === 'byok' ? '自备 Key' : k);

// 趋势竖条：按当日 token 占最大日的比例定高
const trendBars = computed(() => {
  const rows = overview.value?.trend ?? [];
  const max = rows.reduce((m, r) => Math.max(m, r.totalTokens), 0);
  return rows.map((r) => ({
    ...r,
    // 最短也给 4%：0 token 的日子不该出现（有行就有消耗），而极小的值画出来是看不见的
    // 一根线，用户会以为那天没数据。给个下限让「有」这件事看得见。
    h: max > 0 ? Math.max(4, (r.totalTokens / max) * 100) : 4,
    day: r.key.slice(5), // MM-DD，年份在同一屏里是噪音
  }));
});

// ---------------------------------------------------------------------------
// 明细表
// ---------------------------------------------------------------------------
const detail = ref<UsageDetailPage | null>(null);
const detailLoading = ref(false);
const onlyFailed = ref(false);
const PAGE_SIZE = 50;

async function loadDetail(offset = 0) {
  if (!isTauri()) return;
  detailLoading.value = true;
  try {
    detail.value = await tauriApi.listUsageDetail({
      days: days.value || undefined,
      onlyFailed: onlyFailed.value || undefined,
      limit: PAGE_SIZE,
      offset,
    });
  } catch (e) {
    showToast(`用量明细加载失败：${String(e)}`);
  } finally {
    detailLoading.value = false;
  }
}

const detailPage = computed(() => {
  const d = detail.value;
  if (!d) return 0;
  return Math.floor(d.offset / Math.max(1, d.limit)) + 1;
});
const detailPages = computed(() => {
  const d = detail.value;
  if (!d || d.total === 0) return 0;
  return Math.ceil(d.total / Math.max(1, d.limit));
});

async function setDays(d: number) {
  days.value = d;
  await Promise.all([load(), loadDetail(0)]);
}

async function toggleFailed() {
  onlyFailed.value = !onlyFailed.value;
  await loadDetail(0);
}

function tsText(ms: number) {
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function durationText(ms: number) {
  if (ms < 1000) return `${ms}ms`;
  return `${(ms / 1000).toFixed(1)}s`;
}

// ---------------------------------------------------------------------------
// 清理
// ---------------------------------------------------------------------------
// 两段式确认 + 超时回退，复用 DataPanel / MemoryPanel 的既有范式：
// 不用 window.confirm —— WebView 里原生 confirm 会阻塞事件循环，且样式与整页割裂。
const confirmPrune = ref(false);
let pruneTimer: ReturnType<typeof setTimeout> | null = null;
function askPrune() {
  if (confirmPrune.value) {
    if (pruneTimer) clearTimeout(pruneTimer);
    confirmPrune.value = false;
    return;
  }
  confirmPrune.value = true;
  // 10 秒不确认就回退：清理是不可逆操作，用户点了一半走神回来
  // 不该面对一个「还 armed 着」的危险按钮
  pruneTimer = setTimeout(() => (confirmPrune.value = false), 10_000);
}

/**
 * 清理按钮上显示的「保留 X」。
 *
 * **不能照抄 rangeLabel**：选「全部」时 rangeLabel 是「全部时间」，
 * 而后端在 days=0 时走的是**默认保留期 180 天**（repo/usage.rs::PRUNE_KEEP_DAYS_DEFAULT），
 * 也就是会删掉 180 天以前的记录。若按钮写成「保留全部时间」，
 * 用户会以为点下去什么都没删——那是用一个错的文案掩盖一个不可逆操作。
 * 所以「全部」这一档要显式说出真实保留期。
 */
const pruneKeepLabel = computed(() => {
  const d = overview.value?.daysApplied ?? days.value;
  if (d > 0) return `近 ${d} 天`;
  // 0 = 全部时间档：实际保留期是后端默认的 180 天
  return '近 180 天（默认保留期）';
});

async function doPrune() {
  if (!isTauri()) return;
  confirmPrune.value = false;
  if (pruneTimer) clearTimeout(pruneTimer);
  try {
    // 用当前选中的范围作为保留期：用户看着「近 30 天」点清理，预期就是「留这 30 天」。
    // days=0（全部）时传 undefined 走后端默认保留期（180 天），
    // 而不是传 0 —— 0 在后端是「用默认」而不是「删光」。
    const removed = await tauriApi.pruneUsage(days.value || undefined);
    showToast(removed > 0 ? `已清理 ${fmt(removed)} 条较早的用量记录` : '没有需要清理的记录');
    await Promise.all([load(), loadDetail(0)]);
  } catch (e) {
    showToast(`清理失败：${String(e)}`);
  }
}
</script>

<template>
  <div class="usage-panel">
    <div class="up-head">
      <div class="up-head-text">
        <h4>AI 用量</h4>
        <p>
          每次模型调用记一行：用了哪个模型、走平台额度还是自备 Key、属于哪次对话或报告。
          这里是**本地观测**——平台额度的实际扣减以服务端为准（「额度」分区的剩余积分），
          两边用途不同，不该拿这里的数字去核对账单。
        </p>
      </div>
      <button class="ghost-btn" :disabled="loading" @click="setDays(days)">
        {{ loading ? '统计中…' : '刷新' }}
      </button>
    </div>

    <div class="up-ranges">
      <button
        v-for="r in RANGES"
        :key="r.days"
        class="up-range"
        :class="{ 'is-on': days === r.days }"
        @click="setDays(r.days)"
      >
        {{ r.label }}
      </button>
      <span class="up-range-note">实际口径：{{ rangeLabel }}</span>
    </div>

    <p v-if="loadError" class="up-error">
      用量统计加载失败：{{ loadError }}
      <br />
      这不是「没有用量」，而是查询出了问题——刷新试试，持续失败请带着这段文字反馈。
    </p>

    <template v-if="overview">
      <!-- 总量 -->
      <div class="up-stats">
        <div><span class="up-num">{{ fmt(overview.summary.calls) }}</span><span class="up-cap">调用次数</span></div>
        <div><span class="up-num">{{ fmtTokens(overview.summary.totalTokens) }}</span><span class="up-cap">总 token</span></div>
        <div><span class="up-num">{{ fmtTokens(overview.summary.inputTokens) }}</span><span class="up-cap">输入</span></div>
        <div><span class="up-num">{{ fmtTokens(overview.summary.outputTokens) }}</span><span class="up-cap">输出</span></div>
        <div>
          <span class="up-num" :class="{ 'is-bad-num': (failRate ?? 0) > 5 }">
            {{ failRate === null ? '—' : `${failRate.toFixed(1)}%` }}
          </span>
          <span class="up-cap">失败率（{{ overview.summary.failedCalls }} 次）</span>
        </div>
      </div>

      <p class="up-note">
        共 {{ fmt(overview.totalRows) }} 条流水记录（不随时间范围变化），当前范围命中
        {{ fmt(overview.summary.calls) }} 次。
        <template v-if="overview.summary.cacheReadTokens > 0">
          输入里有 {{ fmtTokens(overview.summary.cacheReadTokens) }} token 命中缓存
          ——<strong>它已含在输入数中</strong>，不是额外消耗。
        </template>
      </p>

      <!-- 估算占比：诚实底线 1，必须显眼 -->
      <div v-if="estimatedShare && estimatedShare.calls > 0" class="up-warn">
        <strong>{{ estimatedShare.calls }} 次调用的 token 是估算值</strong>
        （约 {{ fmtTokens(estimatedShare.tokens) }} token，占 {{ estimatedShare.pct.toFixed(0) }}%）。
        这些行上游没有返回用量（部分兼容后端不支持 include_usage），
        数字是本地按字符数推的，<strong>不要拿它们当账单</strong>。
      </div>

      <!-- 趋势 -->
      <div v-if="trendBars.length" class="up-block">
        <h5 class="up-block-title">按日趋势</h5>
        <div class="up-trend">
          <div v-for="t in trendBars" :key="t.key" class="up-trend-col" :title="`${t.key}：${fmt(t.calls)} 次 / ${fmt(t.totalTokens)} token`">
            <div class="up-trend-bar" :style="{ height: `${t.h}%` }"></div>
            <span class="up-trend-day">{{ t.day }}</span>
          </div>
        </div>
      </div>

      <!-- 三个分布 -->
      <div class="up-blocks">
        <div class="up-block">
          <h5 class="up-block-title">按模型</h5>
          <div v-if="!modelBars.length" class="up-empty">暂无数据</div>
          <div v-for="b in modelBars" :key="b.key" class="up-bar-row">
            <span class="up-bar-key" :title="b.key">{{ b.key }}</span>
            <div class="up-bar"><div class="up-bar-fill" :style="{ width: `${b.pct}%` }"></div></div>
            <span class="up-bar-val">{{ fmtTokens(b.totalTokens) }}</span>
            <span class="up-bar-calls">{{ b.calls }} 次</span>
          </div>
        </div>

        <div class="up-block">
          <h5 class="up-block-title">按功能</h5>
          <div v-if="!callerBars.length" class="up-empty">暂无数据</div>
          <div v-for="b in callerBars" :key="b.key" class="up-bar-row">
            <span class="up-bar-key" :title="b.key">{{ callerLabel(b.key) }}</span>
            <div class="up-bar"><div class="up-bar-fill" :style="{ width: `${b.pct}%` }"></div></div>
            <span class="up-bar-val">{{ fmtTokens(b.totalTokens) }}</span>
            <span class="up-bar-calls">{{ b.calls }} 次</span>
          </div>
        </div>

        <div class="up-block">
          <h5 class="up-block-title">按额度来源</h5>
          <div v-if="!billingBars.length" class="up-empty">暂无数据</div>
          <div v-for="b in billingBars" :key="b.key" class="up-bar-row">
            <span class="up-bar-key" :title="b.key">{{ billingLabel(b.key) }}</span>
            <div class="up-bar"><div class="up-bar-fill" :class="{ 'is-platform': b.key === 'platform' }" :style="{ width: `${b.pct}%` }"></div></div>
            <span class="up-bar-val">{{ fmtTokens(b.totalTokens) }}</span>
            <span class="up-bar-calls">{{ b.calls }} 次</span>
          </div>
          <p class="up-hint">
            「平台额度」的消耗对应「额度」分区的积分扣减；「自备 Key」走你自己的 API Key，
            账单在供应商那边。
          </p>
        </div>
      </div>

      <!-- 明细 -->
      <div class="up-block">
        <div class="up-detail-head">
          <h5 class="up-block-title">调用明细</h5>
          <button class="ghost-btn up-small-btn" :class="{ 'is-on': onlyFailed }" @click="toggleFailed">
            只看失败
          </button>
          <!-- 两段式：第一次点 armed（askPrune），第二次点才真删（doPrune）。
               初版两支都只绑 askPrune —— 第二次点击是「取消 armed」而不是执行，
               结果是清理功能根本点不动。vue-tsc 用「doPrune 从未被读取」把它抓了出来：
               未使用告警在这里不是噪音，而是「写好了却没接上」的证据。 -->
          <button class="ghost-btn up-small-btn up-danger" @click="confirmPrune ? doPrune() : askPrune()">
            {{ confirmPrune ? `确认清理（保留${pruneKeepLabel}）` : '清理较早记录' }}
          </button>
        </div>
        <p v-if="confirmPrune" class="up-prune-warn">
          清理会<strong>删掉</strong>当前范围之外的用量记录，且不可恢复。
          再点一次按钮确认，或 10 秒后自动取消。
        </p>
        <p v-else class="up-hint">
          清理保留当前所选范围的记录，删掉更早的（选「全部」时按默认保留期 180 天）。
          这只删观测数据，<strong>不影响</strong>你的记忆、报告或任何工作内容。
        </p>

        <div v-if="detailLoading" class="up-empty">加载中…</div>
        <div v-else-if="!detail || !detail.rows.length" class="up-empty">
          {{ onlyFailed ? '当前范围没有失败记录' : '当前范围没有调用记录' }}
        </div>
        <table v-else class="up-table">
          <thead>
            <tr>
              <th>时间</th><th>功能</th><th>操作</th><th>模型</th><th>额度</th>
              <th class="up-num-col">token</th><th class="up-num-col">耗时</th><th>状态</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="r in detail.rows" :key="r.id" :class="{ 'is-failed': !r.success }">
              <td class="up-ts">{{ tsText(r.ts) }}</td>
              <td :title="r.caller">{{ callerLabel(r.caller) }}</td>
              <td :title="r.operation">{{ operationLabel(r.operation) }}</td>
              <td class="up-model" :title="r.model">{{ r.model }}</td>
              <td>{{ billingLabel(r.billing) }}</td>
              <td class="up-num-col">
                {{ fmtTokens(r.totalTokens) }}
                <span v-if="r.isEstimated" class="up-est" title="上游未返回用量，此数字为本地按字符估算">估</span>
                <span v-if="r.rounds > 1" class="up-rounds" :title="`本回合共 ${r.rounds} 轮模型调用`">{{ r.rounds }} 轮</span>
              </td>
              <td class="up-num-col">{{ durationText(r.durationMs) }}</td>
              <td>
                <span v-if="r.success" class="up-ok">成功</span>
                <span v-else class="up-bad" :title="r.error || ''">失败</span>
              </td>
            </tr>
          </tbody>
        </table>

        <div v-if="detail && detailPages > 1" class="up-pager">
          <button class="ghost-btn up-small-btn" :disabled="detailPage <= 1 || detailLoading" @click="loadDetail((detailPage - 2) * PAGE_SIZE)">
            上一页
          </button>
          <span>{{ detailPage }} / {{ detailPages }}（共 {{ fmt(detail.total) }} 条）</span>
          <button class="ghost-btn up-small-btn" :disabled="detailPage >= detailPages || detailLoading" @click="loadDetail(detailPage * PAGE_SIZE)">
            下一页
          </button>
        </div>
      </div>
    </template>
    <div v-else-if="!loadError && !loading" class="up-empty">还没有用量记录。</div>
  </div>
</template>

<style scoped>
.usage-panel {
  display: flex;
  flex-direction: column;
  gap: 12px;
  margin-top: 12px;
}
.up-head {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 12px;
}
.up-head-text h4 {
  margin: 0 0 4px;
  font-size: 13px;
  font-weight: 600;
}
.up-head-text p {
  margin: 0;
  font-size: 12px;
  line-height: 1.55;
  color: var(--text-secondary, #9a9aa2);
}
.up-ranges {
  display: flex;
  align-items: center;
  gap: 6px;
  flex-wrap: wrap;
}
.up-range {
  background: none;
  border: 1px solid var(--border-color, #2a2a30);
  border-radius: 6px;
  color: var(--text-secondary, #9a9aa2);
  font-size: 12px;
  padding: 3px 10px;
  cursor: pointer;
}
.up-range.is-on {
  border-color: var(--brand-600, #6366f1);
  color: var(--brand-500, #818cf8);
  background: rgba(99, 102, 241, 0.1);
}
.up-range-note {
  margin-left: auto;
  font-size: 11px;
  color: var(--text-secondary, #9a9aa2);
}
.up-error {
  margin: 0;
  font-size: 12px;
  line-height: 1.55;
  color: var(--c-red, #f87171);
  border-left: 2px solid var(--c-red, #f87171);
  padding: 8px 10px;
  background: rgba(248, 113, 113, 0.08);
  border-radius: 4px;
}
.up-stats {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(96px, 1fr));
  gap: 8px;
}
.up-stats > div {
  display: flex;
  flex-direction: column;
  gap: 2px;
  border: 1px solid var(--border-color, #2a2a30);
  border-radius: 8px;
  padding: 8px 10px;
  background: var(--bg-secondary, rgba(255, 255, 255, 0.02));
}
.up-num {
  font-size: 17px;
  font-weight: 600;
  line-height: 1.2;
  font-variant-numeric: tabular-nums;
}
.up-num.is-bad-num {
  color: var(--c-red, #f87171);
}
.up-cap {
  font-size: 11px;
  color: var(--text-secondary, #9a9aa2);
}
.up-note {
  margin: 0;
  font-size: 12px;
  line-height: 1.55;
  color: var(--text-secondary, #9a9aa2);
}
.up-warn {
  font-size: 12px;
  line-height: 1.55;
  border-left: 2px solid var(--c-orange, #fb923c);
  background: rgba(251, 146, 60, 0.08);
  padding: 8px 10px;
  border-radius: 4px;
}
.up-hint {
  margin: 6px 0 0;
  font-size: 11px;
  line-height: 1.5;
  color: var(--text-secondary, #9a9aa2);
}
.up-block {
  border: 1px solid var(--border-color, #2a2a30);
  border-radius: 8px;
  padding: 10px 12px;
  background: var(--bg-secondary, rgba(255, 255, 255, 0.02));
}
.up-blocks {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(260px, 1fr));
  gap: 10px;
}
.up-block-title {
  margin: 0 0 8px;
  font-size: 12px;
  font-weight: 600;
}
.up-empty {
  font-size: 12px;
  color: var(--text-secondary, #9a9aa2);
  padding: 6px 0;
}
.up-bar-row {
  display: grid;
  grid-template-columns: minmax(64px, 110px) 1fr 56px 52px;
  align-items: center;
  gap: 8px;
  font-size: 12px;
  padding: 2px 0;
}
.up-bar-key {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.up-bar {
  height: 6px;
  border-radius: 3px;
  background: var(--bg-primary, rgba(0, 0, 0, 0.2));
  overflow: hidden;
}
.up-bar-fill {
  height: 100%;
  border-radius: 3px;
  background: linear-gradient(90deg, var(--brand-600, #6366f1), var(--brand-500, #818cf8));
}
.up-bar-fill.is-platform {
  background: linear-gradient(90deg, var(--c-orange, #fb923c), #f59e0b);
}
.up-bar-val,
.up-bar-calls {
  text-align: right;
  font-variant-numeric: tabular-nums;
  color: var(--text-secondary, #9a9aa2);
  font-size: 11px;
}
.up-trend {
  display: flex;
  align-items: flex-end;
  gap: 3px;
  height: 72px;
}
.up-trend-col {
  flex: 1 1 0;
  min-width: 0;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: flex-end;
  gap: 3px;
  height: 100%;
}
.up-trend-bar {
  width: 100%;
  max-width: 22px;
  border-radius: 3px 3px 0 0;
  background: linear-gradient(180deg, var(--brand-500, #818cf8), var(--brand-600, #6366f1));
}
.up-trend-day {
  font-size: 10px;
  color: var(--text-secondary, #9a9aa2);
  font-variant-numeric: tabular-nums;
}
.up-detail-head {
  display: flex;
  align-items: center;
  gap: 8px;
}
.up-detail-head .up-block-title {
  margin-right: auto;
}
.up-small-btn {
  font-size: 11px;
  padding: 2px 8px;
}
.up-small-btn.is-on {
  border-color: var(--brand-600, #6366f1);
  color: var(--brand-500, #818cf8);
}
.up-danger {
  color: var(--c-red, #f87171);
}
.up-prune-warn {
  margin: 8px 0 0;
  font-size: 12px;
  line-height: 1.5;
  color: var(--c-red, #f87171);
  border-left: 2px solid var(--c-red, #f87171);
  background: rgba(248, 113, 113, 0.08);
  padding: 8px 10px;
  border-radius: 4px;
}
.up-table {
  width: 100%;
  border-collapse: collapse;
  font-size: 12px;
  margin-top: 8px;
}
.up-table th,
.up-table td {
  text-align: left;
  padding: 5px 6px;
  border-bottom: 1px solid var(--border-color, #2a2a30);
  white-space: nowrap;
}
.up-table th {
  font-weight: 600;
  color: var(--text-secondary, #9a9aa2);
  font-size: 11px;
}
.up-num-col {
  text-align: right;
  font-variant-numeric: tabular-nums;
}
.up-ts {
  color: var(--text-secondary, #9a9aa2);
  font-size: 11px;
}
.up-model {
  max-width: 150px;
  overflow: hidden;
  text-overflow: ellipsis;
}
.up-table tr.is-failed td {
  background: rgba(248, 113, 113, 0.06);
}
.up-ok {
  color: var(--text-secondary, #9a9aa2);
}
.up-bad {
  color: var(--c-red, #f87171);
  cursor: help;
}
.up-est {
  margin-left: 4px;
  font-size: 10px;
  padding: 0 4px;
  border-radius: 3px;
  border: 1px solid var(--c-orange, #fb923c);
  color: var(--c-orange, #fb923c);
  cursor: help;
}
.up-rounds {
  margin-left: 4px;
  font-size: 10px;
  color: var(--text-secondary, #9a9aa2);
  cursor: help;
}
.up-pager {
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 10px;
  margin-top: 8px;
  font-size: 11px;
  color: var(--text-secondary, #9a9aa2);
}
</style>
