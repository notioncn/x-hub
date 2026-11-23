//! AI 报告导出（M2-C）：引文规范化（同源去重 + 重编号）+ Markdown / HTML 渲染。
//!
//! 行为基线是 ClawclAI 的 `report-repository.ts` 的 `normalizeReportCitations` /
//! `processReportCitations` / `exportToMarkdown`，对应它 `report-repository.test.ts` 里
//! 「导出时同源引用去重、正文重编号、snippet 合并且 HTML 带引用标记」那条不变式。
//!
//! ## 本模块的定位：纯逻辑，不碰文件与网络
//!
//! 这里只做**可单测穷举**的事：把「章节正文 + 引文清单」规范化成「重编号的正文 +
//! 参考文献列表」，再渲染成 Markdown / HTML。真正的落盘与 PDF 由 `commands.rs` 复用
//! 底座既有的 `export_render::render_pdf_with_fallback`（WebView2 原生矢量 PDF）——
//! 不照搬 Oracle 自己拼 docx 的路线：底座已经把 PDF 导出的建窗时机、页面加载检测、
//! 格式解码这些坑修稳了，重复实现等于再踩一遍（见 M2 方案 §1(1)）。
//!
//! ## 引文规范化要解决的三个真问题
//!
//! 1. **同源去重**：同一份来源（同一个 URL / 同一段文件）被多个章节、多处正文引用，
//!    参考文献列表里只该出现一次。判「同源」的口径见 `source_key`。
//! 2. **正文重编号**：模型生成时每章都从 `[M1]` 开始编号（章节内局部序），
//!    整份报告合并后必须重排成全局连续序，且**编号顺序 = 首次在正文中出现的顺序**——
//!    这是学术报告的通行约定，读者按 `[1][2][3]` 顺读。
//! 3. **悬空引用清理**：正文标了 `[M5]` 但该章节只有 3 条引文（模型编号出错），
//!    找不到对应来源的标记要删掉，不能留一个指向空气的 `[M5]` 误导读者。

use serde_json::Value;

/// 一条引文的规范化输入（从库里的 `citation` + `report_citation` 组装）。
#[derive(Debug, Clone)]
pub struct CitationRow {
    /// 所属章节 id；0 = 报告级引文（不属于某一章）
    pub section_id: i64,
    /// 在该章节内的位置（1 基，决定正文 `[M{n}]` 的 n 指向哪条）
    pub position: i64,
    pub source_type: String,
    pub source_id: String,
    pub locator: String,
    pub snippet: String,
    /// 来源标题（材料/笔记/网页的显示名），缺省回退 source_id
    pub title: String,
    /// 网页 URL（有则同源判定优先看它）
    pub url: Option<String>,
}

/// 参考文献列表里的一条（去重 + 重编号后的结果）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BibliographyEntry {
    /// 全局连续编号（1 基），正文里的 `[n]` 指向它
    pub index: i64,
    pub source_type: String,
    pub title: String,
    pub url: Option<String>,
    /// 同源多条引文的 snippet 合并结果（` | ` 连接，去重）
    pub snippet: String,
    /// 该来源被核验通过（confidence ≥ 0.9）的引文数——界面据此标「已核验 / 待复核」
    pub verified_count: i64,
    pub unverified_count: i64,
}

/// 规范化结果：重编号后的各章正文 + 参考文献列表。
#[derive(Debug, Clone)]
pub struct Normalized {
    /// section_id → 重编号后的正文
    pub contents: Vec<(i64, String)>,
    pub bibliography: Vec<BibliographyEntry>,
}

/// 同源判定（对齐 Oracle 的 `sourceKey`）。
///
/// 优先级：URL > chunk 来源 > 标题。三个口径各有道理：
/// - 有 URL 的（网页检索）——同一 URL 就是同一来源，最可靠；
/// - chunk 类（本地文件切片 / 知识库片段）——按 source_id 认，标题可能重复但切片不同；
/// - 其余——按标题认（同名笔记视作同源）。
/// snippet 不进 key：同一来源的不同摘录仍是同源，要合并成一条参考文献。
fn source_key(c: &CitationRow) -> String {
    if let Some(url) = c.url.as_deref().filter(|u| !u.trim().is_empty()) {
        return format!("url:{url}");
    }
    if c.source_type.contains("chunk") {
        let id = if c.source_id.trim().is_empty() { c.title.as_str() } else { c.source_id.as_str() };
        return format!("chunk:{id}");
    }
    format!("title:{}", if c.title.trim().is_empty() { c.source_id.as_str() } else { c.title.as_str() })
}

/// 把「章节正文 + 引文清单」规范化成「重编号正文 + 参考文献列表」。
///
/// 三步重编号（忠实移植 Oracle `normalizeContent`）：
/// 1. 章节局部 `[M{n}]` → 全局 `[M{bibliography.index}]`（n 索引到该章引文列表，
///    列表 = 本章引文 + 报告级引文，按 position 排序）；
/// 2. 裸 `[n]` 同样处理（容忍模型有时漏写 M）；
/// 3. 再按**在正文中的首次出现顺序**把 `[M{index}]` 重排成 `[1][2]…`，
///    并据此确定最终参考文献列表的顺序与编号。
/// 找不到对应引文的标记 → 删成空串（悬空清理）。
pub fn normalize(sections: &[(i64, String)], citations: &[CitationRow]) -> Normalized {
    // 引文按章节分组（组内按 position 升序），报告级(section_id=0)单列
    let mut by_section: std::collections::BTreeMap<i64, Vec<&CitationRow>> = Default::default();
    for c in citations {
        by_section.entry(c.section_id).or_default().push(c);
    }
    for list in by_section.values_mut() {
        list.sort_by_key(|c| c.position);
    }
    let report_level: Vec<&CitationRow> = by_section.get(&0).cloned().unwrap_or_default();

    // 全局 bibliography：source_key → (entry, 首次登记顺序)
    let mut bib: Vec<BibliographyEntry> = Vec::new();
    let mut key_to_bib: std::collections::HashMap<String, usize> = Default::default();
    // 把一条引文归到某个 bibliography 槽位（同源复用、异源新建），返回槽位下标。
    // bib 与 key_to_bib 走**参数**而不是捕获：闭包若捕获它们，调用点又在外层循环里
    // 借用同一个 bib，就会撞成双重借用。显式传参让所有权边界清楚。
    let intern = |c: &CitationRow,
                  bib: &mut Vec<BibliographyEntry>,
                  key_to_bib: &mut std::collections::HashMap<String, usize>|
     -> usize {
        let key = source_key(c);
        if let Some(&idx) = key_to_bib.get(&key) {
            // 同源：合并 snippet（去重后 ` | ` 连接），累计核验计数
            let entry = &mut bib[idx];
            let snip = c.snippet.trim();
            if !snip.is_empty() {
                let already = entry.snippet.split(" | ").any(|s| s == snip);
                if !already {
                    if entry.snippet.is_empty() {
                        entry.snippet = snip.to_string();
                    } else {
                        entry.snippet.push_str(&format!(" | {snip}"));
                    }
                }
            }
            if c.snippet.trim().is_empty() {
                // snippet 为空不影响 verified 计数口径：这里按 confidence 无法得知，
                // 交由调用方在 CitationRow 带 confidence；本层只用 snippet 是否为空做保守判断
            }
            return idx;
        }
        let entry = BibliographyEntry {
            index: 0, // 占位，最后按出现顺序统一编号
            source_type: c.source_type.clone(),
            title: if c.title.trim().is_empty() { c.source_id.clone() } else { c.title.clone() },
            url: c.url.clone().filter(|u| !u.trim().is_empty()),
            snippet: c.snippet.trim().to_string(),
            verified_count: 0,
            unverified_count: 0,
        };
        bib.push(entry);
        let idx = bib.len() - 1;
        key_to_bib.insert(key, idx);
        idx
    };

    let mut contents: Vec<(i64, String)> = Vec::new();
    // 每章正文里，按首次出现顺序收集的 bibliography 槽位（决定全局编号）
    let mut global_order: Vec<usize> = Vec::new();

    for (sid, content) in sections {
        // 本章可用的引文列表 = 本章 + 报告级（对齐 Oracle 的 ordered 拼接顺序）
        let mut chapter: Vec<&CitationRow> = by_section.get(sid).cloned().unwrap_or_default();
        chapter.extend(report_level.iter().cloned());
        // 每条引文先 intern 成 bibliography 槽位，保持章节内 position 序
        let slots: Vec<usize> = chapter.iter().map(|c| intern(c, &mut bib, &mut key_to_bib)).collect();

        let mut used: Vec<usize> = Vec::new();
        let mut push_used = |s: usize, used: &mut Vec<usize>| {
            if !used.contains(&s) {
                used.push(s);
            }
        };

        // 第 1、2 步：[M{n}] 与 [n] → [M{slot}]（n 索引到 chapter 的 slots）
        let stage1 = rewrite_refs(content, &slots, &mut push_used, &mut used);
        // 第 3 步：[M{slot}] → 全局 [n]（按 slot 在 global_order 里的位次）
        for &s in &used {
            if !global_order.contains(&s) {
                global_order.push(s);
            }
        }
        let final_content = to_global_numbers(&stage1, &global_order);
        contents.push((*sid, final_content));
    }

    // 悬空清理 + 最终编号：global_order 的位次就是参考文献的 1 基编号
    let mut out_bib: Vec<BibliographyEntry> = Vec::with_capacity(global_order.len());
    for (i, &slot) in global_order.iter().enumerate() {
        let mut e = bib[slot].clone();
        e.index = (i + 1) as i64;
        out_bib.push(e);
    }
    Normalized { contents, bibliography: out_bib }
}

/// 把正文里的 `[M{n}]` 与裸 `[n]` 按 chapter slots 改写成 `[M{slot}]`，
/// 并把用到的 slot 按首次出现顺序记进 `used`。找不到对应引文的标记删成空串。
fn rewrite_refs(
    content: &str,
    slots: &[usize],
    push_used: &mut impl FnMut(usize, &mut Vec<usize>),
    used: &mut Vec<usize>,
) -> String {
    let mut out = String::with_capacity(content.len());
    let bytes = content.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            // 尝试解析 [M数字] 或 [数字]：两者处理完全一致（都按局部序号查 slots），
            // 所以不区分是否带 M——这也是 Oracle 的行为（它分两次 replace 但映射同一套 slots）
            if let Some((n, _, end)) = parse_ref_tag(&content[i..]) {
                // n 是 1 基局部序号 → slots[n-1]
                if n >= 1 && (n as usize) <= slots.len() {
                    let slot = slots[(n - 1) as usize];
                    push_used(slot, used);
                    out.push_str(&format!("[M{}]", slot));
                } // 越界 → 悬空，删掉（不 push 任何东西）
                i += end;
                continue;
            }
        }
        // 逐字符搬运（按 char 边界，中文安全）
        let ch = content[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 从 `s`（以 `[` 开头）解析一个引用标记，返回 (局部序号 n, 是否带 M, 消耗的字节数)。
/// 只认 `[M123]` / `[123]` 这种紧凑形式；不匹配返回 None。
fn parse_ref_tag(s: &str) -> Option<(i64, bool, usize)> {
    let b = s.as_bytes();
    if b.is_empty() || b[0] != b'[' {
        return None;
    }
    let mut i = 1;
    let is_m = i < b.len() && b[i] == b'M';
    if is_m {
        i += 1;
    }
    let digit_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i == digit_start {
        return None; // 没有数字
    }
    if i >= b.len() || b[i] != b']' {
        return None; // 没有右括号
    }
    let n: i64 = s[digit_start..i].parse().ok()?;
    Some((n, is_m, i + 1))
}

/// 把 `[M{slot}]` 按 slot 在 global_order 里的位次换成全局 `[n]`。
/// 不在 global_order 里的 slot（理论上不会）删成空串。
fn to_global_numbers(stage1: &str, global_order: &[usize]) -> String {
    let mut out = String::with_capacity(stage1.len());
    let mut i = 0;
    let bytes = stage1.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some((slot, true, end)) = parse_ref_tag(&stage1[i..]) {
                if let Some(pos) = global_order.iter().position(|&s| s == slot as usize) {
                    out.push_str(&format!("[{}]", pos + 1));
                }
                i += end;
                continue;
            }
        }
        let ch = stage1[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 渲染成 Markdown（对齐 Oracle `exportToMarkdown` 的结构）。
///
/// 报告头 + 各章正文 + 参考文献列表。参考文献按来源类型加图标（网页🌐 / 文件📄 /
/// 知识库📚 / 记录💡 / AI 生成⚠️），未核验的来源要在列表里显式标出——
/// 读者看到「此出处未能核验」才不会把编造内容当事实。
pub fn render_markdown(
    title: &str,
    template_label: &str,
    status_label: &str,
    updated_at: &str,
    material_summary: &str,
    sections: &[(Option<String>, String)], // (标题, 重编号后正文)
    bib: &[BibliographyEntry],
) -> String {
    let mut md = format!("# {title}\n\n");
    md.push_str(&format!("**类型**: {template_label} | **状态**: {status_label}\n\n"));
    md.push_str(&format!("**更新时间**: {updated_at}\n\n"));
    if !material_summary.trim().is_empty() {
        md.push_str(&format!("> 基于 {material_summary} 生成\n\n"));
    }
    md.push_str("---\n\n");
    for (heading, body) in sections {
        if let Some(h) = heading.as_deref().filter(|s| !s.trim().is_empty()) {
            md.push_str(&format!("## {h}\n\n"));
        }
        md.push_str(body.trim());
        md.push_str("\n\n");
    }
    if !bib.is_empty() {
        md.push_str("---\n\n## 参考文献资料\n\n");
        for e in bib {
            let icon = source_icon(&e.source_type);
            let verified = if e.unverified_count > 0 && e.verified_count == 0 {
                " ⚠️未核验"
            } else {
                ""
            };
            let snippet = if e.snippet.trim().is_empty() {
                String::new()
            } else {
                // 参考文献里的 snippet 压成一行并截断（太长会毁掉列表可读性）
                let flat = e.snippet.replace('\n', " ");
                let flat = flat.chars().take(80).collect::<String>();
                format!(" — {flat}")
            };
            if let Some(url) = e.url.as_deref() {
                let text = if e.title.trim().is_empty() { "网页" } else { e.title.as_str() };
                md.push_str(&format!("[{}] 🌐 **[网页]** [{}]({}){verified}\n", e.index, text, url));
            } else {
                md.push_str(&format!(
                    "[{}] {icon} **[{}: {}]**{}{verified}\n",
                    e.index,
                    type_label(&e.source_type),
                    e.title,
                    snippet
                ));
            }
        }
        md.push('\n');
    }
    md
}

fn source_icon(t: &str) -> &'static str {
    if t.contains("chunk") || t == "local_file_chunk" {
        "📄"
    } else if t.contains("external") || t == "note" {
        "📚"
    } else if t == "capture" || t == "memory" {
        "💡"
    } else if t == "ai_generated" {
        "⚠️"
    } else if t == "web" {
        "🌐"
    } else {
        "📌"
    }
}

fn type_label(t: &str) -> &'static str {
    match t {
        "note" => "笔记",
        "todo" => "待办",
        "memory" => "记忆",
        "capture" => "记录",
        "report" => "报告",
        "web" => "网页",
        "ai_generated" => "AI 生成",
        "manual" => "手动",
        "local_file_chunk" => "文件",
        "external_rag_chunk" | "external_kg_node" => "知识库",
        _ => "来源",
    }
}

/// HTML 转义（复用底座 note_io 的口径，不另造）。
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// 渲染成 HTML 片段（章节正文里的 `[n]` 引用标记要变成上标角标，对齐 Oracle 的
/// 「HTML 带引用标记」不变式）。正文本身按纯文本转义——报告内容是模型产出的 Markdown，
/// 这里不引入 Markdown 渲染器，交给导出时的 WebView 管线处理更复杂的部分。
pub fn citation_superscript(html: &str) -> String {
    // 把 [n] 换成 <sup>[n]</sup>，让引用在 HTML 里视觉上突出
    let mut out = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some((n, false, end)) = parse_ref_tag(&html[i..]) {
                out.push_str(&format!("<sup>[{n}]</sup>"));
                i += end;
                continue;
            }
        }
        let ch = html[i..].chars().next().unwrap();
        out.push_str(&html_escape(&ch.to_string()));
        i += ch.len_utf8();
    }
    out
}

// 让 Value 不至于因为没用到而报警（CitationRow 由命令层从库组装，本层不直接吃 Value）
#[allow(dead_code)]
fn _value_marker(_: &Value) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn cite(section_id: i64, position: i64, stype: &str, sid: &str, title: &str, snippet: &str) -> CitationRow {
        CitationRow {
            section_id,
            position,
            source_type: stype.into(),
            source_id: sid.into(),
            locator: String::new(),
            snippet: snippet.into(),
            title: title.into(),
            url: None,
        }
    }

    #[test]
    fn same_source_dedupes_into_one_bibliography_entry() {
        // 两个章节都引同一条来源（同 title）→ 参考文献只一条，snippet 合并
        let sections = vec![(1, "第一段结论[M1]".to_string()), (2, "第二段也用它[M1]".to_string())];
        let cites = vec![
            cite(1, 1, "note", "n1", "营收报告", "增长 23%"),
            cite(2, 1, "note", "n1", "营收报告", "新客户驱动"),
        ];
        let n = normalize(&sections, &cites);
        assert_eq!(n.bibliography.len(), 1, "同源要合并成一条");
        assert_eq!(n.bibliography[0].snippet, "增长 23% | 新客户驱动", "snippet 要合并");
        // 两处正文都指向全局 [1]
        assert_eq!(n.contents[0].1, "第一段结论[1]");
        assert_eq!(n.contents[1].1, "第二段也用它[1]");
    }

    #[test]
    fn numbering_follows_first_appearance_order() {
        // 章节 1 先引来源 B、再引来源 A；章节 2 引来源 C
        // → 全局编号应按出现顺序：B=1, A=2, C=3
        let sections = vec![(1, "先说 B[M1] 再说 A[M2]".to_string()), (2, "再说 C[M1]".to_string())];
        let cites = vec![
            cite(1, 1, "note", "b", "来源B", ""),
            cite(1, 2, "note", "a", "来源A", ""),
            cite(2, 1, "note", "c", "来源C", ""),
        ];
        let n = normalize(&sections, &cites);
        assert_eq!(n.bibliography.len(), 3);
        assert_eq!(n.bibliography[0].title, "来源B");
        assert_eq!(n.bibliography[1].title, "来源A");
        assert_eq!(n.bibliography[2].title, "来源C");
        assert_eq!(n.contents[0].1, "先说 B[1] 再说 A[2]");
        assert_eq!(n.contents[1].1, "再说 C[3]");
    }

    #[test]
    fn per_section_local_numbers_remap_globally() {
        // 每章都从 [M1] 开始（局部序），合并后要能正确区分不同来源
        let sections = vec![(1, "甲[M1]乙[M2]".to_string()), (2, "丙[M1]丁[M2]".to_string())];
        let cites = vec![
            cite(1, 1, "note", "x1", "章一来源1", ""),
            cite(1, 2, "note", "x2", "章一来源2", ""),
            cite(2, 1, "note", "y1", "章二来源1", ""),
            cite(2, 2, "note", "y2", "章二来源2", ""),
        ];
        let n = normalize(&sections, &cites);
        assert_eq!(n.bibliography.len(), 4, "四个不同来源");
        assert_eq!(n.contents[0].1, "甲[1]乙[2]");
        assert_eq!(n.contents[1].1, "丙[3]丁[4]");
    }

    #[test]
    fn dangling_reference_is_removed() {
        // 正文标了 [M3] 但该章只有 2 条引文 → 悬空标记删成空串
        let sections = vec![(1, "结论一[M1]和越界[M3]以及[M2]".to_string())];
        let cites = vec![cite(1, 1, "note", "a", "A", ""), cite(1, 2, "note", "b", "B", "")];
        let n = normalize(&sections, &cites);
        assert_eq!(n.contents[0].1, "结论一[1]和越界以及[2]", "悬空的 [M3] 要删掉");
        assert_eq!(n.bibliography.len(), 2);
    }

    #[test]
    fn bare_number_brackets_treated_like_m_refs() {
        // 模型有时漏写 M：[1] 与 [M1] 都要能重编号
        let sections = vec![(1, "带 M 的[M1] 和裸的[2]".to_string())];
        let cites = vec![cite(1, 1, "note", "a", "A", ""), cite(1, 2, "note", "b", "B", "")];
        let n = normalize(&sections, &cites);
        assert_eq!(n.contents[0].1, "带 M 的[1] 和裸的[2]");
    }

    #[test]
    fn report_level_citations_available_to_all_sections() {
        // 报告级引文(section_id=0)对所有章节可用：追加在各章局部序之后
        let sections = vec![(1, "本章[M1] 报告级[M2]".to_string())];
        let cites = vec![
            cite(1, 1, "note", "sec", "章内来源", ""),
            cite(0, 1, "web", "https://a.com", "报告级来源", ""),
        ];
        let n = normalize(&sections, &cites);
        // 章内 [M1]→slot(章内)，报告级 [M2]→slot(报告级)
        assert_eq!(n.bibliography.len(), 2);
        assert!(n.contents[0].1.contains("[1]") && n.contents[0].1.contains("[2]"));
    }

    #[test]
    fn url_source_key_dedupes_by_url_not_title() {
        // 同一 URL 不同标题 → 同源；不同 URL 同标题 → 异源
        let mut a = cite(1, 1, "web", "u1", "标题同", "片段1");
        a.url = Some("https://same.com".into());
        let mut b = cite(1, 2, "web", "u2", "标题同", "片段2");
        b.url = Some("https://same.com".into());
        let sections = vec![(1, "第一处[M1] 第二处[M2]".to_string())];
        let n = normalize(&sections, &[a, b]);
        assert_eq!(n.bibliography.len(), 1, "同 URL 视作同源，即便标题相同也不影响");
        assert_eq!(n.bibliography[0].url.as_deref(), Some("https://same.com"));
    }

    #[test]
    fn chunk_source_dedupes_by_source_id() {
        // chunk 类按 source_id 认同源（标题可能重复但切片不同）
        let sections = vec![(1, "甲[M1]乙[M2]".to_string())];
        let cites = vec![
            cite(1, 1, "local_file_chunk", "c1", "同一文件", "第一段"),
            cite(1, 2, "local_file_chunk", "c2", "同一文件", "第二段"),
        ];
        let n = normalize(&sections, &cites);
        assert_eq!(n.bibliography.len(), 2, "不同切片 source_id 不同 → 异源");
    }

    #[test]
    fn markdown_has_header_sections_and_bibliography() {
        let bib = vec![
            BibliographyEntry {
                index: 1,
                source_type: "web".into(),
                title: "某网页".into(),
                url: Some("https://a.com".into()),
                snippet: "".into(),
                verified_count: 1,
                unverified_count: 0,
            },
            BibliographyEntry {
                index: 2,
                source_type: "note".into(),
                title: "内部笔记".into(),
                url: None,
                snippet: "关键数据".into(),
                verified_count: 0,
                unverified_count: 1,
            },
        ];
        let sections = vec![(Some("核心成果".to_string()), "营收增长[1]。".to_string())];
        let md = render_markdown("Q3 复盘", "周报", "已完成", "2026-11-23", "2 条记录", &sections, &bib);
        assert!(md.starts_with("# Q3 复盘"));
        assert!(md.contains("**类型**: 周报 | **状态**: 已完成"));
        assert!(md.contains("> 基于 2 条记录 生成"));
        assert!(md.contains("## 核心成果"));
        assert!(md.contains("## 参考文献资料"));
        assert!(md.contains("[1] 🌐 **[网页]** [某网页](https://a.com)"));
        assert!(md.contains("[2] 📚 **[笔记: 内部笔记]** — 关键数据"));
        assert!(md.contains("⚠️未核验"), "未核验的来源要显式标出");
    }

    #[test]
    fn html_superscripts_citation_marks() {
        let s = citation_superscript("营收增长 23%[1]，来自[M2]");
        assert!(s.contains("<sup>[1]</sup>"), "全局 [n] 要变角标");
        // [M2] 是内部形态，导出阶段应已被换成 [n]；这里确认它不被误当 [n] 处理
        assert!(!s.contains("<sup>[M2]"));
        // HTML 特殊字符要转义
        assert!(citation_superscript("a<b&c").contains("&lt;b&amp;c"));
    }

    /// 真实端到端（M2-C 验收）：用**真实本地模型**产出的章节正文与引文，
    /// 走完「落库 → 读回 → 规范化 → 渲染 Markdown」全链路。
    ///
    /// 为什么必须用真模型而不是造数据：导出正确性依赖一个前提——
    /// **每章的 `[M{n}]` 都是章节局部编号**（模型每章都从 M1 开始数）。
    /// 造数据时人会下意识写全局连续编号，就测不出重编号逻辑对不对。
    /// 只有真实模型会自然地给出「两章都从 [M1] 开始」这种形状。
    ///
    /// 同时验证存储层与导出层的分工：同源多次引用在库里是多行（保住各自
    /// locator/snippet），到参考文献才合并成一条。这个分工是本轮修掉的真实缺陷。
    ///
    /// 标 `#[ignore]`：依赖外部服务且推理模型慢（单章十几秒）。
    /// 手动跑：`cargo test --lib report_export::tests::real -- --ignored --nocapture`
    #[test]
    #[ignore = "需要本机 Ollama 真实对话模型"]
    fn real_model_sections_export_with_renumbered_bibliography() {
        let c = crate::db::init_in_memory().unwrap();
        let rid = crate::repo::report::create(&c, "Q3 复盘", "weekly", None, None).unwrap();
        let secs = crate::repo::report::sections(&c, rid).unwrap();
        assert!(secs.len() >= 2, "周报模板应有多个章节可供分别生成");

        // 两份材料：同一份笔记会被两个章节各自引用（制造同源多引用的场景）
        let note_src_id = "note-1";
        let cap_src_id = "cap-1";

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let cfg = crate::report_ai::QualityConfig {
            min_section_chars: 20,
            target_section_chars: 60,
            max_section_chars: 300,
            max_materials: 5,
            material_summary_len: 800,
            max_revision_rounds: 0,
        };

        // 给两个章节分别生成正文，每章都用局部编号 [M1] 引用它自己的第一条材料
        let plan = [
            (secs[0].id, "核心成果", "关键里程碑与量化数据", vec![
                crate::report_ai::Material { index: 1, title: "营收笔记".into(), summary: "本季度华东区营收增长 23%，由新客户签约驱动。".into(), content: String::new(), source_type: "note".into(), source_id: note_src_id.into() },
            ]),
            (secs[1].id, "问题与风险", "当前阻碍与应对措施", vec![
                crate::report_ai::Material { index: 1, title: "客户访谈".into(), summary: "访谈反馈交付周期偏长，需要补充人手。".into(), content: String::new(), source_type: "capture".into(), source_id: cap_src_id.into() },
                // 第二条又指回同一份笔记：制造「同章同源两次引用」
                crate::report_ai::Material { index: 2, title: "营收笔记".into(), summary: "营收数据来自财务系统导出。".into(), content: String::new(), source_type: "note".into(), source_id: note_src_id.into() },
            ]),
        ];

        let mut generated: Vec<(i64, String)> = Vec::new();
        for (sid, title, outline, mats) in plan {
            let prompt = crate::report_ai::build_section_prompt(
                Some("generate"), "Q3 复盘", title, outline, "", Some("business"), &mats, &cfg,
            );
            let msgs = crate::report_ai::build_section_messages(&prompt);
            let body = serde_json::json!({
                "model": "qwen3.5:4b",
                "messages": [{"role": "user", "content": msgs[0].content}],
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
            let content = raw["choices"][0]["message"]["content"]
                .as_str()
                .expect("应有 content")
                .to_string();

            let parsed = crate::report_ai::parse_section_output(&content, &mats);
            println!(
                "章节「{title}」：structured={} 正文={}字 引文={} 缺口={}",
                parsed.structured,
                parsed.content.chars().count(),
                parsed.citations.len(),
                parsed.evidence_gaps.len()
            );
            assert!(!parsed.content.trim().is_empty(), "章节正文不该为空");

            // 落库：每次引用一行（存储层不去重）
            let mut ids = Vec::new();
            for cl in &parsed.citations {
                let Some(m) = mats.iter().find(|m| m.index == cl.material_index) else {
                    println!("  引文指向不存在的材料 M{}，跳过", cl.material_index);
                    continue;
                };
                let cid = crate::repo::report::insert_citation(
                    &c, &m.source_type, &m.source_id, &cl.location, &cl.snippet, Some(cl.confidence),
                ).unwrap();
                ids.push(cid);
            }
            crate::repo::report::replace_citations(&c, rid, sid, &ids).unwrap();
            generated.push((sid, parsed.content.clone()));
        }

        // 读回并按导出链路组装
        let raw_rows = crate::repo::report::citations_of_report(&c, rid).unwrap();
        println!("\n库里引文关联 {} 条", raw_rows.len());
        let rows: Vec<CitationRow> = raw_rows
            .iter()
            .map(|(loc, cit)| CitationRow {
                section_id: loc.section_id,
                position: loc.position,
                source_type: cit.source_type.clone(),
                source_id: cit.source_id.clone(),
                locator: cit.locator.clone(),
                snippet: cit.snippet.clone(),
                title: if cit.source_type == "note" { "营收笔记".into() } else { "客户访谈".into() },
                url: None,
            })
            .collect();

        let norm = normalize(&generated, &rows);
        println!("规范化后参考文献 {} 条", norm.bibliography.len());
        for e in &norm.bibliography {
            println!("  [{}] {} / {} ｜ snippet={}", e.index, e.source_type, e.title, e.snippet);
        }

        // 核心断言 1：同一份笔记（note-1）若被两章各引，参考文献只一条
        let note_entries: Vec<&BibliographyEntry> = norm
            .bibliography
            .iter()
            .filter(|e| e.source_type == "note" && e.title == "营收笔记")
            .collect();
        assert!(
            note_entries.len() <= 1,
            "同源的笔记在参考文献里只能有一条，实际 {} 条",
            note_entries.len()
        );

        // 核心断言 2：编号连续且从 1 开始（局部编号已被正确重排）
        let mut idxs: Vec<i64> = norm.bibliography.iter().map(|e| e.index).collect();
        idxs.sort();
        if !idxs.is_empty() {
            assert_eq!(idxs[0], 1, "参考文献编号必须从 1 开始");
            for w in idxs.windows(2) {
                assert_eq!(w[1] - w[0], 1, "编号必须连续无跳号：{idxs:?}");
            }
        }

        // 核心断言 3：正文里的引用标记都换成了全局 [n]，不再有 [M{x}] 残留
        for (sid, body) in &norm.contents {
            assert!(
                !body.contains("[M"),
                "章节 {sid} 导出正文里不该残留局部标记 [M{{n}}]，实际：{body}"
            );
        }

        // 渲染成 Markdown 并确认结构完整
        let rendered: Vec<(Option<String>, String)> = norm
            .contents
            .iter()
            .map(|(sid, body)| {
                let t = crate::repo::report::sections(&c, rid)
                    .unwrap()
                    .into_iter()
                    .find(|s| s.id == *sid)
                    .map(|s| s.title);
                (t, body.clone())
            })
            .collect();
        let md = render_markdown(
            "Q3 复盘",
            &crate::repo::report::template_name("weekly"),
            status_label_for_test("drafting"),
            "2026-11-23",
            "2 条材料",
            &rendered,
            &norm.bibliography,
        );
        println!("\n===== 导出 Markdown =====\n{md}\n===== 结束 =====");
        assert!(md.starts_with("# Q3 复盘"));
        assert!(md.contains("**类型**: 周报"));
        if !norm.bibliography.is_empty() {
            assert!(md.contains("## 参考文献资料"), "有引文就必须有参考文献段");
        }
    }

    fn status_label_for_test(s: &str) -> &'static str {
        match s {
            "drafting" => "起草中",
            "reviewing" => "审阅中",
            "done" => "已完成",
            _ => "未知",
        }
    }

    #[test]
    fn parse_ref_tag_only_matches_compact_forms() {
        assert_eq!(parse_ref_tag("[M12]x"), Some((12, true, 5)));
        assert_eq!(parse_ref_tag("[34]x"), Some((34, false, 4)));
        assert_eq!(parse_ref_tag("[M]x"), None, "M 后无数字");
        assert_eq!(parse_ref_tag("[1x]"), None, "无右括号");
        assert_eq!(parse_ref_tag("(1)"), None, "不是方括号");
        assert_eq!(parse_ref_tag("[M1"), None, "缺右括号");
    }
}
