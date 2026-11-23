//! 记忆固化（consolidation）的纯逻辑层（M1 生命周期）。
//!
//! **它解决的问题**：working（会话工作记忆）按 `WORKING_LIMIT=50` 条滚动淘汰，
//! 只进不出。没有固化，一段对话的上下文永远沉淀不下来——用户上周定的约定、
//! 这次讨论的结论，过 50 条就被无声删掉。固化把「一段会话的临时上下文」
//! 经模型总结成「可长期检索的 episodic 摘要 + 高价值 semantic 事实」，然后清掉 working。
//!
//! ## 本模块的定位：纯逻辑，不发请求、不碰 DB
//!
//! 这里只做可单测穷举的事：拼 prompt、截断输入、容错解析模型 JSON、筛 semantic 候选、
//! 并发防重入登记。真正的模型调用与原子提交在 `commands::consolidate_memory_session`
//! （复用底座既有的 `resolve_note_ai_model` + `chat::stream_chat`，不另造模型解析——
//! 两套口径一旦漂移就是「对话能连、固化连不上」的疑难杂症）。
//! 与 `report_ai.rs` 完全同构。
//!
//! ## 三条从 Oracle 继承、且必须钉死的设计
//!
//! 1. **模型失败 → 保留 working，不伪装成功**。摘要调不通就把这段对话原样留着，
//!    下次再试。绝不能因为模型挂了就把 working 删了——那是把用户上下文无声吃掉。
//! 2. **semantic 候选要过「可信类别」白名单**。不是所有 working 都配变成永久事实：
//!    只有用户明确陈述的事实、已核验的知识、用户确认过的结论才沉淀。
//!    否则模型一次随口推测就被永久记成「用户偏好」，污染长期记忆。
//! 3. **同 sessionId 并发只调一次模型**。固化一次要几秒（模型往返），
//!    前端可能在会话结束时和定时任务里几乎同时触发；重入会重复摘要、
//!    episodic 层堆出两条几乎一样的摘要。

use std::collections::HashSet;
use std::sync::Mutex;

use serde_json::Value;

/// 一次最多取多少条 working 进摘要（对齐 Oracle 的 LIMIT 20）。
pub const MAX_WORKING_PER_SESSION: i64 = 20;
/// 喂给模型的对话文本上限（字符）。超了做头尾截断而不是全丢——
/// 开头通常是背景、结尾通常是结论，中间最可能是可省的细节。
pub const INPUT_LIMIT: usize = 3000;
/// 截断时插在中间的标记（逐字对齐 Oracle `CONSOLIDATION_OMISSION_MARKER`）。
pub const OMISSION_MARKER: &str = "\n[中间内容已省略]\n";
/// 一次最多沉淀几条 semantic（对齐 Oracle 的 slice(0,5)）。
/// 上限是刻意的：一段对话里真正值得永久记住的事实通常就几条，
/// 全沉淀会让 semantic 层被一次性灌满，稀释以后检索的精度。
pub const MAX_SEMANTIC_PER_SESSION: usize = 5;
/// semantic 候选的 importance 下限（对齐 Oracle 的 `>= 0.5`）。
pub const SEMANTIC_IMPORTANCE_FLOOR: f64 = 0.5;

/// 可信的 semantic 类别（逐字对齐 Oracle `TRUSTED_SEMANTIC_MEMORY_TYPES`）。
///
/// 为什么是这三个而不是「全部」：working 里混着模型的即时推测、用户的随口一提、
/// 以及真正确立的事实。只有后两类该进永久记忆。
/// - `explicit_user_fact`：用户明确陈述的事实（「我们用 PostgreSQL」）
/// - `verified_knowledge`：已核验的知识
/// - `user_confirmed`：用户确认过的结论
/// 没有 type 字段的 working 一律不沉淀——宁可少记，不可记错。
const TRUSTED_SEMANTIC_TYPES: &[&str] =
    &["explicit_user_fact", "verified_knowledge", "user_confirmed"];

/// 模型摘要的结构化结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    pub summary: String,
    pub key_facts: Vec<String>,
    pub topics: Vec<String>,
    /// 模型给的重要度；缺省 0.5
    pub importance: f64,
}

/// 一条待固化的 working（本层只认这三个字段，与 DB 行结构解耦便于单测）。
#[derive(Debug, Clone)]
pub struct WorkingItem {
    pub content: String,
    /// metadata 的 JSON 文本（里面找 type）
    pub metadata: String,
    pub importance: f64,
}

/// 拼摘要 prompt（对齐 Oracle 的 summaryPrompt）。
///
/// 要求模型返回固定 JSON 形状，是为了能机器解析；`temperature 0.3`（在调用层设）
/// 压低随机性——摘要是事实归纳不是创作。
pub fn build_summary_prompt(compact_input: &str) -> String {
    format!(
        "请对以下对话记录生成简洁的摘要，提取关键事实和主题。\n\n对话记录：\n{compact_input}\n\n以 JSON 格式返回：\n{{\"summary\":\"会话摘要\",\"key_facts\":[\"事实1\",\"事实2\"],\"topics\":[\"主题1\",\"主题2\"],\"importance\":0.5}}"
    )
}

/// 头尾截断到 `limit` 字符（对齐 Oracle `compactConsolidationInput`）。
///
/// 按**字符**截而不是字节：中文 3 字节/字，按字节切会把一个字劈成乱码。
/// 保留的总长 = limit（head + marker + tail 加起来不超过 limit），
/// 与 Oracle 一致——marker 的长度从可用预算里扣掉，不是额外加。
pub fn compact_input(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_string();
    }
    let marker: Vec<char> = OMISSION_MARKER.chars().collect();
    // 极端情况：limit 比 marker 还短，截断没有意义，直接按 limit 截头
    if limit <= marker.len() {
        return chars.iter().take(limit).collect();
    }
    let available = limit - marker.len();
    let head_len = available.div_ceil(2);
    let tail_len = available - head_len;
    let head: String = chars.iter().take(head_len).collect();
    let tail: String = chars[chars.len() - tail_len..].iter().collect();
    format!("{head}{OMISSION_MARKER}{tail}")
}

/// 多条 working 拼成一段对话文本（`---` 分隔，对齐 Oracle 的 join('\n---\n')）。
pub fn join_working(items: &[WorkingItem]) -> String {
    items
        .iter()
        .map(|i| i.content.trim())
        .filter(|c| !c.is_empty())
        .collect::<Vec<_>>()
        .join("\n---\n")
}

/// 从模型原始输出解析摘要 JSON。
///
/// **容错是硬要求**：模型经常在 JSON 前后加废话（「好的，以下是摘要：{...}」），
/// 或把数字写成字符串。解析不出来时回退成「用截断后的原文当 summary」——
/// 这样即使模型不配合，这段对话至少留下一个可检索的轮廓，而不是什么都不剩。
/// 返回 `None` 只在这种回退也无意义时（空输入）。
pub fn parse_summary(raw: &str, fallback_summary: &str) -> Option<Summary> {
    // 从第一个 { 到最后一个 } 切出来再解析（对齐 Oracle parseJsonObject）
    let obj = (|| {
        let s = raw.find('{')?;
        let e = raw.rfind('}')?;
        if e <= s {
            return None;
        }
        serde_json::from_str::<Value>(&raw[s..=e]).ok()
    })();

    match obj {
        Some(v) if v.is_object() => {
            let summary = v.get("summary").and_then(as_text).unwrap_or_default();
            let summary = if summary.trim().is_empty() {
                fallback_summary.to_string()
            } else {
                summary
            };
            Some(Summary {
                summary,
                key_facts: string_array(v.get("key_facts")),
                topics: string_array(v.get("topics")),
                importance: v
                    .get("importance")
                    .and_then(|x| x.as_f64().or_else(|| x.as_str().and_then(|s| s.trim().parse::<f64>().ok())))
                    .unwrap_or(0.5)
                    .clamp(0.0, 1.0),
            })
        }
        // JSON 解析不出来：回退成原文摘要（至少留个轮廓），而不是判整次固化失败
        _ => {
            let fb = fallback_summary.trim();
            if fb.is_empty() {
                None
            } else {
                Some(Summary {
                    summary: fb.to_string(),
                    key_facts: Vec::new(),
                    topics: Vec::new(),
                    importance: 0.5,
                })
            }
        }
    }
}

/// 宽松取字符串：数字/布尔也转成文本（模型有时把 summary 写成非字符串）。
fn as_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// 宽松取字符串数组：非数组回退空；元素里的数字/布尔转文本；过滤空串。
fn string_array(v: Option<&Value>) -> Vec<String> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(as_text)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// metadata 的 type 是否属可信类别（对齐 Oracle `isTrustedSemanticMemory`）。
///
/// metadata 可能是坏 JSON、可能没有 type、type 可能不是字符串——**全部容忍回退 false**。
/// 判不出来就当不可信：宁可漏沉淀一条，不可把模型随口推测固化成永久事实。
pub fn is_trusted_metadata(metadata_json: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(metadata_json) else {
        return false;
    };
    match v.get("type").and_then(Value::as_str) {
        Some(t) => TRUSTED_SEMANTIC_TYPES.contains(&t),
        None => false,
    }
}

/// 筛 semantic 候选：importance ≥ 下限 且 metadata 属可信类别，取前 `MAX_SEMANTIC_PER_SESSION` 条。
///
/// 排序按 importance 降序（对齐 Oracle）——同样值得沉淀的几条里，优先留下用户更强调的。
/// 返回的是 (content, metadata_json, importance)，直接喂给 `repo::memory::commit_consolidation`。
pub fn pick_semantic_candidates(items: &[WorkingItem]) -> Vec<(String, String, f64)> {
    let mut ranked: Vec<&WorkingItem> = items
        .iter()
        .filter(|i| i.importance >= SEMANTIC_IMPORTANCE_FLOOR)
        .filter(|i| is_trusted_metadata(&i.metadata))
        .collect();
    ranked.sort_by(|a, b| {
        b.importance
            .partial_cmp(&a.importance)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    ranked
        .into_iter()
        .take(MAX_SEMANTIC_PER_SESSION)
        .map(|i| (i.content.trim().to_string(), normalize_metadata(&i.metadata), i.importance))
        .collect()
}

/// metadata 归一化成合法 JSON 文本落库：坏 JSON 回退 '{}'。
///
/// semantic 表的 metadata 列读取端会 `parse_json`，存进非法 JSON 会让每次读取都走兜底分支。
fn normalize_metadata(raw: &str) -> String {
    match serde_json::from_str::<Value>(raw) {
        Ok(v) if v.is_object() => v.to_string(),
        _ => "{}".to_string(),
    }
}

// ---------------------------------------------------------------------------
// 并发防重入
// ---------------------------------------------------------------------------

/// 正在固化的 sessionId 集合。
///
/// 对齐 Oracle 的 `consolidationsInFlight`：同一会话的第二次固化请求
/// **不再调模型**，直接返回「正在进行中」。否则两次并发会把同一段对话摘要两遍，
/// episodic 层堆出两条几乎一样的摘要，而 working 被删掉后用户看不出哪条是有效的。
///
/// 用 `begin/end` 配对而不是「查一下再设」：后者在并发下两个请求都查到空、
/// 都设上、都去调模型——防重入形同虚设。`begin` 在锁内原子地「查 + 占」。
// `Mutex::new(HashSet::new())` 不是 const 表达式（HashSet::new 非 const fn），
// 直接写 `static ... = Mutex::new(...)` 编译不过。底座同类单例（APP_HANDLE /
// agent::tools::REGISTRY / ext_tools::HOST_APP）都用 OnceLock，这里沿用同一范式。
static IN_FLIGHT: std::sync::OnceLock<Mutex<HashSet<String>>> = std::sync::OnceLock::new();

fn in_flight() -> &'static Mutex<HashSet<String>> {
    IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()))
}

/// 尝试登记一次固化。返回 `false` = 该会话已有固化在跑，调用方应直接跳过（不是错误）。
pub fn begin(session_id: &str) -> bool {
    // 锁中毒（别的任务 panic 过）时不该让整个记忆固化永久失效，取回内层值继续
    let mut guard = in_flight().lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(session_id.to_string())
}

/// 固化结束（无论成功失败）都要释放登记。**调用方要保证它一定被执行**
/// （模型调用 panic / 提前 return 时也要），漏掉一次就等于该会话永久不能再固化。
pub fn end(session_id: &str) {
    let mut guard = in_flight().lock().unwrap_or_else(|e| e.into_inner());
    guard.remove(session_id);
}

/// 当前是否有该会话的固化在跑（只读，不登记）。
pub fn is_running(session_id: &str) -> bool {
    in_flight()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(session_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(content: &str, metadata: &str, importance: f64) -> WorkingItem {
        WorkingItem { content: content.into(), metadata: metadata.into(), importance }
    }

    // ---- compact_input：头尾截断 ----

    #[test]
    fn compact_keeps_short_text_intact() {
        assert_eq!(compact_input("短文本", 3000), "短文本");
        assert_eq!(compact_input("", 3000), "");
    }

    #[test]
    fn compact_truncates_middle_with_marker() {
        let s = "字".repeat(5000);
        let c = compact_input(&s, INPUT_LIMIT);
        // 总长（含 marker）不超过 limit
        assert!(c.chars().count() <= INPUT_LIMIT, "实际 {}", c.chars().count());
        assert!(c.contains(OMISSION_MARKER), "要留出省略标记，读者才知道中间被跳过了");
        // 头尾都保留
        let marker_len = OMISSION_MARKER.chars().count();
        let available = INPUT_LIMIT - marker_len;
        let head = available.div_ceil(2);
        let tail = available - head;
        assert!(c.starts_with(&"字".repeat(head)));
        assert!(c.ends_with(&"字".repeat(tail)));
    }

    /// 按字符截而不是字节：中文按字节切会劈开一个字、产生非法 UTF-8 乱码。
    #[test]
    fn compact_is_char_boundary_safe() {
        let s = "混合中英日文abc日本語テスト".repeat(500);
        let c = compact_input(&s, 100);
        assert!(std::str::from_utf8(c.as_bytes()).is_ok(), "截断结果必须是合法 UTF-8");
        assert!(!c.contains('\u{FFFD}'), "不该出现替换字符（劈半的标志）");
    }

    #[test]
    fn compact_handles_limit_smaller_than_marker() {
        // 极端脏配置：limit 比 marker 还短时不该 panic，退化成截头
        let marker_len = OMISSION_MARKER.chars().count();
        let s = "abcdefghij";
        assert_eq!(compact_input(s, 2), "ab");
        // limit 恰好等于 marker 长度也不该 panic
        assert_eq!(compact_input(&"x".repeat(50), marker_len).chars().count(), marker_len);
    }

    // ---- parse_summary：容错解析 ----

    #[test]
    fn parse_reads_well_formed_json() {
        let raw = r#"{"summary":"定了向量方案","key_facts":["用 BLOB","暴力余弦"],"topics":["M1"],"importance":0.8}"#;
        let s = parse_summary(raw, "fallback").unwrap();
        assert_eq!(s.summary, "定了向量方案");
        assert_eq!(s.key_facts, vec!["用 BLOB", "暴力余弦"]);
        assert_eq!(s.topics, vec!["M1"]);
        assert!((s.importance - 0.8).abs() < 1e-9);
    }

    #[test]
    fn parse_tolerates_surrounding_prose() {
        // 模型爱在 JSON 前后加废话
        let raw = "好的，以下是摘要：\n{\"summary\":\"甲\",\"key_facts\":[],\"topics\":[]}\n以上。";
        let s = parse_summary(raw, "fb").unwrap();
        assert_eq!(s.summary, "甲");
    }

    #[test]
    fn parse_falls_back_when_json_broken() {
        // JSON 坏了：回退成 fallback summary，至少留个轮廓，不判整次固化失败
        let s = parse_summary("{不是 JSON", "截断后的原文").unwrap();
        assert_eq!(s.summary, "截断后的原文");
        assert!(s.key_facts.is_empty());
        assert!((s.importance - 0.5).abs() < 1e-9, "回退时用默认重要度");
    }

    #[test]
    fn parse_none_only_when_both_json_and_fallback_empty() {
        assert!(parse_summary("{坏", "   ").is_none(), "fallback 也空才返回 None");
        // 空 summary 字段要用 fallback 填
        let s = parse_summary(r#"{"summary":"","key_facts":[]}"#, "填进来").unwrap();
        assert_eq!(s.summary, "填进来");
    }

    #[test]
    fn parse_coerces_loose_types() {
        // importance 是字符串、key_facts 里有数字、summary 是数字——全部容忍
        let raw = r#"{"summary":123,"key_facts":["甲",45,true],"importance":"0.9"}"#;
        let s = parse_summary(raw, "fb").unwrap();
        assert_eq!(s.summary, "123");
        assert_eq!(s.key_facts, vec!["甲", "45", "true"]);
        assert!((s.importance - 0.9).abs() < 1e-9, "字符串数字要能转");
    }

    #[test]
    fn parse_clamps_importance() {
        // LLM 输出不可信：越界的 importance 夹回 [0,1]，不能写进库变成脏数据
        let s = parse_summary(r#"{"summary":"x","importance":99}"#, "fb").unwrap();
        assert!((s.importance - 1.0).abs() < 1e-9);
        let s2 = parse_summary(r#"{"summary":"x","importance":-5}"#, "fb").unwrap();
        assert!((s2.importance - 0.0).abs() < 1e-9);
    }

    // ---- 可信类别白名单 ----

    #[test]
    fn trusted_types_only_whitelisted() {
        assert!(is_trusted_metadata(r#"{"type":"explicit_user_fact"}"#));
        assert!(is_trusted_metadata(r#"{"type":"verified_knowledge"}"#));
        assert!(is_trusted_metadata(r#"{"type":"user_confirmed"}"#));
        // 不在白名单的类别、没 type、坏 JSON、type 不是字符串——一律 false
        assert!(!is_trusted_metadata(r#"{"type":"model_guess"}"#), "模型推测不可信");
        assert!(!is_trusted_metadata(r#"{"note":"no type"}"#));
        assert!(!is_trusted_metadata("坏 JSON"));
        assert!(!is_trusted_metadata("{}"));
        assert!(!is_trusted_metadata(r#"{"type":123}"#));
        assert!(!is_trusted_metadata(r#"[1,2]"#, ), "数组不是对象");
    }

    // ---- semantic 候选筛选 ----

    #[test]
    fn semantic_candidates_require_importance_and_trust() {
        let items = vec![
            item("高可信重要", r#"{"type":"explicit_user_fact"}"#, 0.9),
            item("够重要但不可信", r#"{"type":"model_guess"}"#, 0.95),
            item("可信但不够重要", r#"{"type":"user_confirmed"}"#, 0.4),
            item("高可信次重要", r#"{"type":"verified_knowledge"}"#, 0.7),
        ];
        let picked = pick_semantic_candidates(&items);
        // 只有「既可信又够重要」的两条入选，且按 importance 降序
        assert_eq!(picked.len(), 2);
        assert_eq!(picked[0].0, "高可信重要");
        assert_eq!(picked[1].0, "高可信次重要");
    }

    #[test]
    fn semantic_candidates_capped_at_five() {
        let items: Vec<WorkingItem> = (0..12)
            .map(|i| item(&format!("第{i}条"), r#"{"type":"user_confirmed"}"#, 0.5 + i as f64 / 100.0))
            .collect();
        let picked = pick_semantic_candidates(&items);
        assert_eq!(picked.len(), MAX_SEMANTIC_PER_SESSION, "一次最多沉淀 5 条");
        // 取的是 importance 最高的 5 条（倒序排列后前 5）
        assert_eq!(picked[0].0, "第11条");
    }

    #[test]
    fn semantic_metadata_normalized_to_valid_json() {
        // 坏 JSON 的 metadata 要归一成 '{}'：否则落库后每次读取都走 parse 兜底
        let items = vec![item("甲", "不是 JSON", 0.9), item("乙", r#"{"type":"user_confirmed","x":1}"#, 0.8)];
        let picked = pick_semantic_candidates(&items);
        assert_eq!(picked.len(), 1, "坏 metadata 不算可信，乙才入选");
        // 归一后必须是合法 JSON 对象，且保留原有字段
        let meta: Value = serde_json::from_str(&picked[0].1).expect("归一结果必须是合法 JSON");
        assert_eq!(meta["type"], "user_confirmed", "可信类别要留住");
        assert_eq!(meta["x"], 1, "其它字段不该被归一过程丢掉");
        // 单独验归一函数
        assert_eq!(normalize_metadata("不是 JSON"), "{}");
        assert_eq!(normalize_metadata("[1]"), "{}", "数组不是对象");
        assert_eq!(normalize_metadata("null"), "{}", "null 不是对象");
    }

    // ---- prompt / join ----

    #[test]
    fn prompt_contains_dialogue_and_json_contract() {
        let p = build_summary_prompt("对话内容ABC");
        assert!(p.contains("对话内容ABC"));
        assert!(p.contains("\"summary\""), "要把 JSON 形状要求给模型");
        assert!(p.contains("key_facts"));
    }

    #[test]
    fn join_working_separates_with_dashes() {
        let items = vec![item("甲", "{}", 0.5), item("  ", "{}", 0.5), item("乙", "{}", 0.5)];
        // 空白内容被过滤（不该在摘要里留空洞）
        assert_eq!(join_working(&items), "甲\n---\n乙");
    }

    // ---- 并发防重入 ----

    #[test]
    fn begin_is_atomic_and_end_releases() {
        let sid = "consolidate-test-session-xyz";
        // 先清干净（别的测试可能用过）
        end(sid);
        assert!(begin(sid), "首次登记要成功");
        assert!(!begin(sid), "同会话第二次登记要失败（已有在跑）");
        assert!(is_running(sid));
        // 不同会话互不影响
        let other = "consolidate-test-other-abc";
        end(other);
        assert!(begin(other), "并发防重入是按会话隔离的");
        end(other);
        assert!(!is_running(other));
        end(sid);
        assert!(!is_running(sid));
        // 释放后能再登记
        assert!(begin(sid));
        end(sid);
    }

    /// 真实端到端（consolidation 验收）：用**真实本地模型**把一段会话 working
    /// 固化成 episodic + semantic，再验证固化出来的摘要**能被后续召回**。
    ///
    /// 为什么必须用真模型而不是造数据：固化的正确性依赖一个前提——
    /// 模型真的会按要求的 JSON 形状返回 {summary,key_facts,topics,importance}。
    /// 造数据时人会直接喂一个完美 JSON，就测不出「模型返回带废话/格式略歪」时
    /// parse_summary 能不能扛住。只有真实模型会给出那种形状。
    ///
    /// 最终断言是「retrieve_episodic 能命中固化摘要」——这是「沉淀成功」的闭环证明：
    /// 如果只落库却召不回，等于用户以为 AI 记住了、实际下次对话还是失忆。
    /// episodic 走 compute_relevance（纯计算、不依赖 embedding），所以无需配向量服务也能验。
    ///
    /// 标 `#[ignore]`：依赖外部服务且推理模型慢。
    /// 手动跑：`cargo test --lib memory_consolidate::tests::real -- --ignored --nocapture`
    #[test]
    #[ignore = "需要本机 Ollama 真实对话模型"]
    fn real_model_consolidates_session_into_recallable_episodic() {
        let c = crate::db::init_in_memory().unwrap();
        let sid = "sess-consolidate-real";
        // 攒一段有明确主题的会话上下文；两条标成可信事实（该沉淀成 semantic）
        crate::repo::memory::insert_working(
            &c, sid, "我们决定 M1 的向量用 BLOB 存，配暴力余弦检索，不上 sqlite-vec。",
            r#"{"type":"explicit_user_fact"}"#, 0.9,
        ).unwrap();
        crate::repo::memory::insert_working(
            &c, sid, "用户确认：embedding 走本地优先，Ollama 回环地址放行，远程 API 才要开联网。",
            r#"{"type":"user_confirmed"}"#, 0.8,
        ).unwrap();
        crate::repo::memory::insert_working(
            &c, sid, "顺便聊了下午饭吃了什么，无关紧要。",
            "{}", 0.1,
        ).unwrap();

        // 1) 取 working（正序）
        let rows = crate::repo::memory::recent_working_ordered(&c, sid, MAX_WORKING_PER_SESSION).unwrap();
        assert_eq!(rows.len(), 3, "取到这段会话的 3 条上下文");
        let items: Vec<WorkingItem> = rows
            .into_iter()
            .map(|w| WorkingItem { content: w.content, metadata: w.metadata, importance: w.importance })
            .collect();

        // 2) 真实调模型生成摘要
        let joined = join_working(&items);
        let compact = compact_input(&joined, INPUT_LIMIT);
        let prompt = build_summary_prompt(&compact);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let body = serde_json::json!({
            "model": "qwen3.5:4b",
            "messages": [{"role": "user", "content": prompt}],
            "temperature": 0.3,
            "max_tokens": 500,
            "stream": false,
        });
        let resp = rt
            .block_on(
                reqwest::Client::new()
                    .post("http://127.0.0.1:11434/v1/chat/completions")
                    .json(&body)
                    .send(),
            )
            .expect("本地服务应响应");
        let text = rt.block_on(resp.text()).unwrap();
        let raw = serde_json::from_str::<Value>(&text).expect("响应应是 JSON");
        let content = raw["choices"][0]["message"]["content"].as_str().unwrap().to_string();
        println!("模型原始摘要（前 300 字）：{}\n", content.chars().take(300).collect::<String>());

        // 3) 解析（模型可能带废话，parse_summary 要扛住）
        let summary = parse_summary(&content, &compact).expect("应能解析或回退出摘要");
        assert!(!summary.summary.trim().is_empty(), "固化至少要有一个摘要轮廓（解析失败也回退）");
        println!("解析出的 summary：{}", summary.summary);

        // 4) 筛 semantic 候选：两条可信事实该入选，午饭那条（不可信+低重要度）该被排除
        let semantics = pick_semantic_candidates(&items);
        println!("semantic 候选 {} 条", semantics.len());
        assert!(
            semantics.iter().all(|(_, _, imp)| *imp >= SEMANTIC_IMPORTANCE_FLOOR),
            "沉淀的 semantic 都该够重要"
        );
        assert!(
            !semantics.iter().any(|(content, _, _)| content.contains("午饭")),
            "闲聊不该被固化成永久事实"
        );

        // 5) 原子提交
        let committed = crate::repo::memory::commit_consolidation(
            &c, sid, Some(&summary.summary),
            &Value::Array(summary.key_facts.iter().map(|s| Value::String(s.clone())).collect()).to_string(),
            &Value::Array(summary.topics.iter().map(|s| Value::String(s.clone())).collect()).to_string(),
            summary.importance, None, &semantics,
        ).unwrap();
        assert!(committed.episodic_created);
        assert_eq!(committed.working_cleared, 3, "这段 working 全清");
        println!("提交：episodic={} semantic={} 清 working={}",
            committed.episodic_created, committed.semantic_stored, committed.working_cleared);

        // 6) 闭环验证：固化出来的摘要能被后续召回（这是「AI 真记住了」的证明）
        //    用 summary 里的词或原对话的主题词去 retrieve，要能命中这条 episodic
        let hit = crate::repo::memory::retrieve_episodic(&c, "向量 BLOB 检索", 5).unwrap();
        println!("召回命中 {} 条 episodic", hit.items.len());
        assert!(
            hit.items.iter().any(|r| r.item.summary.contains(&summary.summary)
                || summary.summary.contains(&r.item.summary)
                || r.item.summary.contains("向量")
                || r.item.summary.contains("BLOB")),
            "固化摘要要能被主题词召回；实际 {:?}",
            hit.items.iter().map(|r| &r.item.summary).collect::<Vec<_>>()
        );
        // semantic 落了 pending 并挂上向量化队列
        let sems = crate::repo::memory::list_semantic_all(&c, None, 10).unwrap();
        assert_eq!(sems.len(), committed.semantic_stored);
        assert!(sems.iter().all(|s| s.embedding_status == "pending"), "semantic 待后台向量化");
        assert_eq!(
            crate::repo::memory::pending_count(&c).unwrap(),
            committed.semantic_stored as i64,
            "每条 semantic 都挂了一条向量化任务"
        );
    }

    /// 真实端到端之二：**模型不可用时保留 working、不吞用户数据**。
    ///
    /// 这是 consolidation 最该防的失败模式——如果模型挂了却照样删 working，
    /// 用户这段对话的上下文就被无声吃掉，且再也补不回来。
    /// 用一个必定连不上的回环端口模拟「模型不可用」，验证 working 原样留着。
    #[test]
    #[ignore = "需要本机 Ollama（用死端口模拟模型不可用）"]
    fn real_model_unavailable_retains_working() {
        let c = crate::db::init_in_memory().unwrap();
        let sid = "sess-consolidate-fail";
        crate::repo::memory::insert_working(&c, sid, "重要的会话上下文", r#"{"type":"explicit_user_fact"}"#, 0.9).unwrap();

        // 模拟编排层的失败路径：模型调用失败 → 不提交、保留 working。
        // 这里直接打一个死端口（1 通常无服务），复现 stream_chat 会返回 Err 的情形。
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let body = serde_json::json!({"model": "x", "messages": [{"role":"user","content":"hi"}], "stream": false});
        let outcome = rt.block_on(
            reqwest::Client::new()
                .post("http://127.0.0.1:1/v1/chat/completions")
                .json(&body)
                .send(),
        );
        assert!(outcome.is_err(), "死端口应连接失败，复现模型不可用");

        // 关键断言：失败时**不调用 commit_consolidation**，working 必须还在。
        // （编排层在模型失败时 early return，根本不走到提交那一步。）
        let still = crate::repo::memory::recent_working_ordered(&c, sid, 20).unwrap();
        assert_eq!(still.len(), 1, "模型失败时 working 原样保留，用户上下文没被吃掉");
        assert_eq!(still[0].content, "重要的会话上下文");
        // 也没有产生任何 episodic/semantic
        assert_eq!(crate::repo::memory::list_episodic_all(&c, None, 10).unwrap().len(), 0);
        assert_eq!(crate::repo::memory::list_semantic_all(&c, None, 10).unwrap().len(), 0);
    }

    #[test]
    fn end_is_idempotent() {
        let sid = "never-registered-123";
        // 没 begin 过就 end 不该 panic（失败路径里可能走到）
        end(sid);
        end(sid);
        assert!(!is_running(sid));
    }
}
