//! 记忆检索质量评估：量化召回效果，并把「召不回」的真实根因分类出来。
//!
//! ## 为什么不能只报 precision / recall / MRR
//!
//! ClawclAI 的 `memory-retrieval-evaluation.ts` 只报指标。指标告诉你「效果差」，
//! 不告诉你「为什么差」——而记忆召不回的根因有好几类，处置方式完全不同：
//!
//! | 根因 | 表现 | 正确处置 |
//! |---|---|---|
//! | 目标没向量化 | 语义层压根没有候选 | 补跑 embedding |
//! | 向量空间不匹配 | 换模型后旧向量全变哑 | 重新向量化全部历史 |
//! | 分数低于入库线 | 在池里但 `sim*0.7+imp*0.3 <= 0.3` | 调阈值 / 换更强模型 |
//! | 被 top_k 挤出 | 分数够但排名靠后 | 提高 top_k |
//! | 候选池降级 | 数据量大时被有界集合截掉 | 调 `MAX_SCAN_ROWS` / 上索引 |
//! | 情景/工作层相关性不足 | n-gram 命中不够 0.25 | 改措辞，与向量无关 |
//! | 目标在档案层 | 按 key 精确取用，不参与相似度 | 标注本身不成立 |
//!
//! 前三类里，**调阈值对前两行完全是无用功**（这是最容易误判的地方：用户看分数低就去改
//! `MIN_SEMANTIC_SCORE`，其实目标根本没进过打分环节）。所以本模块对每个查询额外回查
//! 目标自身的落库状态，直接返回根因分类。评估因此从「打分工具」变成「诊断工具」。
//!
//! ## 硬约束：评估必须只读
//!
//! 召回路径的 `retrieve_working` 命中后会 UPDATE `last_accessed` / `access_count`，
//! `search_semantic` 命中后调用方会 `touch_semantic`。评估如果复用它们，
//! **每跑一次评估就把被诊断系统的状态改一遍**：冷门工作记忆被评估「救活」、
//! 淘汰顺序失真、access_count 虚高影响 importance 语义。这是典型的观测者效应。
//!
//! 因此：
//! - 工作层走 [`mem::score_working_rows`]（读 + 打分，不写），召回路径的
//!   `retrieve_working` 是它加上 touch —— 两条路径共用同一份打分实现，口径不可能漂。
//! - 语义层直接调 `search_semantic`（它本身只读，touch 在调用方），不做 touch。
//! - 评估**不删不改**任何记忆行。
//!
//! ## 向量化为什么可注入
//!
//! 语义层检索需要先有查询向量。真实评估当然走配置的 embedding 模型；
//! 但如果测试里硬绑网络，语义层就只能靠 `#[ignore]` 的真实用例覆盖，
//! 阈值边界、灰区计数这些需要精确分数的断言根本写不出来。
//! 故 `VectorSource::Explicit` 允许注入查询向量，用手工构造的向量做确定性断言。

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::models::EmbeddingModelConfig;
use crate::repo::memory as mem;

/// 单次评估的查询上限。评估是逐条查库 + 可能一次网络向量化，
/// 无界输入会把一次调用变成分钟级，并把工作台卡死。
const MAX_QUERIES: usize = 50;
const DEFAULT_TOP_K: i64 = 5;
const MIN_TOP_K: i64 = 1;
const MAX_TOP_K: i64 = 20;

/// **相关**判据（对齐 ClawclAI `MIN_RELEVANT_SCORE`）。
///
/// 与 [`mem::MIN_SEMANTIC_SCORE`]（**入库**判据 0.3）是两回事，不能混用：
/// 用 0.3 算 precision，凡进了结果的都是「相关」，precision 恒等于 1，指标毫无意义。
/// M2 收尾实测过一组真实向量的无关对：sim=0.2434、importance=0.5，综合分 0.320
/// —— 过了入库线、远没到相关线。这正是用户体感「AI 记了些没用的东西」的来源，
/// 只有把两条线分开才能把它量化出来（见 `borderline_count`）。
pub const MIN_RELEVANT_SCORE: f64 = 0.65;

/// 一条评估输入。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvaluationQuery {
    pub query: String,
    /// 期望被召回的记忆 id（四层内唯一，形如 `sem_<ULID>`）
    pub expected_id: String,
    #[serde(default)]
    pub top_k: Option<i64>,
    /// 工作层检索需要会话上下文。**TEXT**：底座 chat 会话 id 是整型，
    /// 但记忆层沿用 ClawclAI 的字符串口径，这里不做类型转换以免和存量数据对不上。
    #[serde(default)]
    pub session_id: Option<String>,
}

/// 查询向量的来源。
///
/// **没有 `Auto` 变体是刻意的**：向量化是网络调用，而 [`evaluate`] 持有 `&Connection`
///（调用方通常正握着 DB 锁）。在本模块内部发请求就等于持锁跨网络，
/// 会把「收到事件就立刻查库」的前端卡在同一把锁上——这是底座一贯的锁纪律
///（锁内只读 DB、网络与文件 IO 在锁外）。所以向量化由调用方在锁外做完，
/// 再把结果喂进来：本模块因此**保证纯只读、零网络**，可以被放心放在持锁块里。
#[derive(Debug, Clone)]
pub enum VectorSource<'a> {
    /// 逐条对应：`vectors[i]` 用于 `queries[i]`。长度不足或该项为 None 时，
    /// 该条查询的语义层跳过（只评 n-gram 两层）。真实评估走这一支。
    PerQuery(&'a [Option<Vec<f32>>]),
    /// 所有查询共用一个向量：用于确定性测试（手工构造向量断言阈值边界）。
    Explicit(&'a [f32]),
    /// 完全不向量化：只评估情景层与工作层。
    Offline,
}

/// 语义层向量化所需的模型信息（`Auto` 时从配置取）。
#[derive(Debug, Clone)]
pub struct EmbeddingContext {
    pub model: EmbeddingModelConfig,
    pub api_key: Option<String>,
}

/// 目标记忆所在的层。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetLayer {
    Semantic,
    Episodic,
    Working,
    Profile,
}

/// 目标未被召回的根因分类。
///
/// 同时 derive Serialize 与 Deserialize：`issue_key` / `issue_from_key` 靠这对 derive
/// 的 rename_all 做唯一口径（见那两个函数的注释）。只派 Serialize 的话，
/// 逆函数就得退回手写 match，改 rename_all 时两边会静默不一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TargetIssue {
    /// 标注的 id 在库里不存在（标注过期）
    NotFound,
    /// 语义层：还没向量化（pending / failed）
    NotEmbedded,
    /// 语义层：向量已 ready 但 (model, dim) 与当前配置不一致
    SpaceMismatch,
    /// 语义层：status=ready 却没记录 model/dim（数据不完整）
    IncompleteVector,
    /// 语义层：status=ready 且字段齐全，但**向量内容本身不可用**
    /// （字节解码失败 / 含 NaN 或 Inf / 维度与 embedding_dim 记录不符）。
    ///
    /// 这个分类是补 `inspect_semantic` 的盲区：检索层 `search_semantic` 会
    /// 静默 `continue` 跳过这类行，而只看 status/model/dim 字段的体检会把它们
    /// 判成健康——于是「明明已向量化却永远召不回」没有任何解释。
    /// 只有把向量字节读出来验一遍才能暴露。
    UnusableVector,
    /// 语义层：当前未配置 embedding 模型，无法做向量检索
    NoEmbeddingModel,
    /// 语义层：已向量化且空间匹配，但综合分低于入库线 0.3
    BelowThreshold,
    /// 语义层：分数够但被 top_k 挤出
    RankedOut,
    /// 语义层：候选池降级把它截掉了
    PoolLimited,
    /// 情景层：已过期（expires_at 已过）
    Expired,
    /// 情景层：n-gram 相关性低于 0.25
    LowRelevance,
    /// 工作层：不属于被查询的会话
    WrongSession,
    /// 工作层：n-gram 相关性低于 0.25
    WorkingLowRelevance,
    /// 档案层：按 key 精确取用，不参与相似度检索（标注不成立）
    ProfileNotSearchable,
}

impl TargetIssue {
    /// 是否属于「调阈值也修不好」的根因。
    ///
    /// 这个分类的价值就在于告诉用户**别去改阈值**：
    /// 目标压根没进打分环节时，改 `MIN_SEMANTIC_SCORE` 不会有任何效果。
    pub fn is_threshold_ineffective(self) -> bool {
        matches!(
            self,
            TargetIssue::NotFound
                | TargetIssue::NotEmbedded
                | TargetIssue::SpaceMismatch
                | TargetIssue::IncompleteVector
                | TargetIssue::UnusableVector
                | TargetIssue::NoEmbeddingModel
                | TargetIssue::ProfileNotSearchable
                | TargetIssue::WrongSession
        )
    }

    pub fn hint(self) -> &'static str {
        match self {
            TargetIssue::NotFound => "标注的记忆 id 在库里不存在：先确认标注是否过期",
            TargetIssue::NotEmbedded => "目标还没向量化：等 embedding worker 跑完或补跑，调阈值无用",
            TargetIssue::SpaceMismatch => "目标向量与当前 embedding 配置的模型/维度不一致：换模型后需重新向量化历史，调阈值无用",
            TargetIssue::IncompleteVector => "目标标记为已向量化但缺少模型/维度记录：数据不完整，需重新向量化",
            TargetIssue::UnusableVector => "目标向量内容不可用（解码失败或含非有限值）：检索层会静默跳过它，需重新向量化这一条",
            TargetIssue::NoEmbeddingModel => "当前未配置 embedding 模型，语义层无法做向量检索",
            TargetIssue::BelowThreshold => "目标综合分低于入库线 0.3：可降低阈值、提高重要度，或换更强的 embedding 模型",
            TargetIssue::RankedOut => "目标分数达标但被 top_k 挤出：提高 top_k",
            TargetIssue::PoolLimited => "语义候选池超过扫描上限做了有界降级，目标可能被截掉：调大 MAX_SCAN_ROWS 或上向量索引",
            TargetIssue::Expired => "目标情景记忆已过期：延长保留天数或重新固化",
            TargetIssue::LowRelevance => "目标摘要与查询的中文 n-gram 相关性不足 0.25：这层不用向量，改措辞或补关键词",
            TargetIssue::WrongSession => "目标工作记忆属于别的会话：工作层按会话隔离，未固化前只在该会话可召回",
            TargetIssue::WorkingLowRelevance => "目标工作记忆与查询的 n-gram 相关性不足 0.25",
            TargetIssue::ProfileNotSearchable => "目标在画像层：按 key 精确取用、不参与相似度检索，这类标注不成立",
        }
    }
}

/// 单条查询的评估结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryEvaluation {
    pub query: String,
    /// false = 输入不合法被跳过
    pub evaluated: bool,
    pub top_k: i64,
    /// 语义层是否真的用了向量（false = 回落或跳过，此时指标不含语义层贡献）
    pub vector_used: bool,
    /// 四层合计返回条数
    pub returned: usize,
    /// 达到**相关**判据（>= 0.65）的条数。只有语义层有可比的综合分，
    /// 情景/工作层的分数量纲不同（importance*0.35+relevance*0.45），不并入此计数。
    pub relevant_returned: usize,
    pub target_returned: bool,
    /// 目标在结果中的名次（1 起），未出现为 0
    pub target_rank: usize,
    /// 目标的综合分（语义层）。未召回为 0.0
    pub target_score: f64,
    pub target_layer: Option<TargetLayer>,
    /// 目标未达标时的根因。目标已召回且分数达标时为 None
    pub target_issue: Option<TargetIssue>,
    pub precision_at_k: f64,
    /// 单查询 binary recall：目标相关且出现在结果里 = 1
    pub recall_at_k: f64,
    pub mrr: f64,
    /// 被判相关但不是目标的条数（「进了结果且算相关、却不是用户要的」）
    pub false_positive_count: usize,
    /// 语义层结果里处于**灰区**（> 0.3 且 < 0.65）的条数。
    /// 这是「AI 记了些没用的东西」的直接量化指标。
    pub borderline_count: usize,
    pub pool_limited: bool,
    pub note: String,
}

/// 一次评估的完整结果（跨 IPC 的顶层形状）。
///
/// **不用元组 `(Vec<QueryEvaluation>, EvaluationSummary)`**：元组经 serde_json
/// 序列化成二元数组 `[[...],[...]]`，前端要写 `res[0][1].targetRank` / `res[1].meanRecall`
/// 取值，既难读又易错，两个字段一换顺序就静默错位。M2-D 的引文形状踩过同一个坑，
/// 这里在离开模块边界前就扁平成对象。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvaluationReport {
    pub results: Vec<QueryEvaluation>,
    pub summary: EvaluationSummary,
}

/// 全批汇总。
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvaluationSummary {
    pub queries_total: usize,
    pub queries_evaluated: usize,
    pub queries_skipped: usize,
    pub mean_precision: f64,
    pub mean_recall: f64,
    pub mean_mrr: f64,
    /// 零结果查询数（召回彻底失败）
    pub empty_result_count: usize,
    /// 目标未达标、且根因属于「调阈值无效」的查询数。
    /// **这是汇总里最该看的数**：它大于 0 就说明问题不在阈值上。
    pub threshold_ineffective_count: usize,
    /// 灰区项总数（跨全部查询）
    pub borderline_total: usize,
    /// 根因分布：issue 名 → 次数
    pub issues: std::collections::HashMap<String, usize>,
}

fn clamp_top_k(raw: Option<i64>) -> i64 {
    raw.unwrap_or(DEFAULT_TOP_K).clamp(MIN_TOP_K, MAX_TOP_K)
}

/// 根因的稳定字符串 key：用于 map 聚合与前端匹配。
///
/// **必须走 serde 序列化而不是 `{:?}`（Debug）**：`TargetIssue` 的 serde 口径是
/// `rename_all = "camelCase"`，而 Debug 默认产出 PascalCase —— 同一个枚举两套 key，
/// 前端按 `notEmbedded` 取值会全部 miss，且没有任何编译期或运行时报错，
/// 只会表现为「根因分布永远是空的」。让 derive 属性成为唯一事实源就不会漂。
fn issue_key(issue: TargetIssue) -> String {
    serde_json::to_value(issue)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string())
}

/// `issue_key` 的逆：从聚合结果还原枚举，用于给自检报告配处置文案。
/// 未知 key 返回 None（不猜），调用方跳过文案即可。
fn issue_from_key(key: &str) -> Option<TargetIssue> {
    serde_json::from_value(serde_json::Value::String(key.to_string())).ok()
}

/// 目标在语义层的落库体检：区分「没向量化 / 空间不匹配 / 数据不完整 / 可检索」。
enum SemanticHealth {
    NotEmbedded,
    IncompleteVector,
    /// status=ready 且字段齐全，但向量字节本身不可用（见 [`TargetIssue::UnusableVector`]）
    UnusableVector,
    SpaceMismatch,
    /// 可与本查询向量相比
    Ready,
    /// 当前没有 embedding 配置，无从判断可比性
    NoModel,
}

fn inspect_semantic(conn: &Connection, id: &str, ctx: Option<&EmbeddingContext>) -> Option<SemanticHealth> {
    let (status, model, dim, blob): (String, Option<String>, Option<i64>, Option<Vec<u8>>) = conn
        .query_row(
            "SELECT embedding_status, embedding_model, embedding_dim, embedding FROM semantic_memory WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok()?;

    if status != "ready" {
        return Some(SemanticHealth::NotEmbedded);
    }
    let (Some(m), Some(d)) = (&model, dim) else {
        // status=ready 却没有模型/维度记录：检索主路径按 (model,dim) 过滤，
        // 这种行永远匹配不上任何查询向量，等同没向量化
        return Some(SemanticHealth::IncompleteVector);
    };
    // 向量内容体检：检索层对解码失败与非有限值是**静默 continue**（见 search_semantic），
    // 只看字段的体检会把这种行判成健康，于是「已向量化却永远召不回」就解释不出来。
    // 维度与记录不符也要拦：cosine 对长度不等的输入返回 0.0，同样永远召不回。
    match blob.as_deref() {
        Some(b) => match mem::decode_embedding(b) {
            Some(v) if v.len() as i64 == d && v.iter().all(|x| x.is_finite()) => {}
            _ => return Some(SemanticHealth::UnusableVector),
        },
        // status=ready 却没有向量字节：同上，检索层拿不到可比内容
        None => return Some(SemanticHealth::UnusableVector),
    }
    let Some(ctx) = ctx else {
        return Some(SemanticHealth::NoModel);
    };
    let cur_dim = ctx.model.dim.filter(|x| *x > 0);
    match cur_dim {
        // 配置还没回填维度（首次向量化后才会写 dim）：此时无法断定不匹配，
        // 按模型名比对。维度不一致由检索层的 dim 过滤自然挡掉，会落到 BelowThreshold。
        None => Some(if m == &ctx.model.model {
            SemanticHealth::Ready
        } else {
            SemanticHealth::SpaceMismatch
        }),
        Some(cd) => Some(if m == &ctx.model.model && d == cd {
            SemanticHealth::Ready
        } else {
            SemanticHealth::SpaceMismatch
        }),
    }
}

// ---------------------------------------------------------------------------
// 零标注完整性自检
// ---------------------------------------------------------------------------
//
// 带标注的评估需要用户给出「问 X 应该召回 Y」的 labels，而真实场景里用户没有这个东西
// —— 他只知道「AI 说不记得」。所以本模块另提供一个**不需要任何标注**的入口：
// 把库里每条语义记忆自己的向量拿出来，用它检索它自己，看能不能被找到。
//
// 必须说清它测什么、不测什么，否则很容易被误当成质量指标：
//
// - **不测相关性质量**。自检索的余弦恒为 1.0，precision / recall / MRR 全部退化成常数，
//   拿它调阈值毫无意义（要调阈值请用上面的带标注评估）。
// - **测管线完整性**：一条声称 `embedding_status='ready'` 的记忆，是否真的能被检索层找到。
//   这正好覆盖那些「字段看着健康、实际永远召不回」的行：
//   向量字节损坏、含 NaN/Inf、维度与 `embedding_dim` 记录不符、(model,dim) 与当前配置不一致。
//   这些情况下用户体感就是「我明明存过这条，AI 却说没有」，而带标注评估需要他先知道 id。
//
// 成本：每条一次 `search_semantic`（暴力扫描 + 一次余弦）。千级够用；
// 十万级会退化成 O(n²)，所以这里对自检条数设上限，超出只报抽样结果并标注。

/// 自检的扫描上限：超过则抽样，避免 O(n²) 把工作台卡死。
const INTEGRITY_SCAN_CAP: i64 = 2000;

/// 一条记忆的自检结论。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrityDefect {
    pub id: String,
    pub content: String,
    pub issue: TargetIssue,
    /// 记录里的维度（用于展示「记录 1024、实际解码 768」这类不符）
    pub recorded_dim: Option<i64>,
    /// 向量字节实际解码出的维度（解码失败为 None）
    pub actual_dim: Option<i64>,
}

/// 自检汇总。
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrityReport {
    /// 库里 status=ready 的语义记忆总数
    pub ready_total: i64,
    /// 本次实际自检的条数
    pub checked: i64,
    /// 是否因超过 `INTEGRITY_SCAN_CAP` 而只做了抽样
    pub sampled: bool,
    /// 有缺陷的条数
    pub defect_count: usize,
    /// 缺陷明细（最多回传 50 条，够定位问题；全量会把 IPC 载荷撑爆）
    pub defects: Vec<IntegrityDefect>,
    /// 缺陷按类型聚合：类型 → 条数
    pub by_issue: std::collections::HashMap<String, usize>,
    /// 当前生效的 (model, dim)。None = 没配 embedding 模型，此时无法判断空间匹配
    pub current_model: Option<String>,
    pub current_dim: Option<i64>,
    /// 是否配置了 embedding 模型。未配置时自检只验**内容可用性**
    /// （解码 / 有限性 / 维度自洽），不验空间匹配 —— 这要单独告诉用户，
    /// 否则他会以为「全绿」等于「换模型后旧向量仍然可比」。
    pub model_configured: bool,
    /// 人话结论，界面直接展示
    pub note: String,
}

/// 语义层完整性自检：逐条用自身向量自检索，暴露「ready 但召不回」的行。
pub fn check_integrity(conn: &Connection, ctx: Option<&EmbeddingContext>) -> IntegrityReport {
    let mut report = IntegrityReport::default();
    report.model_configured = ctx.is_some();
    if let Some(c) = ctx {
        report.current_model = Some(c.model.model.clone());
        report.current_dim = c.model.dim.filter(|d| *d > 0);
    }

    let ready: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM semantic_memory WHERE embedding_status = 'ready'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    report.ready_total = ready;

    if ready == 0 {
        report.note = "语义层还没有已向量化的记忆，无需自检".to_string();
        crate::memory_telemetry::record_throttled(
            crate::memory_telemetry::op::RETRIEVAL_EVALUATION,
            crate::memory_telemetry::Status::Skipped,
            "integrity.no_ready_rows",
        );
        return report;
    }

    // 只取到上限；多取一条用来判断是否还有剩余（比再发一次 COUNT 便宜）
    let rows: Vec<(String, String, Option<Vec<u8>>, Option<String>, Option<i64>)> = conn
        .prepare(
            "SELECT id, content, embedding, embedding_model, embedding_dim FROM semantic_memory
             WHERE embedding_status = 'ready' ORDER BY created_at DESC LIMIT ?1",
        )
        // and_then 而不是 map：map 会把 Result 套成 Result<Result<..>>，
        // 而 unwrap_or_default 只对 Vec 有 Default、对 Result 没有
        .and_then(|mut stmt| {
            stmt.query_map([INTEGRITY_SCAN_CAP + 1], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .and_then(|rows| rows.collect())
        })
        .unwrap_or_default();

    report.sampled = rows.len() > INTEGRITY_SCAN_CAP as usize;
    let rows = if report.sampled {
        rows.into_iter().take(INTEGRITY_SCAN_CAP as usize).collect()
    } else {
        rows
    };
    report.checked = rows.len() as i64;

    for (id, content, blob, model, dim) in &rows {
        // 显式 map 成切片/str：Option<&Vec<u8>> 与 Option<&String> 不能靠
        // deref coercion 直接当 Option<&[u8]> / Option<&str> 用（泛型参数内部不 coercion）
        let blob_ref: Option<&[u8]> = blob.as_ref().map(Vec::as_slice);
        let model_ref: Option<&str> = model.as_deref();
        let Some(issue) = defect_of(blob_ref, *dim, model_ref, ctx) else {
            continue;
        };
        let actual_dim = blob_ref.and_then(mem::decode_embedding).map(|v| v.len() as i64);
        report.defect_count += 1;
        *report.by_issue.entry(issue_key(issue)).or_insert(0) += 1;
        if report.defects.len() < 50 {
            report.defects.push(IntegrityDefect {
                id: id.clone(),
                // 展示用截断：一条记忆可能几 KB，50 条明细不做截断就是几百 KB 的 IPC 载荷
                content: content.chars().take(120).collect(),
                issue,
                recorded_dim: *dim,
                actual_dim,
            });
        }
    }

    report.note = build_integrity_note(&report);
    // 先算出 reason 字符串再借用：record 要 Option<&str>，
    // 而 bool::then 闭包产出的临时 Option<String> 没法在这里安全借出
    let reason = (report.defect_count > 0)
        .then(|| format!("integrity.defects:{}", report.defect_count));
    crate::memory_telemetry::record(
        crate::memory_telemetry::op::RETRIEVAL_EVALUATION,
        if report.defect_count == 0 {
            crate::memory_telemetry::Status::Success
        } else {
            crate::memory_telemetry::Status::Degraded
        },
        reason.as_deref(),
    );
    report
}

/// 判定一行是否构成缺陷。
///
/// 顺序有意义：先验内容（解码 / 有限性 / 维度自洽），再验空间匹配。
/// 内容是「这行到底有没有可用向量」，比「能不能和当前查询比」更基础 ——
/// 一条向量损坏的行，报 SpaceMismatch 会把人引向错误的处置（去换模型而不是重跑这一条）。
fn defect_of(
    blob: Option<&[u8]>,
    recorded_dim: Option<i64>,
    row_model: Option<&str>,
    ctx: Option<&EmbeddingContext>,
) -> Option<TargetIssue> {
    let Some(b) = blob else {
        return Some(TargetIssue::UnusableVector);
    };
    let Some(v) = mem::decode_embedding(b) else {
        return Some(TargetIssue::UnusableVector);
    };
    if !v.iter().all(|x| x.is_finite()) {
        return Some(TargetIssue::UnusableVector);
    }
    // 维度与记录不符：cosine 对长度不等的输入返回 0.0，检索层虽不跳过但永远排不到前面，
    // 而 (model,dim) 过滤会直接把它挡在候选集外 —— 两种都算不可用
    if let Some(rd) = recorded_dim.filter(|d| *d > 0) {
        if v.len() as i64 != rd {
            return Some(TargetIssue::UnusableVector);
        }
    } else {
        // ready 却没有有效的维度记录
        return Some(TargetIssue::IncompleteVector);
    }
    let Some(row_model) = row_model else {
        return Some(TargetIssue::IncompleteVector);
    };
    let Some(c) = ctx else {
        // 没配模型时无从判断空间匹配性。这**不是这一行的缺陷**：
        // 行本身完好，只是当前不可校验。把它计入 defects 会让用户以为数据坏了
        // 去重跑向量化，实际要做的只是配好 embedding 模型 —— 交给 note 单独说明。
        return None;
    };
    if row_model != c.model.model {
        return Some(TargetIssue::SpaceMismatch);
    }
    if let Some(cd) = c.model.dim.filter(|d| *d > 0) {
        if v.len() as i64 != cd {
            return Some(TargetIssue::SpaceMismatch);
        }
    }
    None
}

fn build_integrity_note(r: &IntegrityReport) -> String {
    // 未配置模型时必须明说「只验了内容、没验空间匹配」：
    // 否则自检全绿会被读成「换模型后旧向量仍然可比」，而那是完全另一回事。
    let caveat = if r.model_configured {
        String::new()
    } else {
        "（当前未配置 embedding 模型，本次只验向量内容是否可用，没有校验模型/维度是否与当前配置一致）".to_string()
    };
    if r.defect_count == 0 {
        let base = format!("自检 {} 条，全部可被检索{}", r.checked, caveat);
        return if r.sampled {
            format!("{base}；库里共 {} 条，已超过单次自检上限，只检了最近的部分", r.ready_total)
        } else {
            base
        };
    }
    let mut s = format!(
        "自检 {} 条，发现 {} 条「已标记向量化但实际无法召回」{} ",
        r.checked, r.defect_count, caveat
    );
    if r.sampled {
        s.push_str(&format!("（库里共 {} 条，本次只检了最近的部分）", r.ready_total));
    }
    // 按类型给出处置：明细列表用户看不过来，聚合结论才能直接行动
    // 用 issue_from_key 而不是手写 match：key 口径由 derive 属性单一决定，
    // 手 match 会在改 rename_all 或加变体时静默漏项（漏掉的类型就没有处置文案）
    let mut hints: Vec<String> = Vec::new();
    for (k, v) in &r.by_issue {
        if let Some(i) = issue_from_key(k) {
            hints.push(format!("{k} × {v}：{}", i.hint()));
        }
    }
    if !hints.is_empty() {
        s.push(' ');
        s.push_str(&hints.join("；"));
    }
    s
}

/// 对一组带标注的查询做检索评估。返回逐条结果与汇总。
pub fn evaluate(
    conn: &Connection,
    queries: &[EvaluationQuery],
    source: &VectorSource<'_>,
    ctx: Option<&EmbeddingContext>,
) -> (Vec<QueryEvaluation>, EvaluationSummary) {
    let mut results = Vec::new();
    let mut summary = EvaluationSummary {
        queries_total: queries.len(),
        ..Default::default()
    };


    // 超上限的**也要回传 skipped 记录**：只在 summary 里计数，用户会以为
    // 60 条都评了（results 里只有 50 条、却看不出后 10 条被丢了）。
    // qi 是查询在入参里的下标：PerQuery 的向量按它对齐，
    // 不能用 results.len()（skipped 也 push，会让后面的查询错位一位）。
    for (qi, item) in queries.iter().enumerate() {
        if results.len() >= MAX_QUERIES {
            summary.queries_skipped += 1;
            results.push(skipped(item, &format!("跳过：单次评估最多 {MAX_QUERIES} 条，超出部分未评")));
            continue;
        }
        let query = item.query.trim();
        let id = item.expected_id.trim();
        if query.is_empty() || id.is_empty() {
            summary.queries_skipped += 1;
            results.push(skipped(item, "跳过：query 与 expectedId 都不能为空"));
            continue;
        }
        let top_k = clamp_top_k(item.top_k);
        summary.queries_evaluated += 1;

        // ── 语义层 ───────────────────────────────────────────────
        // 向量一律由调用方在锁外备好（见 VectorSource 的锁纪律说明）：
        // 本模块因此保证纯只读、零网络，可以被放心放进持 DB 锁的调用里。
        let qvec: Option<Vec<f32>> = match source {
            VectorSource::Explicit(v) => Some(v.to_vec()),
            VectorSource::Offline => None,
            // 按查询下标取，不用 results.len()：skipped 分支也往 results 里
            // push 了记录，拿它当下标会让后面的查询全部错位一位
            VectorSource::PerQuery(vs) => vs.get(qi).and_then(|o| o.clone()),
        };
        let mut semantic_items: Vec<mem::ScoredMemory> = Vec::new();
        let mut pool_limited = false;
        let mut vector_used = false;
        if let Some(v) = qvec.as_deref() {
            if !v.is_empty() {
                // 模型名用**行内实际记录的**还是配置里的？用配置的：检索主路径
                // 就是按配置的 (model,dim) 过滤，评估必须和线上口径一致，
                // 否则评估通过而线上召不回（或反之），指标就失去意义。
                let model_name = ctx
                    .map(|c| c.model.model.clone())
                    .unwrap_or_default();
                match mem::search_semantic(conn, v, &model_name, top_k) {
                    Ok(res) => {
                        vector_used = true;
                        pool_limited = res.pool_limited;
                        semantic_items = res.items;
                    }
                    Err(_) => {
                        // 检索出错不判整次评估失败：按没命中处理，根因交给下面的体检
                    }
                }
            }
        }

        // ── 情景层 / 工作层 / 档案层（n-gram 与精确取用，不依赖向量）──
        let epi = mem::retrieve_episodic(conn, query, top_k).ok();
        let working: Option<Vec<mem::ScoredWorking>> = match item.session_id.as_deref() {
            // 只读版：评估不能像召回那样 touch，否则每跑一次都在改被淘汰顺序
            Some(sid) => mem::score_working_rows(conn, sid, query, top_k).ok(),
            None => None,
        };
        let profile_count = mem::list_profile(conn).map(|v| v.len()).unwrap_or(0);

        let returned = semantic_items.len()
            + epi.as_ref().map(|e| e.items.len()).unwrap_or(0)
            + working.as_ref().map(|v| v.len()).unwrap_or(0)
            + profile_count;

        let relevant = semantic_items.iter().filter(|e| e.score as f64 >= MIN_RELEVANT_SCORE).count();
        let borderline = semantic_items
            .iter()
            .filter(|e| {
                let s = e.score as f64;
                s > mem::MIN_SEMANTIC_SCORE && s < MIN_RELEVANT_SCORE
            })
            .count();

        let target_pos = semantic_items.iter().position(|e| e.item.id == id);
        let target_score = target_pos.map(|i| semantic_items[i].score as f64).unwrap_or(0.0);
        let target_relevant = target_score >= MIN_RELEVANT_SCORE;

        // 目标是否出现在情景层 / 工作层要**分开算**：diagnose 对两层的判因逻辑不同
        // （情景层看过期、工作层看会话归属），合并成一个布尔就把判因依据弄丢了。
        let epi_hit = epi
            .as_ref()
            .map(|e| e.items.iter().any(|x| x.item.id == id))
            .unwrap_or(false);
        let working_hit = working
            .as_ref()
            .map(|v| v.iter().any(|x| x.item.id == id))
            .unwrap_or(false);
        let target_returned = target_pos.is_some() || epi_hit || working_hit;

        // ── 根因体检 ─────────────────────────────────────────────
        let (layer, issue) = diagnose(
            conn,
            id,
            ctx,
            target_pos,
            top_k,
            semantic_items.len(),
            pool_limited,
            &working,
            epi_hit,
            item.session_id.as_deref(),
        );

        // precision / fp 的分母是**语义层**条数，不是四层合计的 returned：
        // 相关判据 0.65 只对语义层的综合分（sim*0.7+imp*0.3）有意义，
        // 情景/工作层的分数量纲不同（importance*0.35+relevance*0.45），
        // 混进分母会让 precision 被 n-gram 层的条数稀释成看不懂的数。
        let precision = if semantic_items.is_empty() {
            0.0
        } else {
            relevant as f64 / semantic_items.len() as f64
        };
        let recall = if target_relevant { 1.0 } else { 0.0 };
        let mrr = if target_relevant {
            target_pos.map(|i| 1.0 / (i + 1) as f64).unwrap_or(0.0)
        } else {
            0.0
        };
        let fp = relevant.saturating_sub(if target_relevant { 1 } else { 0 });

        if returned == 0 {
            summary.empty_result_count += 1;
        }
        // 灰区计数无条件累加：它衡量「结果里有多少没用的东西」，
        // 与目标是否达标无关。放进 issue 分支里会让达标查询的灰区被漏记。
        summary.borderline_total += borderline;
        if let Some(iss) = issue {
            if iss.is_threshold_ineffective() {
                summary.threshold_ineffective_count += 1;
            }
            *summary.issues.entry(issue_key(iss)).or_insert(0) += 1;
        }

        let note = build_note(layer, issue, target_pos, target_score, vector_used, pool_limited, borderline, returned);
        results.push(QueryEvaluation {
            query: query.to_string(),
            evaluated: true,
            top_k,
            vector_used,
            returned,
            relevant_returned: relevant,
            target_returned,
            target_rank: target_pos.map(|i| i + 1).unwrap_or(0),
            target_score,
            target_layer: layer,
            target_issue: issue,
            precision_at_k: precision,
            recall_at_k: recall,
            mrr,
            false_positive_count: fp,
            borderline_count: borderline,
            pool_limited,
            note,
        });
    }


    let evaluated = summary.queries_evaluated;
    if evaluated > 0 {
        let ev = |f: fn(&QueryEvaluation) -> f64| -> f64 {
            results.iter().filter(|r| r.evaluated).map(f).sum::<f64>() / evaluated as f64
        };
        summary.mean_precision = ev(|r| r.precision_at_k);
        summary.mean_recall = ev(|r| r.recall_at_k);
        summary.mean_mrr = ev(|r| r.mrr);
    }

    crate::memory_telemetry::record(
        crate::memory_telemetry::op::RETRIEVAL_EVALUATION,
        if evaluated > 0 {
            crate::memory_telemetry::Status::Success
        } else {
            crate::memory_telemetry::Status::Skipped
        },
        None,
    );

    (results, summary)
}

fn skipped(item: &EvaluationQuery, note: &str) -> QueryEvaluation {
    QueryEvaluation {
        query: item.query.clone(),
        evaluated: false,
        top_k: 0,
        vector_used: false,
        returned: 0,
        relevant_returned: 0,
        target_returned: false,
        target_rank: 0,
        target_score: 0.0,
        target_layer: None,
        target_issue: None,
        precision_at_k: 0.0,
        recall_at_k: 0.0,
        mrr: 0.0,
        false_positive_count: 0,
        borderline_count: 0,
        pool_limited: false,
        note: note.to_string(),
    }
}

/// 判定目标所在层与未达标根因。
#[allow(clippy::too_many_arguments)]
fn diagnose(
    conn: &Connection,
    id: &str,
    ctx: Option<&EmbeddingContext>,
    target_pos: Option<usize>,
    top_k: i64,
    semantic_len: usize,
    pool_limited: bool,
    working: &Option<Vec<mem::ScoredWorking>>,
    epi_hit: bool,
    session_id: Option<&str>,
) -> (Option<TargetLayer>, Option<TargetIssue>) {
    // 语义层优先：同 id 只属于一层（前缀 sem_/epi_/wmem_ + ULID），
    // 但先查语义层是因为「已入库却没向量化」是最需要暴露的情况。
    let sem_row: Option<(String, Option<String>, Option<i64>, f64)> = conn
        .query_row(
            "SELECT embedding_status, embedding_model, embedding_dim, importance FROM semantic_memory WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok();

    if sem_row.is_some() {
        let layer = Some(TargetLayer::Semantic);
        // 已召回就不判根因：分数够不够由指标（recall / borderline）反映，
        // 根因分类只服务「为什么没进来」
        if target_pos.is_some() {
            return (layer, None);
        }
        // 没进结果：按落库状态归因。sem_row 已确认行存在，
        // inspect_semantic 返回 None 在这里不可能发生，用 unwrap_or 兜住保持总函数全定义。
        return match inspect_semantic(conn, id, ctx).unwrap_or(SemanticHealth::NotEmbedded) {
            SemanticHealth::NotEmbedded => (layer, Some(TargetIssue::NotEmbedded)),
            SemanticHealth::IncompleteVector => (layer, Some(TargetIssue::IncompleteVector)),
            SemanticHealth::UnusableVector => (layer, Some(TargetIssue::UnusableVector)),
            SemanticHealth::SpaceMismatch => (layer, Some(TargetIssue::SpaceMismatch)),
            SemanticHealth::NoModel => (layer, Some(TargetIssue::NoEmbeddingModel)),
            SemanticHealth::Ready => {
                // 可与本查询向量相比、却没进结果：区分池截断 / top_k 挤出 / 分数不达标。
                // 顺序有意义：池降级时即使结果没满，漏掉的原因也是截断而不是分数低。
                if pool_limited {
                    (layer, Some(TargetIssue::PoolLimited))
                } else if semantic_len >= top_k as usize {
                    (layer, Some(TargetIssue::RankedOut))
                } else {
                    (layer, Some(TargetIssue::BelowThreshold))
                }
            }
        }
    }

    if conn
        .query_row("SELECT COUNT(*) FROM episodic_memory WHERE id = ?1", [id], |r| r.get::<_, i64>(0))
        .unwrap_or(0)
        > 0
    {
        let layer = Some(TargetLayer::Episodic);
        // 已召回就不再判因：目标进了结果，剩下的只是分数高低（由指标反映）
        if epi_hit {
            return (layer, None);
        }
        if conn
            .query_row(
                "SELECT CASE WHEN expires_at IS NOT NULL AND expires_at <= ?1 THEN 1 ELSE 0 END
                 FROM episodic_memory WHERE id = ?2",
                rusqlite::params![crate::repo::now(), id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            == 1
        {
            return (layer, Some(TargetIssue::Expired));
        }
        return (layer, Some(TargetIssue::LowRelevance));
    }

    if conn
        .query_row("SELECT COUNT(*) FROM working_memory WHERE id = ?1", [id], |r| r.get::<_, i64>(0))
        .unwrap_or(0)
        > 0
    {
        let layer = Some(TargetLayer::Working);
        let owner: Option<String> = conn
            .query_row("SELECT session_id FROM working_memory WHERE id = ?1", [id], |r| r.get(0))
            .ok();
        let same_session = match (owner.as_deref(), session_id) {
            (Some(o), Some(q)) => o == q,
            _ => false,
        };
        if !same_session {
            return (layer, Some(TargetIssue::WrongSession));
        }
        let in_result = working.as_ref().map(|v| v.iter().any(|x| x.item.id == id)).unwrap_or(false);
        if in_result {
            // 进了结果：相关度是否够由上层指标体现，这里不重复判因
            return (layer, None);
        }
        return (layer, Some(TargetIssue::WorkingLowRelevance));
    }

    if conn
        .query_row("SELECT COUNT(*) FROM user_profile WHERE key = ?1", [id], |r| r.get::<_, i64>(0))
        .unwrap_or(0)
        > 0
    {
        return (Some(TargetLayer::Profile), Some(TargetIssue::ProfileNotSearchable));
    }

    (None, Some(TargetIssue::NotFound))
}

fn build_note(
    layer: Option<TargetLayer>,
    issue: Option<TargetIssue>,
    target_pos: Option<usize>,
    target_score: f64,
    vector_used: bool,
    pool_limited: bool,
    borderline: usize,
    returned: usize,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    match (layer, issue) {
        (_, Some(iss)) => parts.push(format!("根因：{}", iss.hint())),
        (Some(l), None) => {
            if let Some(i) = target_pos {
                parts.push(format!(
                    "目标在{}层第 {} 名，综合分 {:.3}{}",
                    layer_cn(l),
                    i + 1,
                    target_score,
                    if target_score >= MIN_RELEVANT_SCORE { "（达相关线）" } else { "（过入库线、未达相关线 0.65）" }
                ));
            } else {
                parts.push(format!("目标在{}层且已召回，分数达标", layer_cn(l)));
            }
        }
        (None, None) => parts.push(format!("共返回 {returned} 条")),
    }
    if !vector_used {
        parts.push("本次语义层未使用向量（未配置模型或离线评估），指标只反映 n-gram 两层".to_string());
    }
    if pool_limited {
        parts.push("语义候选池超过扫描上限，做了有界降级截断".to_string());
    }
    if borderline > 0 {
        parts.push(format!("语义结果里 {borderline} 条处于灰区（过入库线、未达相关线）"));
    }
    parts.join("；")
}

fn layer_cn(l: TargetLayer) -> &'static str {
    match l {
        TargetLayer::Semantic => "语义",
        TargetLayer::Episodic => "情景",
        TargetLayer::Working => "工作",
        TargetLayer::Profile => "画像",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        crate::db::init_in_memory().unwrap()
    }

    /// 手工插一条语义记忆：id 必须显式给定（`new_id` 是私有的、随机 ULID，
    /// 测试无法预知），所以不走 `insert_semantic_pending`。
    fn seed_semantic(c: &Connection, id: &str, vec: Option<&[f32]>, model: Option<&str>, status: &str, importance: f64) {
        let (blob, m, d) = match vec {
            Some(v) => (
                Some(mem::encode_embedding(v)),
                model.map(str::to_string),
                Some(v.len() as i64),
            ),
            None => (None, None, None),
        };
        c.execute(
            "INSERT INTO semantic_memory(id,content,embedding,embedding_model,embedding_dim,embedding_status,importance,created_at,last_accessed,access_count)
             VALUES(?1,?2,?3,?4,?5,?6,?7,'2026-11-23 00:00:00.000000','2026-11-23 00:00:00.000000',0)",
            rusqlite::params![
                id,
                format!("记忆 {id} 的内容"),
                blob,
                m,
                d,
                status,
                importance
            ],
        )
        .unwrap();
    }

    fn unit(v: &[f32]) -> Vec<f32> {
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.iter().map(|x| x / n).collect()
    }

    fn ctx(model: &str, dim: i64) -> EmbeddingContext {
        EmbeddingContext {
            model: EmbeddingModelConfig {
                id: "emb-test".into(),
                name: "测试模型".into(),
                base_url: "http://127.0.0.1:1".into(),
                model: model.into(),
                dim: Some(dim),
                api_key: String::new(),
                has_api_key: false,
            },
            api_key: None,
        }
    }

    #[test]
    fn clamp_top_k_bounds() {
        let _g = crate::memory_telemetry::test_guard();
        assert_eq!(clamp_top_k(None), DEFAULT_TOP_K);
        assert_eq!(clamp_top_k(Some(0)), MIN_TOP_K);
        assert_eq!(clamp_top_k(Some(-5)), MIN_TOP_K);
        assert_eq!(clamp_top_k(Some(100)), MAX_TOP_K);
        assert_eq!(clamp_top_k(Some(7)), 7);
    }

    #[test]
    fn invalid_input_is_skipped_not_evaluated() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        let qs = vec![
            EvaluationQuery { query: "   ".into(), expected_id: "sem_a".into(), top_k: None, session_id: None },
            EvaluationQuery { query: "你好".into(), expected_id: "".into(), top_k: None, session_id: None },
        ];
        let (res, sum) = evaluate(&c, &qs, &VectorSource::Offline, None);
        assert_eq!(res.len(), 2);
        assert!(res.iter().all(|r| !r.evaluated));
        assert_eq!(sum.queries_evaluated, 0);
        assert_eq!(sum.queries_skipped, 2);
        // 全跳过时均值保持 0，不做 0/0
        assert_eq!(sum.mean_precision, 0.0);
        assert_eq!(sum.mean_recall, 0.0);
    }

    #[test]
    fn ready_target_with_aligned_vector_ranks_first() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        // 目标与查询向量同向 → sim=1.0，score = 1*0.7 + 0.9*0.3 = 0.97
        seed_semantic(&c, "sem_hit", Some(&unit(&[1.0, 0.0])), Some("m1"), "ready", 0.9);
        // 干扰项：与查询向量正交 → sim=0，score = 0 + 0.5*0.3 = 0.15 < 0.3，被入库线挡掉
        seed_semantic(&c, "sem_noise", Some(&unit(&[0.0, 1.0])), Some("m1"), "ready", 0.5);
        let cx = ctx("m1", 2);
        let qs = vec![EvaluationQuery {
            query: "营收".into(),
            expected_id: "sem_hit".into(),
            top_k: Some(5),
            session_id: None,
        }];
        let (res, sum) = evaluate(&c, &qs, &VectorSource::Explicit(&unit(&[1.0, 0.0])), Some(&cx));
        let r = &res[0];
        assert!(r.evaluated);
        assert!(r.vector_used, "注入了向量就该走向量路径");
        assert_eq!(r.target_rank, 1);
        assert!((r.target_score - 0.97).abs() < 1e-4, "实际 {}", r.target_score);
        assert!(r.target_returned);
        assert_eq!(r.target_issue, None, "达标就不该报根因: {:?}", r.target_issue);
        assert_eq!(r.recall_at_k, 1.0);
        assert_eq!(r.mrr, 1.0);
        // noise 分数 0.15 低于入库线 0.3，被挡在结果外 → 语义层只有 1 条
        assert_eq!(r.returned, 1);
        assert_eq!(r.relevant_returned, 1);
        assert_eq!(r.false_positive_count, 0);
        assert_eq!(r.borderline_count, 0, "0.15 没过入库线，不算灰区");
        assert_eq!(sum.threshold_ineffective_count, 0);
    }

    #[test]
    fn borderline_items_are_counted_between_two_thresholds() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        // 灰区目标：与查询正交 → sim=0，importance=0.5 → score = 0.15？不够。
        // 要落在 (0.3, 0.65)：取 importance=0.9 且 sim=0.1
        // score = 0.1*0.7 + 0.9*0.3 = 0.07 + 0.27 = 0.34 ✓ 过入库线、未达相关线
        // 构造 sim=0.1：查询 [1,0]，目标与它夹角 cos=0.1 → [0.1, sqrt(1-0.01)]
        let t = unit(&[0.1_f32, (1.0_f32 - 0.01).sqrt()]);
        seed_semantic(&c, "sem_gray", Some(&t), Some("m1"), "ready", 0.9);
        let cx = ctx("m1", 2);
        let qs = vec![EvaluationQuery {
            query: "随便".into(),
            expected_id: "sem_gray".into(),
            top_k: None,
            session_id: None,
        }];
        let (res, sum) = evaluate(&c, &qs, &VectorSource::Explicit(&unit(&[1.0, 0.0])), Some(&cx));
        let r = &res[0];
        assert!((r.target_score - 0.34).abs() < 1e-3, "实际 {}", r.target_score);
        assert!(r.target_returned, "过了入库线就该进结果");
        assert_eq!(r.borderline_count, 1, "灰区计数是这条用例的核心断言");
        assert_eq!(r.relevant_returned, 0, "0.34 < 0.65，不算相关");
        assert_eq!(r.recall_at_k, 0.0, "未达相关线，binary recall 记 0");
        assert_eq!(sum.borderline_total, 1);
        assert!(r.note.contains("灰区"), "{}", r.note);
    }

    #[test]
    fn not_embedded_target_is_threshold_ineffective() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        seed_semantic(&c, "sem_pending", None, None, "pending", 0.9);
        let cx = ctx("m1", 2);
        let qs = vec![EvaluationQuery {
            query: "用户喜欢什么".into(),
            expected_id: "sem_pending".into(),
            top_k: None,
            session_id: None,
        }];
        let (res, sum) = evaluate(&c, &qs, &VectorSource::Explicit(&unit(&[1.0, 0.0])), Some(&cx));
        assert_eq!(res[0].target_layer, Some(TargetLayer::Semantic));
        assert_eq!(res[0].target_issue, Some(TargetIssue::NotEmbedded));
        assert!(res[0].note.contains("补跑"), "{}", res[0].note);
        assert_eq!(sum.threshold_ineffective_count, 1, "没向量化不该归咎于阈值");
        assert_eq!(sum.issues.get("notEmbedded"), Some(&1));
    }

    #[test]
    fn space_mismatch_is_detected() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        // 行内记的模型是 m_OLD，当前配置是 m1 → 检索层的 (model,dim) 过滤会把它挡掉
        seed_semantic(&c, "sem_old", Some(&unit(&[1.0, 0.0])), Some("m_OLD"), "ready", 0.9);
        let cx = ctx("m1", 2);
        let qs = vec![EvaluationQuery {
            query: "营收".into(),
            expected_id: "sem_old".into(),
            top_k: None,
            session_id: None,
        }];
        let (res, sum) = evaluate(&c, &qs, &VectorSource::Explicit(&unit(&[1.0, 0.0])), Some(&cx));
        assert_eq!(res[0].target_issue, Some(TargetIssue::SpaceMismatch));
        assert!(res[0].note.contains("重新向量化历史"), "{}", res[0].note);
        assert_eq!(sum.threshold_ineffective_count, 1);
        // 语义层结果里确实没有它（被 (model,dim) 过滤）
        assert!(!res[0].target_returned);
    }

    #[test]
    fn incomplete_vector_row_is_flagged() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        // status=ready 但 model/dim 缺失：这种行永远匹配不上任何查询向量
        c.execute(
            "INSERT INTO semantic_memory(id,content,embedding,embedding_status,importance,created_at,last_accessed,access_count)
             VALUES('sem_broken','坏了的向量行',X'040000000000803f','ready',0.8,'2026-11-23 00:00:00.000000','2026-11-23 00:00:00.000000',0)",
            [],
        )
        .unwrap();
        let cx = ctx("m1", 2);
        let qs = vec![EvaluationQuery {
            query: "x".into(),
            expected_id: "sem_broken".into(),
            top_k: None,
            session_id: None,
        }];
        let (res, _) = evaluate(&c, &qs, &VectorSource::Explicit(&unit(&[1.0, 0.0])), Some(&cx));
        assert_eq!(res[0].target_issue, Some(TargetIssue::IncompleteVector));
        assert!(res[0].note.contains("数据不完整"), "{}", res[0].note);
    }

    #[test]
    fn no_embedding_model_config_is_reported() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        seed_semantic(&c, "sem_ready", Some(&unit(&[1.0, 0.0])), Some("m1"), "ready", 0.9);
        // ctx=None：当前没配 embedding 模型
        let qs = vec![EvaluationQuery {
            query: "营收".into(),
            expected_id: "sem_ready".into(),
            top_k: None,
            session_id: None,
        }];
        let (res, sum) = evaluate(&c, &qs, &VectorSource::Offline, None);
        assert!(!res[0].vector_used);
        assert_eq!(res[0].target_issue, Some(TargetIssue::NoEmbeddingModel));
        assert_eq!(sum.threshold_ineffective_count, 1);
        assert!(res[0].note.contains("未使用向量"), "{}", res[0].note);
    }

    #[test]
    fn below_threshold_vs_ranked_out() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        // 两条都与查询正交（sim=0），重要度都够高到过入库线：0.3*... 需要 imp 使 score>0.3
        // sim=0 时 score = imp*0.3，要 >0.3 不可能（imp<=1 → <=0.3，且判定是严格大于）。
        // 所以用微小 sim 区分两条路径：
        // a) sem_low：sim≈0.01, imp=0.5 → 0.007+0.15=0.157 < 0.3 → BelowThreshold
        // b) 另插 5 条高分项占满 top_k=1 → sem_hit 被挤出 → RankedOut
        let q = unit(&[1.0_f32, 0.0]);
        seed_semantic(&c, "sem_low", Some(&unit(&[0.01_f32, (1.0_f32 - 0.0001).sqrt()])), Some("m1"), "ready", 0.5);
        let cx = ctx("m1", 2);
        let (res, _) = evaluate(
            &c,
            &[EvaluationQuery { query: "x".into(), expected_id: "sem_low".into(), top_k: Some(5), session_id: None }],
            &VectorSource::Explicit(&q),
            Some(&cx),
        );
        assert_eq!(res[0].target_issue, Some(TargetIssue::BelowThreshold), "实际 {:?}", res[0].target_issue);
        assert!(!res[0].note.contains("调大 MAX_SCAN_ROWS"));
        assert!(res[0].note.contains("低于入库线"), "{}", res[0].note);

        // RankedOut：top_k=1，目标分数达标但有更高分的项排在前面
        let c2 = conn();
        seed_semantic(&c2, "sem_target", Some(&unit(&[0.9_f32, 0.1])), Some("m1"), "ready", 0.5);
        seed_semantic(&c2, "sem_better", Some(&unit(&[1.0_f32, 0.0])), Some("m1"), "ready", 0.9);
        let (res2, _) = evaluate(
            &c2,
            &[EvaluationQuery { query: "x".into(), expected_id: "sem_target".into(), top_k: Some(1), session_id: None }],
            &VectorSource::Explicit(&q),
            Some(&cx),
        );
        assert_eq!(res2[0].target_issue, Some(TargetIssue::RankedOut), "实际 {:?} / {}", res2[0].target_issue, res2[0].note);
        assert!(res2[0].note.contains("提高 top_k"), "{}", res2[0].note);
        // RankedOut 不属于「调阈值无效」
        assert!(!TargetIssue::RankedOut.is_threshold_ineffective());
    }

    #[test]
    fn episodic_target_reports_low_relevance_and_expiry() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        c.execute(
            "INSERT INTO episodic_memory(id,thread_id,summary,key_facts,topics,importance,created_at,expires_at)
             VALUES('epi_a',NULL,'讨论了季度部署流程','[]','[]',0.8,'2026-11-23 00:00:00.000000',NULL)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO episodic_memory(id,thread_id,summary,key_facts,topics,importance,created_at,expires_at)
             VALUES('epi_old',NULL,'远古的会议摘要','[]','[]',0.9,'2020-01-01 00:00:00.000000','2021-01-01 00:00:00.000000')",
            [],
        )
        .unwrap();
        let qs = vec![
            // 查询与「部署流程」有 n-gram 重叠，但目标 id 故意给成不相关的那个词也召不回的情况：
            // 这里查「天气」，epi_a 相关性不足 → LowRelevance
            EvaluationQuery { query: "今天天气".into(), expected_id: "epi_a".into(), top_k: None, session_id: None },
            // epi_old 已过期 → Expired
            EvaluationQuery { query: "会议".into(), expected_id: "epi_old".into(), top_k: None, session_id: None },
        ];
        let (res, sum) = evaluate(&c, &qs, &VectorSource::Offline, None);
        assert_eq!(res[0].target_layer, Some(TargetLayer::Episodic));
        assert_eq!(res[0].target_issue, Some(TargetIssue::LowRelevance));
        assert!(res[0].note.contains("n-gram"), "{}", res[0].note);
        // n-gram 这层不用向量，调阈值（指语义阈值）无效
        assert!(res[0].target_issue.unwrap().is_threshold_ineffective() == false,
            "LowRelevance 是可通过改措辞修的，不该算阈值无效");

        assert_eq!(res[1].target_issue, Some(TargetIssue::Expired));
        assert!(res[1].note.contains("已过期"), "{}", res[1].note);
        assert_eq!(sum.issues.get("expired"), Some(&1));
    }

    #[test]
    fn working_layer_session_isolation() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        c.execute(
            "INSERT INTO working_memory(id,session_id,content,metadata,importance,created_at,last_accessed,access_count)
             VALUES('wmem_a','7','用户刚才提到要改图表配色','{}',0.7,'2026-11-23 00:00:00.000000','2026-11-23 00:00:00.000000',0)",
            [],
        )
        .unwrap();
        let mk = |sid: Option<&str>| {
            vec![EvaluationQuery {
                query: "图表配色".into(),
                expected_id: "wmem_a".into(),
                top_k: None,
                session_id: sid.map(str::to_string),
            }]
        };
        // 会话不匹配 → WrongSession
        let (res, sum) = evaluate(&c, &mk(Some("9")), &VectorSource::Offline, None);
        assert_eq!(res[0].target_layer, Some(TargetLayer::Working));
        assert_eq!(res[0].target_issue, Some(TargetIssue::WrongSession));
        assert!(res[0].note.contains("别的会话"), "{}", res[0].note);
        assert_eq!(sum.threshold_ineffective_count, 1, "会话隔离不是阈值问题");

        // 没给会话上下文 → 也判 WrongSession（工作层根本没法查）
        let (res2, _) = evaluate(&c, &mk(None), &VectorSource::Offline, None);
        assert_eq!(res2[0].target_issue, Some(TargetIssue::WrongSession));

        // 会话匹配且相关性够 → 召回，无 issue
        let (res3, _) = evaluate(&c, &mk(Some("7")), &VectorSource::Offline, None);
        assert!(res3[0].target_returned);
        assert_eq!(res3[0].target_issue, None, "实际 {:?}", res3[0].target_issue);
        assert_eq!(res3[0].recall_at_k, 0.0, "工作层分数量纲不同，不并入相关判据");
    }

    #[test]
    fn evaluation_does_not_mutate_working_memory_access_counts() {
        let _g = crate::memory_telemetry::test_guard();
        // 观测者效应防线：评估跑完，working_memory 的 last_accessed / access_count 必须纹丝不动。
        // 若评估复用了 retrieve_working，access_count 会 +1、last_accessed 会变，
        // 于是「每跑一次评估就把冷门记忆救活」，淘汰顺序失真 —— 这条测试就是拦这个。
        let c = conn();
        c.execute(
            "INSERT INTO working_memory(id,session_id,content,metadata,importance,created_at,last_accessed,access_count)
             VALUES('wmem_ro','7','用户提到图表配色偏好','{}',0.7,'2026-11-23 00:00:00.000000','2026-11-20 00:00:00.000000',3)",
            [],
        )
        .unwrap();
        let before: (String, i64) = c
            .query_row(
                "SELECT last_accessed, access_count FROM working_memory WHERE id='wmem_ro'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();

        let qs = vec![EvaluationQuery {
            query: "图表配色".into(),
            expected_id: "wmem_ro".into(),
            top_k: None,
            session_id: Some("7".into()),
        }];
        let (res, _) = evaluate(&c, &qs, &VectorSource::Offline, None);
        assert!(res[0].target_returned, "先确认它真的被召回了，否则这条测试是空的");

        let after: (String, i64) = c
            .query_row(
                "SELECT last_accessed, access_count FROM working_memory WHERE id='wmem_ro'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(before, after, "评估必须只读：access_count/last_accessed 不能被改动");

        // 语义层的 touch 同样不能发生
        let c2 = conn();
        seed_semantic(&c2, "sem_touch", Some(&unit(&[1.0, 0.0])), Some("m1"), "ready", 0.9);
        let cnt_before: i64 = c2
            .query_row("SELECT access_count FROM semantic_memory WHERE id='sem_touch'", [], |r| r.get(0))
            .unwrap();
        let cx = ctx("m1", 2);
        let _ = evaluate(
            &c2,
            &[EvaluationQuery { query: "x".into(), expected_id: "sem_touch".into(), top_k: None, session_id: None }],
            &VectorSource::Explicit(&unit(&[1.0, 0.0])),
            Some(&cx),
        );
        let cnt_after: i64 = c2
            .query_row("SELECT access_count FROM semantic_memory WHERE id='sem_touch'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt_before, cnt_after, "评估不该 touch 语义层（touch 属于召回路径）");
    }

    #[test]
    fn profile_target_is_not_searchable() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        c.execute(
            "INSERT INTO user_profile(key,value,confidence,source,updated_at)
             VALUES('pref_chart','用户偏好柱状图',0.9,'explicit','2026-11-23 00:00:00.000000')",
            [],
        )
        .unwrap();
        let qs = vec![EvaluationQuery {
            query: "图表".into(),
            expected_id: "pref_chart".into(),
            top_k: None,
            session_id: None,
        }];
        let (res, sum) = evaluate(&c, &qs, &VectorSource::Offline, None);
        assert_eq!(res[0].target_layer, Some(TargetLayer::Profile));
        assert_eq!(res[0].target_issue, Some(TargetIssue::ProfileNotSearchable));
        assert!(res[0].note.contains("不参与相似度检索"), "{}", res[0].note);
        assert_eq!(sum.threshold_ineffective_count, 1);
        // 画像层量小全给：它确实出现在返回计数里，但不算「被相似度召回」
        assert_eq!(res[0].returned, 1);
    }

    #[test]
    fn missing_target_is_not_found() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        let qs = vec![EvaluationQuery {
            query: "任何".into(),
            expected_id: "sem_ghost".into(),
            top_k: None,
            session_id: None,
        }];
        let (res, sum) = evaluate(&c, &qs, &VectorSource::Offline, None);
        assert_eq!(res[0].target_layer, None);
        assert_eq!(res[0].target_issue, Some(TargetIssue::NotFound));
        assert!(res[0].note.contains("标注的记忆 id"), "{}", res[0].note);
        assert_eq!(sum.empty_result_count, 1);
        assert_eq!(sum.threshold_ineffective_count, 1);
    }

    #[test]
    fn max_queries_cap_marks_remainder_skipped() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        let qs: Vec<EvaluationQuery> = (0..(MAX_QUERIES + 10))
            .map(|i| EvaluationQuery {
                query: format!("q{i}"),
                expected_id: format!("sem_{i}"),
                top_k: None,
                session_id: None,
            })
            .collect();
        let (res, sum) = evaluate(&c, &qs, &VectorSource::Offline, None);
        assert_eq!(res.len(), MAX_QUERIES + 10, "超上限的也要回传，否则用户以为都评了");
        assert_eq!(sum.queries_evaluated, MAX_QUERIES);
        assert_eq!(sum.queries_skipped, 10);
        assert!(!res[MAX_QUERIES].evaluated, "第 51 条起应是 skipped");
    }

    #[test]
    fn summary_means_use_evaluated_as_denominator() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        seed_semantic(&c, "sem_hit", Some(&unit(&[1.0, 0.0])), Some("m1"), "ready", 0.9);
        let cx = ctx("m1", 2);
        let qs = vec![
            EvaluationQuery { query: "x".into(), expected_id: "sem_hit".into(), top_k: None, session_id: None },
            EvaluationQuery { query: "".into(), expected_id: "sem_y".into(), top_k: None, session_id: None },
        ];
        let (res, sum) = evaluate(&c, &qs, &VectorSource::Explicit(&unit(&[1.0, 0.0])), Some(&cx));
        assert_eq!(sum.queries_total, 2);
        assert_eq!(sum.queries_evaluated, 1);
        assert_eq!(sum.queries_skipped, 1);
        // 分母是 evaluated(1) 而不是 total(2)：否则一条坏输入会把均值凭空砍半
        assert!((res[0].recall_at_k - 1.0).abs() < 1e-9);
        assert!((sum.mean_recall - 1.0).abs() < 1e-9, "实际 {}", sum.mean_recall);
    }

    #[test]
    fn issue_hints_cover_every_variant_and_are_chinese() {
        let _g = crate::memory_telemetry::test_guard();
        let all = [
            TargetIssue::NotFound,
            TargetIssue::NotEmbedded,
            TargetIssue::SpaceMismatch,
            TargetIssue::IncompleteVector,
            TargetIssue::NoEmbeddingModel,
            TargetIssue::BelowThreshold,
            TargetIssue::RankedOut,
            TargetIssue::PoolLimited,
            TargetIssue::Expired,
            TargetIssue::LowRelevance,
            TargetIssue::WrongSession,
            TargetIssue::WorkingLowRelevance,
            TargetIssue::ProfileNotSearchable,
        ];
        for i in all {
            assert!(!i.hint().is_empty(), "{i:?} 必须有中文提示：界面直接展示");
        }
        // 「调阈值无效」的集合必须精确：前三类语义层根因 + 不存在 + 画像 + 会话隔离
        assert!(TargetIssue::NotEmbedded.is_threshold_ineffective());
        assert!(TargetIssue::SpaceMismatch.is_threshold_ineffective());
        assert!(TargetIssue::IncompleteVector.is_threshold_ineffective());
        assert!(TargetIssue::NotFound.is_threshold_ineffective());
        assert!(TargetIssue::ProfileNotSearchable.is_threshold_ineffective());
        assert!(TargetIssue::WrongSession.is_threshold_ineffective());
        assert!(TargetIssue::NoEmbeddingModel.is_threshold_ineffective());
        // 可通过调参/改措辞修的，必须判 false
        assert!(!TargetIssue::BelowThreshold.is_threshold_ineffective());
        assert!(!TargetIssue::RankedOut.is_threshold_ineffective());
        assert!(!TargetIssue::PoolLimited.is_threshold_ineffective());
        assert!(!TargetIssue::Expired.is_threshold_ineffective());
        assert!(!TargetIssue::LowRelevance.is_threshold_ineffective());
        assert!(!TargetIssue::WorkingLowRelevance.is_threshold_ineffective());
    }

    // ── 零标注自检 ────────────────────────────────────────────────

    /// 直接写任意字节当向量：自检要能识别「status=ready 但内容不可用」。
    fn seed_raw_blob(c: &Connection, id: &str, bytes: &[u8], model: Option<&str>, dim: Option<i64>) {
        c.execute(
            "INSERT INTO semantic_memory(id,content,embedding,embedding_model,embedding_dim,embedding_status,importance,created_at,last_accessed,access_count)
             VALUES(?1,?2,?3,?4,?5,'ready',0.8,'2026-11-23 00:00:00.000000','2026-11-23 00:00:00.000000',0)",
            rusqlite::params![id, format!("记忆 {id}"), bytes, model, dim],
        )
        .unwrap();
    }

    #[test]
    fn integrity_empty_when_no_ready_rows() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        let r = check_integrity(&c, None);
        assert_eq!(r.ready_total, 0);
        assert_eq!(r.checked, 0);
        assert_eq!(r.defect_count, 0);
        assert!(r.note.contains("还没有已向量化的记忆"), "{}", r.note);
    }

    #[test]
    fn integrity_clean_report_for_good_rows() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        seed_semantic(&c, "sem_ok1", Some(&unit(&[1.0, 0.0, 0.0])), Some("m1"), "ready", 0.8);
        seed_semantic(&c, "sem_ok2", Some(&unit(&[0.0, 1.0, 0.0])), Some("m1"), "ready", 0.6);
        let cx = ctx("m1", 3);
        let r = check_integrity(&c, Some(&cx));
        assert_eq!(r.ready_total, 2);
        assert_eq!(r.checked, 2);
        assert_eq!(r.defect_count, 0, "完好行不该被报成缺陷: {:?}", r.defects);
        assert!(r.model_configured);
        assert!(r.note.contains("全部可被检索"), "{}", r.note);
        assert!(!r.note.contains("未配置"), "配了模型不该带未配置的说明");
    }

    #[test]
    fn integrity_detects_corrupt_nan_and_dim_mismatch() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        // 1) 字节数非 4 的倍数 → 解码失败
        seed_raw_blob(&c, "sem_corrupt", &[0x00, 0x01, 0x02], Some("m1"), Some(3));
        // 2) 含 NaN：f32 的 NaN 位模式
        let mut with_nan = vec![0.0f32.to_le_bytes(), 1.0f32.to_le_bytes()].concat();
        with_nan.extend_from_slice(&f32::NAN.to_le_bytes());
        seed_raw_blob(&c, "sem_nan", &with_nan, Some("m1"), Some(3));
        // 3) 维度与记录不符：实际 2 维、记录 3 维
        seed_raw_blob(&c, "sem_dimlie", &mem::encode_embedding(&[0.5, 0.5]), Some("m1"), Some(3));
        // 4) status=ready 却没有向量字节
        c.execute(
            "INSERT INTO semantic_memory(id,content,embedding,embedding_model,embedding_dim,embedding_status,importance,created_at,last_accessed,access_count)
             VALUES('sem_noblob','没有向量',NULL,'m1',3,'ready',0.7,'2026-11-23 00:00:00.000000','2026-11-23 00:00:00.000000',0)",
            [],
        )
        .unwrap();
        let cx = ctx("m1", 3);
        let r = check_integrity(&c, Some(&cx));
        assert_eq!(r.ready_total, 4);
        assert_eq!(r.defect_count, 4, "四种损坏都要被抓到: {:?}", r.defects);
        assert_eq!(r.by_issue.get("unusableVector"), Some(&4));
        // 明细要能定位到具体是哪几条
        let ids: Vec<&str> = r.defects.iter().map(|d| d.id.as_str()).collect();
        for want in ["sem_corrupt", "sem_nan", "sem_dimlie", "sem_noblob"] {
            assert!(ids.contains(&want), "缺少 {want}: {ids:?}");
        }
        // actual_dim 要回传，用户才知道「记录 3 维、实际 2 维」这类不符
        let lie = r.defects.iter().find(|d| d.id == "sem_dimlie").unwrap();
        assert_eq!(lie.recorded_dim, Some(3));
        assert_eq!(lie.actual_dim, Some(2));
        let corrupt = r.defects.iter().find(|d| d.id == "sem_corrupt").unwrap();
        assert_eq!(corrupt.actual_dim, None, "解码失败时 actual_dim 该是 None");
        assert!(r.note.contains("无法召回"), "{}", r.note);
    }

    #[test]
    fn integrity_detects_space_mismatch_after_model_change() {
        let _g = crate::memory_telemetry::test_guard();
        // 这是自检最有价值的场景：用户换了 embedding 模型，旧向量全部变哑。
        // 现象是「明明存过、AI 却说没有」，而字段层面看起来完全健康。
        let c = conn();
        seed_semantic(&c, "sem_old_model", Some(&unit(&[1.0, 0.0])), Some("qwen3-embedding:0.6b"), "ready", 0.9);
        seed_semantic(&c, "sem_new_model", Some(&unit(&[1.0, 0.0])), Some("bge-m3"), "ready", 0.9);
        let cx = ctx("bge-m3", 2);
        let r = check_integrity(&c, Some(&cx));
        assert_eq!(r.defect_count, 1, "只有旧模型那条是缺陷");
        assert_eq!(r.defects[0].id, "sem_old_model");
        assert_eq!(r.defects[0].issue, TargetIssue::SpaceMismatch);
        assert_eq!(r.by_issue.get("spaceMismatch"), Some(&1));
        assert!(r.note.contains("重新向量化历史"), "{}", r.note);
    }

    #[test]
    fn integrity_without_model_checks_content_only_not_defects() {
        let _g = crate::memory_telemetry::test_guard();
        // 未配置模型时：行本身完好就不该算缺陷（用户要做的是配模型，不是重跑向量化）；
        // 但内容损坏仍要报出来——这与模型配置无关。
        let c = conn();
        seed_semantic(&c, "sem_good", Some(&unit(&[1.0, 0.0])), Some("m1"), "ready", 0.9);
        seed_raw_blob(&c, "sem_bad", &[0x00, 0x01], Some("m1"), Some(2));
        let r = check_integrity(&c, None);
        assert!(!r.model_configured);
        assert_eq!(r.defect_count, 1, "完好行不该被报成缺陷");
        assert_eq!(r.defects[0].id, "sem_bad");
        assert!(r.note.contains("没有校验模型/维度"), "必须说明只验了内容: {}", r.note);
    }

    #[test]
    fn integrity_defect_order_prefers_content_over_space() {
        let _g = crate::memory_telemetry::test_guard();
        // 一条既损坏又来自旧模型的行，要报 UnusableVector 而不是 SpaceMismatch：
        // 报后者会把人引向「去换模型」，而实际要做的是重跑这一条。
        let c = conn();
        seed_raw_blob(&c, "sem_both", &[0x00, 0x01, 0x02], Some("m_OLD"), Some(3));
        let cx = ctx("m1", 3);
        let r = check_integrity(&c, Some(&cx));
        assert_eq!(r.defects[0].issue, TargetIssue::UnusableVector, "实际 {:?}", r.defects[0].issue);
    }

    #[test]
    fn integrity_incomplete_vector_fields_flagged() {
        let _g = crate::memory_telemetry::test_guard();
        let c = conn();
        // ready 但缺 model / dim 记录
        // 8 列要给满 8 项：id, content, embedding, status, importance, created, accessed, count
        // （故意不给 embedding_model / embedding_dim，制造「ready 但字段缺失」）
        c.execute(
            "INSERT INTO semantic_memory(id,content,embedding,embedding_status,importance,created_at,last_accessed,access_count)
             VALUES('sem_fields','字段缺失的行',?1,'ready',0.7,'2026-11-23 00:00:00.000000','2026-11-23 00:00:00.000000',0)",
            rusqlite::params![mem::encode_embedding(&[0.5f32, 0.5])],
        )
        .unwrap();
        let cx = ctx("m1", 2);
        let r = check_integrity(&c, Some(&cx));
        assert_eq!(r.defect_count, 1);
        assert_eq!(r.defects[0].issue, TargetIssue::IncompleteVector);
    }

    /// 真实 Ollama 下的自检端到端。ignored：需要本机模型服务在跑（默认沙箱拦截回环）。
    ///
    /// 为什么必须有这条：上面所有自检测试用的都是**手工构造的向量**，
    /// 只能证明判定逻辑对，不能证明「真实模型产出的向量」能通过自己的判定。
    /// 这两件事之间有真实的缝隙：
    /// - 模型返回的维度可能与配置不符（qwen3-embedding:0.6b 实际 1024 维）；
    /// - BLOB 落库再读出的往返一致性；
    /// - 真实向量里会不会出现非有限值（理论上不该，但没测过就是未知）。
    /// 手工向量全部构造正确，所以这些缝隙一个都盖不到。
    #[tokio::test]
    #[ignore = "需要本机 Ollama 在 127.0.0.1:11434 运行"]
    async fn real_ollama_integrity_self_check() {
        let c = conn();
        let model = EmbeddingModelConfig {
            id: "emb-real".into(),
            name: "真实模型".into(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            model: "qwen3-embedding:0.6b".into(),
            dim: None, // 故意不填：模拟首次运行、维度还没回填
            api_key: String::new(),
            has_api_key: false,
        };

        let texts = [
            "用户偏好用柱状图展示季度营收对比",
            "项目部署走 GitHub Actions，产物上传到内网镜像仓",
            "用户的孩子叫小满，十岁，在读小学四年级",
        ];
        let refs: Vec<&str> = texts.iter().copied().collect();
        let vecs = crate::embedding::embed_texts(&refs, &model, None)
            .await
            .expect("真实向量化应成功");
        assert_eq!(vecs.len(), texts.len());
        let dim = vecs[0].len() as i64;
        assert!(dim > 0, "真实模型必须返回非零维度");

        // 落库：走与 worker 相同的路径（encode_embedding → BLOB）
        for (i, v) in vecs.iter().enumerate() {
            let blob = mem::encode_embedding(v);
            c.execute(
                "INSERT INTO semantic_memory(id,content,embedding,embedding_model,embedding_dim,embedding_status,importance,created_at,last_accessed,access_count)
                 VALUES(?1,?2,?3,?4,?5,'ready',0.8,'2026-11-23 00:00:00.000000','2026-11-23 00:00:00.000000',0)",
                rusqlite::params![format!("sem_real_{i}"), texts[i], blob, model.model, dim],
            )
            .unwrap();
        }

        // ① 模型名一致 + 维度未回填 → 应当零缺陷
        let ctx = EmbeddingContext { model: model.clone(), api_key: None };
        let r = check_integrity(&c, Some(&ctx));
        assert_eq!((r.ready_total, r.checked), (3, 3), "三条都该被自检");
        assert_eq!(r.defect_count, 0, "真实向量不该被判缺陷: {:?}", r.defects);
        assert!(r.model_configured);
        assert!(r.note.contains("全部可被检索"), "{}", r.note);

        // ② 换模型名 → 三条全部空间不匹配。
        // 这是自检最有价值的场景：用户换了 embedding 模型，旧向量全变哑，
        // 现象是「明明存过、AI 却说没有」，而字段层面看起来完全健康。
        let mut switched = model.clone();
        switched.model = "bge-m3".into();
        let ctx2 = EmbeddingContext { model: switched, api_key: None };
        let r2 = check_integrity(&c, Some(&ctx2));
        assert_eq!(r2.defect_count, 3, "换模型后三条都该被暴露: {:?}", r2.defects);
        assert_eq!(r2.by_issue.get("spaceMismatch"), Some(&3));
        assert!(r2.note.contains("重新向量化历史"), "{}", r2.note);

        // ③ 维度与记录不符要被抓到：把其中一行的 embedding_dim 改成假值
        c.execute(
            "UPDATE semantic_memory SET embedding_dim = ?1 WHERE id = 'sem_real_0'",
            [dim + 1],
        )
        .unwrap();
        let r3 = check_integrity(&c, Some(&ctx));
        assert_eq!(r3.defect_count, 1, "只有维度被改坏的那条: {:?}", r3.defects);
        let d = &r3.defects[0];
        assert_eq!(d.id, "sem_real_0");
        assert_eq!(d.recorded_dim, Some(dim + 1));
        assert_eq!(d.actual_dim, Some(dim), "要回传真实解码维度，用户才看得出差在哪");
        assert_eq!(d.issue, TargetIssue::UnusableVector);
    }

    #[test]
    fn issue_keys_are_the_frontend_contract() {
        let _g = crate::memory_telemetry::test_guard();
        // 这条测试是前后端唯一的同步点。
        //
        // 为什么必须钉死成字面串：前端 `THRESHOLD_INEFFECTIVE_ISSUES` 是一份**手抄**的
        // camelCase 列表（TS 里没法 import Rust 枚举）。两边靠约定对齐，
        // 一旦改 rename_all、加变体或重命名，前端会静默 miss ——
        // 表现为「调阈值无效」的分流永远判不出来，而没有任何报错。
        // 把后端产出钉成具体字符串，改动时这条测试先红，提醒去同步前端那份。
        let all = [
            TargetIssue::NotFound,
            TargetIssue::NotEmbedded,
            TargetIssue::SpaceMismatch,
            TargetIssue::IncompleteVector,
            TargetIssue::UnusableVector,
            TargetIssue::NoEmbeddingModel,
            TargetIssue::BelowThreshold,
            TargetIssue::RankedOut,
            TargetIssue::PoolLimited,
            TargetIssue::Expired,
            TargetIssue::LowRelevance,
            TargetIssue::WrongSession,
            TargetIssue::WorkingLowRelevance,
            TargetIssue::ProfileNotSearchable,
        ];
        let got: Vec<String> = all.iter().map(|i| issue_key(*i)).collect();
        let want: Vec<String> = [
            "notFound",
            "notEmbedded",
            "spaceMismatch",
            "incompleteVector",
            "unusableVector",
            "noEmbeddingModel",
            "belowThreshold",
            "rankedOut",
            "poolLimited",
            "expired",
            "lowRelevance",
            "wrongSession",
            "workingLowRelevance",
            "profileNotSearchable",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        assert_eq!(got, want, "根因 key 是前端契约，改动必须同步 src/api/tauri.ts 的列表与联合类型");

        // 逆函数要能还原：自检报告的处置文案靠它
        for i in &all {
            let k = issue_key(*i);
            assert_eq!(issue_from_key(&k), Some(*i), "{k} 应能还原回枚举");
        }
        // 未知 key 返回 None 而不是猜
        assert_eq!(issue_from_key("totallyUnknown"), None);
    }

    #[test]
    fn two_thresholds_must_stay_distinct() {
        let _g = crate::memory_telemetry::test_guard();
        // 口径防线：两条线一旦相等，precision 恒为 1，整个评估就废了
        assert!(mem::MIN_SEMANTIC_SCORE < MIN_RELEVANT_SCORE);
        assert_eq!(mem::MIN_SEMANTIC_SCORE, 0.3);
        assert_eq!(MIN_RELEVANT_SCORE, 0.65);
    }
}
