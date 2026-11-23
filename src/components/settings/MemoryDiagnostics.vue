<script setup lang="ts">
// 记忆诊断（M1 收尾）：把「AI 说不记得」变成可归因的结论。
//
// 为什么单独成组件：MemoryPanel 已经承载四层列表 + 单删 + 两段式清空 + 按会话固化，
// 再把自检 / 带标注评估 / 埋点聚合塞进去就失控了。底座同类做法是 AiProviders 独立成件。
//
// 三个入口的**可用性差别很大**，界面顺序因此是刻意的：
//   1. 完整性自检（零标注）—— 用户唯一能直接用的。不需要他提供任何 labels，
//      点一下就知道「有多少条记忆声称已向量化、实际召不回」。
//   2. 带标注评估 —— 需要用户给出「问 X 应该召回 Y」的标注，真实场景里拿不到，
//      所以做成默认折叠的高级区，并明确标注它是给进阶用户/开发者用的。
//      不假装它很好用，是这块界面的诚实底线。
//   3. 埋点聚合 —— 进程内内存缓冲、重启即清，定位是「刚才那次为什么」的即时排查，
//      不是历史审计。界面上必须说清这点，否则用户会以为能查上周的问题。
import { computed, inject, ref } from 'vue';
import {
  isTauri,
  tauriApi,
  THRESHOLD_INEFFECTIVE_ISSUES,
  type IntegrityReport,
  type EvaluationReportView,
  type TelemetryAggregate,
  type TelemetryRecord,
} from '../../api/tauri';

const showToast = inject<(msg: string) => void>('showToast', () => {});

// ---------------------------------------------------------------------------
// ① 完整性自检
// ---------------------------------------------------------------------------
const integrity = ref<IntegrityReport | null>(null);
const integrityRunning = ref(false);

async function runIntegrity() {
  if (!isTauri() || integrityRunning.value) return;
  integrityRunning.value = true;
  try {
    integrity.value = await tauriApi.checkMemoryIntegrity();
    if (integrity.value.defectCount === 0) {
      showToast('自检完成：已向量化的记忆都能被检索');
    } else {
      showToast(`自检完成：发现 ${integrity.value.defectCount} 条无法召回的记忆`);
    }
  } catch (e) {
    showToast(`自检失败：${String(e)}`);
  } finally {
    integrityRunning.value = false;
  }
}

/**
 * 自检结论的色调：有缺陷才标红，未配置模型只标黄。
 *
 * 区分这两者是因为**处置完全不同**：
 * 缺陷要去重跑向量化，未配置模型只要去配模型 —— 把后者也显示成红色，
 * 用户会以为数据坏了去清空，那是实打实的数据损失。
 */
const integrityTone = computed(() => {
  const r = integrity.value;
  if (!r) return '';
  if (r.defectCount > 0) return 'is-bad';
  if (!r.modelConfigured) return 'is-warn';
  return 'is-good';
});

// ---------------------------------------------------------------------------
// ② 带标注评估（进阶）
// ---------------------------------------------------------------------------
const evalOpen = ref(false);
/** 每行一条标注。expectedId 从哪来是个真实可用性问题，所以界面给了明确指引。 */
const evalRows = ref<Array<{ query: string; expectedId: string }>>([
  { query: '', expectedId: '' },
]);
const evalTopK = ref(5);
const evalReport = ref<EvaluationReportView | null>(null);
const evalRunning = ref(false);

const evalValidRows = computed(() =>
  evalRows.value.filter((r) => r.query.trim() && r.expectedId.trim()),
);

function addEvalRow() {
  // 上限与后端 MAX_QUERIES 对齐：超过也只是被后端截断并回传 skipped，
  // 在这里挡住能让用户少一次无效等待
  if (evalRows.value.length >= 50) return;
  evalRows.value.push({ query: '', expectedId: '' });
}
function removeEvalRow(i: number) {
  if (evalRows.value.length <= 1) return;
  evalRows.value.splice(i, 1);
}

async function runEvaluation() {
  if (!isTauri() || evalRunning.value) return;
  if (!evalValidRows.value.length) {
    showToast('每行都要填「查询」与「期望召回的记忆 id」');
    return;
  }
  evalRunning.value = true;
  try {
    evalReport.value = await tauriApi.evaluateMemoryRetrieval(
      evalValidRows.value.map((r) => ({
        query: r.query.trim(),
        expectedId: r.expectedId.trim(),
        topK: evalTopK.value,
      })),
    );
    const s = evalReport.value.summary;
    // 先说结论再说数字：thresholdIneffectiveCount > 0 时，
    // 用户最该知道的是「别去改阈值」，而不是 precision 是多少
    showToast(
      s.thresholdIneffectiveCount > 0
        ? `评估完成：${s.thresholdIneffectiveCount} 条问题的根因不在阈值，改阈值没用`
        : `评估完成：平均 precision ${(s.meanPrecision * 100).toFixed(0)}%`,
    );
  } catch (e) {
    showToast(`评估失败：${String(e)}`);
  } finally {
    evalRunning.value = false;
  }
}

/**
 * 「调阈值无效」的条数。
 *
 * 这是整个评估最想传达的一句话：目标压根没进打分环节时，
 * 让用户去调 MIN_SEMANTIC_SCORE 是纯误导。前端有一份手抄的 issue 列表
 *（THRESHOLD_INEFFECTIVE_ISSUES），后端有单测把 key 钉成字面串防漂。
 */
const ineffectiveIssues = computed(() => {
  const issues = evalReport.value?.summary.issues ?? {};
  let n = 0;
  for (const k of Object.keys(issues)) {
    if ((THRESHOLD_INEFFECTIVE_ISSUES as readonly string[]).includes(k)) n += issues[k];
  }
  return n;
});

// ---------------------------------------------------------------------------
// ③ 埋点聚合
// ---------------------------------------------------------------------------
const telemetryOpen = ref(false);
const aggregates = ref<TelemetryAggregate[]>([]);
const recentRecords = ref<TelemetryRecord[]>([]);
const telemetryRunning = ref(false);

async function loadTelemetry() {
  if (!isTauri() || telemetryRunning.value) return;
  telemetryRunning.value = true;
  try {
    const r = await tauriApi.getMemoryTelemetry(80);
    aggregates.value = r.aggregates;
    recentRecords.value = r.recent;
  } catch (e) {
    showToast(`读取埋点失败：${String(e)}`);
  } finally {
    telemetryRunning.value = false;
  }
}

function toggleTelemetry() {
  telemetryOpen.value = !telemetryOpen.value;
  // 展开时才拉取：埋点是内存缓冲、没有持久化成本，但也没必要在进页面时就查
  if (telemetryOpen.value && !aggregates.value.length) void loadTelemetry();
}

/** 降级率：degraded / total。单独算出来比让用户自己对着四个数字心算有用。 */
function degradeRate(a: TelemetryAggregate): number {
  if (!a.total) return 0;
  return (a.degraded + a.failed) / a.total;
}

const OP_LABEL: Record<string, string> = {
  recall: '记忆召回',
  store_semantic: '写入语义记忆',
  embedding: '后台向量化',
  consolidation: '会话固化',
  retrieval_evaluation: '检索评估',
};
function opLabel(op: string): string {
  return OP_LABEL[op] ?? op;
}

/**
 * 原因码 → 人话。
 *
 * 后端存的是稳定机器码（`semantic.pool_limited` 这种），
 * 直接展示给用户等于没解释。这里做一层中文映射；
 * 映射不到的**原样显示**而不是丢掉 —— 漏一个原因码时用户还能拿去反馈，
 * 静默吞掉就什么线索都没有了。
 */
const REASON_LABEL: Record<string, string> = {
  'semantic.pool_limited': '语义候选池过大，只在有界集合里比对，可能漏掉冷门记忆',
  'semantic.pool_limited_empty': '语义候选池降级后没有命中',
  'semantic.no_embedded_rows': '还没有已向量化且可比的语义记忆',
  'semantic.search_error': '语义层检索出错',
  'semantic.embed_error': '查询向量化失败，语义层按重要度回落',
  'semantic.no_model': '未配置 embedding 模型，语义层回落',
  'episodic.pool_limited': '情景候选池降级',
  'episodic.search_error': '情景层检索出错',
  'working.search_error': '工作层检索出错',
  'working.no_session': '无会话上下文，工作记忆层跳过',
  disabled_by_config: '记忆总开关关闭，向量化停摆',
  no_model: '未配置 embedding 模型',
  retry_scheduled: '向量化失败、已安排重试',
  dead_after_max_attempts: '向量化多次失败、已放弃（这条会一直显示为失败）',
  count_mismatch: '模型返回条数与请求不符（提供商静默丢条目，需换模型或提供商）',
  embed_request_failed: '向量化请求失败（网络或端点问题）',
  no_working: '这段会话没有待固化的工作记忆',
  already_running: '同一段会话已有固化在跑',
  learn_disabled: '「允许 AI 学习新记忆」关闭，固化被拒',
  model_unavailable: '没有可用的对话模型',
  model_call_failed: '模型调用失败',
  empty_content: '模型返回了空内容（本地小模型常见：把推理写进 reasoning、正文留空）',
  parse_failed: '模型输出解析失败且无回退内容',
  'integrity.no_ready_rows': '还没有已向量化的记忆',
};
function reasonLabel(r: string): string {
  return REASON_LABEL[r] ?? r;
}
function recordReason(rec: TelemetryRecord): string {
  return rec.reason ? reasonLabel(rec.reason) : '—';
}

const STATUS_LABEL: Record<TelemetryRecord['status'], string> = {
  success: '正常',
  failed: '失败',
  skipped: '跳过',
  degraded: '降级',
};

/** 埋点是否为空（决定要不要展示「重启即清」的提示） */
const telemetryEmpty = computed(
  () => !aggregates.value.length && !recentRecords.value.length,
);
</script>

<template>
  <div class="mem-diag">
    <!-- ① 自检：零标注，主入口 -->
    <div class="diag-block">
      <div class="diag-head">
        <div class="diag-head-text">
          <h4>完整性自检</h4>
          <p>
            检查「已标记向量化、实际召不回」的记忆。不需要你提供标注，
            也不用联网调模型 —— 只读本地向量，秒级完成。
          </p>
        </div>
        <button class="ghost-btn" :disabled="integrityRunning" @click="runIntegrity">
          {{ integrityRunning ? '自检中…' : '开始自检' }}
        </button>
      </div>

      <div v-if="integrity" class="diag-result" :class="integrityTone">
        <p class="diag-note">{{ integrity.note }}</p>
        <dl class="diag-stats">
          <div><dt>已向量化的记忆</dt><dd>{{ integrity.readyTotal }}</dd></div>
          <div><dt>本次自检</dt><dd>{{ integrity.checked }}</dd></div>
          <div><dt>无法召回</dt><dd :class="{ 'is-bad-num': integrity.defectCount > 0 }">{{ integrity.defectCount }}</dd></div>
        </dl>
        <p v-if="!integrity.modelConfigured" class="diag-warn">
          当前未配置 embedding 模型，本次只校验了向量内容是否损坏，
          <strong>没有</strong>校验它们与当前模型是否可比。配好模型后重新自检一次。
        </p>
        <div v-if="integrity.defects.length" class="diag-defects">
          <div v-for="d in integrity.defects" :key="d.id" class="diag-defect">
            <span class="diag-defect-id">{{ d.id }}</span>
            <span class="diag-defect-text">{{ d.content }}</span>
            <span
              v-if="d.recordedDim !== null || d.actualDim !== null"
              class="diag-defect-dim"
            >
              记录 {{ d.recordedDim ?? '—' }} 维 / 实际 {{ d.actualDim ?? '解码失败' }}
            </span>
          </div>
          <p v-if="integrity.defectCount > integrity.defects.length" class="diag-more">
            仅展示前 {{ integrity.defects.length }} 条，共 {{ integrity.defectCount }} 条
          </p>
        </div>
      </div>
    </div>

    <!-- ② 带标注评估：进阶，默认折叠 -->
    <div class="diag-block">
      <button class="diag-toggle" @click="evalOpen = !evalOpen">
        <span class="diag-caret" :class="{ 'is-open': evalOpen }">▸</span>
        <span>检索质量评估（需要标注，进阶用户）</span>
      </button>
      <div v-show="evalOpen" class="diag-body">
        <p class="diag-desc">
          你提供若干「问这句话、应该召回哪条记忆」的标注，系统跑出 precision / recall / MRR，
          并对每条没召回的结果<strong>给出根因</strong>。
          记忆 id 可以在上面的记忆列表里展开看到，或从自检结果里取。
        </p>
        <div class="diag-eval-rows">
          <div v-for="(row, i) in evalRows" :key="i" class="diag-eval-row">
            <input v-model="row.query" type="text" placeholder="查询，例如：用户偏好的图表库" />
            <input
              v-model="row.expectedId"
              type="text"
              class="diag-id-input"
              placeholder="期望召回的记忆 id，如 sem_01J..."
            />
            <button
              class="ghost-btn diag-row-del"
              :disabled="evalRows.length <= 1"
              title="删除这一行"
              @click="removeEvalRow(i)"
            >
              ✕
            </button>
          </div>
        </div>
        <div class="diag-eval-actions">
          <label class="diag-inline">
            top_k
            <input
              v-model.number="evalTopK"
              type="number"
              min="1"
              max="20"
              class="num-input diag-topk"
            />
          </label>
          <button class="ghost-btn" :disabled="evalRows.length >= 50" @click="addEvalRow">
            加一行
          </button>
          <button class="ghost-btn" :disabled="evalRunning || !evalValidRows.length" @click="runEvaluation">
            {{ evalRunning ? '评估中…（每条要调一次模型）' : `评估 ${evalValidRows.length} 条` }}
          </button>
        </div>

        <div v-if="evalReport" class="diag-result">
          <dl class="diag-stats">
            <div><dt>precision</dt><dd>{{ (evalReport.summary.meanPrecision * 100).toFixed(1) }}%</dd></div>
            <div><dt>recall</dt><dd>{{ (evalReport.summary.meanRecall * 100).toFixed(1) }}%</dd></div>
            <div><dt>MRR</dt><dd>{{ evalReport.summary.meanMrr.toFixed(3) }}</dd></div>
            <div><dt>零结果查询</dt><dd>{{ evalReport.summary.emptyResultCount }}</dd></div>
            <div><dt>灰区条目</dt><dd>{{ evalReport.summary.borderlineTotal }}</dd></div>
          </dl>

          <!-- 分流提示：这是评估最想传达的一句话 -->
          <p v-if="ineffectiveIssues > 0" class="diag-warn">
            有 <strong>{{ ineffectiveIssues }}</strong> 条问题的根因<strong>不在阈值</strong>
            （目标还没向量化、向量空间不匹配、或标注本身不成立）。
            这种情况下调低检索阈值不会有任何效果，请按下面每条的根因提示处理。
          </p>
          <p v-else-if="evalReport.summary.queriesEvaluated" class="diag-ok">
            所有未召回的根因都属于「可通过调参改善」一类：检索阈值、top_k 或候选池上限。
          </p>

          <p v-if="evalReport.summary.queriesSkipped" class="diag-muted">
            {{ evalReport.summary.queriesSkipped }} 条输入被跳过（缺查询或缺 id，或超出单次 50 条上限）。
          </p>

          <div class="diag-eval-items">
            <div
              v-for="(r, i) in evalReport.results"
              :key="i"
              class="diag-eval-item"
              :class="{ 'is-skipped': !r.evaluated }"
            >
              <template v-if="r.evaluated">
                <div class="diag-eval-item-head">
                  <span class="diag-q">{{ r.query }}</span>
                  <span v-if="r.targetReturned" class="diag-badge is-good">
                    第 {{ r.targetRank }} 名 · {{ r.targetScore.toFixed(3) }}
                  </span>
                  <span v-else class="diag-badge is-bad">未召回</span>
                  <span v-if="!r.vectorUsed" class="diag-badge is-muted">未用向量</span>
                </div>
                <p class="diag-eval-note">{{ r.note }}</p>
              </template>
              <p v-else class="diag-eval-note diag-muted">{{ r.note }}</p>
            </div>
          </div>
        </div>
      </div>
    </div>

    <!-- ③ 埋点聚合 -->
    <div class="diag-block">
      <button class="diag-toggle" @click="toggleTelemetry">
        <span class="diag-caret" :class="{ 'is-open': telemetryOpen }">▸</span>
        <span>运行埋点（降级原因分布）</span>
      </button>
      <div v-show="telemetryOpen" class="diag-body">
        <p class="diag-desc">
          记录召回、固化、向量化各自的降级与失败原因，用来回答「刚才那次为什么没记住 / 没召回」。
          <strong>数据只存在内存里、上限 200 条、重启即清</strong>
          —— 它是即时排查工具，不是历史审计，查不了上周的问题。
        </p>
        <div class="diag-eval-actions">
          <button class="ghost-btn" :disabled="telemetryRunning" @click="loadTelemetry">
            {{ telemetryRunning ? '读取中…' : '刷新' }}
          </button>
        </div>

        <p v-if="telemetryEmpty" class="diag-muted">
          还没有埋点记录。用过一段时间的记忆功能后这里才会有内容。
        </p>

        <div v-for="a in aggregates" :key="a.operation" class="diag-agg">
          <div class="diag-agg-head">
            <span class="diag-agg-op">{{ opLabel(a.operation) }}</span>
            <span class="diag-agg-count">共 {{ a.total }} 次</span>
            <span
              v-if="degradeRate(a) > 0"
              class="diag-badge"
              :class="degradeRate(a) >= 0.5 ? 'is-bad' : 'is-warn'"
            >
              降级/失败 {{ (degradeRate(a) * 100).toFixed(0) }}%
            </span>
          </div>
          <div class="diag-agg-break">
            <span v-if="a.success" class="diag-chip is-good">正常 {{ a.success }}</span>
            <span v-if="a.degraded" class="diag-chip is-warn">降级 {{ a.degraded }}</span>
            <span v-if="a.failed" class="diag-chip is-bad">失败 {{ a.failed }}</span>
            <span v-if="a.skipped" class="diag-chip is-muted">跳过 {{ a.skipped }}</span>
          </div>
          <ul v-if="Object.keys(a.reasons).length" class="diag-reasons">
            <li v-for="(n, k) in a.reasons" :key="k">
              <span class="diag-reason-count">{{ n }}</span>
              <span>{{ reasonLabel(String(k)) }}</span>
            </li>
          </ul>
        </div>

        <details v-if="recentRecords.length" class="diag-recent">
          <summary>最近 {{ recentRecords.length }} 条流水</summary>
          <table class="diag-table">
            <thead>
              <tr><th>时间</th><th>操作</th><th>状态</th><th>原因</th></tr>
            </thead>
            <tbody>
              <tr v-for="(rec, i) in recentRecords" :key="i">
                <td class="diag-time">{{ rec.at.slice(11, 19) }}</td>
                <td>{{ opLabel(rec.operation) }}</td>
                <td :class="`is-${rec.status}`">{{ STATUS_LABEL[rec.status] }}</td>
                <td>{{ recordReason(rec) }}</td>
              </tr>
            </tbody>
          </table>
        </details>
      </div>
    </div>
  </div>
</template>

<style scoped>
.mem-diag {
  display: flex;
  flex-direction: column;
  gap: 10px;
  margin-top: 12px;
}
.diag-block {
  border: 1px solid var(--border-color, #2a2a30);
  border-radius: 8px;
  padding: 10px 12px;
  background: var(--bg-secondary, rgba(255, 255, 255, 0.02));
}
.diag-head {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 12px;
}
.diag-head-text h4 {
  margin: 0 0 4px;
  font-size: 13px;
  font-weight: 600;
}
.diag-head-text p {
  margin: 0;
  font-size: 12px;
  line-height: 1.5;
  color: var(--text-secondary, #9a9aa2);
}
.diag-toggle {
  display: flex;
  align-items: center;
  gap: 6px;
  width: 100%;
  background: none;
  border: none;
  color: inherit;
  font-size: 13px;
  font-weight: 600;
  cursor: pointer;
  padding: 0;
}
.diag-caret {
  display: inline-block;
  transition: transform 0.15s ease;
  color: var(--text-secondary, #9a9aa2);
}
.diag-caret.is-open {
  transform: rotate(90deg);
}
.diag-body {
  margin-top: 10px;
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.diag-desc {
  margin: 0;
  font-size: 12px;
  line-height: 1.55;
  color: var(--text-secondary, #9a9aa2);
}
.diag-result {
  border-radius: 6px;
  padding: 10px;
  font-size: 12px;
  background: var(--bg-primary, rgba(0, 0, 0, 0.15));
  display: flex;
  flex-direction: column;
  gap: 8px;
}
.diag-result.is-good {
  box-shadow: inset 2px 0 0 var(--success-color, #34a06a);
}
.diag-result.is-warn {
  box-shadow: inset 2px 0 0 var(--warning-color, #d99a2b);
}
.diag-result.is-bad {
  box-shadow: inset 2px 0 0 var(--danger-color, #d9534f);
}
.diag-note {
  margin: 0;
  line-height: 1.55;
}
.diag-warn {
  margin: 0;
  padding: 6px 8px;
  border-radius: 5px;
  background: var(--warning-bg, rgba(217, 154, 43, 0.12));
  line-height: 1.55;
}
.diag-ok {
  margin: 0;
  color: var(--success-color, #34a06a);
}
.diag-muted {
  color: var(--text-secondary, #9a9aa2);
}
.diag-stats {
  display: flex;
  flex-wrap: wrap;
  gap: 14px;
  margin: 0;
}
.diag-stats > div {
  display: flex;
  flex-direction: column;
  gap: 2px;
}
.diag-stats dt {
  font-size: 11px;
  color: var(--text-secondary, #9a9aa2);
}
.diag-stats dd {
  margin: 0;
  font-size: 15px;
  font-weight: 600;
  font-variant-numeric: tabular-nums;
}
.is-bad-num {
  color: var(--danger-color, #d9534f);
}
.diag-defects {
  display: flex;
  flex-direction: column;
  gap: 4px;
  max-height: 220px;
  overflow-y: auto;
}
.diag-defect {
  display: flex;
  gap: 8px;
  align-items: baseline;
  padding: 4px 6px;
  border-radius: 4px;
  background: var(--bg-secondary, rgba(255, 255, 255, 0.03));
}
.diag-defect-id {
  font-family: var(--font-mono, ui-monospace, monospace);
  font-size: 11px;
  color: var(--text-secondary, #9a9aa2);
  flex-shrink: 0;
}
.diag-defect-text {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.diag-defect-dim {
  flex-shrink: 0;
  font-size: 11px;
  color: var(--warning-color, #d99a2b);
}
.diag-more {
  margin: 0;
  font-size: 11px;
  color: var(--text-secondary, #9a9aa2);
}
.diag-eval-rows {
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.diag-eval-row {
  display: flex;
  gap: 6px;
  align-items: center;
}
.diag-eval-row input[type='text'] {
  flex: 1;
  min-width: 0;
}
.diag-id-input {
  max-width: 240px;
  font-family: var(--font-mono, ui-monospace, monospace);
  font-size: 12px;
}
.diag-row-del {
  flex-shrink: 0;
  padding: 2px 6px;
}
.diag-eval-actions {
  display: flex;
  gap: 8px;
  align-items: center;
  flex-wrap: wrap;
}
.diag-inline {
  display: flex;
  align-items: center;
  gap: 6px;
  font-size: 12px;
  color: var(--text-secondary, #9a9aa2);
}
.diag-topk {
  width: 64px;
}
.diag-eval-items {
  display: flex;
  flex-direction: column;
  gap: 6px;
  max-height: 320px;
  overflow-y: auto;
}
.diag-eval-item {
  padding: 6px 8px;
  border-radius: 5px;
  background: var(--bg-secondary, rgba(255, 255, 255, 0.03));
}
.diag-eval-item.is-skipped {
  opacity: 0.6;
}
.diag-eval-item-head {
  display: flex;
  gap: 8px;
  align-items: center;
  flex-wrap: wrap;
}
.diag-q {
  font-weight: 600;
}
.diag-eval-note {
  margin: 4px 0 0;
  font-size: 11.5px;
  line-height: 1.5;
  color: var(--text-secondary, #9a9aa2);
}
.diag-badge {
  font-size: 11px;
  padding: 1px 6px;
  border-radius: 10px;
  background: var(--bg-primary, rgba(0, 0, 0, 0.2));
}
.diag-badge.is-good {
  color: var(--success-color, #34a06a);
}
.diag-badge.is-warn {
  color: var(--warning-color, #d99a2b);
}
.diag-badge.is-bad {
  color: var(--danger-color, #d9534f);
}
.diag-badge.is-muted {
  color: var(--text-secondary, #9a9aa2);
}
.diag-agg {
  padding: 8px;
  border-radius: 6px;
  background: var(--bg-secondary, rgba(255, 255, 255, 0.03));
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.diag-agg-head {
  display: flex;
  gap: 8px;
  align-items: center;
}
.diag-agg-op {
  font-weight: 600;
}
.diag-agg-count {
  font-size: 11px;
  color: var(--text-secondary, #9a9aa2);
}
.diag-agg-break {
  display: flex;
  gap: 6px;
  flex-wrap: wrap;
}
.diag-chip {
  font-size: 11px;
  padding: 1px 7px;
  border-radius: 10px;
  background: var(--bg-primary, rgba(0, 0, 0, 0.2));
}
.diag-chip.is-good {
  color: var(--success-color, #34a06a);
}
.diag-chip.is-warn {
  color: var(--warning-color, #d99a2b);
}
.diag-chip.is-bad {
  color: var(--danger-color, #d9534f);
}
.diag-chip.is-muted {
  color: var(--text-secondary, #9a9aa2);
}
.diag-reasons {
  margin: 0;
  padding-left: 0;
  list-style: none;
  display: flex;
  flex-direction: column;
  gap: 3px;
  font-size: 11.5px;
  color: var(--text-secondary, #9a9aa2);
}
.diag-reasons li {
  display: flex;
  gap: 6px;
  align-items: baseline;
  line-height: 1.45;
}
.diag-reason-count {
  flex-shrink: 0;
  min-width: 18px;
  text-align: right;
  font-variant-numeric: tabular-nums;
  color: var(--warning-color, #d99a2b);
}
.diag-recent {
  font-size: 12px;
}
.diag-recent summary {
  cursor: pointer;
  color: var(--text-secondary, #9a9aa2);
}
.diag-table {
  width: 100%;
  border-collapse: collapse;
  margin-top: 6px;
  font-size: 11.5px;
}
.diag-table th,
.diag-table td {
  text-align: left;
  padding: 3px 6px;
  border-bottom: 1px solid var(--border-color, #2a2a30);
}
.diag-table th {
  color: var(--text-secondary, #9a9aa2);
  font-weight: 500;
}
.diag-time {
  font-family: var(--font-mono, ui-monospace, monospace);
  color: var(--text-secondary, #9a9aa2);
}
.diag-table .is-degraded {
  color: var(--warning-color, #d99a2b);
}
.diag-table .is-failed {
  color: var(--danger-color, #d9534f);
}
.diag-table .is-success {
  color: var(--success-color, #34a06a);
}
</style>
