//! 记忆系统埋点（telemetry）：记录检索/固化的降级原因，供排查「记忆为什么召不回」。
//!
//! ## 为什么需要它
//!
//! 记忆召回失败的表现通常是「AI 说它不记得」，而真实原因可能有一整串：
//! 没配 embedding 模型、向量空间不匹配（换了模型后旧向量全变哑）、候选池降级漏掉了目标、
//! 脏向量被跳过、模型调用超时……这些信息如果只拼进给模型的 note 文本，
//! 用户看不见、开发者也聚合不出来——排查全靠猜。Oracle 用一份内存埋点解决同一问题。
//!
//! ## 口径：内存环形缓冲，不落库
//!
//! 与 Oracle 一致，且理由在底座更成立：
//! - 这是**运维诊断数据**，不是用户数据。落库会让它进备份、进 `clear_all` 的清理范围，
//!   而用户从没要求看历史埋点——把诊断数据和用户记忆混在一张库里只会增加语义负担。
//! - 排查的场景是「刚才那次召不回为什么」，进程内有效就够。
//! - 上限 200 条（对齐 Oracle `MAX_MEMORY_TELEMETRY_RECORDS`）：再多也没人读，
//!   而且埋点在热路径上，无界增长就是内存泄漏。
//!
//! ## 硬约束：埋点绝不能影响正确性
//!
//! 所有记录函数都是 `void` 且内部吞掉锁错误。埋点失败不该让检索失败——
//! 用户要的是记忆能召回，不是诊断数据齐全。反过来（为记埋点而 panic 或返回 Err）
//! 就是把观测性做成了故障源，得不偿失。

use std::collections::HashMap;
use std::sync::Mutex;

/// 环形缓冲上限（对齐 Oracle）。
const MAX_RECORDS: usize = 200;

/// 一次操作的结果状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// 正常完成
    Success,
    /// 失败（没产出结果）
    Failed,
    /// 主动跳过（开关关了、没东西可做）
    Skipped,
    /// **降级完成**：有产出但质量打了折。这是排查时最该看的一档
    Degraded,
}


/// 一条埋点记录。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    /// ISO-8601 UTC（底座时间惯例）
    pub at: String,
    pub operation: String,
    pub status: Status,
    /// 降级/失败原因。`None` = 无特别原因
    pub reason: Option<String>,
}

/// 按 operation 聚合后的视图（界面直接展示这个，不是 200 条流水）。
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Aggregate {
    pub operation: String,
    pub total: u64,
    pub success: u64,
    pub failed: u64,
    pub skipped: u64,
    pub degraded: u64,
    /// 原因 → 次数。排查时看这个就知道「降级都是为什么」
    pub reasons: HashMap<String, u64>,
    pub last_at: Option<String>,
}

static SINK: std::sync::OnceLock<Mutex<Vec<Record>>> = std::sync::OnceLock::new();

fn sink() -> &'static Mutex<Vec<Record>> {
    SINK.get_or_init(|| Mutex::new(Vec::new()))
}

/// 记一条埋点。**永不返回错误、永不 panic**（见模块注释的硬约束）。
///
/// 锁中毒时取回内层值继续：埋点是旁路观测，不该因为别的任务 panic 就永久失效。
pub fn record(operation: &str, status: Status, reason: Option<&str>) {
    let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let rec = Record {
        at,
        operation: operation.to_string(),
        status,
        reason: reason.map(str::to_string),
    };
    let mut guard = match sink().lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    guard.push(rec);
    // 环形：超上限从头丢。一次只丢一条（push 一条最多超一条），
    // 用 drain(..overflow) 而不是 splice 计算长度，省一次遍历
    let overflow = guard.len().saturating_sub(MAX_RECORDS);
    if overflow > 0 {
        guard.drain(..overflow);
    }
}

/// 便捷封装：降级（最常记的一类）。
pub fn degraded(operation: &str, reason: &str) {
    record(operation, Status::Degraded, Some(reason));
}

/// 节流窗口：同一 (operation, reason) 在窗口内只记一次。
const THROTTLE_WINDOW: std::time::Duration = std::time::Duration::from_secs(300);

/// **周期性事件**专用的节流打点。
///
/// 为什么必须有：embedding worker 空闲时每 5 秒一轮（`IDLE_SLEEP`），
/// 若「未配置模型」「记忆开关关闭」这类每轮都成立的状态也无脑打点，
/// 200 条的环形缓冲大约 16 分钟就被同一条原因刷满，
/// **把真正的偶发降级记录全挤掉**——埋点反而毁掉了自己要诊断的东西。
///
/// 所以后台 ticker 一律用本函数：状态持续期间只留一条，
/// 状态变了（原因字符串不同）才留新的一条。`reasons` 的计数因此
/// 反映「发生过多少种问题」，而不是「轮询了多少次」。
///
/// 热路径（一次召回、一次固化）不需要节流：它们由用户动作触发，
/// 频率天然有界，而且每次都记才有统计意义。
pub fn record_throttled(operation: &str, status: Status, reason: &str) {
    let key = (operation.to_string(), reason.to_string());
    let now = std::time::Instant::now();
    {
        let mut last = match last_seen().lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if let Some(prev) = last.get(&key) {
            if now.duration_since(*prev) < THROTTLE_WINDOW {
                return; // 窗口内：不记
            }
        }
        last.insert(key, now);
    }
    record(operation, status, Some(reason));
}

fn last_seen() -> &'static std::sync::Mutex<HashMap<(String, String), std::time::Instant>> {
    static S: std::sync::OnceLock<std::sync::Mutex<HashMap<(String, String), std::time::Instant>>> =
        std::sync::OnceLock::new();
    S.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// 最近 N 条流水（倒序，最新的在前）。界面默认不展示，排查时才展开。
pub fn recent(limit: usize) -> Vec<Record> {
    let limit = limit.clamp(1, MAX_RECORDS);
    let guard = match sink().lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    guard.iter().rev().take(limit).cloned().collect()
}

/// 按 operation 聚合。
///
/// 排序按 degraded 降序、再按 total 降序：排查时第一眼要看到的
/// 是「哪个操作降级最多」，而不是字母序第一个。
pub fn summarize() -> Vec<Aggregate> {
    let guard = match sink().lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let mut by_op: HashMap<String, Aggregate> = HashMap::new();
    for rec in guard.iter() {
        let agg = by_op
            .entry(rec.operation.clone())
            .or_insert_with(|| Aggregate {
                operation: rec.operation.clone(),
                ..Default::default()
            });
        agg.total += 1;
        match rec.status {
            Status::Success => agg.success += 1,
            Status::Failed => agg.failed += 1,
            Status::Skipped => agg.skipped += 1,
            Status::Degraded => agg.degraded += 1,
        }
        if let Some(r) = rec.reason.as_deref() {
            *agg.reasons.entry(r.to_string()).or_insert(0) += 1;
        }
        agg.last_at = Some(rec.at.clone());
    }
    let mut out: Vec<Aggregate> = by_op.into_values().collect();
    out.sort_by(|a, b| {
        b.degraded
            .cmp(&a.degraded)
            .then(b.total.cmp(&a.total))
            .then(a.operation.cmp(&b.operation))
    });
    out
}

/// 清空埋点（测试用；界面不提供，避免用户误以为删了它就能修问题）。
///
/// 节流表必须一起清：否则上一个测试记过的 (op, reason) 会让下一个测试的
/// `record_throttled` 被窗口压制，出现「单独跑通过、全量跑失败」的假故障。
#[cfg(test)]
pub fn reset() {
    let mut guard = match sink().lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    guard.clear();
    drop(guard);
    let mut last = match last_seen().lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    last.clear();
}

/// 埋点操作名常量：集中定义避免各处字面串拼写漂移
/// （`recall` 与 `Recall` 会被聚合成两个操作，原因分布就散了）。
///
/// 只列**实际会打点**的操作：本模块是私有 mod，留下未使用的 `pub const`
/// 会被 dead_code 警告揪出来，而警告一多真问题就被淹了。
pub mod op {
    /// 一次召回。跨层降级都记在这个操作下、用 reason 的层前缀区分
    /// （`semantic.pool_limited` / `episodic.low_relevance` …）：
    /// 排查时想知道的是「这次召回降了几层、各是为什么」，
    /// 按层拆成三个 operation 就看不出单次召回的全貌。
    pub const RECALL: &str = "recall";
    /// 写入语义记忆
    pub const STORE_SEMANTIC: &str = "store_semantic";
    /// 后台向量化 worker
    pub const EMBEDDING: &str = "embedding";
    /// 会话固化
    pub const CONSOLIDATION: &str = "consolidation";
    /// 检索质量评估
    pub const RETRIEVAL_EVALUATION: &str = "retrieval_evaluation";
}

/// 测试串行化令牌：**所有碰全局 sink 的测试必须持有它**。
///
/// 为什么需要：Rust 默认多线程跑测试，而本模块是进程级单例。并行下会出现三种假故障——
/// 1. 一个测试故意把锁弄中毒，另一个测试 `lock().unwrap()` 直接 PoisonError；
/// 2. `summarize()` 按 degraded 降序排，别的测试写进来的记录会把 s[0] 顶掉；
/// 3. 环形缓冲上限断言被别人的记录挤掉条数。
///
/// 这不是实现有缺陷，而是「全局单例 + 并行测试」的固有冲突；用一把测试专用锁
/// 把它们排开，比把断言写成模糊的「包含」更有价值。
///
/// `pub(crate)` 而不是藏在 `mod tests` 里：埋点的**接线**测试在别的模块
///（`agent::memory_tools` 要证明召回降级真的打了点），它们写的是同一个 sink，
/// 必须共用同一把锁，否则跨模块串扰会复现上面三种假故障。
#[cfg(test)]
pub(crate) fn test_guard() -> std::sync::MutexGuard<'static, ()> {
    static G: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    let m = G.get_or_init(|| std::sync::Mutex::new(()));
    // 中毒也要继续：测试里的 panic 不该让后续测试永久拿不到锁
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;


    /// 串行化令牌：**碰全局 sink 的测试必须互斥**。
    ///
    /// 为什么需要：Rust 默认多线程跑测试，而本模块是进程级单例。
    /// 并行下会出现三种假故障——
    /// 1. 一个测试故意把锁弄中毒，另一个测试 `lock().unwrap()` 直接 PoisonError；
    /// 2. `summarize()` 按 degraded 降序排，别的测试写进来的记录会把 s[0] 顶掉；
    /// 3. 环形缓冲上限断言被别人的记录挤掉条数。
    /// 这不是实现有缺陷，而是「全局单例 + 并行测试」的固有冲突；
    /// 用一把测试专用锁把它们排开，比把断言写成模糊的「包含」更有价值。



    // 埋点是全局单例，测试之间会互相看到对方的记录。
    // 每个测试先 reset，并用**独有的 operation 名**，避免并行跑时串扰。
    #[test]
    fn ring_buffer_caps_at_limit_and_drops_oldest() {
        let _g = test_guard();
        reset();
        for i in 0..(MAX_RECORDS + 50) {
            record("cap-test-op", Status::Success, Some(&format!("r{i}")));
        }
        // 容忍中毒：中毒测试可能先跑，而 Mutex 的中毒标志不会自动清除
        let g = sink().lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(g.len(), MAX_RECORDS, "超上限要截到 {MAX_RECORDS} 条");
        // 丢的是最老的：留下的应该是 r50..r249
        assert_eq!(g[0].reason.as_deref().unwrap(), "r50");
        assert_eq!(g[g.len() - 1].reason.as_deref().unwrap(), "r249");
    }

    #[test]
    fn recent_returns_newest_first() {
        let _g = test_guard();
        reset();
        record("recent-test-op", Status::Degraded, Some("first"));
        record("recent-test-op", Status::Failed, Some("second"));
        let r = recent(10);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].reason.as_deref().unwrap(), "second", "最新的在前");
        // limit 生效
        assert_eq!(recent(1).len(), 1);
    }

    #[test]
    fn summarize_aggregates_status_and_reasons() {
        let _g = test_guard();
        reset();
        let op = "summarize-test-op";
        record(op, Status::Success, None);
        record(op, Status::Degraded, Some("candidate_pool_limited"));
        record(op, Status::Degraded, Some("candidate_pool_limited"));
        record(op, Status::Degraded, Some("vector_space_mismatch"));
        record(op, Status::Failed, Some("embedding_unavailable"));
        record(op, Status::Skipped, None);

        let s = summarize();
        assert_eq!(s.len(), 1);
        let a = &s[0];
        assert_eq!(a.operation, op);
        // 分项相加：success 1 + degraded 3 + failed 1 + skipped 1 = 6
        assert_eq!(a.total, 6);
        assert_eq!(a.success, 1);
        assert_eq!(a.degraded, 3);
        assert_eq!(a.failed, 1);
        assert_eq!(a.skipped, 1);
        // 原因计数：同一原因累加
        assert_eq!(a.reasons.get("candidate_pool_limited"), Some(&2));
        assert_eq!(a.reasons.get("vector_space_mismatch"), Some(&1));
        assert_eq!(a.reasons.get("embedding_unavailable"), Some(&1));
        // success/skipped 没给 reason，不该出现在 reasons 里
        assert_eq!(a.reasons.len(), 3);
        assert!(a.last_at.is_some());
    }

    #[test]
    fn summarize_orders_by_degraded_desc() {
        let _g = test_guard();
        reset();
        // 一个降级多、一个降级少、一个全成功
        for _ in 0..3 {
            record("worst-op", Status::Degraded, Some("x"));
        }
        record("mild-op", Status::Degraded, Some("y"));
        for _ in 0..10 {
            record("fine-op", Status::Success, None);
        }
        let s = summarize();
        let names: Vec<&str> = s.iter().map(|a| a.operation.as_str()).collect();
        assert_eq!(names[0], "worst-op", "降级最多的排第一：排查时第一眼要看它");
        assert_eq!(names[1], "mild-op");
        assert_eq!(names[2], "fine-op");
        reset();
    }

    #[test]
    fn record_never_panics_on_poisoned_lock() {
        let _g = test_guard();
        // 埋点的硬约束：旁路观测不该成为故障源。
        // 制造中毒：在 panic 里持有 guard，drop 时锁被标记中毒。
        // 注意不能先在外面 lock 再去内层 lock——Mutex 不可重入，会直接挂住测试。
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = sink().lock().unwrap();
            panic!("模拟中毒");
        }));
        reset();
        // 中毒后 record 与 summarize 都不能 panic，且仍能写入
        record("poison-test-op", Status::Degraded, Some("after_poison"));
        let s = summarize();
        assert!(
            s.iter().any(|a| a.operation == "poison-test-op"),
            "锁中毒后埋点仍要工作，不能静默失效"
        );
        reset();
    }

    #[test]
    fn status_serializes_lowercase() {
        let _g = test_guard();
        // 前端按 lowercase 字符串匹配状态，序列化口径不能漂
        let v = serde_json::to_value(Status::Degraded).unwrap();
        assert_eq!(v, serde_json::json!("degraded"));
        assert_eq!(serde_json::to_value(Status::Success).unwrap(), serde_json::json!("success"));
    }

    #[test]
    fn throttle_suppresses_repeats_within_window() {
        let _g = test_guard();
        reset();
        // 模拟 worker 每 5 秒一轮的空转：同一原因只该留一条
        for _ in 0..20 {
            record_throttled("embedding", Status::Skipped, "no_model");
        }
        let s = summarize();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].total, 1, "窗口内重复必须被压制，否则缓冲会被空转刷满");
        assert_eq!(s[0].skipped, 1);

        // 原因不同就该各留一条：这是「发生过多少种问题」的语义
        record_throttled("embedding", Status::Skipped, "disabled_by_config");
        let s2 = summarize();
        assert_eq!(s2[0].total, 2, "不同原因是不同事件，不能互相压制");
        assert_eq!(s2[0].reasons.len(), 2);

        // 同一原因、不同 operation 也不互相压制
        record_throttled("consolidation", Status::Skipped, "no_model");
        assert_eq!(summarize().len(), 2, "operation 维度独立");
        reset();
    }

    #[test]
    fn throttle_does_not_affect_plain_record() {
        let _g = test_guard();
        // 热路径（一次召回一次固化）不该被节流：每次都要留痕才能算降级率
        reset();
        record_throttled("recall", Status::Degraded, "semantic.pool_limited");
        for _ in 0..5 {
            degraded("recall", "semantic.pool_limited");
        }
        let s = summarize();
        assert_eq!(s[0].total, 6, "record 不受节流影响：1 条 throttled + 5 条普通");
        reset();
    }

    #[test]
    fn op_names_are_well_formed() {
        let _g = test_guard();
        // 字面串拼写漂移会把同一操作聚合成两条，原因分布就散了
        let all = [
            op::RECALL,
            op::STORE_SEMANTIC,
            op::EMBEDDING,
            op::CONSOLIDATION,
            op::RETRIEVAL_EVALUATION,
        ];
        let uniq: std::collections::HashSet<&str> = all.iter().copied().collect();
        assert_eq!(uniq.len(), all.len(), "操作名不能重复");
        for name in all {
            assert!(name.is_ascii(), "操作名用 ASCII 蛇命名，避免中英文混排");
            assert!(!name.is_empty(), "操作名不能为空");
            assert_eq!(
                name.to_lowercase(),
                name,
                "操作名统一小写，避免 retrieve_Semantic 与 retrieve_semantic 分成两条"
            );
            assert!(
                name.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "操作名只允许小写字母与下划线：{name}"
            );
        }
    }
}
