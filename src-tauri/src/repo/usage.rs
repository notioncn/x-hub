//! AI 用量仓储（M3-A）：模型调用流水的记录与聚合查询。
//!
//! 设计规格来自 ClawclAI 的 `services/token-usage.ts`（197 行）与 `llm-gateway.ts` 的
//! `recordTokenUsage`，但**表结构是底座自己定的**：Oracle 的 `token_usage` 在生产库里
//! 从来没有建表语句（只有 `tests/unit/p4b-helpers.ts` 建了），所以那份实现不是可运行基线。
//! 完整考证见 `db.rs::migrate_usage` 的文档注释。
//!
//! ## 三条口径纪律
//!
//! 1. **`total_tokens = input + output`，绝不加上 cache_read / reasoning**。
//!    OpenAI 兼容协议里 `prompt_tokens_details.cached_tokens` 是 `prompt_tokens` 的**子集**、
//!    `completion_tokens_details.reasoning_tokens` 是 `completion_tokens` 的**子集**
//!    （见 `chat.rs::usage_from_json`）。Oracle 只有 prompt/completion 两个字段，无从犯错；
//!    底座多了这两个维度，反而有了把同一批 token 算两遍的空间——那会让总量虚高，
//!    而且看起来像是「统计得更细了」，不会有人怀疑。四个分量单独留着做分析用，
//!    求和只用前两个。
//! 2. **打点不影响主流程**：`record` 返回 `()`，内部把错误记成 `log::warn!` 后吞掉。
//!    这条承接 Oracle 的 `Token accounting must never break embedding or search`，
//!    但**不用空 try/catch**——Oracle 正是因为吞得干净，表从来没建起来却没人发现。
//!    记日志保留可发现性，与 M1-G 的埋点纪律一致。
//!    签名返回 `()` 而不是 `Result` 也是有意的：返回 `Result` 总有调用方顺手写 `?`，
//!    那一写就把「观测失败」变成了「业务失败」，正是这条纪律要避免的。
//! 3. **`billing` 不由调用方填字符串**，而由 `UsageRecord::platform: bool` 现算。
//!    字面量 `'byok'` / `'platform'` 只出现在本模块一处，调用方不需要知道它们叫什么。
//!    两处口径分离迟早漂（M2 的 citation、M1 的 embedding dim 都是这个形状）。
//!
//! ## 与 Oracle 查询写法的两处不同
//!
//! - **不用 `WHERE (? IS NULL OR timestamp >= ?)`**。这个写法看着省事，但 SQLite 对
//!   `? IS NULL OR col >= ?` 做不了范围索引扫描，等于每次聚合都全表扫。本模块一律传明确的
//!   半开区间 [`Range::start_ms`, `Range::end_ms`)，"全部时间"用一个极宽区间表达，
//!   索引 `idx_token_usage_ts` 始终可用。
//! - **时间过滤用 INTEGER 毫秒**，不用 ISO 字符串比较（见 `db.rs::migrate_usage` 差异 1）。
//!   按天分组仍用 SQL 的 `date(ts/1000,'unixepoch','localtime')`，边界由 Rust 侧算好传入。

use crate::chat::ChatUsage;
use rusqlite::{params, Connection, Result};

// ---------------------------------------------------------------------------
// 归因常量（caller / operation 的取值集中在这里，调用方不写字面量）
// ---------------------------------------------------------------------------

pub const CALLER_CHAT: &str = "chat-service";
pub const CALLER_REPORT: &str = "report-ai";
pub const CALLER_MEMORY: &str = "memory-consolidate";
pub const CALLER_EMBEDDING: &str = "embedding";

pub const OP_CHAT: &str = "chat";
pub const OP_AGENT: &str = "agent";
pub const OP_SECTION: &str = "section-generate";
pub const OP_CONSOLIDATE: &str = "consolidate";
pub const OP_NOTE_TRANSFORM: &str = "note-transform";
pub const OP_EMBED: &str = "embed";
// 不预留 OP_RERANK：底座还没有 rerank 能力（`grep -rn rerank src-tauri/src` 为空）。
// 留一个没人打的点，等于在常量表里放一个「看起来支持、实际永远查不到」的值，
// 而按 operation 过滤的用户只会得到空结果并以为功能坏了。与 M1-G 的
// 「operation 常量只列实际打点的」同一条原则。

/// 错误文本落库上限（对齐 Oracle 的 `error?.message?.slice(0, 500)`）。
const ERROR_CAP_CHARS: usize = 500;
/// `detail` 分页上限（对齐 Oracle 的 `Math.min(500, ...)`）。
const DETAIL_LIMIT_MAX: i64 = 500;
const DETAIL_LIMIT_DEFAULT: i64 = 50;
/// `daily_trend` 天数上限（对齐 Oracle 的 `Math.min(365, ...)`）。
///
/// `pub` 而不只是私有：命令层要回显「实际生效的天数」（用户传 9999、后端夹到 365，
/// 界面该显示 365 而不是 9999）。两处各写一份 365 靠注释约定同步，
/// 正是 M1-G 记过的那类遗留（`MAX_QUERIES` 与前端上限是两处独立常量）——
/// 改一处忘另一处时，界面回显的口径就和实际查询口径悄悄分叉。
pub const TREND_DAYS_MAX: i64 = 365;
const TREND_DAYS_DEFAULT: i64 = 30;

/// 清理的默认保留天数（`prune_usage` 在用户没指定时用）。
///
/// 有名字而不是埋在命令层写 180：这是**数据保留策略**，属于本模块的口径，
/// 与 `memory_retention_days`（情景记忆保留期）是同一类决策，该能对照着调。
pub const PRUNE_KEEP_DAYS_DEFAULT: i64 = 180;

// ---------------------------------------------------------------------------
// Token 估算
// ---------------------------------------------------------------------------

/// 上游没返回 usage 时，按字符数估算 token。
///
/// 公式沿用 Oracle：`cjk / 1.5 + other / 4`（中文约 1.5 字/token，英文约 4 字符/token）。
/// CJK 判定复用 `relevance::is_cjk`，不另写一份区间（见该函数注释里的漂移风险）。
///
/// **与 Oracle 的一处刻意差异**：它写 `Math.max(1, ...)`，空串也返回 1；这里返回 0。
/// 理由：空输入就是没消耗，用 1 去掩盖它，会让「模型未返回任何内容」这类失败在统计里
/// 看起来像正常开销。`is_estimated` 标记本身已经说明这一行是估算值，不需要靠下限去暗示
/// 「发了请求就至少有开销」。
pub fn estimate_tokens(text: &str) -> i64 {
    let mut cjk: i64 = 0;
    let mut other: i64 = 0;
    for ch in text.chars() {
        if crate::repo::relevance::is_cjk(ch) {
            cjk += 1;
        } else {
            other += 1;
        }
    }
    let est = (cjk as f64) / 1.5 + (other as f64) / 4.0;
    // 非有限值与负数都不该进库（脏输入不该变成脏统计）
    if !est.is_finite() || est <= 0.0 {
        0
    } else {
        est.round() as i64
    }
}

// ---------------------------------------------------------------------------
// 估算与真值的判据
// ---------------------------------------------------------------------------

/// 上游没返回 usage 时按字符估算，并回答「这份 usage 是不是估的」。
///
/// **判据是 `output == 0 && 有正文输出`**，而不是「usage 全 0」：
/// 有正文却不可能是 0 个输出 token，所以它只能是上游没给 usage（部分 OpenAI 兼容后端
/// 不支持 `stream_options.include_usage`，静默返回 0 而不报错）。
/// 反过来「没有正文」时 usage 全 0 是**真值**（请求被拒、空回复），不该标估算——
/// 标错会让估算里混进失败行，而两者的处置完全不同。
///
/// 估算时 `cache_read` / `reasoning` 一律 0：这两个维度只有上游能告诉我们是多少，
/// 本地无从推断。宁可少两个维度，也不编一个数填进去。
pub fn usage_or_estimate(
    usage: crate::chat::ChatUsage,
    output_text: &str,
    prompt_text: &str,
) -> (crate::chat::ChatUsage, bool) {
    if usage.output > 0 || output_text.trim().is_empty() {
        return (usage, false);
    }
    (
        crate::chat::ChatUsage {
            input: estimate_tokens(prompt_text),
            output: estimate_tokens(output_text),
            cache_read: 0,
            reasoning: 0,
        },
        true,
    )
}

/// 把一次请求的消息序列拼成用于估算的文本。
///
/// tool 消息与带 tool_calls 的 assistant 也算进去：它们同样占上游的 token，
/// 漏掉会让 agent 多轮循环的估算系统性偏低（而偏低看起来像「这次用得省」）。
///
/// `ChatMessage.tool_calls` 是 **JSON 数组文本**（`Option<String>`）而不是结构体向量
/// —— 落库与回传上游都按这个形状走，所以整段文本就是要付的 token，直接拼进来即可，
/// 不需要解析（解析失败也不该影响估算：宁可多算也不漏算）。
/// `tool_name` / `tool_call_id` 同样占上游 token（`payload_message` 会把它们带上），一并算进去。
pub fn prompt_text(messages: &[crate::models::ChatMessage]) -> String {
    let mut out = String::new();
    for m in messages {
        out.push_str(&m.content);
        if let Some(calls) = &m.tool_calls {
            out.push_str(calls);
        }
        if let Some(name) = &m.tool_name {
            out.push_str(name);
        }
        if let Some(cid) = &m.tool_call_id {
            out.push_str(cid);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 写入
// ---------------------------------------------------------------------------

/// 一次模型调用的流水记录。
pub struct UsageRecord {
    pub caller: &'static str,
    pub operation: &'static str,
    /// 实际使用的模型名。平台链路要传**负载切换后**的真值，不是入口名「x-hub 平台」——
    /// 记成入口名就看不出这次到底用了哪个模型，归因就失去意义。
    pub model: String,
    /// 是否走平台额度（由调用方的 `chat::is_platform_model` 结果传入）。
    pub platform: bool,
    pub session_id: Option<i64>,
    pub report_id: Option<i64>,
    pub usage: ChatUsage,
    /// true = usage 是本地估算（上游没返回），false = 上游真值。
    pub is_estimated: bool,
    /// 真实轮数：普通对话 1，agent 多轮循环传 `TurnArtifacts::rounds`。
    pub rounds: i64,
    pub duration_ms: i64,
    pub stream_mode: bool,
    pub success: bool,
    pub error: Option<String>,
}

// 没有 `failure(...)` 之类的便捷构造器：六个打点点的「失败形状」各不相同
// （chat 失败有 reply 文本、embedding 失败 token 是 0、固化失败的 error 是人读文本
// 而 usage 来自 Ok 分支、agent 中断是 success=false 但有真实 usage），
// 一个统一助手只能覆盖最简的那一种，其余仍要手拼——最后它会变成「有时用有时不用」的
// 第二套写法，而两套构造路径的字段默认值迟早漂。直接让每个调用点显式写全字段。

/// 落一条流水。**永不影响调用方**：错误只记 warn，返回单元。
///
/// `total_tokens` 在这里算好（口径见模块头注释第 1 条），读端不再各自求和。
pub fn record(conn: &Connection, r: &UsageRecord) {
    let total = r.usage.input.max(0) + r.usage.output.max(0);
    let result = conn.execute(
        "INSERT INTO token_usage
         (call_uid, ts, caller, operation, model, billing,
          session_id, report_id,
          input_tokens, output_tokens, cache_read_tokens, reasoning_tokens,
          total_tokens, is_estimated, rounds, duration_ms, stream_mode, success, error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
        params![
            ulid::Ulid::new().to_string(),
            chrono::Utc::now().timestamp_millis(),
            r.caller,
            r.operation,
            r.model,
            // billing 的字面量只在这一处出现（口径集中，见模块头注释第 3 条）
            if r.platform { "platform" } else { "byok" },
            r.session_id,
            r.report_id,
            r.usage.input.max(0),
            r.usage.output.max(0),
            r.usage.cache_read.max(0),
            r.usage.reasoning.max(0),
            total,
            r.is_estimated,
            r.rounds.max(1),
            r.duration_ms.max(0),
            r.stream_mode,
            r.success,
            // 按字符截断而不是按字节：&s[..500] 在多字节字符中间会直接 panic，
            // 而「记录失败原因」这条路径自己 panic 就等于把观测做成故障源。
            r.error.as_deref().map(truncate_error),
        ],
    );
    if let Err(e) = result {
        log::warn!("用量流水落库失败（不影响主流程）: {e}");
    }
}

fn truncate_error(s: &str) -> String {
    if s.chars().count() <= ERROR_CAP_CHARS {
        return s.to_string();
    }
    s.chars().take(ERROR_CAP_CHARS).collect()
}

// ---------------------------------------------------------------------------
// 时间区间
// ---------------------------------------------------------------------------

/// 半开区间 `[start_ms, end_ms)`。不用 Oracle 的 `? IS NULL OR ...`（那会让索引失效）。
#[derive(Debug, Clone, Copy)]
pub struct Range {
    pub start_ms: i64,
    pub end_ms: i64,
}

impl Range {
    /// 全部时间。上界用 `i64::MAX` 而不是某个「2100 年」常量：
    /// 后者在系统时钟被调到更远的将来时会静默漏掉数据，而漏数据看起来像「没有用量」。
    pub const ALL: Range = Range { start_ms: i64::MIN, end_ms: i64::MAX };

    /// 精确构造区间。**仅测试使用**（标 `#[cfg(test)]` 而不是留着被 dead_code 警告揪）：
    /// 半开区间的边界语义要靠「ts 恰好等于 end」这种手工边界才能断言，
    /// 生产路径一律走 `from_days` / `last_days`，不需要裸边界。
    /// 留成 pub 而不加 cfg 的话，`cargo check --lib`（不编译测试）会报未使用，
    /// 而警告一多真问题就被淹了——这是 M1-G 定过的原则。
    #[cfg(test)]
    pub const fn between(start_ms: i64, end_ms: i64) -> Self {
        Self { start_ms, end_ms }
    }

    /// 由前端的 `days` 参数构造区间。
    ///
    /// `None` 与 `Some(0)` 都表示「全部时间」而**不是**「0 天」：界面上「全部」是一个
    /// 独立选项，把它编码成 0 比编码成 null 更顺手，而后端若把 0 当「0 天」就会
    /// 永远查不到数据——用户选「全部」却看到空表，与「没有用量」无法区分。
    /// 负数同样按全部处理（脏输入不报错，与 M1-E 的保留天数夹取同一口径）。
    pub fn from_days(days: Option<i64>) -> Self {
        Self::from_days_with_echo(days).0
    }

    /// 同上，并回传**实际生效的天数**（0 = 全部时间）。
    ///
    /// 为什么要把 range 与天数一起返回而不是让调用方自己再算一遍 days：
    /// 两者都由 `days` 解析而来，分两处算就会分叉——`last_days` 内部走 `clamp_days`
    /// 夹到 TREND_DAYS_MAX，而调用方若忘了夹取就会把 9999 回显给界面，
    /// 用户看到「近 9999 天」而实际只查了 365 天，两张表数对不上还找不到原因。
    /// 单一入口让「查询区间」与「回显口径」不可能不一致。
    pub fn from_days_with_echo(days: Option<i64>) -> (Self, i64) {
        match days.map(|d| d.max(0)) {
            None | Some(0) => (Self::ALL, 0),
            Some(d) => (Self::last_days(d), clamp_days(d)),
        }
    }

    /// 最近 `days` 天（含今天），按**本地时区**的日历日切边界。
    ///
    /// 口径必须与 `daily_trend` 的分组表达式一致（`date(ts/1000,'unixepoch','localtime')`），
    /// 否则「最近 7 天」的过滤边界和图表的日界线错开一天，用户会看到首尾两天条长减半。
    pub fn last_days(days: i64) -> Self {
        let days = clamp_days(days);
        use chrono::{Local, Duration};
        let today = Local::now().date_naive();
        // 半开区间：起点 = 今天 - (days-1)，终点 = 明天 00:00（不含）
        let start = today - Duration::days(days - 1);
        let end = today + Duration::days(1);
        let to_ms = |d: chrono::NaiveDate| {
            d.and_hms_opt(0, 0, 0)
                .map(|t| t.and_local_timezone(Local).single().map(|z| z.timestamp_millis()))
                .flatten()
        };
        // 时区换算在 DST 跳变/非法时刻可能无解。此时退回 ALL 而不是猜一个边界：
        // 宁可多算一点，也不要静默漏掉用户的用量数据。
        match (to_ms(start), to_ms(end)) {
            (Some(s), Some(e)) if s < e => Self { start_ms: s, end_ms: e },
            _ => Self::ALL,
        }
    }
}

fn clamp_days(days: i64) -> i64 {
    if days <= 0 {
        TREND_DAYS_DEFAULT
    } else {
        days.min(TREND_DAYS_MAX)
    }
}

fn clamp_limit(limit: Option<i64>) -> i64 {
    match limit {
        Some(l) if l > 0 => l.min(DETAIL_LIMIT_MAX),
        // None 或 <=0 / NaN 落到的 0 都取默认值（对齐 Oracle 的 `options.limit ?? 50` 再夹取）
        _ => DETAIL_LIMIT_DEFAULT,
    }
}

fn clamp_offset(offset: Option<i64>) -> i64 {
    offset.unwrap_or(0).max(0)
}

// ---------------------------------------------------------------------------
// 聚合查询
// ---------------------------------------------------------------------------

/// 一段时间内的总量。字段命名与 `ChatUsage` 对齐，不沿用 Oracle 的 prompt/completion。
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummary {
    pub calls: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub reasoning_tokens: i64,
    pub total_tokens: i64,
    /// 估算行贡献的 token 数。用户该看得出「这份统计里有多少不是真值」。
    pub estimated_tokens: i64,
    pub estimated_calls: i64,
    pub failed_calls: i64,
}

const AGG_COLS: &str = "COUNT(*), COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0), \
     COALESCE(SUM(cache_read_tokens),0), COALESCE(SUM(reasoning_tokens),0), \
     COALESCE(SUM(total_tokens),0), \
     COALESCE(SUM(CASE WHEN is_estimated=1 THEN total_tokens ELSE 0 END),0), \
     COALESCE(SUM(CASE WHEN is_estimated=1 THEN 1 ELSE 0 END),0), \
     COALESCE(SUM(CASE WHEN success=0 THEN 1 ELSE 0 END),0)";

fn row_to_summary(r: &rusqlite::Row<'_>) -> rusqlite::Result<UsageSummary> {
    Ok(UsageSummary {
        calls: r.get(0)?,
        input_tokens: r.get(1)?,
        output_tokens: r.get(2)?,
        cache_read_tokens: r.get(3)?,
        reasoning_tokens: r.get(4)?,
        total_tokens: r.get(5)?,
        estimated_tokens: r.get(6)?,
        estimated_calls: r.get(7)?,
        failed_calls: r.get(8)?,
    })
}

/// 区间内的总量统计。
pub fn summary(conn: &Connection, range: Range) -> Result<UsageSummary> {
    let sql = format!("SELECT {AGG_COLS} FROM token_usage WHERE ts >= ?1 AND ts < ?2");
    conn.query_row(&sql, params![range.start_ms, range.end_ms], row_to_summary)
        .or_else(|_| Ok(UsageSummary::default()))
}

/// 分组维度。`ByCaller` / `ByModel` / `ByDay` 共用一个行形状。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakdownRow {
    /// 分组键：模型名 / caller / 日期（YYYY-MM-DD）
    pub key: String,
    pub calls: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    pub failed_calls: i64,
}

/// 聚合列带**显式别名**，且排序必须用别名。
///
/// 这里踩过一个静默缺陷：`ORDER BY total_tokens DESC` 里的 `total_tokens` 是原始列名，
/// 而 SELECT 输出的是 `SUM(total_tokens)`。SQLite 在聚合查询里对「既不是聚合、也不在
/// GROUP BY 里」的 ORDER BY 列名，取的是**分组内某一行的值**而不是 SUM——
/// 于是排序排的是任意一行的 token 数。按 model / caller 分组时每组恰好一行
/// （原始值 == SUM），错误完全看不出来；按 billing 分组每组多行，顺序立刻就错了。
/// 这类 bug 不会报错、不会崩，只会让「总量降序」的榜单偶尔顺序不对，
/// 而人会把顺序不对解释成「数据本来就这样」。
const BREAKDOWN_COLS: &str = "COUNT(*), COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0), \
     COALESCE(SUM(total_tokens),0) AS tok_sum, \
     COALESCE(SUM(CASE WHEN success=0 THEN 1 ELSE 0 END),0)";

fn breakdown(
    conn: &Connection,
    group_expr: &str,
    alias: &str,
    range: Range,
    order: &str,
) -> Result<Vec<BreakdownRow>> {
    let sql = format!(
        "SELECT {alias} AS k, {BREAKDOWN_COLS} FROM token_usage \
         WHERE ts >= ?1 AND ts < ?2 GROUP BY {group_expr} ORDER BY {order}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![range.start_ms, range.end_ms], |r| {
        Ok(BreakdownRow {
            key: r.get(0)?,
            calls: r.get(1)?,
            input_tokens: r.get(2)?,
            output_tokens: r.get(3)?,
            total_tokens: r.get(4)?,
            failed_calls: r.get(5)?,
        })
    })?;
    rows.collect()
}

/// 按模型分组（对齐 Oracle 的 `byModel`：总量降序、同量按名字升序保证稳定）。
pub fn by_model(conn: &Connection, range: Range) -> Result<Vec<BreakdownRow>> {
    breakdown(conn, "model", "model", range, "tok_sum DESC, model ASC")
}

/// 按调用方分组（对齐 Oracle 的 `byCaller`）。
pub fn by_caller(conn: &Connection, range: Range) -> Result<Vec<BreakdownRow>> {
    breakdown(conn, "caller", "caller", range, "tok_sum DESC, caller ASC")
}

/// 按计费方式分组。底座比 Oracle 多这一刀：用户想知道消耗里有多少走了平台额度。
pub fn by_billing(conn: &Connection, range: Range) -> Result<Vec<BreakdownRow>> {
    breakdown(conn, "billing", "billing", range, "tok_sum DESC, billing ASC")
}

/// 按本地日历日分组，区间由调用方给定。
///
/// **不提供 `daily_trend(days)` 那样的 days 入口**（初版有，本轮删掉）：
/// 它内部走 `clamp_days`，会把 0（=「全部时间」）变成 TREND_DAYS_DEFAULT=30，
/// 而「全部」与「近 30 天」是两个不同的用户意图——那个入口让它们在同一个参数位上
/// 语义冲突，谁在命令层顺手用它谁就制造出「总量是全部、趋势只有近 30 天」的分叉
///（M3-B 真的犯过，防线测试见 `overview_trend_and_summary_share_one_range`）。
/// 「近 N 天」的语义由 `overview(days)` / `Range::from_days` 统一承载，
/// 那里 range 与 days_applied 同源于一次解析，不可能分叉。
///
/// 没有用量的日期不补零行：Oracle 也不补。前端按日期画折线时缺项即 0，
/// 在 SQL 侧造日历表反而引入「时区/闰秒/跨年」一类新坑。
///
/// 与 `daily_trend(days)` 的差别只在**入口**：后者内部走 `clamp_days`，
/// 会把 0（=「全部时间」）变成 TREND_DAYS_DEFAULT=30。当调用方已经有一个
/// 算好的 Range（例如 overview 里的 ALL）时必须用这个版本，否则
/// 「总量是全部时间、趋势图只有近 30 天」——两张表数对不上，看起来像统计有 bug。
/// 保留 days 入口是因为它对应界面上真实的「近 N 天」选项，那个语义下夹取是对的。
pub fn trend_in_range(conn: &Connection, range: Range) -> Result<Vec<BreakdownRow>> {
    breakdown(
        conn,
        "date(ts/1000,'unixepoch','localtime')",
        "date(ts/1000,'unixepoch','localtime')",
        range,
        "date(ts/1000,'unixepoch','localtime') ASC",
    )
}

/// 用量面板的一屏数据（M3-C）。
///
/// **定义在 repo 层而不是 commands 层**，因为这里承载的是口径正确性而不是 IPC 形状：
/// 五个查询必须落在同一个 range 上。放在命令层就测不到——命令需要 `State`/`AppHandle`，
/// 而底座没有任何测试能构造 AppHandle（M3-B 已查实），于是「趋势只有近 30 天而总量是全部」
/// 这种分叉一旦发生就没有测试会变红，只能靠用户在界面上发现「两张表数对不上」。
/// 下沉到这里，口径就变成可断言的（见 `overview_trend_and_summary_share_one_range`）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Overview {
    pub summary: UsageSummary,
    pub by_model: Vec<BreakdownRow>,
    pub by_caller: Vec<BreakdownRow>,
    pub by_billing: Vec<BreakdownRow>,
    pub trend: Vec<BreakdownRow>,
    /// 流水总条数（**不受 days 过滤影响**）：界面要显示「共 N 条记录，其中近 M 天…」，
    /// 若它也跟着过滤走，用户切时间范围时总数会变，就看不出「历史上一共有多少」。
    pub total_rows: i64,
    /// 回显实际生效的天数：0 = 全部时间；正数 = 夹取后的真实天数
    /// （用户传 9999、后端夹到 365，界面该显示 365 而不是 9999）。
    pub days_applied: i64,
}

/// 一屏用量数据。
///
/// `days`：None / 0 / 负数 = 全部时间；正数 = 近 N 天（上限 `TREND_DAYS_MAX`）。
/// 五个查询共用同一个 range，`days_applied` 与 range 由同一次解析得出——
/// 分两处解析就会分叉（M3-B 的初版正是这么错的：range 走 `from_days`、
/// trend 走 `daily_trend(days.unwrap_or(0))`，后者内部 clamp 把 0 变成 30）。
pub fn overview(conn: &Connection, days: Option<i64>) -> Result<Overview, String> {
    // range 与 days_applied 由同一次解析得出（见 from_days_with_echo 的注释）：
    // 分两处算就会分叉，而分叉的表现是「界面回显的天数与实际查的不是同一段」。
    let (range, days_applied) = Range::from_days_with_echo(days);
    Ok(Overview {
        summary: summary(conn, range).map_err(|e| e.to_string())?,
        by_model: by_model(conn, range).map_err(|e| e.to_string())?,
        by_caller: by_caller(conn, range).map_err(|e| e.to_string())?,
        by_billing: by_billing(conn, range).map_err(|e| e.to_string())?,
        trend: trend_in_range(conn, range).map_err(|e| e.to_string())?,
        total_rows: count(conn).map_err(|e| e.to_string())?,
        days_applied,
    })
}

/// 明细行（界面表格用）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRow {
    pub id: i64,
    pub call_uid: String,
    pub ts: i64,
    pub caller: String,
    pub operation: String,
    pub model: String,
    pub billing: String,
    pub session_id: Option<i64>,
    pub report_id: Option<i64>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub reasoning_tokens: i64,
    pub total_tokens: i64,
    pub is_estimated: bool,
    pub rounds: i64,
    pub duration_ms: i64,
    pub stream_mode: bool,
    pub success: bool,
    pub error: Option<String>,
}

const DETAIL_COLS: &str = "id, call_uid, ts, caller, operation, model, billing, session_id, report_id, \
     input_tokens, output_tokens, cache_read_tokens, reasoning_tokens, total_tokens, \
     is_estimated, rounds, duration_ms, stream_mode, success, error";

fn row_to_usage(r: &rusqlite::Row<'_>) -> rusqlite::Result<UsageRow> {
    Ok(UsageRow {
        id: r.get(0)?,
        call_uid: r.get(1)?,
        ts: r.get(2)?,
        caller: r.get(3)?,
        operation: r.get(4)?,
        model: r.get(5)?,
        billing: r.get(6)?,
        session_id: r.get(7)?,
        report_id: r.get(8)?,
        input_tokens: r.get(9)?,
        output_tokens: r.get(10)?,
        cache_read_tokens: r.get(11)?,
        reasoning_tokens: r.get(12)?,
        total_tokens: r.get(13)?,
        is_estimated: r.get(14)?,
        rounds: r.get(15)?,
        duration_ms: r.get(16)?,
        stream_mode: r.get(17)?,
        success: r.get(18)?,
        error: r.get(19)?,
    })
}

/// 明细查询的过滤条件。空字段 = 不过滤（不是 NULL 判空那套写法）。
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub caller: Option<String>,
    pub operation: Option<String>,
    pub model: Option<String>,
    pub billing: Option<String>,
    pub session_id: Option<i64>,
    pub only_failed: bool,
}

/// 一页明细 + 符合条件的总条数（分页控件要显示「共 N 条」）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetailPage {
    pub rows: Vec<UsageRow>,
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
}

/// 组装 WHERE 子句与绑定值。
///
/// 占位符编号一律按「当前 binds 长度 + 1」现算，不用 base+N 的相对偏移
/// —— M2-A 的 `list()` 就是栽在这里：过滤条件全空时算出 `?2/?3` 而 binds 只有 2 个，
/// rusqlite 直接 `InvalidParameterCount`，把「不带筛选条件列全部」这条最常用的路打断了。
fn build_where(f: &Filter, range: Range) -> (String, Vec<rusqlite::types::Value>) {
    let mut sql = String::from(" WHERE ts >= ?1 AND ts < ?2");
    let mut binds: Vec<rusqlite::types::Value> =
        vec![rusqlite::types::Value::Integer(range.start_ms),
            rusqlite::types::Value::Integer(range.end_ms)];
    let push = |sql: &mut String, binds: &mut Vec<rusqlite::types::Value>, col: &str, v| {
        let idx = binds.len() + 1;
        sql.push_str(&format!(" AND {col} = ?{idx}"));
        binds.push(v);
    };
    if let Some(c) = &f.caller {
        push(&mut sql, &mut binds, "caller", rusqlite::types::Value::Text(c.clone()));
    }
    if let Some(o) = &f.operation {
        push(&mut sql, &mut binds, "operation", rusqlite::types::Value::Text(o.clone()));
    }
    if let Some(m) = &f.model {
        push(&mut sql, &mut binds, "model", rusqlite::types::Value::Text(m.clone()));
    }
    if let Some(b) = &f.billing {
        push(&mut sql, &mut binds, "billing", rusqlite::types::Value::Text(b.clone()));
    }
    if let Some(s) = f.session_id {
        push(&mut sql, &mut binds, "session_id", rusqlite::types::Value::Integer(s));
    }
    if f.only_failed {
        // 固定值不进 binds：它是布尔判据而不是用户输入，写死在 SQL 里更清楚
        sql.push_str(" AND success = 0");
    }
    (sql, binds)
}

pub fn detail(
    conn: &Connection,
    f: &Filter,
    range: Range,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<DetailPage> {
    let (where_sql, binds) = build_where(f, range);
    let total: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM token_usage{where_sql}"),
        bind_refs(&binds).as_slice(),
        |r| r.get(0),
    )?;

    let lim = clamp_limit(limit);
    let off = clamp_offset(offset);
    let mut final_binds = binds;
    let lim_idx = final_binds.len() + 1;
    let off_idx = final_binds.len() + 2;
    final_binds.push(rusqlite::types::Value::Integer(lim));
    final_binds.push(rusqlite::types::Value::Integer(off));

    let sql = format!(
        "SELECT {DETAIL_COLS} FROM token_usage{where_sql} \
         ORDER BY ts DESC, id DESC LIMIT ?{lim_idx} OFFSET ?{off_idx}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(bind_refs(&final_binds).as_slice(), row_to_usage)?
        .collect::<Result<Vec<_>>>()?;
    Ok(DetailPage { rows, total, limit: lim, offset: off })
}

fn bind_refs(binds: &[rusqlite::types::Value]) -> Vec<&dyn rusqlite::ToSql> {
    binds.iter().map(|v| v as &dyn rusqlite::ToSql).collect()
}

/// 流水总条数（界面「共 N 条记录」与 prune 前后的对照）。
pub fn count(conn: &Connection) -> Result<i64> {
    conn.query_row("SELECT COUNT(*) FROM token_usage", [], |r| r.get(0))
        .or_else(|_| Ok(0))
}

/// 删除 `end_ms` 之前的流水，返回实删条数。
///
/// 返回实删数而不是「已清理」：用户点清理时要知道清掉了多少，
/// 与 M1 的 `clear_all`、M2 的版本恢复同一口径。
pub fn prune(conn: &Connection, end_ms: i64) -> Result<i64> {
    let n = conn.execute("DELETE FROM token_usage WHERE ts < ?1", params![end_ms])?;
    Ok(n as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        crate::db::init_in_memory().unwrap()
    }

    fn usage(input: i64, output: i64, cache: i64, reasoning: i64) -> ChatUsage {
        ChatUsage { input, output, cache_read: cache, reasoning }
    }

    fn rec(caller: &'static str, op: &'static str, model: &str) -> UsageRecord {
        UsageRecord {
            caller,
            operation: op,
            model: model.to_string(),
            platform: false,
            session_id: None,
            report_id: None,
            usage: usage(0, 0, 0, 0),
            is_estimated: false,
            rounds: 1,
            duration_ms: 100,
            stream_mode: true,
            success: true,
            error: None,
        }
    }

    // ---------------------------------------------------------------- 估算

    /// 公式逐项核算，不凭直觉写期望值（M2-A 在此连错 3 次）。
    #[test]
    fn estimate_tokens_follows_cjk_and_ascii_rates() {
        // 期望值一律先数清字符串里有几个字，再套公式（本项目在这一点上已错过 5 次）。
        // 纯中文 14 字：14/1.5 = 9.333 → 9
        assert_eq!(estimate_tokens("一二三四五六七八九十甲乙丙丁"), 9);
        // 纯英文 20 字符：20/4 = 5
        assert_eq!(estimate_tokens("abcdefghijklmnopqrst"), 5);
        // 混合 5 中文 + 8 英文：5/1.5 + 8/4 = 3.333 + 2 = 5.333 → 5
        assert_eq!(estimate_tokens("中文三个字abcdefgh"), 5);
        // 四舍五入：1 中文 + 1 英文 = 0.6667 + 0.25 = 0.9167 → 1
        assert_eq!(estimate_tokens("中a"), 1);
        // 空串返回 0（与 Oracle 的 max(1) 是刻意差异，见函数注释）
        assert_eq!(estimate_tokens(""), 0);
    }

    /// 扩展 A 区的字要算进 CJK（复用 relevance::is_cjk 的直接好处）。
    #[test]
    fn estimate_tokens_counts_cjk_ext_a_as_cjk() {
        // 㐀 = U+3400，落在 0x3400..=0x4dbf
        assert_eq!(estimate_tokens("㐀"), 1); // 1/1.5 = 0.667 → 1
        assert_eq!(estimate_tokens("㐀㐁㐂㐃"), 3); // 4/1.5 = 2.667 → 3
    }

    // ---------------------------------------------------------------- 写入

    #[test]
    fn record_writes_one_row_with_billing_and_totals() {
        let c = conn();
        let mut r = rec(CALLER_CHAT, OP_CHAT, "qwen-plus");
        r.usage = usage(100, 40, 25, 12);
        r.platform = true;
        record(&c, &r);

        let page = detail(&c, &Filter::default(), Range::ALL, None, None).unwrap();
        assert_eq!(page.rows.len(), 1);
        let row = &page.rows[0];
        assert_eq!(row.billing, "platform");
        assert_eq!(row.caller, "chat-service");
        assert_eq!(row.operation, "chat");
        // 口径纪律：total = input + output，缓存与推理是子集、不参与求和
        assert_eq!(row.total_tokens, 140);
        assert_eq!(row.cache_read_tokens, 25);
        assert_eq!(row.reasoning_tokens, 12);
        assert!(!row.is_estimated);
        assert!(row.success);
        assert!(row.stream_mode);
        assert_eq!(row.error, None);
        assert!(!row.call_uid.is_empty());
    }

    /// byok / platform 的字面量只由 platform 布尔决定，调用方不填字符串。
    #[test]
    fn billing_derives_from_platform_flag_only() {
        let c = conn();
        let mut byok = rec(CALLER_CHAT, OP_CHAT, "m");
        byok.platform = false;
        let mut plat = rec(CALLER_CHAT, OP_CHAT, "m");
        plat.platform = true;
        record(&c, &byok);
        record(&c, &plat);
        let rows = detail(&c, &Filter::default(), Range::ALL, None, None).unwrap().rows;
        let mut billings: Vec<&str> = rows.iter().map(|r| r.billing.as_str()).collect();
        billings.sort_unstable();
        assert_eq!(billings, vec!["byok", "platform"]);
    }

    /// 负数与 rounds=0 这类脏输入夹取到合法值，而不是原样落库。
    #[test]
    fn record_clamps_dirty_values() {
        let c = conn();
        let mut r = rec(CALLER_CHAT, OP_CHAT, "m");
        r.usage = usage(-5, -9, -1, -1);
        r.rounds = 0;
        r.duration_ms = -100;
        record(&c, &r);
        let row = &detail(&c, &Filter::default(), Range::ALL, None, None).unwrap().rows[0];
        assert_eq!(row.input_tokens, 0);
        assert_eq!(row.output_tokens, 0);
        assert_eq!(row.total_tokens, 0);
        assert_eq!(row.cache_read_tokens, 0);
        assert_eq!(row.reasoning_tokens, 0);
        assert_eq!(row.rounds, 1);
        assert_eq!(row.duration_ms, 0);
    }

    /// 超长错误文本按**字符**截断：按字节截会在多字节中间 panic。
    #[test]
    fn error_is_truncated_by_chars_not_bytes() {
        let c = conn();
        let mut r = rec(CALLER_CHAT, OP_CHAT, "m");
        r.success = false;
        r.error = Some("错".repeat(600)); // 600 个汉字 = 1800 字节
        record(&c, &r);
        let row = &detail(&c, &Filter::default(), Range::ALL, None, None).unwrap().rows[0];
        let err = row.error.as_deref().expect("失败行该有错误文本");
        assert_eq!(err.chars().count(), ERROR_CAP_CHARS);
        assert!(err.is_char_boundary(err.len())); // 没切在多字节中间
    }

    /// 打点失败不影响调用方：约束 CHECK 拒绝的写入只记 warn，不 panic、不返回 Err。
    #[test]
    fn record_never_panics_on_constraint_violation() {
        let c = conn();
        // 直接绕过 record() 插一条非法 billing，验证表约束真的在挡；
        // 再走 record 写合法行，确认前一次的失败没有污染连接状态。
        let bad = c.execute(
            "INSERT INTO token_usage (call_uid, ts, caller, operation, model, billing) \
             VALUES ('x', 1, 'a', 'b', 'm', 'managed')",
            [],
        );
        assert!(bad.is_err(), "CHECK 该拒掉 Oracle 的 'managed' 写法");
        record(&c, &rec(CALLER_CHAT, OP_CHAT, "m"));
        assert_eq!(count(&c).unwrap(), 1);
    }

    // ---------------------------------------------------------------- 聚合

    fn seed(c: &Connection) {
        let mut a = rec(CALLER_CHAT, OP_CHAT, "qwen-plus");
        a.usage = usage(100, 40, 25, 12);
        a.platform = true;
        a.session_id = Some(7);
        record(c, &a);

        let mut b = rec(CALLER_REPORT, OP_SECTION, "qwen-flash");
        b.usage = usage(200, 80, 0, 0);
        b.is_estimated = true;
        b.report_id = Some(3);
        b.rounds = 2;
        record(c, &b);

        let mut f = rec(CALLER_EMBEDDING, OP_EMBED, "qwen3-embedding:0.6b");
        f.usage = usage(50, 0, 0, 0);
        f.stream_mode = false;
        f.success = false;
        f.error = Some("上游 500".into());
        record(c, &f);
    }

    #[test]
    fn summary_aggregates_tokens_and_estimated_and_failed_counts() {
        let c = conn();
        seed(&c);
        let s = summary(&c, Range::ALL).unwrap();
        assert_eq!(s.calls, 3);
        assert_eq!(s.input_tokens, 350);
        assert_eq!(s.output_tokens, 120);
        assert_eq!(s.cache_read_tokens, 25);
        assert_eq!(s.reasoning_tokens, 12);
        // 140 + 280 + 50
        assert_eq!(s.total_tokens, 470);
        // 只有 b 是估算行，它的 total = 280
        assert_eq!(s.estimated_tokens, 280);
        assert_eq!(s.estimated_calls, 1);
        assert_eq!(s.failed_calls, 1);
    }

    #[test]
    fn summary_on_empty_table_is_zeroed_not_error() {
        let c = conn();
        let s = summary(&c, Range::ALL).unwrap();
        assert_eq!(s.calls, 0);
        assert_eq!(s.total_tokens, 0);
    }

    /// 排序必须按**分组求和**而不是组内任意一行。
    ///
    /// 这条是 BREAKDOWN_COLS 注释里那个静默缺陷的专属防线：`ORDER BY total_tokens`
    /// （原始列名）在「每组一行」时与 `SUM(total_tokens)` 恰好等值，所以
    /// 下面那个 byModel / byCaller 的常规断言全都测不出来。只有构造**同组多行、
    /// 且单行最大值与求和排序结论相反**的数据，错误才会暴露：
    /// 模型 A 两行各 100（求和 200），模型 B 一行 150（求和 150）。
    /// 按分组求和 A 在前；按 SQLite 取的「组内任意一行」则 B(150) > A(100)，
    /// **顺序直接反过来**。
    #[test]
    fn breakdown_orders_by_group_sum_not_by_single_row() {
        let c = conn();
        // 模型 A：两行各 100 → 求和 200
        for _ in 0..2 {
            let mut r = rec(CALLER_CHAT, OP_CHAT, "model-a");
            r.usage = usage(100, 0, 0, 0);
            record(&c, &r);
        }
        // 模型 B：一行 150 → 求和 150，但**单行值比 A 的每一行都大**
        let mut b = rec(CALLER_CHAT, OP_CHAT, "model-b");
        b.usage = usage(150, 0, 0, 0);
        record(&c, &b);

        let rows = by_model(&c, Range::ALL).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].key, "model-a", "该按分组求和 200 排第一，不是按单行 150");
        assert_eq!(rows[0].total_tokens, 200);
        assert_eq!(rows[1].key, "model-b");
        assert_eq!(rows[1].total_tokens, 150);

        // billing 同理：byok 两行求和胜过 platform 一行
        let mut p = rec(CALLER_CHAT, OP_CHAT, "model-c");
        p.platform = true;
        p.usage = usage(250, 0, 0, 0);
        record(&c, &p);
        let by_bill = by_billing(&c, Range::ALL).unwrap();
        assert_eq!(by_bill.len(), 2);
        // byok = 200 + 150 = 350 > platform 250
        assert_eq!(by_bill[0].key, "byok");
        assert_eq!(by_bill[0].total_tokens, 350);
        assert_eq!(by_bill[1].key, "platform");
        assert_eq!(by_bill[1].total_tokens, 250);
    }

    #[test]
    fn breakdown_groups_by_model_caller_and_billing() {
        let c = conn();
        seed(&c);
        let by_model = by_model(&c, Range::ALL).unwrap();
        assert_eq!(by_model.len(), 3);
        // 总量降序：qwen-flash 280 > qwen-plus 140 > embedding 50
        assert_eq!(by_model[0].key, "qwen-flash");
        assert_eq!(by_model[0].total_tokens, 280);
        assert_eq!(by_model[1].key, "qwen-plus");
        assert_eq!(by_model[2].key, "qwen3-embedding:0.6b");
        assert_eq!(by_model[2].failed_calls, 1);

        let by_caller = by_caller(&c, Range::ALL).unwrap();
        assert_eq!(by_caller.len(), 3);
        assert_eq!(by_caller[0].key, "report-ai");

        let by_billing = by_billing(&c, Range::ALL).unwrap();
        assert_eq!(by_billing.len(), 2);
        // byok 280+50=330 > platform 140
        assert_eq!(by_billing[0].key, "byok");
        assert_eq!(by_billing[0].total_tokens, 330);
        assert_eq!(by_billing[1].key, "platform");
    }

    /// 趋势与聚合必须落在**同一个 range** 上。
    ///
    /// 这条守的是命令层刚修掉的口径分叉：overview 里 days=None 表示「全部时间」，
    /// 若把 days 原样丢给 daily_trend，它内部的 clamp_days 会把 0 变成
    /// TREND_DAYS_DEFAULT=30 —— 于是总量是全部时间、趋势图只有近 30 天，
    /// 用户对着两张表会发现数对不上，而看起来像「统计有 bug」。
    #[test]
    fn trend_in_range_covers_what_summary_covers() {
        let c = conn();
        // 一条很久以前的、一条刚才的：两者相距远超 30 天
        let now = chrono::Utc::now().timestamp_millis();
        c.execute(
            "INSERT INTO token_usage (call_uid, ts, caller, operation, model, total_tokens) \
             VALUES ('far', ?1, 'chat-service', 'chat', 'm', 700)",
            rusqlite::params![now - 200 * 86400_000],
        )
        .unwrap();
        let mut r = rec(CALLER_CHAT, OP_CHAT, "m");
        r.usage = usage(100, 0, 0, 0);
        record(&c, &r);

        // 全部时间：summary 与 trend 都该看到两条、总量一致
        let s_all = summary(&c, Range::ALL).unwrap();
        let t_all = trend_in_range(&c, Range::ALL).unwrap();
        assert_eq!(s_all.calls, 2);
        assert_eq!(t_all.iter().map(|row| row.calls).sum::<i64>(), s_all.calls,
            "趋势的条数和必须等于总量，否则两张表对不上");
        assert_eq!(t_all.iter().map(|row| row.total_tokens).sum::<i64>(), s_all.total_tokens);
        assert_eq!(t_all.len(), 2, "跨 200 天该有两个日期桶");

        // 近 30 天：trend_in_range 用同一个窄 range 时也只看到近的
        let narrow = Range::last_days(30);
        let s_n = summary(&c, narrow).unwrap();
        let t_n = trend_in_range(&c, narrow).unwrap();
        assert_eq!(s_n.calls, 1, "200 天前那条不该进近 30 天");
        assert_eq!(t_n.iter().map(|row| row.calls).sum::<i64>(), s_n.calls);
        assert_eq!(t_n.len(), 1);

        // clamp 语义本身要断言：last_days(0) 经 clamp_days 变成默认 30 天，
        // 只覆盖近段。这正是「全部时间」不能走 days 入口的原因
        //（初版的 daily_trend(days) 就是这个形状，已从 API 上删掉，不让它有机会被误用）。
        let (r_clamped, applied) = Range::from_days_with_echo(Some(0));
        assert_eq!(applied, 0, "0 是「全部」的编码，不该被当成 0 天");
        assert!(matches!(r_clamped, Range { start_ms: i64::MIN, .. }), "0 必须解析成 ALL");
        let t_clamped = trend_in_range(&c, Range::last_days(0)).unwrap();
        assert_eq!(t_clamped.iter().map(|row| row.calls).sum::<i64>(), 1,
            "last_days(0) 被 clamp 成默认 30 天，只覆盖近段——所以「全部」必须走 from_days");
    }

    /// **overview 的五个查询必须同区间**——这条是 M3-B 那个口径分叉的专属防线。
    ///
    /// 为什么必须测 overview 而不是测命令层：命令需要 `State`/`AppHandle`，
    /// 而底座没有任何测试能构造 AppHandle（M3-B 已查实），所以口径正确性
    /// 只能靠 repo 层承载。若 overview 只是「命令层顺手调五个函数」，
    /// 那么「days=None 时趋势被 clamp 成 30 天而总量是全部」这种分叉
    /// **没有任何测试会变红**，只能等用户在界面上发现「两张表数对不上」。
    #[test]
    fn overview_trend_and_summary_share_one_range() {
        let c = conn();
        let now = chrono::Utc::now().timestamp_millis();
        // 一条 200 天前的、一条刚才的：跨度远超 TREND_DAYS_DEFAULT=30
        c.execute(
            "INSERT INTO token_usage (call_uid, ts, caller, operation, model, total_tokens, billing) \
             VALUES ('far', ?1, 'chat-service', 'chat', 'old-model', 700, 'byok')",
            rusqlite::params![now - 200 * 86400_000],
        )
        .unwrap();
        let mut r = rec(CALLER_CHAT, OP_CHAT, "qwen-plus");
        r.usage = usage(100, 0, 0, 0);
        r.platform = true;
        record(&c, &r);

        // 1) days=None：全部时间。趋势的和必须等于总量
        let ov = overview(&c, None).unwrap();
        assert_eq!(ov.days_applied, 0, "None 回显 0 = 全部");
        assert_eq!(ov.summary.calls, 2);
        assert_eq!(ov.total_rows, 2, "total_rows 不受过滤影响");
        let trend_calls: i64 = ov.trend.iter().map(|x| x.calls).sum();
        let trend_tokens: i64 = ov.trend.iter().map(|x| x.total_tokens).sum();
        assert_eq!(trend_calls, ov.summary.calls,
            "趋势条数和 ≠ 总量 → 两者区间不一致（M3-B 犯过的那个错）");
        assert_eq!(trend_tokens, ov.summary.total_tokens, "趋势 token 和 ≠ 总量 token");
        assert_eq!(ov.trend.len(), 2, "跨 200 天该有两个日期桶");

        // 2) 三个分布的和也必须等于总量（同一个 range 的另一面）
        assert_eq!(ov.by_model.iter().map(|x| x.calls).sum::<i64>(), ov.summary.calls);
        assert_eq!(ov.by_caller.iter().map(|x| x.calls).sum::<i64>(), ov.summary.calls);
        assert_eq!(ov.by_billing.iter().map(|x| x.calls).sum::<i64>(), ov.summary.calls);
        assert_eq!(ov.by_billing.iter().map(|x| x.total_tokens).sum::<i64>(), ov.summary.total_tokens);
        // billing 分布要有两个组（platform 与 byok 各一条）
        assert_eq!(ov.by_billing.len(), 2);

        // 3) days=30：窄区间。趋势与聚合同时变窄，仍然互等
        let ov30 = overview(&c, Some(30)).unwrap();
        assert_eq!(ov30.days_applied, 30);
        assert_eq!(ov30.summary.calls, 1, "200 天前那条不该进近 30 天");
        assert_eq!(ov30.trend.iter().map(|x| x.calls).sum::<i64>(), ov30.summary.calls,
            "窄区间下趋势与总量也必须互等");
        assert_eq!(ov30.total_rows, 2, "total_rows 不随 days 过滤变化——\
            否则用户切时间范围时「共 N 条」会跟着变，看不出历史总量");

        // 4) 超过上限要夹取并如实回显（界面显示 365 而不是 9999）
        let ov_big = overview(&c, Some(9999)).unwrap();
        assert_eq!(ov_big.days_applied, TREND_DAYS_MAX, "回显夹取后的真实天数");
        assert_eq!(ov_big.summary.calls, 2, "365 天覆盖两条");
    }

    /// 时间过滤是半开区间：ts == end 不算进来。
    #[test]
    fn range_is_half_open() {
        let c = conn();
        let now = chrono::Utc::now().timestamp_millis();
        let mut r = rec(CALLER_CHAT, OP_CHAT, "m");
        r.usage = usage(10, 10, 0, 0);
        record(&c, &r);
        // 刚写入的行 ts ≈ now：包含 now+1 的区间该能查到，右界为 now 的区间查不到
        let in_range = summary(&c, Range::between(now - 1000, now + 1000)).unwrap();
        assert_eq!(in_range.calls, 1);
        let out_range = summary(&c, Range::between(now - 2000, now)).unwrap();
        assert_eq!(out_range.calls, 0, "ts == end 不该计入（半开区间）");
    }

    /// `last_days` 的边界与趋势的分组必须是**同一套本地时区口径**。
    ///
    /// 这条断言的价值在于它同时踩到两侧：区间由 `Range::from_days` 算（本地日历日 00:00
    /// 到次日 00:00），分组由 SQL 的 `date(ts/1000,'unixepoch','localtime')` 算。
    /// 两侧若时区不一致，表现是「首尾两天的条长莫名减半」或「今天的记录掉进昨天那个桶」，
    /// 而这两种都不会报错，只让图表看起来怪。
    #[test]
    fn trend_buckets_today_into_local_date() {
        let c = conn();
        let mut r = rec(CALLER_CHAT, OP_CHAT, "m");
        r.usage = usage(5, 5, 0, 0);
        record(&c, &r);
        // 走 overview（生产唯一入口）而不是已删掉的 daily_trend(days)
        let ov = overview(&c, Some(7)).unwrap();
        assert_eq!(ov.trend.len(), 1);
        let today = chrono::Local::now().date_naive().to_string();
        assert_eq!(ov.trend[0].key, today, "日界线该按本地时区，不是 UTC");
        assert_eq!(ov.trend[0].total_tokens, 10);
        assert_eq!(ov.days_applied, 7, "回显的是请求的口径");

        // 反面断言：UTC 口径下的「今天」在本地时区跨日界时会落到别的桶。
        // 这里只验我们的 key **不是** UTC 日期——若两者恰好相同（本地就是 UTC 时区）
        // 就没有区分力，所以先判断再断言，避免写出一条永远为真的假断言。
        let utc_today = chrono::Utc::now().date_naive().to_string();
        if utc_today != today {
            assert_ne!(ov.trend[0].key, utc_today, "分组用的是 localtime 不是 unixepoch 裸日期");
        } else {
            println!("提示：本机时区与 UTC 同日（{today}），UTC 反面断言本轮无区分力");
        }
    }

    #[test]
    fn clamp_days_and_limit_match_oracle_bounds() {
        assert_eq!(clamp_days(0), TREND_DAYS_DEFAULT);
        assert_eq!(clamp_days(-5), TREND_DAYS_DEFAULT);
        assert_eq!(clamp_days(1), 1);
        assert_eq!(clamp_days(1000), TREND_DAYS_MAX);
        assert_eq!(clamp_limit(None), DETAIL_LIMIT_DEFAULT);
        assert_eq!(clamp_limit(Some(0)), DETAIL_LIMIT_DEFAULT);
        assert_eq!(clamp_limit(Some(-3)), DETAIL_LIMIT_DEFAULT);
        assert_eq!(clamp_limit(Some(500)), DETAIL_LIMIT_MAX);
        assert_eq!(clamp_limit(Some(9999)), DETAIL_LIMIT_MAX);
        assert_eq!(clamp_offset(None), 0);
        assert_eq!(clamp_offset(Some(-9)), 0);
    }

    // ---------------------------------------------------------------- 明细

    /// 过滤条件全空时也必须能查（M2-A 的 `list()` 就是栽在这一条）。
    #[test]
    fn detail_works_with_no_filters_at_all() {
        let c = conn();
        seed(&c);
        let page = detail(&c, &Filter::default(), Range::ALL, None, None).unwrap();
        assert_eq!(page.rows.len(), 3);
        assert_eq!(page.total, 3);
        assert_eq!(page.limit, DETAIL_LIMIT_DEFAULT);
        assert_eq!(page.offset, 0);
    }

    #[test]
    fn detail_filters_combine_correctly() {
        let c = conn();
        seed(&c);
        // 单条件
        let only_failed = detail(
            &c,
            &Filter { only_failed: true, ..Default::default() },
            Range::ALL,
            None,
            None,
        )
        .unwrap();
        assert_eq!(only_failed.rows.len(), 1);
        assert_eq!(only_failed.rows[0].caller, "embedding");
        assert_eq!(only_failed.total, 1, "total 该跟着过滤条件走");

        // session 归因
        let by_sess = detail(
            &c,
            &Filter { session_id: Some(7), ..Default::default() },
            Range::ALL,
            None,
            None,
        )
        .unwrap();
        assert_eq!(by_sess.rows.len(), 1);
        assert_eq!(by_sess.rows[0].report_id, None);

        // 两个条件同时生效（占位符编号不能撞）
        let both = detail(
            &c,
            &Filter {
                caller: Some(CALLER_REPORT.to_string()),
                operation: Some(OP_SECTION.to_string()),
                ..Default::default()
            },
            Range::ALL,
            None,
            None,
        )
        .unwrap();
        assert_eq!(both.rows.len(), 1);
        assert_eq!(both.rows[0].rounds, 2);

        // 互斥条件 → 空结果而不是报错
        let none = detail(
            &c,
            &Filter {
                billing: Some("platform".into()),
                caller: Some(CALLER_EMBEDDING.to_string()),
                ..Default::default()
            },
            Range::ALL,
            None,
            None,
        )
        .unwrap();
        assert_eq!(none.rows.len(), 0);
        assert_eq!(none.total, 0);
    }

    #[test]
    fn detail_paginates_and_orders_newest_first() {
        let c = conn();
        for i in 0..5 {
            let mut r = rec(CALLER_CHAT, OP_CHAT, "m");
            r.usage = usage(10 + i, 0, 0, 0);
            record(&c, &r);
        }
        let p0 = detail(&c, &Filter::default(), Range::ALL, Some(2), Some(0)).unwrap();
        assert_eq!(p0.rows.len(), 2);
        assert_eq!(p0.total, 5);
        assert_eq!(p0.rows[0].input_tokens, 14, "最新的在前");
        assert_eq!(p0.rows[1].input_tokens, 13);

        let p2 = detail(&c, &Filter::default(), Range::ALL, Some(2), Some(4)).unwrap();
        assert_eq!(p2.rows.len(), 1);
        assert_eq!(p2.rows[0].input_tokens, 10);

        // 越界 offset 返回空页，不报错
        let over = detail(&c, &Filter::default(), Range::ALL, Some(2), Some(99)).unwrap();
        assert_eq!(over.rows.len(), 0);
        assert_eq!(over.total, 5, "total 不受分页影响");
    }

    // ---------------------------------------------------------------- 清理

    #[test]
    fn prune_deletes_only_older_rows_and_reports_count() {
        let c = conn();
        let now = chrono::Utc::now().timestamp_millis();
        // 一条很久以前的、一条刚才的
        c.execute(
            "INSERT INTO token_usage (call_uid, ts, caller, operation, model, total_tokens) \
             VALUES ('old', ?1, 'chat-service', 'chat', 'm', 100)",
            params![now - 100 * 86400_000],
        )
        .unwrap();
        let mut r = rec(CALLER_CHAT, OP_CHAT, "m");
        r.usage = usage(10, 10, 0, 0);
        record(&c, &r);

        let deleted = prune(&c, now - 30 * 86400_000).unwrap();
        assert_eq!(deleted, 1, "返回实删条数");
        assert_eq!(count(&c).unwrap(), 1);
        let rows = detail(&c, &Filter::default(), Range::ALL, None, None).unwrap().rows;
        // 活下来的必须是刚写的那条（call_uid 由 record 生成 ULID），不是 'old'
        assert_eq!(rows.len(), 1);
        assert_ne!(rows[0].call_uid, "old", "超期行该被删掉");
        assert_eq!(rows[0].total_tokens, 20, "留下的该是刚写的那条");

        // 再清一次没有可删的：返回 0 而不是报错
        assert_eq!(prune(&c, now - 30 * 86400_000).unwrap(), 0);
        assert_eq!(count(&c).unwrap(), 1);
    }

    /// 表迁移真的建出了表与索引（Oracle 的教训：代码在读写一张没建的表）。
    #[test]
    fn migration_creates_table_and_indexes() {
        let c = conn();
        let tables: Vec<String> = c
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name='token_usage'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(tables, vec!["token_usage".to_string()]);
        let idx: Vec<String> = c
            .prepare(
                "SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='token_usage' \
                 ORDER BY name",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        // 只断言我显式建的 4 个：UNIQUE 还会额外生成 sqlite_autoindex_token_usage_1，
        // 拿全等比较会把列表的实际形状钉在「不含自动索引」上，而它必然存在（下面单独验）。
        let mine: Vec<&str> = idx.iter().filter(|n| n.starts_with("idx_")).map(String::as_str).collect();
        assert_eq!(
            mine,
            vec![
                "idx_token_usage_caller",
                "idx_token_usage_model",
                "idx_token_usage_session",
                "idx_token_usage_ts",
            ]
        );
        // 列属性按**名字**取而不是按位置索引：PRAGMA table_info 的列序是
        // cid/name/type/notnull/dflt_value/pk，靠数下标写断言正是 M1-G 记过的那类错
        // （双层查询列数会变，索引必须对着实际 SELECT 数）。
        struct ColInfo {
            name: String,
            notnull: i64,
            dflt: Option<String>,
        }
        let cols: Vec<ColInfo> = c
            .prepare("PRAGMA table_info(token_usage)")
            .unwrap()
            .query_map([], |r| {
                Ok(ColInfo { name: r.get(1)?, notnull: r.get(3)?, dflt: r.get(4)? })
            })
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        let find = |n: &str| cols.iter().find(|c| c.name == n).unwrap_or_else(|| panic!("该有列 {n}"));
        let total = find("total_tokens");
        assert_eq!(total.notnull, 1, "total_tokens 是 NOT NULL");
        assert_eq!(total.dflt.as_deref(), Some("0"), "DEFAULT 0（文本形状）");
        // error 列刻意可空：成功行不写错误文本
        assert_eq!(find("error").notnull, 0, "error 允许 NULL");
        assert_eq!(find("error").dflt, None, "error 无默认值");
        // session_id / report_id 可空（NULL = 非会话 / 非报告归因）
        assert_eq!(find("session_id").notnull, 0);
        assert_eq!(find("report_id").notnull, 0);
        // billing 有默认值 'byok'
        assert_eq!(find("billing").dflt.as_deref(), Some("'byok'"));
        // call_uid 的 UNIQUE 也在。SQLite 把表内 UNIQUE 约束实现成自动索引
        // sqlite_autoindex_<表>_<n>（sql 为 NULL），没有 sqlite_index 这种表。
        let auto: String = c
            .query_row(
                "SELECT COALESCE(group_concat(name),'') FROM sqlite_master \
                 WHERE type='index' AND tbl_name='token_usage' AND name LIKE 'sqlite_autoindex%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!auto.is_empty(), "call_uid 的 UNIQUE 该生成自动索引，实际: {auto}");

        // 唯一约束真的挡得住重复 call_uid（断言行为而不只是断言元数据）
        c.execute(
            "INSERT INTO token_usage (call_uid, ts, caller, operation, model) \
             VALUES ('dup', 1, 'a', 'b', 'm')",
            [],
        )
        .unwrap();
        let dup = c.execute(
            "INSERT INTO token_usage (call_uid, ts, caller, operation, model) \
             VALUES ('dup', 2, 'a', 'b', 'm')",
            [],
        );
        assert!(dup.is_err(), "重复 call_uid 该被 UNIQUE 拒掉");
    }

    // ---------------------------------------------------------------- 估算判据
    // （复用上面已有的 usage() 助手构造 ChatUsage，不另写一份同签名的）

    // ------------------------------------------------------- 真实端到端（chat）

    /// M3 真实端到端：一次**真实** chat 请求后，用量流水的形状与 `is_estimated` 判定正确。
    ///
    /// 这条测试要回答的是一个**事实问题**，不是逻辑问题：
    /// 本机 Ollama（qwen3.5:4b）到底在 `stream_options.include_usage` 下返回不返回 usage？
    /// 返回 → 生产走真值分支（is_estimated=0）；不返回 → 走估算分支。
    /// 这个答案决定界面那份统计的精度，也决定「估算路径」到底是兜底还是主力路径。
    /// 单测里手工构造的 usage 覆盖不到它——手工向量与手工 usage 永远「构造正确」。
    ///
    /// 复用生产的 `chat::usage_from_json` 解析（已提 pub(crate)），不另写一份：
    /// 测试自己解析一遍的话，验的就不是线上真正吃的那套逻辑。
    #[test]
    #[ignore = "需要本机 Ollama 真实服务"]
    fn real_ollama_chat_usage_row_reflects_true_or_estimated_usage() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let c = crate::db::init_in_memory().unwrap();

        let prompt = "用一句话说明什么是向量数据库。";
        let body = serde_json::json!({
            "model": "qwen3.5:4b",
            "messages": [{"role": "user", "content": prompt}],
            "stream": true,
            // 与底座 stream_chat 一致：让兼容后端在最后一个 chunk 带 usage
            "stream_options": {"include_usage": true},
        });
        let started = std::time::Instant::now();
        let resp = rt
            .block_on(
                reqwest::Client::new()
                    .post("http://127.0.0.1:11434/v1/chat/completions")
                    .json(&body)
                    .send(),
            )
            .expect("本地服务应响应");
        let sse = rt.block_on(resp.text()).expect("应读到 SSE 文本");
        let dur = started.elapsed().as_millis() as i64;

        // 从 SSE 里取 usage 帧与累积正文（只取形状，不做完整 SSE 解析）
        let mut usage_json: Option<serde_json::Value> = None;
        let mut content = String::new();
        for line in sse.lines() {
            let Some(data) = line.trim().strip_prefix("data:") else { continue };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(data.trim()) else { continue };
            if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
                usage_json = Some(u.clone());
            }
            if let Some(delta) = v["choices"][0]["delta"]["content"].as_str() {
                content.push_str(delta);
            }
        }
        // 先取出「上游有没有给 usage」这个判据，再解析：
        // unwrap_or_default() 会消费 Option，而下面还要按它分两条断言路径。
        let got_usage = usage_json.as_ref().is_some_and(|u| !u.is_null());
        let usage = crate::chat::usage_from_json(usage_json.as_ref().unwrap_or(&serde_json::Value::Null));
        println!(
            "真实 chat：usage帧={} input={} output={} cache={} reasoning={} 正文长={}字 耗时={}ms",
            got_usage,
            usage.input,
            usage.output,
            usage.cache_read,
            usage.reasoning,
            content.chars().count(),
            dur
        );
        assert!(!content.trim().is_empty(), "真实模型该有正文输出");

        // 走生产的判据函数，再落库——与 commands.rs 的打点口径完全一致
        let (u_final, is_est) = usage_or_estimate(usage, &content, prompt);
        record(
            &c,
            &UsageRecord {
                caller: CALLER_CHAT,
                operation: OP_CHAT,
                model: "qwen3.5:4b".to_string(),
                platform: false,
                session_id: Some(1),
                report_id: None,
                usage: u_final,
                is_estimated: is_est,
                rounds: 1,
                duration_ms: dur,
                stream_mode: true,
                success: true,
                error: None,
            },
        );

        let s = summary(&c, Range::ALL).unwrap();
        assert_eq!(s.calls, 1);
        assert_eq!(s.failed_calls, 0);
        assert!(s.total_tokens > 0, "真实请求的用量不该是 0");

        if got_usage && usage.output > 0 {
            // 真值分支：上游给了 usage，不该标估算，且缓存/推理维度要存活
            assert!(!is_estimated_of(&s), "上游给了 usage 就必须是真值行");
            assert_eq!(s.input_tokens, usage.input, "真值不能被估算覆盖");
            assert_eq!(s.output_tokens, usage.output);
            println!("✅ Ollama 支持 include_usage —— 生产走真值分支");
        } else {
            // 估算分支：上游没给（或给了 0 output 而有正文），必须标估算
            assert!(is_estimated_of(&s), "上游没给 usage 就必须标估算，否则统计精度是假的");
            assert_eq!(s.estimated_calls, 1);
            assert_eq!(s.cache_read_tokens, 0, "估算路径不编造缓存维度");
            assert_eq!(s.reasoning_tokens, 0, "估算路径不编造推理维度");
            println!("⚠️ Ollama 未返回可用 usage —— 生产走估算分支（is_estimated=1）");
        }

        // 归因字段在真实路径上也对
        let rows = detail(&c, &Filter::default(), Range::ALL, None, None).unwrap().rows;
        assert_eq!(rows[0].caller, "chat-service");
        assert_eq!(rows[0].operation, "chat");
        assert_eq!(rows[0].model, "qwen3.5:4b");
        assert_eq!(rows[0].session_id, Some(1), "对话归因到会话");
        assert_eq!(rows[0].billing, "byok");
        assert!(rows[0].duration_ms > 0);
    }

    /// 从 summary 反推这一行是不是估算行（summary 只暴露聚合数，不暴露单行标记）。
    fn is_estimated_of(s: &UsageSummary) -> bool {
        s.estimated_calls > 0
    }

    /// `from_days` 的「全部时间」语义：None / 0 / 负数都必须是 ALL，不是「0 天」。
    ///
    /// 这条断言守的是一个真实的产品故障形态：界面上「全部」是个独立选项，
    /// 若后端把 0 当「0 天」，用户选「全部」就永远看到空表——
    /// 而「没有用量」与「查询条件错了」在界面上无法区分。
    #[test]
    fn from_days_treats_zero_and_negative_as_all_time() {
        assert!(matches!(Range::from_days(None), Range { start_ms: i64::MIN, end_ms: i64::MAX }));
        assert!(matches!(Range::from_days(Some(0)), Range { start_ms: i64::MIN, end_ms: i64::MAX }),
            "0 该是「全部」而不是「0 天」");
        assert!(matches!(Range::from_days(Some(-5)), Range { start_ms: i64::MIN, end_ms: i64::MAX }),
            "脏输入负数按全部处理，不报错");
        // 正数才走 last_days：区间是有限的、且 end > start
        let r = Range::from_days(Some(7));
        assert!(r.start_ms > i64::MIN, "7 天该有真实起点");
        assert!(r.end_ms > r.start_ms);
        // 与 last_days 同口径（夹取上限也一致）
        let big = Range::from_days(Some(9999));
        assert_eq!(big.start_ms, Range::last_days(TREND_DAYS_MAX).start_ms,
            "超过上限的天数按上限夹取，与 last_days 同一口径");
    }

    /// 上游给了 usage → 原样返回、不标估算。
    #[test]
    fn real_usage_passes_through_unmarked() {
        let u = usage(100, 40, 25, 12);
        let (out, est) = usage_or_estimate(u, "任意正文", "任意提示");
        assert!(!est);
        assert_eq!((out.input, out.output, out.cache_read, out.reasoning), (100, 40, 25, 12));
        // 缓存与推理维度必须存活（估算路径会把它们清零，真值路径不该）
        assert_eq!(out.cache_read, 25);
        assert_eq!(out.reasoning, 12);
    }

    /// 有正文却 output==0 → 只能是上游没给 usage，标估算。
    #[test]
    fn missing_usage_is_estimated_and_marked() {
        // 参数顺序：(usage, 正文输出, 提示文本)
        let (out, est) = usage_or_estimate(usage(0, 0, 0, 0), "一二三四五六七八九十", "abcdefghij");
        assert!(est, "有正文而 output=0 只能是上游没返回 usage");
        // 提示 10 英文字符 / 4 = 2.5 → 3（input）；正文 10 中文 / 1.5 = 6.67 → 7（output）
        assert_eq!(out.input, 3, "input 来自提示文本");
        assert_eq!(out.output, 7, "output 来自正文");
        // 估算路径不编造缓存/推理维度
        assert_eq!(out.cache_read, 0);
        assert_eq!(out.reasoning, 0);
    }

    /// 反向断言：**没有正文**时 usage 全 0 是真值，不该标估算。
    /// 只测正向触发的话，「无条件标估算」的实现也能通过，埋点就失去区分能力。
    #[test]
    fn empty_output_with_zero_usage_is_not_marked_estimated() {
        for text in ["", "   ", "\n\t "] {
            let (out, est) = usage_or_estimate(usage(0, 0, 0, 0), text, "提示词");
            assert!(!est, "空回复（{text:?}）的 0 usage 是真值，不是估算");
            assert_eq!(out.output, 0);
        }
    }

    /// input>0 但 output==0 且有正文：仍按估算处理（上游只给了部分字段）。
    #[test]
    fn partial_usage_with_output_is_still_estimated() {
        let (out, est) = usage_or_estimate(usage(500, 0, 0, 0), "有正文输出", "提示");
        assert!(est);
        // 估算会重算 input，不沿用上游那个 500：两个维度同源才可比
        assert_ne!(out.input, 500);
    }

    /// prompt_text 把 tool_calls / tool_name / tool_call_id 也算进去
    /// （漏掉会让 agent 多轮循环的估算系统性偏低）。
    #[test]
    fn prompt_text_includes_tool_call_fields() {
        use crate::models::ChatMessage;
        let mk = |role: &str, content: &str| ChatMessage {
            id: 0,
            session_id: 0,
            turn_id: None,
            role: role.into(),
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
            tool_name: None,
            tool_status: None,
            created_at: String::new(),
        };
        // 纯文本消息：按顺序拼接
        let plain = vec![mk("user", "你好"), mk("assistant", "在的")];
        assert_eq!(prompt_text(&plain), "你好在的");

        // 带 tool_calls 的 assistant：整段 JSON 文本都要进估算
        let mut asst = mk("assistant", "我来查一下");
        asst.tool_calls = Some("[{\"name\":\"list_todos\",\"arguments\":{\"limit\":5}}]".into());
        let t = prompt_text(&[asst.clone()]);
        assert!(t.contains("list_todos"), "工具调用该进估算文本，实际: {t}");
        assert!(t.contains("limit"), "参数该进估算文本，实际: {t}");
        assert!(t.contains("我来查一下"), "正文不能被 tool_calls 挤掉");
        assert!(estimate_tokens(&t) > estimate_tokens("我来查一下"), "带上 tool_calls 该更大");

        // tool 消息：tool_name 与 tool_call_id 占上游 token，也要算
        let mut tool = mk("tool", "{\"ok\":true}");
        tool.tool_name = Some("list_todos".into());
        tool.tool_call_id = Some("call_abc123".into());
        let tt = prompt_text(&[tool]);
        assert!(tt.contains("list_todos"));
        assert!(tt.contains("call_abc123"));
        assert!(tt.contains("{\"ok\":true}"));
    }
}
