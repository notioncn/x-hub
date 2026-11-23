//! 关键词相关性打分（M1 收尾）：ClawclAI `MemoryManager.computeRelevance` 的 Rust 等价实现。
//!
//! **为什么需要它**：向量检索只在配了 embedding 模型时可用；而情景记忆与工作记忆
//! **本来就没有向量**（只有语义层向量化）。如果这两层不参与相关性判断，
//! `recall_memory` 就会把「所有未过期的情景记忆」按重要度一股脑塞给模型——
//! 用户问「我的图表偏好」，模型却收到一堆无关的会议摘要，白烧上下文还容易得错结论。
//!
//! 这个函数让**没有向量的两层也能按 query 过滤**，且它是纯计算、零网络、零依赖：
//! 无云模式下、没配 embedding 时照样工作。这正是本地优先设计要的形态。
//!
//! 算法逐条对齐 Oracle（不是「差不多就行」——阈值 0.25 与权重是调过的，改了口径
//! 就得重新验）：
//! 1. 空 query → 0；query 长度 < 2 → 0.5（单字查询信息量太低，给个中性分）
//! 2. 内容整串包含 query → 直接 1.0
//! 3. 分词命中率：把 query 切成「连续中文段（≥2 字）」与「英文词（≥2 字符）」，
//!    命中段数 / 总段数
//! 4. 中文 n-gram 加权命中（n=2..4，按 gram 长度加权）：比整段匹配更宽容，
//!    能抓住「语序被打乱但词都在」的情况
//! 5. 字符集重叠 × 0.8：最后的兜底，×0.8 是刻意压低——单字重合最容易误报
//! 取 3/4/5 的最大值。

/// 中文停用词（逐字对齐 Oracle `CN_STOP_RE` 的字符集）。
///
/// 这些虚词几乎出现在每条记忆里，留着它们会让 n-gram 与字符重叠双双虚高：
/// 「的」「是」这种字命中一次就贡献一分相关性，等于所有记忆都彼此相关。
const CN_STOP_CHARS: &str = "的了是在有和与及对为不也就都而被让把这那它他她我你您们吗呢吧啊哦嗯么地得着过如何要能可以到来会个些种请给将所其又再还";

/// CJK 基本区 + 扩展 A 区（对齐 Oracle 的 `\u4e00-\u9fff\u3400-\u4dbf`）。
///
/// `pub(crate)` 而不只是本模块私有：`repo::usage::estimate_tokens` 要复用同一份区间判定。
/// 两处各写一份迟早漂移，而漂移的后果是「相关性判定里的中文」与「token 估算里的中文」
/// 不再是同一个概念——那是最难查的那种不一致（两边各自都自洽，只有对照才看得出来）。
pub(crate) fn is_cjk(ch: char) -> bool {
    let u = ch as u32;
    (0x4e00..=0x9fff).contains(&u) || (0x3400..=0x4dbf).contains(&u)
}

fn is_stop(ch: char) -> bool {
    CN_STOP_CHARS.contains(ch)
}

/// 只保留中文并剔掉停用词。
fn cn_chars(s: &str) -> Vec<char> {
    s.chars().filter(|ch| is_cjk(*ch) && !is_stop(*ch)).collect()
}

/// query 切段：连续中文（≥2 字）成一段；英文词 `[a-z][a-z0-9]+`（≥2 字符）成一段。
///
/// 手工扫描而不引 regex crate：规则就两条，引个正则引擎换不来任何清晰度，
/// 还会给 Cargo 添一个和记忆无关的依赖。
fn segments(q: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = q.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if is_cjk(ch) {
            // 吃一段连续中文
            let start = i;
            while i < chars.len() && is_cjk(chars[i]) {
                i += 1;
            }
            // Oracle 要求 {2,}：单字中文不成段
            if i - start >= 2 {
                out.push(chars[start..i].iter().collect());
            }
        } else if ch.is_ascii_alphabetic() && ch.is_ascii_lowercase() {
            // 吃一段 [a-z][a-z0-9]+
            let start = i;
            i += 1;
            while i < chars.len() && (chars[i].is_ascii_lowercase() || chars[i].is_ascii_digit()) {
                i += 1;
            }
            // {1,} 跟在首字母后 ⇒ 至少 2 字符
            if i - start >= 2 {
                out.push(chars[start..i].iter().collect());
            }
        } else {
            i += 1;
        }
    }
    out
}

/// 关键词相关性 ∈ [0, 1]。`content` 与 `query` 都按小写比较（Oracle 两端都 toLowerCase）。
pub fn compute_relevance(content: &str, query: &str) -> f64 {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return 0.0;
    }
    // 单字符查询：信息量太低，给中性分而不是 0——否则「我是谁」这类查询会全军覆没
    if q.chars().count() < 2 {
        return 0.5;
    }
    let c = content.to_lowercase();
    // 整串包含是最强信号，直接满分
    if c.contains(&q) {
        return 1.0;
    }
    let mut best = 0.0f64;

    // ③ 分词命中率
    let segs = segments(&q);
    if !segs.is_empty() {
        let hits = segs.iter().filter(|s| c.contains(s.as_str())).count();
        best = best.max(hits as f64 / segs.len() as f64);
    }

    // ④ 中文 n-gram 加权命中
    let cn = cn_chars(&q);
    if cn.len() >= 2 {
        let max_n = cn.len().min(4);
        let mut weighted_hits = 0usize;
        let mut weighted_total = 0usize;
        for n in 2..=max_n {
            for i in 0..=(cn.len() - n) {
                let gram: String = cn[i..i + n].iter().collect();
                weighted_total += n;
                if c.contains(&gram) {
                    weighted_hits += n;
                }
            }
        }
        if weighted_total > 0 {
            best = best.max(weighted_hits as f64 / weighted_total as f64);
        }
    }

    // ⑤ 字符集重叠兜底（×0.8 刻意压低：单字重合最容易误报）
    if cn.len() >= 2 {
        let query_chars: std::collections::HashSet<char> = cn.into_iter().collect();
        let content_cn = cn_chars(&c);
        let content_set: std::collections::HashSet<char> = content_cn.into_iter().collect();
        let overlap = query_chars.iter().filter(|ch| content_set.contains(ch)).count();
        if !query_chars.is_empty() {
            best = best.max((overlap as f64 / query_chars.len() as f64) * 0.8);
        }
    }

    best
}

/// 相关性下限（对齐 Oracle 的 `relevance >= 0.25`）：低于它的条目不进结果。
pub const MIN_RELEVANCE: f64 = 0.25;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_is_zero() {
        assert_eq!(compute_relevance("任何内容", ""), 0.0);
        assert_eq!(compute_relevance("任何内容", "   "), 0.0);
    }

    #[test]
    fn single_char_query_is_neutral_half() {
        // 单字信息量太低：给 0.5 而不是 0，否则任何单字查询都召不回东西
        assert_eq!(compute_relevance("用户偏好中文", "文"), 0.5);
        assert_eq!(compute_relevance("完全无关", "x"), 0.5);
    }

    #[test]
    fn full_substring_is_one() {
        assert_eq!(compute_relevance("用户偏好紧凑的界面布局", "紧凑的界面"), 1.0);
        // 大小写不敏感
        assert_eq!(compute_relevance("Uses Rust For Backend", "rust for"), 1.0);
    }

    #[test]
    fn stop_words_do_not_inflate_relevance() {
        // 停用词被剔除后，「的了吗呢」这类查询不该与任意中文内容算出高相关
        let r = compute_relevance("今天的会议纪要讨论了架构", "的吗呢");
        assert!(r < MIN_RELEVANCE, "停用词不该撑起相关性，实际 {r}");
    }

    #[test]
    fn unrelated_content_is_low() {
        let r = compute_relevance("股市今天涨了百分之二", "用户偏好的图表库");
        assert!(r < MIN_RELEVANCE, "无关内容该低于阈值，实际 {r}");
    }

    #[test]
    fn related_but_not_verbatim_scores_above_threshold() {
        // 不是整串包含，但词都在：n-gram 与分词该把它抬到阈值之上
        let r = compute_relevance("用户习惯用中文沟通，偏好简洁回答", "中文沟通偏好");
        assert!(r >= MIN_RELEVANCE, "同主题不同措辞该过阈值，实际 {r}");
        assert!(r < 1.0, "不是整串包含不该给满分，实际 {r}");
    }

    #[test]
    fn english_word_segments_match() {
        // [a-z][a-z0-9]+ 成段：chart 命中、库不是英文段
        let r = compute_relevance("图表 chart 渲染用的是 ECharts", "chart");
        assert!(r >= 0.5, "英文词命中该有可观相关性，实际 {r}");
    }

    #[test]
    fn single_chinese_char_does_not_form_segment() {
        // Oracle 的中文段要求 {2,}：单字不配成段，否则任何含该字的记忆都算命中
        let segs = segments("图表库");
        assert!(segs.iter().any(|s| s == "图表库") || segs.iter().any(|s| s.len() >= 2));
        assert!(segs.iter().all(|s| s.chars().count() >= 2), "不该出现单字段：{segs:?}");
    }

    #[test]
    fn relevance_is_bounded_in_unit_interval() {
        let cases = [
            ("内容", "查询"),
            ("用户偏好中文回答所有问题", "中文回答"),
            ("aaaaaaaa", "aaaa"),
            ("图表", "chart"),
            ("", "任意"),
        ];
        for (content, query) in cases {
            let r = compute_relevance(content, query);
            assert!((0.0..=1.0).contains(&r), "内容「{content}」查询「{query}」越界：{r}");
            assert!(r.is_finite(), "相关性必须是有限值，不能出现 NaN");
        }
    }

    #[test]
    fn mixed_cjk_and_ascii_query_segments_correctly() {
        let segs = segments("用 echarts 画图");
        assert!(segs.contains(&"echarts".to_string()), "{segs:?}");
        // 「画图」是连续中文 ≥2，成段
        assert!(segs.iter().any(|s| s.contains("画图")), "{segs:?}");
    }
}
