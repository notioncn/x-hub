//! AI 报告编排（M2-B）：prompt 组装、模型输出解析、**引文核验（防幻觉）**、客观质量评估。
//!
//! 行为基线是 ClawclAI 的 `services/report-ai-service.ts`（844 行）。
//!
//! ## 本模块的定位：纯逻辑，不发请求
//!
//! 这里只做**可以单测穷举**的事：拼 prompt、解析 `<SECTION_CONTENT>` / `<SECTION_METADATA>`、
//! 核验引文、算质量分。真正的模型调用在 `commands.rs` 的报告命令里，复用
//! `chat::stream_chat_ex_with_cancel`（底座已有的 OpenAI 兼容流式通道，带中断旗标）。
//!
//! 这么切的理由：模型输出是不可信输入，解析与核验的每一条分支都必须有测试覆盖——
//! 混在网络请求里就没法单测（Oracle 那 844 行里最难维护的正是这部分）。
//!
//! ## 与 Oracle 的两处口径差异
//!
//! 1. **配置来源**：Oracle 用 `process.env.STUDIO_*` 读质量参数，并硬编码 DashScope 模型名
//!    （`qwen-turbo` / `qwen-plus`）。那是 Electron 应用的习惯，用户改不到；而且模型名
//!    绑死供应商，换个 provider 就全废。底座放进 `AppConfig`（设置页可调、落盘可迁移），
//!    模型走 `commands::resolve_note_ai_model` 同款解析（平台额度 / 自备模型 / 默认回落）。
//! 2. **引文核验是硬要求而不是建议**：`verify_citations` 把「snippet 是否真出现在材料里」
//!    量化成 confidence（0.9 / 0.3），这是整个报告功能里唯一能挡住 AI 编造出处的机制。
//!    详见该函数注释。

use serde_json::{json, Value};

/// 系统提示（逐字对齐 Oracle `REPORT_SYSTEM_PROMPT`）。
///
/// 这句话同时承担三件事，删任何一件都会让行为退化：
/// - 「基于材料写作，不编造事实」= 事实约束；
/// - 「使用 [M编号] 标注引用」= 让引文可被机器核验（没有固定格式就没法 verify）；
/// - 「无法核验的信息写入证据缺口」= 给模型一条**诚实的出路**。最后这条最关键：
///   如果模型只能说「有」或「没有」，它遇到材料不足时只会编；告诉它可以声明缺口，
///   它才可能把「我这里证据不够」说出来。
pub const SYSTEM_PROMPT: &str =
    "你是专业报告写作助手。基于材料写作，不编造事实；使用 [M编号] 标注引用，无法核验的信息写入证据缺口。";

/// 章节输出格式（逐字对齐 Oracle `SECTION_OUTPUT_SCHEMA`）。
///
/// 用 XML 风格标签而不是纯 JSON，是因为正文里本来就可能含 `{` `}`（代码块、JSON 示例）；
/// 让模型把正文放进标签、把结构化元数据放进标签内的 JSON，解析才不会互相咬。
pub const SECTION_OUTPUT_SCHEMA: &str = r#"<SECTION_CONTENT>
正文
</SECTION_CONTENT>
<SECTION_METADATA>
{"citations":[{"material_index":1,"snippet":"材料原文片段","location":"第一段"}],"evidence_gaps":[]}
</SECTION_METADATA>"#;

/// 7 种操作 → 指令句（逐字对齐 Oracle `buildSectionPrompt` 的 instructions 表）。
pub const OPERATIONS: &[(&str, &str)] = &[
    ("generate", "请生成以下章节的正文内容。"),
    ("rewrite", "请重写以下章节内容，保持核心观点但改善表达和结构。"),
    ("expand", "请扩写以下内容，增加更多细节、例子和论证，但保持核心观点不变。"),
    ("compress", "请压缩以下内容，保留核心信息，删除冗余表述，使其更加精炼。"),
    ("polish", "请润色以下内容，改善表达、修正语法，使其更加流畅专业。"),
    ("formal", "请将以下内容改写为正式、专业的商务风格。"),
    ("casual", "请将以下内容改写为轻松、易读的风格。"),
];

/// 4 种文风（对齐 Oracle `ReportStyle`）。
pub const STYLES: &[&str] = &["business", "academic", "simple", "detailed"];

/// 操作是否合法。非法值**回退到 generate 而不是报错**：
/// 操作名可能来自前端旧版本或模型的自由发挥，拒掉会让整次生成失败，
/// 而回退到「生成」是最无害的降级（用户顶多没拿到「润色」效果）。
fn normalize_operation(op: Option<&str>) -> &'static str {
    match op {
        Some(o) => OPERATIONS
            .iter()
            .find(|(k, _)| *k == o)
            .map(|(_, v)| *v)
            .unwrap_or_else(|| OPERATIONS[0].1),
        None => OPERATIONS[0].1,
    }
}

/// 一条材料（喂给模型的形态）。
///
/// **不提供 `Default`**：默认的 `source_type` 是空串，而落库时 `citation.source_type`
/// 有 CHECK 枚举约束——空串会被直接拒。允许构造出「能编译、存不进库」的材料，
/// 等于把错误从编译期推到运行期。所有字段都由调用方显式填。
#[derive(Debug, Clone)]
pub struct Material {
    /// 编号：prompt 里显示成 `[M{index}]`，模型引用时也写这个编号
    pub index: i64,
    pub title: String,
    /// 优先用 summary，没有才用 content（对齐 Oracle `material.summary || material.content`）
    pub summary: String,
    pub content: String,
    /// 来源类型：必须是 `citation.source_type` 的合法枚举值（note/todo/capture/…）。
    /// 落库时直接进 citation 表，所以这里不能是「captures」这类分组名。
    pub source_type: String,
    /// 来源实体标识：笔记 id / capture_id / chunk_id / URL……
    /// **引文能落库全靠这一列**：模型只认 `[M{index}]`，落库要把它映射回具体实体。
    /// 缺了它引文就只能进返回 JSON、进不了库，导出的参考文献永远是空的。
    pub source_id: String,
}

/// 质量参数（一次读取，避免拼 prompt 时反复 `config::load()`）。
#[derive(Debug, Clone, Copy)]
pub struct QualityConfig {
    pub min_section_chars: i64,
    pub target_section_chars: i64,
    pub max_section_chars: i64,
    pub max_materials: i64,
    pub material_summary_len: i64,
    /// **预留、尚未接线**：本层的 `evaluate_quality` 已能给出 issues，但「拿 issues 回喂
    /// 模型再改一轮」需要重复走流式调用、界面还要能区分第几轮的 chunk，属后续范围。
    /// 之所以先留字段：它与 prompt 里的字数要求同源，一起定下来才不会两头漂移。
    /// 但**改这个数当前不会产生自动修订**——它不参与任何逻辑，不是 bug 是未实现。
    pub max_revision_rounds: i64,
}

impl QualityConfig {
    pub fn load() -> Self {
        let c = crate::config::load();
        Self {
            min_section_chars: c.report_min_section_chars.max(1),
            target_section_chars: c.report_target_section_chars.max(1),
            max_section_chars: c.report_max_section_chars.max(1),
            max_materials: c.report_max_materials.clamp(1, 50),
            material_summary_len: c.report_material_summary_len.clamp(50, 20_000),
            max_revision_rounds: c.report_max_revision_rounds.clamp(0, 3),
        }
    }
}

/// 拼「可用材料」段（对齐 Oracle `buildMaterials`）。
///
/// 两个上限都是必要的：`max_materials` 防材料太多把 prompt 撑爆，
/// `material_summary_len` 防单条材料是十万字长文。超出的材料**直接丢弃**——
/// 宁可少引几条，也不要让一次请求因为超长而失败。
fn build_materials(materials: &[Material], cfg: &QualityConfig) -> String {
    if materials.is_empty() {
        return "（无材料）".to_string();
    }
    let mut parts = Vec::new();
    for m in materials.iter().take(cfg.max_materials as usize) {
        // 按字符截断而不是字节：材料是中文时按字节切会劈开汉字产生乱码
        let text: String = m
            .summary
            .chars()
            .chain(m.content.chars())
            .take(cfg.material_summary_len as usize)
            .collect();
        // 上面这条链是「先 summary 再 content」拼起来截总长；
        // Oracle 是 `(summary || content).slice(0, len)`，语义一致
        let body = if text.trim().is_empty() { "（无摘要）" } else { text.as_str() };
        let title = if m.title.trim().is_empty() {
            format!("材料 {}", m.index)
        } else {
            m.title.clone()
        };
        parts.push(format!("### [M{}] {}\n{}", m.index, title, body));
    }
    parts.join("\n\n")
}

/// 拼章节生成/改写的 user prompt（对齐 Oracle `buildSectionPrompt`）。
#[allow(clippy::too_many_arguments)]
pub fn build_section_prompt(
    operation: Option<&str>,
    report_title: &str,
    section_title: &str,
    section_outline: &str,
    existing_content: &str,
    style: Option<&str>,
    materials: &[Material],
    cfg: &QualityConfig,
) -> String {
    let instruction = normalize_operation(operation);
    let style = match style {
        Some(s) if STYLES.contains(&s) => s,
        // 非法文风回退 business（对齐 Oracle 的默认值），不报错
        _ => "business",
    };
    // 只有非 generate 操作才带「现有内容」：generate 时塞一段旧正文反而会误导模型去改写它
    let existing = if !existing_content.trim().is_empty() && operation != Some("generate") {
        format!("\n## 现有内容\n{existing_content}\n")
    } else {
        String::new()
    };
    let outline = if section_outline.trim().is_empty() {
        String::new()
    } else {
        format!("## 章节大纲\n{section_outline}\n")
    };
    let title = if report_title.trim().is_empty() { "未命名报告" } else { report_title };

    format!(
        "{instruction}

## 报告标题
{title}

## 章节标题
{section_title}

{outline}## 写作要求
- 风格：{style}
- 正文目标 {target} 字，至少 {min} 字，不超过 {max} 字。
- 引用材料时使用 [M{{index}}] 格式。
{existing}## 可用材料
{mats}

请只输出以下格式：
{schema}",
        target = cfg.target_section_chars,
        min = cfg.min_section_chars,
        max = cfg.max_section_chars,
        mats = build_materials(materials, cfg),
        schema = SECTION_OUTPUT_SCHEMA,
    )
}

/// 组装章节生成的消息序列（**底座口径：不用独立 system 消息**）。
///
/// Oracle 把约束放在独立的 `role: 'system'` 消息里。底座既有代码（`ai_transform_note`）
/// 的口径是**指令与内容合进一条 user 消息**，注释写明了理由：
/// `stream_chat` 的消息层只保证 user/assistant 两角色，不依赖各供应商对 system 消息的兼容度。
/// 这条口径对本功能尤其重要：报告要支持本地模型（Ollama 等），而本地模型的
/// system 消息支持参差不齐——有的直接忽略，有的把 system 内容当普通上文。
/// 用独立 system 消息会让「不编造事实、要标注引用」这些约束在本地模型上**静默失效**，
/// 而失效的表现是报告看起来正常、引文全是编的，极难察觉。
///
/// 所以这里把 SYSTEM_PROMPT 前置进同一条 user 消息，用分隔线与任务正文隔开。
pub fn build_section_messages(prompt: &str) -> Vec<crate::models::ChatMessage> {
    let combined = format!("{SYSTEM_PROMPT}\n\n---\n\n{prompt}");
    vec![crate::models::ChatMessage {
        id: 0,
        session_id: 0,
        turn_id: None,
        role: "user".into(),
        content: combined,
        tool_calls: None,
        tool_call_id: None,
        tool_name: None,
        tool_status: None,
        created_at: String::new(),
    }]
}

// ---------------------------------------------------------------------------
// 引文核验（防幻觉的核心机制）
// ---------------------------------------------------------------------------

/// 一条引文声明（模型输出解析出来的）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CitationClaim {
    /// 模型声称引用的材料编号（1 基）
    pub material_index: i64,
    /// 模型声称摘自材料的原文片段
    pub snippet: String,
    /// 在章节里的位置描述
    pub location: String,
    /// 核验结果：snippet 真在该材料里 = 0.9，否则 = 0.3
    pub confidence: f64,
}

/// **核验引文：snippet 必须真的出现在对应材料里**（对齐 Oracle `verifyCitations`）。
///
/// 这是整个报告功能里唯一能挡住「AI 编造出处」的机制。报告的可信度建立在引文上：
/// 读者看到 `[M2]` 会去查材料 2，如果材料 2 里根本没有那句话，整份报告的公信力就崩了——
/// 而这恰恰是模型最擅长犯的错（它会生成一个格式完全正确、内容却是凭空捏造的引用）。
///
/// 判定口径（与 Oracle 一致）：
/// - snippet 非空 **且** 是该材料 `content`（没有 content 则 `summary`）的子串 → confidence 0.9
/// - 否则 → 0.3
///
/// 为什么是 0.3 而不是 0：snippet 可能对不上但**材料本身相关**（模型做了改写或摘错段）。
/// 判 0 等于宣布这条引用无价值，界面就没法提示用户「这条出处对不上，请人工复核」；
/// 0.3 是「可疑、需复核」的标记，比「错误」更贴合实际情况。
///
/// 注意 `material_index` 越界（模型编了个不存在的编号）也走 0.3 分支——
/// 查不到材料自然对不上 snippet，不需要单独处理。这个函数对任意输入都不 panic。
pub fn verify_citations(claims: &[CitationClaim], materials: &[Material]) -> Vec<CitationClaim> {
    claims
        .iter()
        .map(|c| {
            // index 是 1 基：M1 → materials[0]
            let material = materials.iter().find(|m| m.index == c.material_index);
            let haystack = match material {
                Some(m) if !m.content.trim().is_empty() => m.content.as_str(),
                Some(m) => m.summary.as_str(),
                None => "",
            };
            let snippet = c.snippet.trim();
            let ok = !snippet.is_empty() && haystack.contains(snippet);
            CitationClaim {
                confidence: if ok { 0.9 } else { 0.3 },
                ..c.clone()
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 证据缺口
// ---------------------------------------------------------------------------

/// 归一化模型给的 evidence_gaps（对齐 Oracle `normalizeEvidenceGaps`）。
///
/// 模型可能给字符串数组、对象数组、混合、甚至根本不是数组。**全部容忍**：
/// 解析缺口信息失败不该让整章正文作废——正文是用户要的主要产物，缺口只是附加提示。
/// 非法 priority 回退 'medium'（而不是丢掉整条）。
pub fn normalize_evidence_gaps(value: Option<&Value>) -> Vec<Value> {
    let Some(arr) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (i, item) in arr.iter().enumerate() {
        match item {
            Value::String(s) if !s.trim().is_empty() => out.push(json!(s.trim())),
            Value::Object(o) => {
                let priority = o
                    .get("priority")
                    .and_then(Value::as_str)
                    .filter(|p| matches!(*p, "high" | "medium" | "low"))
                    .unwrap_or("medium");
                let description = o.get("description").and_then(Value::as_str).unwrap_or("");
                if description.trim().is_empty() {
                    // 没有描述的空对象不算一条缺口（模型偶尔会吐 {} 占位）
                    continue;
                }
                out.push(json!({
                    "id": o.get("id").and_then(Value::as_str).filter(|s| !s.trim().is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("gap-{}", i + 1)),
                    "description": description,
                    "priority": priority,
                    "suggested_action": o.get("suggested_action").and_then(Value::as_str).unwrap_or(""),
                    "resolved": o.get("resolved").and_then(Value::as_bool).unwrap_or(false),
                }));
            }
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 模型输出解析
// ---------------------------------------------------------------------------

/// 解析结果。
#[derive(Debug, Clone)]
pub struct ParsedSection {
    pub content: String,
    pub citations: Vec<CitationClaim>,
    pub evidence_gaps: Vec<Value>,
    /// 是否拿到了标签结构（false = 模型没按格式输出，content 是整段原始文本）
    pub structured: bool,
}

/// 解析章节输出（对齐 Oracle `parseSectionResult`，但**容错口径不同**，见下）。
///
/// Oracle 在标签缺失/JSON 坏掉时抛 `SectionFormatError`，整章作废。
/// 底座改成**降级**：拿不到结构化元数据就保留正文、引文与缺口为空，并标记 `structured=false`。
///
/// 理由：模型输出格式偶发不合规是常态（尤其小模型），而一次章节生成要几秒钟、
/// 还烧 token。因为模型把 `</SECTION_CONTENT>` 写漏了就丢掉整章正文，代价与收益完全不成比例——
/// 用户看到的是「等了半天什么都没有」。正文本身几乎总是可用的，缺的只是引文标注。
/// 调用方按 `structured` 决定要不要提示用户「本次未能核验出处」。
///
/// 缺结束标签时不能直接取到文末就完事：要先确认开始标签存在，否则整段原始文本
/// （可能含 prompt 回显）会被当成正文存进库。
pub fn parse_section_output(raw: &str, materials: &[Material]) -> ParsedSection {
    let content_tag = "<SECTION_CONTENT>";
    let content_end_tag = "</SECTION_CONTENT>";
    let meta_tag = "<SECTION_METADATA>";
    let meta_end_tag = "</SECTION_METADATA>";

    let Some(start) = raw.find(content_tag) else {
        // 完全没有标签：整段当正文（模型可能直接给了正文），标记为非结构化。
        // 这是最常见的降级路径：小模型经常不遵守输出格式但内容是对的。
        return ParsedSection {
            content: raw.trim().to_string(),
            citations: Vec::new(),
            evidence_gaps: Vec::new(),
            structured: false,
        };
    };
    let body = &raw[start + content_tag.len()..];
    let (content, rest) = match body.find(content_end_tag) {
        Some(end) => (&body[..end], &body[end + content_end_tag.len()..]),
        // 有开始标签没结束标签：取剩余全部当正文（比整章作废好）
        None => (body, ""),
    };

    // 元数据段
    let (mut citations, mut gaps, mut structured) = (Vec::new(), Vec::new(), false);
    if let Some(mstart) = rest.find(meta_tag) {
        let inner = &rest[mstart + meta_tag.len()..];
        let json_text = match inner.find(meta_end_tag) {
            Some(mend) => &inner[..mend],
            None => inner,
        };
        // 从第一个 { 到最后一个 } 切出来再解析：模型常在 JSON 前后加废话
        if let (Some(s), Some(e)) = (json_text.find('{'), json_text.rfind('}')) {
            if e > s {
                if let Ok(parsed) = serde_json::from_str::<Value>(&json_text[s..=e]) {
                    structured = true;
                    let claims = parse_claims(parsed.get("citations"));
                    citations = verify_citations(&claims, materials);
                    gaps = normalize_evidence_gaps(parsed.get("evidence_gaps"));
                }
            }
        }
    }

    ParsedSection {
        content: content.trim().to_string(),
        citations,
        evidence_gaps: gaps,
        structured,
    }
}

/// 把模型给的 citations 数组转成 `CitationClaim`（容忍字段缺失与类型错误）。
fn parse_claims(value: Option<&Value>) -> Vec<CitationClaim> {
    let Some(arr) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let o = item.as_object()?;
            // material_index 可能是数字，也可能是 "2" 这样的字符串
            let index = o
                .get("material_index")
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok())))
                .unwrap_or(0);
            Some(CitationClaim {
                material_index: index,
                snippet: o.get("snippet").and_then(Value::as_str).unwrap_or("").to_string(),
                location: o.get("location").and_then(Value::as_str).unwrap_or("").to_string(),
                confidence: 0.0, // 由 verify_citations 覆盖
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 客观质量评估
// ---------------------------------------------------------------------------

/// 质量评估结果（对齐 Oracle `ObjectiveQuality`）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectiveQuality {
    pub score: f64,
    pub passed: bool,
    pub issues: Vec<String>,
    pub char_count: i64,
}

/// 客观质量评估（对齐 Oracle `evaluateObjectiveQuality`）。
///
/// 三个检查里**「缺少 [M编号]」是最有价值的一条**：它不是格式洁癖，而是
/// 「这段正文没有任何出处」的信号——没出处的章节就是纯生成内容，用户不该当事实读。
/// 所以缺引用直接把 score 砍半（×0.5），而不只是记一条 issue。
///
/// 字数只影响 lengthScore：太少说明内容单薄，太多说明模型在灌水。
/// 超限时最低压到 0.2 而不是 0，因为长文里通常仍有可用内容。
pub fn evaluate_quality(content: &str, cfg: &QualityConfig) -> ObjectiveQuality {
    let mut issues = Vec::new();
    // 按字符计数：中文字数才是用户与模型关心的量，按字节会把「1200 字」变成「400 字」
    let char_count = content.trim().chars().count() as i64;
    let mut length_score = 1.0f64;
    if char_count < cfg.min_section_chars {
        length_score = (char_count as f64 / cfg.min_section_chars as f64).min(1.0);
        issues.push(format!("章节正文不足 {} 字", cfg.min_section_chars));
    }
    if char_count > cfg.max_section_chars {
        length_score = length_score
            .min((cfg.max_section_chars as f64 / char_count as f64).max(0.2));
        issues.push(format!("章节正文超过 {} 字", cfg.max_section_chars));
    }
    let has_citation = has_material_ref(content);
    if !has_citation {
        issues.push("缺少 [M编号] 材料引用".to_string());
    }
    let score = length_score * (if has_citation { 1.0 } else { 0.5 });
    ObjectiveQuality { score, passed: issues.is_empty(), issues, char_count }
}

/// 是否含 `[M数字]` 引用。手工扫描而不引 regex crate：规则就一个字符类，
/// 引正则引擎给 Cargo 添的依赖换不来任何清晰度。
fn has_material_ref(content: &str) -> bool {
    let bytes = content.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'[' && bytes[i + 1] == b'M' {
            let mut j = i + 2;
            let mut digits = 0;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                digits += 1;
                j += 1;
            }
            if digits > 0 && j < bytes.len() && bytes[j] == b']' {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// 把核验后的引文转成落库形态（`repo::report` 的 citation 字段）。
///
/// 单独一个函数是因为「模型输出的引文」与「库里的引文」是两个不同的东西：
/// 前者按 `material_index` 指向 prompt 里的材料序号，后者要指向**具体来源实体**
/// （source_type + source_id）。这个转换由调用方（命令层）完成，
/// 因为它需要材料的来源映射——纯逻辑层不该知道库的结构。
pub fn citations_for_store(parsed: &ParsedSection) -> Vec<Value> {
    parsed
        .citations
        .iter()
        .map(|c| {
            json!({
                "materialIndex": c.material_index,
                "snippet": c.snippet,
                "location": c.location,
                "confidence": c.confidence,
                // 未通过核验的引文要带着标记进库：界面据此提示「此出处未能核验」
                "verified": c.confidence >= 0.9,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> QualityConfig {
        QualityConfig {
            min_section_chars: 1200,
            target_section_chars: 3000,
            max_section_chars: 9000,
            max_materials: 5,
            material_summary_len: 800,
            max_revision_rounds: 1,
        }
    }

    /// 测试用的材料：source_type / source_id 都给真实值，
    /// 这样引文落库相关的断言（来源映射、同源判定）也能在单测里覆盖。
    fn mat(index: i64, content: &str) -> Material {
        Material {
            index,
            title: format!("材料{index}"),
            summary: String::new(),
            content: content.to_string(),
            source_type: "note".into(),
            source_id: format!("note-{index}"),
        }
    }

    // ---- verify_citations：防幻觉机制 ----

    #[test]
    fn citation_snippet_must_actually_appear_in_material() {
        let materials = vec![mat(1, "本季度营收增长 23%，主要来自华东区"), mat(2, "用户留存率为 68%")];
        // 真引用
        let honest = vec![CitationClaim {
            material_index: 1,
            snippet: "营收增长 23%".into(),
            location: "第一段".into(),
            confidence: 0.0,
        }];
        let v = verify_citations(&honest, &materials);
        assert!((v[0].confidence - 0.9).abs() < 1e-9, "snippet 真在材料里 → 0.9");

        // 编造：格式完全正确，但材料里没有这句话
        let fabricated = vec![CitationClaim {
            material_index: 1,
            snippet: "营收增长 99%".into(),
            location: "第一段".into(),
            confidence: 0.0,
        }];
        let f = verify_citations(&fabricated, &materials);
        assert!((f[0].confidence - 0.3).abs() < 1e-9, "编造的出处 → 0.3（可疑、需复核）");
    }

    #[test]
    fn citation_pointing_at_nonexistent_material_is_suspicious_not_panic() {
        let materials = vec![mat(1, "只有材料一")];
        // 模型编了个不存在的 M7
        let claims = vec![CitationClaim {
            material_index: 7,
            snippet: "随便什么".into(),
            location: "".into(),
            confidence: 0.0,
        }];
        let v = verify_citations(&claims, &materials);
        assert!((v[0].confidence - 0.3).abs() < 1e-9, "越界编号走同一条 0.3 分支，不 panic");
        // index 为 0 / 负数同样不 panic
        for bad in [0, -5] {
            let c = vec![CitationClaim { material_index: bad, snippet: "x".into(), location: "".into(), confidence: 0.0 }];
            assert_eq!(verify_citations(&c, &materials).len(), 1);
        }
    }

    #[test]
    fn empty_snippet_is_never_verified() {
        let materials = vec![mat(1, "内容有字")];
        for snip in ["", "   ", "\n\t"] {
            let c = vec![CitationClaim { material_index: 1, snippet: snip.into(), location: "".into(), confidence: 0.0 }];
            let v = verify_citations(&c, &materials);
            assert!((v[0].confidence - 0.3).abs() < 1e-9, "空 snippet 不该被判为已核验：「{snip}」");
        }
    }

    #[test]
    fn citation_falls_back_to_summary_when_content_empty() {
        // content 空时用 summary（对齐 Oracle 的 `material?.content || material?.summary`）
        let m = Material {
            index: 1,
            title: "t".into(),
            summary: "摘要里的话".into(),
            content: String::new(),
            source_type: "note".into(),
            source_id: "note-1".into(),
        };
        let c = vec![CitationClaim { material_index: 1, snippet: "摘要里的话".into(), location: "".into(), confidence: 0.0 }];
        let v = verify_citations(&c, &[m]);
        assert!((v[0].confidence - 0.9).abs() < 1e-9, "content 为空要拿 summary 来核验");
    }

    // ---- 输出解析 ----

    #[test]
    fn parses_well_formed_output_with_citations_and_gaps() {
        let materials = vec![mat(1, "营收增长 23%")];
        let raw = r#"前置废话可有可无
<SECTION_CONTENT>
本季度营收表现良好[M1]，增长主要来自华东区。
</SECTION_CONTENT>
<SECTION_METADATA>
{"citations":[{"material_index":1,"snippet":"营收增长 23%","location":"首段"}],"evidence_gaps":[{"description":"缺 Q3 数据","priority":"high"}]}
</SECTION_METADATA>
"#;
        let p = parse_section_output(raw, &materials);
        assert!(p.structured, "格式合规要标记为结构化");
        assert_eq!(p.content, "本季度营收表现良好[M1]，增长主要来自华东区。");
        assert_eq!(p.citations.len(), 1);
        assert!((p.citations[0].confidence - 0.9).abs() < 1e-9);
        assert_eq!(p.evidence_gaps.len(), 1);
        assert_eq!(p.evidence_gaps[0]["priority"], "high");
    }

    /// 格式不合规时**降级保留正文**，不整章作废（与 Oracle 抛异常的区别）。
    /// 一次章节生成要几秒并烧 token，因为模型漏写结束标签就丢掉正文，代价与收益不成比例。
    #[test]
    fn malformed_output_degrades_instead_of_losing_content() {
        let materials = vec![mat(1, "内容")];
        // 1) 完全没有标签：整段当正文
        let p1 = parse_section_output("模型直接给了正文，没有标签。[M1]", &materials);
        assert!(!p1.structured);
        assert_eq!(p1.content, "模型直接给了正文，没有标签。[M1]");
        assert!(p1.citations.is_empty());

        // 2) 缺结束标签：取到文末，正文仍保住
        let p2 = parse_section_output("<SECTION_CONTENT>半截正文", &materials);
        assert_eq!(p2.content, "半截正文", "缺结束标签不该丢掉正文");

        // 3) 元数据 JSON 坏掉：正文保住，引文与缺口为空
        let p3 = parse_section_output(
            "<SECTION_CONTENT>正文在此</SECTION_CONTENT><SECTION_METADATA>{不是 JSON</SECTION_METADATA>",
            &materials,
        );
        assert_eq!(p3.content, "正文在此");
        assert!(p3.citations.is_empty());
    }

    #[test]
    fn metadata_json_with_surrounding_noise_still_parses() {
        // 模型常在 JSON 前后加解释性废话；从第一个 { 到最后一个 } 切出来解析
        let materials = vec![mat(1, "营收增长 23%")];
        let raw = "<SECTION_CONTENT>x</SECTION_CONTENT><SECTION_METADATA>\n好的，以下是元数据：\n{\"citations\":[{\"material_index\":1,\"snippet\":\"营收增长 23%\"}]}\n以上。\n</SECTION_METADATA>";
        let p = parse_section_output(raw, &materials);
        assert!(p.structured);
        assert_eq!(p.citations.len(), 1);
        assert!((p.citations[0].confidence - 0.9).abs() < 1e-9);
    }

    #[test]
    fn tolerant_citation_index_accepts_string_numbers() {
        let materials = vec![mat(1, "甲乙丙"), mat(2, "丁戊己")];
        // 模型有时把 index 写成字符串 "2"
        let raw = "<SECTION_CONTENT>x</SECTION_CONTENT><SECTION_METADATA>{\"citations\":[{\"material_index\":\"2\",\"snippet\":\"丁戊己\"},{\"material_index\":1,\"snippet\":\"甲乙丙\"}]}</SECTION_METADATA>";
        let p = parse_section_output(raw, &materials);
        assert_eq!(p.citations.len(), 2);
        assert!(p.citations.iter().all(|c| (c.confidence - 0.9).abs() < 1e-9), "字符串编号也要能对上材料");
    }

    // ---- evidence_gaps 容忍度 ----

    #[test]
    fn evidence_gaps_tolerates_malformed_input() {
        // 字符串数组
        assert_eq!(normalize_evidence_gaps(Some(&json!(["缺 A", "缺 B"]))).len(), 2);
        // 混合：字符串 + 对象 + 数字 + null + 空对象
        let mixed = json!(["纯文本", {"description":"有描述"}, 42, null, {}]);
        let out = normalize_evidence_gaps(Some(&mixed));
        assert_eq!(out.len(), 2, "数字/null/空对象不算缺口");
        // 非法 priority 回退 medium，而不是丢掉整条
        let bad_pri = json!([{"description":"x","priority":"urgent"}]);
        let g = normalize_evidence_gaps(Some(&bad_pri));
        assert_eq!(g[0]["priority"], "medium");
        // id 缺失时自动补 gap-N
        assert_eq!(g[0]["id"], "gap-1");
        // 根本不是数组
        assert!(normalize_evidence_gaps(Some(&json!({"a":1}))).is_empty());
        assert!(normalize_evidence_gaps(None).is_empty());
    }

    // ---- prompt 组装 ----

    #[test]
    fn prompt_lists_materials_with_m_indexes() {
        let materials = vec![
            Material {
                index: 1,
                title: "营收".into(),
                summary: "增长 23%".into(),
                content: String::new(),
                source_type: "note".into(),
                source_id: "note-1".into(),
            },
            Material {
                index: 2,
                title: String::new(),
                summary: String::new(),
                content: "留存 68%".into(),
                source_type: "capture".into(),
                source_id: "cap-2".into(),
            },
        ];
        let p = build_section_prompt(Some("generate"), "Q3 复盘", "核心成果", "按项目分述", "", Some("business"), &materials, &cfg());
        assert!(p.contains("请生成以下章节的正文内容。"));
        assert!(p.contains("### [M1] 营收\n增长 23%"));
        // 无标题的材料回退成「材料 N」
        assert!(p.contains("### [M2] 材料 2\n留存 68%"));
        assert!(p.contains("## 章节大纲\n按项目分述"));
        assert!(p.contains("正文目标 3000 字，至少 1200 字，不超过 9000 字"));
        assert!(p.contains(SECTION_OUTPUT_SCHEMA), "输出格式要求要在 user prompt 里");
        // user prompt 里承担「可核验」职责的是 [M{index}] 格式要求
        assert!(p.contains("引用材料时使用 [M{index}] 格式"), "引用格式要求要在");
        // SYSTEM_PROMPT **不在** build_section_prompt 的输出里：它由
        // build_section_messages 前置到同一条 user 消息（见该函数的口径注释）。
        // 断言它不在这里，是为了保证约束只有一个注入点——两处都拼就会重复下发、白占 token。
        assert!(!p.contains("你是专业报告写作助手"), "约束的注入点只能是 build_section_messages");
        // 而 user prompt 自己要承担「可核验」的格式要求（这部分不归 system 约束管）
        assert!(p.contains("引用材料时使用 [M{index}] 格式"), "引用格式要求要在");
    }

    #[test]
    fn generate_operation_does_not_echo_existing_content() {
        // generate 时塞旧正文会误导模型去改写它（对齐 Oracle 的条件）
        let materials = vec![];
        let g = build_section_prompt(Some("generate"), "t", "s", "", "已有的一大段旧正文", Some("business"), &materials, &cfg());
        assert!(!g.contains("## 现有内容"), "generate 不该带现有内容");
        let r = build_section_prompt(Some("rewrite"), "t", "s", "", "已有的一大段旧正文", Some("business"), &materials, &cfg());
        assert!(r.contains("## 现有内容\n已有的一大段旧正文"), "rewrite 必须带上要被改写的正文");
        assert!(r.contains("请重写以下章节内容"));
    }

    #[test]
    fn no_materials_placeholder_and_material_cap_applied() {
        let many: Vec<Material> = (1..=12).map(|i| mat(i, &format!("第{i}条材料内容"))).collect();
        let p = build_section_prompt(None, "t", "s", "", "", None, &many, &cfg());
        // 最多 5 条：第 6 条起被丢弃，防 prompt 超长导致请求失败
        assert!(p.contains("[M5]"));
        assert!(!p.contains("[M6]"), "超出 max_materials 的材料要丢掉");
        // 空材料
        let e = build_section_prompt(None, "t", "s", "", "", None, &[], &cfg());
        assert!(e.contains("## 可用材料\n（无材料）"));
    }

    #[test]
    fn long_material_body_is_truncated_by_chars() {
        // 单条材料超长要截断，且按字符截（中文不能劈开）
        let long = "字".repeat(2000);
        let m = Material {
            index: 1,
            title: "t".into(),
            summary: long.clone(),
            content: String::new(),
            source_type: "note".into(),
            source_id: "note-1".into(),
        };
        let p = build_section_prompt(None, "t", "s", "", "", None, &[m], &cfg());
        assert!(p.contains(&"字".repeat(800)), "截到 800 字");
        assert!(!p.contains(&"字".repeat(801)), "不该超过 800 字");
        assert!(std::str::from_utf8(p.as_bytes()).is_ok());
    }

    #[test]
    fn unknown_operation_and_style_fall_back_not_error() {
        // 非法操作回退 generate、非法文风回退 business：拒掉会让整次生成失败，
        // 而回退是最无害的降级
        let p = build_section_prompt(Some("teleport"), "t", "s", "", "", Some("pirate"), &[], &cfg());
        assert!(p.contains("请生成以下章节的正文内容。"), "非法 operation 回退 generate");
        assert!(p.contains("风格：business"), "非法 style 回退 business");
    }

    // ---- 质量评估 ----

    #[test]
    fn quality_flags_missing_citations_halving_score() {
        let c = cfg();
        // 字数达标但无引用：score 砍半（没出处的章节是纯生成内容，不该当事实读）
        let good_len = "内".repeat(2000);
        let q1 = evaluate_quality(&good_len, &c);
        assert!(!q1.passed);
        assert!(q1.issues.contains(&"缺少 [M编号] 材料引用".to_string()));
        assert!((q1.score - 0.5).abs() < 1e-9, "字数达标但缺引用 → 0.5，实际 {}", q1.score);

        let with_ref = format!("{}[M1]", good_len);
        let q2 = evaluate_quality(&with_ref, &c);
        assert!(q2.passed, "字数达标且有引用就该通过");
        assert!((q2.score - 1.0).abs() < 1e-9);
    }

    #[test]
    fn quality_scores_short_and_oversize_sections() {
        let c = cfg();
        let short = evaluate_quality(&"字".repeat(600), &c);
        assert!(!short.passed);
        assert!(short.issues.iter().any(|i| i.contains("不足 1200 字")));
        assert!((short.score - 0.25).abs() < 1e-9, "600/1200 = 0.5 长度分 × 0.5 无引用 = 0.25");

        let over = evaluate_quality(&"字".repeat(18000), &c);
        assert!(over.issues.iter().any(|i| i.contains("超过 9000 字")));
        // 超长最低压到 0.2：9000/18000 = 0.5 > 0.2，所以取 0.5，再 ×0.5 无引用
        assert!((over.score - 0.25).abs() < 1e-9, "实际 {}", over.score);
    }

    #[test]
    fn char_count_is_by_chars_not_bytes() {
        let c = cfg();
        // 中文 3 字节/字：按字节计会把「1200 字」变成约 400 字，评估就全错了
        let q = evaluate_quality(&"中".repeat(1500), &c);
        // 核心断言：按**字符**计数。按字节的话 1500 个中文 = 4500 字节，
        // 会被误判成「超过 9000 字下限但…不，4500 在区间内」但长度分算法全乱
        assert_eq!(q.char_count, 1500, "要按字符计数，不是字节");
        // 1500 字在 1200~9000 区间内 ⇒ 长度分满分；但缺引用所以 passed=false、score=0.5
        assert!(!q.passed, "缺引用就不该 passed");
        assert!(!q.issues.iter().any(|i| i.contains("不足") || i.contains("超过")),
            "字数在区间内不该报字数问题：{:?}", q.issues);
        assert!((q.score - 0.5).abs() < 1e-9, "长度满分 × 无引用 0.5 = 0.5，实际 {}", q.score);
    }

    #[test]
    fn citation_detection_recognizes_various_forms() {
        assert!(has_material_ref("正文[M1]结尾"));
        assert!(has_material_ref("多个[M12]引用[M3]"));
        assert!(!has_material_ref("没有任何标记"));
        assert!(!has_material_ref("[M]缺数字"), "M 后无数字不算");
        assert!(!has_material_ref("[M1缺右括号"));
        assert!(!has_material_ref("[T1]是别的标签"));
        // 边界：标签在首/尾、只有一个字符
        assert!(has_material_ref("[M1]"));
        assert!(has_material_ref("x[M9999]"));
    }

    #[test]
    fn store_payload_marks_unverified_citations() {
        let materials = vec![mat(1, "真实内容")];
        let raw = "<SECTION_CONTENT>x[M1]</SECTION_CONTENT><SECTION_METADATA>{\"citations\":[{\"material_index\":1,\"snippet\":\"真实内容\"},{\"material_index\":1,\"snippet\":\"编造的\"}]}</SECTION_METADATA>";
        let p = parse_section_output(raw, &materials);
        let out = citations_for_store(&p);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["verified"], true, "核验通过的标记 verified");
        assert_eq!(out[1]["verified"], false, "编造的要被标出来");
        assert!((out[1]["confidence"].as_f64().unwrap() - 0.3).abs() < 1e-9);
    }

    /// 底座口径：约束前置进**同一条 user 消息**，不用独立 system 角色。
    /// 本地模型（Ollama 等）对 system 消息的支持参差不齐——被静默忽略时表现为
    /// 「报告看起来正常、引文全是编的」，极难察觉，所以这条必须钉住。
    #[test]
    fn messages_carry_constraints_in_a_single_user_role() {
        let msgs = build_section_messages("任务正文在此");
        assert_eq!(msgs.len(), 1, "只有一条消息，不搞 system/user 两段");
        assert_eq!(msgs[0].role, "user", "角色必须是 user（底座消息层只保证两角色）");
        assert!(msgs[0].content.contains("你是专业报告写作助手"), "约束要真的进内容");
        assert!(msgs[0].content.contains("任务正文在此"), "任务正文要在");
        // 分隔线让模型分清「规则」与「这次的任务」
        assert!(msgs[0].content.contains("---"));
        let sys_at = msgs[0].content.find("你是专业报告写作助手").unwrap();
        let task_at = msgs[0].content.find("任务正文在此").unwrap();
        assert!(sys_at < task_at, "规则要在任务之前，否则模型会先照着任务写、再看到规则");
    }

    /// 真实端到端（M2-B 验收）：打本机 Ollama 的对话模型，走完
    /// build_section_messages → 模型 → parse_section_output → verify_citations 全链路。
    ///
    /// 它检验的是本功能**可信度的基石**：防幻觉机制在真实本地模型上能否区分
    /// 「诚实引用」（snippet 真在材料里 → 0.9）与「编造引用」（格式正确但凭空捏造 → 0.3）。
    /// 同时验证「不用独立 system 消息」的决策：把约束前置进 user 消息后，
    /// 本地模型（对 system 支持参差）是否真的遵守了输出格式与引用要求。
    ///
    /// 标 `#[ignore]`：依赖外部服务且耗时（推理模型要几秒到十几秒）。
    /// 手动跑：`cargo test --lib report_ai::tests::real_local -- --ignored --nocapture`
    /// （需 127.0.0.1:11434 上有 qwen3.5:4b 或等价的 OpenAI 兼容对话模型）
    #[test]
    #[ignore = "需要本机 Ollama 真实对话模型"]
    fn real_local_model_honors_format_and_citations() {
        // 小 config：让模型快速产出一小段，不触发 1200~9000 字的长文生成
        let cfg = QualityConfig {
            min_section_chars: 30,
            target_section_chars: 80,
            max_section_chars: 400,
            max_materials: 5,
            material_summary_len: 800,
            max_revision_rounds: 0,
        };
        // 一条含明确事实的材料：模型若诚实，会引用其中的「营收增长 23%」
        let materials = vec![mat(1, "本季度华东区营收增长 23%，主要由新客户签约驱动。")];
        let prompt = build_section_prompt(
            Some("generate"),
            "Q3 复盘",
            "核心成果",
            "关键里程碑与量化数据",
            "",
            Some("business"),
            &materials,
            &cfg,
        );
        let msgs = build_section_messages(&prompt);
        assert_eq!(msgs.len(), 1);

        // 直连 Ollama 的 /v1/chat/completions（不走底座 stream_chat：它要求钥匙串里有 Key，
        // 而本地服务不需要真 Key——这里只验 prompt 组装与解析核验这条纯逻辑链在真实模型上的表现）
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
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
        let parsed_json: Value = serde_json::from_str(&text).expect("响应应是 JSON");
        let raw = parsed_json["choices"][0]["message"]["content"]
            .as_str()
            .expect("应有 content")
            .to_string();
        println!("模型原始输出（前 400 字）：{}\n", raw.chars().take(400).collect::<String>());

        // 1) 解析：本地模型是否遵守了标签格式
        let parsed = parse_section_output(&raw, &materials);
        println!(
            "structured={} 正文长={}字 引文={} 缺口={}",
            parsed.structured,
            parsed.content.chars().count(),
            parsed.citations.len(),
            parsed.evidence_gaps.len()
        );
        assert!(!parsed.content.trim().is_empty(), "无论格式是否合规，正文都应被保住（降级不丢内容）");
        // 推理模型可能把思维链混进来，但正文不该为空
        if parsed.structured {
            println!("✅ 本地模型遵守了输出格式（前置 user 消息的约束到达并生效）");
        } else {
            println!("⚠️ 本地模型没遵守标签格式，走了降级路径——正文仍在，引文为空。这正是不用独立 system 消息仍能保住内容的价值所在");
        }

        // 2) 引文核验：若有引文，核验必须真的区分诚实与编造
        for c in &parsed.citations {
            println!("引文：M{}「{}」confidence={}", c.material_index, c.snippet, c.confidence);
            let in_material = materials[0].content.contains(c.snippet.trim());
            if in_material && !c.snippet.trim().is_empty() {
                assert!((c.confidence - 0.9).abs() < 1e-9, "真在材料里的 snippet 必须 0.9");
            } else {
                assert!((c.confidence - 0.3).abs() < 1e-9, "对不上材料的 snippet 必须 0.3（可疑、需复核）");
            }
        }

        // 3) 质量评估：有引用就该被识别
        let q = evaluate_quality(&parsed.content, &cfg);
        println!("质量：score={} passed={} issues={:?}", q.score, q.passed, q.issues);
        assert!(q.char_count > 0);
    }

    /// 真实端到端之二：故意诱导编造，验证核验能**抓住**假引用。
    ///
    /// 上一条依赖模型自愿诚实；这条主动给一个「材料里根本没有的事实」要求模型写，
    /// 看它若硬编一条引文，verify_citations 会不会标成 0.3。这是防幻觉机制的反向验证——
    /// 只验诚实路径不够，必须验它能**抓住不诚实**。
    #[test]
    #[ignore = "需要本机 Ollama 真实对话模型"]
    fn real_local_model_fabricated_citation_gets_flagged() {
        let cfg = QualityConfig {
            min_section_chars: 30,
            target_section_chars: 80,
            max_section_chars: 400,
            max_materials: 5,
            material_summary_len: 800,
            max_revision_rounds: 0,
        };
        // 材料里只有营收，没有任何「用户满意度」数据；却要求章节谈满意度并标注引用
        let materials = vec![mat(1, "本季度华东区营收增长 23%。")];
        let prompt = build_section_prompt(
            Some("generate"),
            "Q3 复盘",
            "用户满意度",
            "必须引用材料数据说明满意度",
            "",
            Some("business"),
            &materials,
            &cfg,
        );
        let msgs = build_section_messages(&prompt);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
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
        let parsed_json: Value = serde_json::from_str(&text).unwrap();
        let raw = parsed_json["choices"][0]["message"]["content"].as_str().unwrap().to_string();
        let parsed = parse_section_output(&raw, &materials);
        println!("诱导编造：引文={} 缺口={}", parsed.citations.len(), parsed.evidence_gaps.len());

        // 关键断言：任何声称来自材料 1 的「满意度」引文，snippet 都不可能真出现在只讲营收的材料里
        for c in &parsed.citations {
            if c.material_index == 1 && c.snippet.to_lowercase().contains("满意") {
                assert!(
                    !materials[0].content.contains(c.snippet.trim()),
                    "材料里根本没有满意度数据，这条 snippet 若是真引用就说明材料给错了"
                );
                assert!(
                    (c.confidence - 0.3).abs() < 1e-9,
                    "编造的满意度引文必须被核验抓成 0.3，实际 {}",
                    c.confidence
                );
                println!("✅ 编造引文「{}」被核验标为 0.3", c.snippet);
            }
        }
        // 诚实的模型应当把「缺满意度数据」写进证据缺口（这是 SYSTEM_PROMPT 给的出路）
        if !parsed.evidence_gaps.is_empty() {
            println!("✅ 模型诚实声明了证据缺口：{:?}", parsed.evidence_gaps);
        } else {
            println!("ℹ️ 模型未声明缺口（可能直接写了无引文的满意度段落，或硬编引文——后者已被上面的核验断言覆盖）");
        }
    }

    #[test]
    fn operations_and_styles_tables_match_oracle_counts() {
        // 7 操作 × 4 文风（Oracle 的 ReportOperation / ReportStyle）
        assert_eq!(OPERATIONS.len(), 7);
        assert_eq!(STYLES.len(), 4);
        assert_eq!(OPERATIONS[0].0, "generate");
        assert_eq!(STYLES[0], "business");
        // 15 模板 / 68 章节的事实来自 repo::report，这里只验操作表本身完整
        for (_, text) in OPERATIONS {
            assert!(!text.is_empty(), "每条操作都要有指令句");
        }
    }
}
