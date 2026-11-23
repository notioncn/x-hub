//! AI 报告仓储（M2-A）：报告 / 章节 / 引文 / 版本快照的读写。
//!
//! 行为基线是 ClawclAI 的 `db/report-repository.ts`（956 行）与
//! `tests/unit/report-repository.test.ts`（4 个 it）。本模块只做**同步**的 DB 操作——
//! AI 生成（4 文风 × 7 操作、章节内容、证据缺口判定）是 M2-B，走 `services` 层与模型通道。
//!
//! ## 与 Oracle 的一处关键差异：事务
//!
//! Oracle 全文**没有任何事务**（`grep -n "transaction" report-repository.ts` 为空），
//! 而 `restoreVersion` 是「UPDATE report → DELETE 全部章节 → INSERT 章节」三步裸写：
//! 中途失败（磁盘满、锁冲突、进程被杀）就留下**半恢复状态**——report 已是新版本的内容、
//! 章节却被删光了。这不是理论风险：恢复旧版本恰恰是用户最不想再丢数据的时刻。
//!
//! 所以本模块凡是「多表多行必须一起生效」的动作都包在 `unchecked_transaction()` 里：
//! 创建报告带模板章节、版本恢复、章节批量重排、引文整批替换。
//! 单表单行的写不包（SQLite 自身已是原子的，多一层事务只是开销）。
//!
//! ## 模板种子表
//!
//! `TEMPLATE_SECTIONS` 是从 Oracle 的 `TEMPLATE_DEFINITIONS` **机械抽取**的
//! （见 project-folder 下 `tools/extract-templates.cjs`），15 个模板 / 68 个章节，
//! 标题与大纲逐字一致。不手抄：这个量级人工誊写必出错字，而这些文本是产品可见内容，
//! 错了就是缺陷。抽取脚本的存在本身就是「这份数据有来源、可复现」的证明。

use crate::repo::now;
use rusqlite::{params, Connection, Result};
use serde_json::Value;

/// 模板 → (显示名, 默认章节 [(标题, 大纲)])。
///
/// 未知模板 key 回退到 `custom`（对齐 Oracle 的 `?? TEMPLATE_DEFINITIONS.custom`）——
/// **不是报错**：模板是产品迭代出来的，旧客户端存的 key 在新版本里可能还没登记，
/// 拒掉会让用户打不开自己的报告。
pub const TEMPLATE_SECTIONS: &[(&str, &str, &[(&str, &str)])] = &[
    ("weekly", "周报", &[
        ("本周工作概述", "核心工作方向、整体完成情况"),
        ("重点工作进展", "按项目/目标分述关键成果与交付"),
        ("问题与风险", "当前阻碍、应对措施、需协调事项"),
        ("下周计划", "重点目标、资源需求与优先级"),
    ]),
    ("monthly", "月报", &[
        ("月度工作概述", "整体工作方向、核心目标完成情况"),
        ("重点成果", "关键里程碑、量化成果数据"),
        ("问题与改进", "遇到的主要问题、改进措施"),
        ("下月计划", "核心目标、资源需求"),
    ]),
    ("quarterly", "季报", &[
        ("季度目标回顾", "季度初设定目标、完成度评估"),
        ("核心成果", "重大项目进展、业务数据对比"),
        ("推进与支持", "关键推进动作、外部支持与资源配合"),
        ("问题分析", "未达成目标原因、风险识别"),
        ("下季度规划", "战略方向、关键目标与里程碑"),
    ]),
    ("annual", "年终总结", &[
        ("年度概述", "年度工作方向、岗位职责履行"),
        ("核心成果与业绩", "重大项目、量化成果、创新贡献"),
        ("能力成长", "技能提升、学习与培训"),
        ("问题与反思", "不足之处、关键教训"),
        ("下年度规划", "个人发展目标、工作规划"),
    ]),
    ("meeting", "会议纪要", &[
        ("会议基本信息", "会议时间、地点、主持人、参会人员"),
        ("会议议程", "本次会议讨论的主要议题清单"),
        ("讨论内容与要点", "各议题的详细讨论记录、关键观点与分歧"),
        ("决议与行动项", "达成的决议、责任人、截止时间"),
        ("下次会议安排", "下次会议时间、议题预告"),
    ]),
    ("proposal", "方案汇报", &[
        ("背景与问题", "当前痛点、影响范围、汇报目的"),
        ("方案概述", "核心思路、关键亮点、与现状对比"),
        ("实施路径", "阶段划分、时间线、里程碑与资源需求"),
        ("预期成效", "投入产出、风险预案、需决策事项"),
    ]),
    ("industry_research", "行业研究", &[
        ("行业概览", "行业定义、市场规模、发展阶段"),
        ("市场趋势", "增长驱动、政策环境、技术变革"),
        ("竞争格局", "主要玩家、市场份额、竞争态势"),
        ("机会与挑战", "结构性机会、潜在风险与壁垒"),
        ("结论与建议", "核心判断、战略启示与行动方向"),
    ]),
    ("data_analysis", "数据分析", &[
        ("分析背景", "分析目的、数据来源、分析范围"),
        ("核心指标概览", "关键 KPI、同比/环比变化"),
        ("深度分析", "维度拆解、异常点、关联因素"),
        ("可视化洞察", "趋势特征、分布规律、对比结论"),
        ("结论与建议", "数据驱动的判断与可执行建议"),
    ]),
    ("market_research", "市场调研", &[
        ("调研背景", "调研目的、范围、方法与样本说明"),
        ("市场概况", "市场规模、细分结构、增长趋势"),
        ("用户需求洞察", "目标人群、痛点、购买决策因素"),
        ("竞争与机会", "主要竞争者、空白市场、切入机会"),
        ("结论与建议", "核心发现、策略建议与下一步行动"),
    ]),
    ("user_research", "用户研究", &[
        ("研究背景", "研究目标、方法、样本与伦理说明"),
        ("用户画像", "人群特征、使用场景、核心需求"),
        ("行为与痛点", "关键行为路径、摩擦点、未满足需求"),
        ("体验评估", "满意度、NPS、可用性问题汇总"),
        ("优化建议", "优先级排序、设计/产品改进方向"),
    ]),
    ("project_initiation", "项目立项", &[
        ("项目背景", "立项动因、业务诉求、战略对齐"),
        ("目标与范围", "项目目标、交付边界、成功标准"),
        ("方案概要", "技术/业务方案、关键里程碑"),
        ("资源与预算", "人力投入、预算估算、依赖条件"),
        ("风险与建议", "主要风险、应对策略、立项建议"),
    ]),
    ("feasibility_analysis", "可行性分析", &[
        ("项目概述", "分析对象、评估目的、评估范围"),
        ("技术可行性", "技术方案、成熟度、实现难度与风险"),
        ("商业可行性", "市场需求、商业模式、收益预测"),
        ("运营与资源", "团队能力、成本投入、时间窗口"),
        ("综合结论", "可行性判断、关键前提、决策建议"),
    ]),
    ("review", "复盘", &[
        ("背景与目标", "项目/阶段背景、设定的目标"),
        ("过程与执行", "关键步骤、执行偏差"),
        ("经验与教训", "成功因素、可改进之处"),
        ("行动建议", "具体改进措施、落地计划"),
    ]),
    ("competitor", "竞品分析", &[
        ("竞品概览", "竞品基本信息、市场定位"),
        ("功能对比", "核心功能、差异化特性"),
        ("优劣势分析", "竞品优势、竞品不足"),
        ("策略建议", "我方差异化方向、应对策略"),
    ]),
    ("custom", "自定义", &[
        ("概述", "背景说明、核心主题"),
        ("主要内容", "核心要点、关键数据"),
        ("总结", "结论、后续行动"),
    ]),
];

/// 模板显示名；未登记的回退到 key 本身（对齐 Oracle 的 `?? template`）。
///
/// 返回 `String` 而不是 `&'static str`：未登记的 key 要原样显示它自己，
/// 那是调用方传进来的借用、不是静态数据。若为了返回 &'static 而回退成空串，
/// 界面就会给用户的报告显示一个**空白模板名**——看起来像数据丢了。
pub fn template_name(template: &str) -> String {
    TEMPLATE_SECTIONS
        .iter()
        .find(|(k, _, _)| *k == template)
        .map(|(_, name, _)| (*name).to_string())
        .unwrap_or_else(|| template.to_string())
}

/// 模板的默认章节；未登记的回退到 `custom`（对齐 Oracle，不报错）。
fn default_sections(template: &str) -> &'static [(&'static str, &'static str)] {
    TEMPLATE_SECTIONS
        .iter()
        .find(|(k, _, _)| *k == template)
        .map(|(_, _, s)| *s)
        .unwrap_or_else(|| {
            TEMPLATE_SECTIONS
                .iter()
                .find(|(k, _, _)| *k == "custom")
                .map(|(_, _, s)| *s)
                .unwrap_or(&[])
        })
}

fn new_uid(prefix: &str) -> String {
    format!("{prefix}_{}", ulid::Ulid::new())
}

// ---------------------------------------------------------------------------
// 行结构
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub id: i64,
    pub uid: String,
    pub title: String,
    pub template: String,
    pub status: String,
    /// 已解析的 JSON（Oracle 的 config_json：tone / length 等在这里，不是独立列）
    pub config: Value,
    pub materials: Value,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Section {
    pub id: i64,
    pub uid: String,
    pub report_id: i64,
    pub parent_id: Option<i64>,
    pub title: String,
    pub outline: String,
    pub content: String,
    pub order_index: i64,
    pub evidence_gaps: Value,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Citation {
    pub id: i64,
    pub uid: String,
    pub source_type: String,
    pub source_id: String,
    pub locator: String,
    pub snippet: String,
    pub confidence: Option<f64>,
    pub captured_at: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Version {
    pub id: i64,
    pub report_id: i64,
    pub version_no: i64,
    pub description: String,
    pub created_at: String,
}

/// 报告统计（对齐 Oracle getStats：按状态分组 + 总数）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportStats {
    pub drafting: i64,
    pub reviewing: i64,
    pub done: i64,
    pub total: i64,
}

const REPORT_COLS: &str = "id, uid, title, template, status, config, materials, created_at, updated_at";
const SECTION_COLS: &str =
    "id, uid, report_id, parent_id, title, outline, content, order_index, evidence_gaps, created_at, updated_at";
const CITATION_COLS: &str =
    "id, uid, source_type, source_id, locator, snippet, confidence, captured_at";

fn parse_json(s: &str, fallback: Value) -> Value {
    serde_json::from_str::<Value>(s).unwrap_or(fallback)
}

fn row_to_report(r: &rusqlite::Row) -> Result<Report> {
    let config: String = r.get(5)?;
    let materials: String = r.get(6)?;
    Ok(Report {
        id: r.get(0)?,
        uid: r.get(1)?,
        title: r.get(2)?,
        template: r.get(3)?,
        status: r.get(4)?,
        config: parse_json(&config, Value::Object(Default::default())),
        materials: parse_json(&materials, Value::Object(Default::default())),
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
    })
}

fn row_to_section(r: &rusqlite::Row) -> Result<Section> {
    let gaps: String = r.get(8)?;
    Ok(Section {
        id: r.get(0)?,
        uid: r.get(1)?,
        report_id: r.get(2)?,
        parent_id: r.get(3)?,
        title: r.get(4)?,
        outline: r.get(5)?,
        content: r.get(6)?,
        order_index: r.get(7)?,
        evidence_gaps: parse_json(&gaps, Value::Array(vec![])),
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
    })
}

fn row_to_citation(r: &rusqlite::Row) -> Result<Citation> {
    Ok(Citation {
        id: r.get(0)?,
        uid: r.get(1)?,
        source_type: r.get(2)?,
        source_id: r.get(3)?,
        locator: r.get(4)?,
        snippet: r.get(5)?,
        confidence: r.get(6)?,
        captured_at: r.get(7)?,
    })
}

// ---------------------------------------------------------------------------
// 报告
// ---------------------------------------------------------------------------

/// 创建报告并带模板默认章节，**同事务**。
///
/// 为什么必须同事务：Oracle 是先 INSERT report、再逐条 INSERT 章节，两步裸写。
/// 中途失败会留下「报告存在但一个章节都没有」的残缺报告——用户看到的是空壳，
/// 而且因为报告已落库，界面上也没法判断它是坏的。
pub fn create(
    conn: &Connection,
    title: &str,
    template: &str,
    config: Option<Value>,
    materials: Option<Value>,
) -> Result<i64> {
    let uid = new_uid("rpt");
    let ts = now();
    // config 的默认值对齐 Oracle：{ template, tone: 'professional', length: 'medium' } 再叠加用户传的
    let mut base = serde_json::Map::new();
    base.insert("template".into(), Value::String(template.into()));
    base.insert("tone".into(), Value::String("professional".into()));
    base.insert("length".into(), Value::String("medium".into()));
    if let Some(Value::Object(user)) = config {
        for (k, v) in user {
            base.insert(k, v);
        }
    }
    let config_json = Value::Object(base).to_string();

    // materials 的默认结构对齐 Oracle：一组空数组 + 两个 null 字段
    let mut mat = serde_json::Map::new();
    for key in [
        "active_workspace_id",
        "selected_folder_paths",
        "selected_doc_ids",
        "captures",
        "chunks",
        "external_chunks",
        "entities",
        "tasks",
    ] {
        let v = if key == "active_workspace_id" { Value::Null } else { Value::Array(vec![]) };
        mat.insert(key.into(), v);
    }
    if let Some(Value::Object(user)) = materials {
        for (k, v) in user {
            mat.insert(k, v);
        }
    }
    let materials_json = Value::Object(mat).to_string();

    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO report (uid, title, template, status, config, materials, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'drafting', ?4, ?5, ?6, ?6)",
        params![uid, title, template, config_json, materials_json, ts],
    )?;
    let report_id = tx.last_insert_rowid();

    // 模板章节：order_index 从 1 开始（对齐 Oracle 的 index + 1）
    for (i, (sec_title, outline)) in default_sections(template).iter().enumerate() {
        tx.execute(
            "INSERT INTO report_section (uid, report_id, title, outline, order_index, evidence_gaps, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, '[]', ?6, ?6)",
            params![new_uid("sec"), report_id, sec_title, outline, (i + 1) as i64, ts],
        )?;
    }
    tx.commit()?;
    Ok(report_id)
}

pub fn get(conn: &Connection, id: i64) -> Result<Option<Report>> {
    let mut stmt = conn.prepare(&format!("SELECT {REPORT_COLS} FROM report WHERE id = ?1"))?;
    let mut rows = stmt.query_map(params![id], row_to_report)?;
    match rows.next() {
        Some(r) => r.map(Some),
        None => Ok(None),
    }
}

/// 列表（可按状态与模板过滤 + 分页）。
///
/// `statuses` 用 IN 列表（对齐 Oracle 的 `status IN (...)`）：界面要一次看
/// 「草稿 + 审阅中」这类组合，逐个查再合并会多打好几轮。
pub fn list(
    conn: &Connection,
    statuses: &[String],
    template: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Report>> {
    let mut sql = format!("SELECT {REPORT_COLS} FROM report WHERE 1=1");
    // 动态条数的绑定用 rusqlite 的 OwnedValue（它实现了 ToSql）；
    // serde_json::Value 没实现 ToSql（除非开 feature），不给它加依赖包装层。
    let mut binds: Vec<rusqlite::types::Value> = Vec::new();
    if !statuses.is_empty() {
        let marks: Vec<String> = (1..=statuses.len()).map(|i| format!("?{i}")).collect();
        sql.push_str(&format!(" AND status IN ({})", marks.join(", ")));
        for s in statuses {
            binds.push(rusqlite::types::Value::Text(s.clone()));
        }
    }
    // 每个占位符的编号都按「当前 binds 长度 + 1」现算，不用 base+N 的相对偏移。
    // 先前写成 `LIMIT ?(base+2) OFFSET ?(base+3)` 在 **statuses 为空且 template 为 None** 时
    // 会算出 ?2/?3，而 binds 只有 2 个（limit、offset 落在 ?1/?2）——
    // rusqlite 直接 InvalidParameterCount，界面「不带筛选条件列全部报告」这条路就断了。
    if let Some(t) = template {
        let idx = binds.len() + 1;
        sql.push_str(&format!(" AND template = ?{idx}"));
        binds.push(rusqlite::types::Value::Text(t.into()));
    }
    let lim_idx = binds.len() + 1;
    let off_idx = binds.len() + 2;
    sql.push_str(&format!(" ORDER BY updated_at DESC, id DESC LIMIT ?{lim_idx} OFFSET ?{off_idx}"));
    binds.push(rusqlite::types::Value::Integer(limit));
    binds.push(rusqlite::types::Value::Integer(offset));

    let mut stmt = conn.prepare(&sql)?;
    let params_refs: Vec<&dyn rusqlite::ToSql> =
        binds.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
    let rows = stmt.query_map(params_refs.as_slice(), row_to_report)?;
    rows.collect()
}

pub fn stats(conn: &Connection) -> Result<ReportStats> {
    let mut stmt = conn.prepare("SELECT status, COUNT(*) FROM report GROUP BY status")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    let mut out = ReportStats::default();
    for row in rows {
        let (status, count) = row?;
        match status.as_str() {
            "drafting" => out.drafting = count,
            "reviewing" => out.reviewing = count,
            "done" => out.done = count,
            // CHECK 约束保证只有这三种；出现别的值说明库被外部改过，不计入 total 也不猜
            _ => continue,
        }
        out.total += count;
    }
    Ok(out)
}

/// 改标题 / 状态 / config / materials，并**同步 bump 报告的 updated_at**。
///
/// Oracle 把这件事拆成 `updateTitle` / `updateStatus` / `updateMaterials` 三个方法，
/// 每个都单独调 `updateReportUpdatedAt`。三个方法三份重复的「记得 bump」责任——
/// 漏掉任何一个，报告的列表排序就不会跟着变（用户改了内容，列表里它还排在旧位置）。
/// 这里合并成一个 `patch`，bump 只写一次，漏不掉。
pub fn patch(
    conn: &Connection,
    id: i64,
    title: Option<&str>,
    status: Option<&str>,
    config: Option<&Value>,
    materials: Option<&Value>,
) -> Result<bool> {
    // **占位符一律显式编号**，不与无编号 `?` 混用。
    // 混用会撞号：SET 里 k 个无编号 `?` 占 1..k，若 WHERE 再写 `?k` 就和最后一个撞了，
    // rusqlite 直接报 InvalidParameterCount（本轮真实踩到，9 个测试同时失败）。
    let mut sets: Vec<String> = Vec::new();
    let mut binds: Vec<rusqlite::types::Value> = Vec::new();
    macro_rules! set_field {
        ($col:literal, $val:expr) => {{
            let idx = binds.len() + 1;
            sets.push(format!("{} = ?{}", $col, idx));
            binds.push($val);
        }};
    }
    if let Some(t) = title {
        set_field!("title", rusqlite::types::Value::Text(t.into()));
    }
    if let Some(s) = status {
        set_field!("status", rusqlite::types::Value::Text(s.into()));
    }
    if let Some(c) = config {
        // JSON 列存的是**文本**（与 create() 同一口径）。
        // 若塞 Value 的其它序列化形式，同一列会出现两种写法，读取端就得猜格式——
        // 列的类型必须只有一个真相。
        set_field!("config", rusqlite::types::Value::Text(c.to_string()));
    }
    if let Some(m) = materials {
        set_field!("materials", rusqlite::types::Value::Text(m.to_string()));
    }
    if sets.is_empty() {
        // 没有任何字段要改：不写库、也不该 bump（Oracle 同样 early return）
        return Ok(get(conn, id)?.is_some());
    }
    // updated_at 由本函数统一 bump，调用方无法「忘记」
    set_field!("updated_at", rusqlite::types::Value::Text(now()));
    let where_idx = binds.len() as i64 + 1;
    let sql = format!("UPDATE report SET {} WHERE id = ?{}", sets.join(", "), where_idx);
    binds.push(rusqlite::types::Value::Integer(id));
    let mut stmt = conn.prepare(&sql)?;
    let params_refs: Vec<&dyn rusqlite::ToSql> =
        binds.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
    let changed = stmt.execute(params_refs.as_slice())?;
    Ok(changed > 0)
}

pub fn delete(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn.execute("DELETE FROM report WHERE id = ?1", params![id])? > 0)
}

// ---------------------------------------------------------------------------
// 章节
// ---------------------------------------------------------------------------

/// 报告的全部章节，按 (order_index, id) 排序。
///
/// 排序必须带 `id` 兜底：`order_index` 在同级里应当唯一，但 Oracle 的
/// `getNextSectionOrderIndex` 是「查 MAX + 1」两步裸写，并发下会算出重复值。
/// 重复时若无二级排序键，章节顺序就取决于 SQLite 行序——用户看到的目录会随机抖动。
pub fn sections(conn: &Connection, report_id: i64) -> Result<Vec<Section>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SECTION_COLS} FROM report_section WHERE report_id = ?1
         ORDER BY order_index ASC, id ASC"
    ))?;
    let rows = stmt.query_map(params![report_id], row_to_section)?;
    rows.collect()
}

/// 加章节。`order_index` 缺省取同级末尾（在事务里用 SQL 表达式算，不靠先查后写）。
pub fn add_section(
    conn: &Connection,
    report_id: i64,
    parent_id: Option<i64>,
    title: &str,
    outline: &str,
    content: &str,
    order_index: Option<i64>,
    evidence_gaps: Option<&Value>,
) -> Result<i64> {
    let ts = now();
    let gaps_json = match evidence_gaps {
        Some(v) if v.as_array().map(|a| !a.is_empty()).unwrap_or(false) => v.to_string(),
        // 空数组与「没给」同样落 '[]'（不是 NULL）：读取端不用判空
        _ => "[]".to_string(),
    };
    let uid = new_uid("sec");
    let tx = conn.unchecked_transaction()?;
    let order = match order_index {
        Some(o) => o,
        // 同级下一个序号：直接在 SQL 里算，避免「查 MAX 再 +1」的并发竞态
        None => tx.query_row(
            "SELECT COALESCE(MAX(order_index), 0) + 1 FROM report_section
             WHERE report_id = ?1 AND parent_id IS ?2",
            params![report_id, parent_id],
            |r| r.get(0),
        )?,
    };
    tx.execute(
        "INSERT INTO report_section (uid, report_id, parent_id, title, outline, content, order_index, evidence_gaps, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        params![uid, report_id, parent_id, title, outline, content, order, gaps_json, ts],
    )?;
    let id = tx.last_insert_rowid();
    // 章节变了要 bump 报告的 updated_at（同事务，不会只改一半）
    tx.execute("UPDATE report SET updated_at = ?1 WHERE id = ?2", params![now(), report_id])?;
    tx.commit()?;
    Ok(id)
}

/// 改章节（只改给到的字段），同事务 bump 报告 updated_at。
pub fn update_section(
    conn: &Connection,
    report_id: i64,
    section_id: i64,
    title: Option<&str>,
    outline: Option<&str>,
    content: Option<&str>,
    order_index: Option<i64>,
    evidence_gaps: Option<&Value>,
) -> Result<bool> {
    // 占位符一律显式编号（理由见 patch() 的同款注释：混用无编号 `?` 会撞号）
    let mut sets: Vec<String> = Vec::new();
    let mut binds: Vec<rusqlite::types::Value> = Vec::new();
    macro_rules! set_field {
        ($col:literal, $val:expr) => {{
            let idx = binds.len() + 1;
            sets.push(format!("{} = ?{}", $col, idx));
            binds.push($val);
        }};
    }
    if let Some(t) = title {
        set_field!("title", rusqlite::types::Value::Text(t.into()));
    }
    if let Some(o) = outline {
        set_field!("outline", rusqlite::types::Value::Text(o.into()));
    }
    if let Some(c) = content {
        set_field!("content", rusqlite::types::Value::Text(c.into()));
    }
    if let Some(o) = order_index {
        set_field!("order_index", rusqlite::types::Value::Integer(o));
    }
    if let Some(g) = evidence_gaps {
        let empty = g.as_array().map(|a| a.is_empty()).unwrap_or(true);
        set_field!(
            "evidence_gaps",
            rusqlite::types::Value::Text(if empty { "[]".into() } else { g.to_string() })
        );
    }
    if sets.is_empty() {
        return Ok(false);
    }
    set_field!("updated_at", rusqlite::types::Value::Text(now()));
    let id_idx = binds.len() as i64 + 1;
    let rid_idx = id_idx + 1;
    let tx = conn.unchecked_transaction()?;
    let sql = format!(
        "UPDATE report_section SET {} WHERE id = ?{id_idx} AND report_id = ?{rid_idx}",
        sets.join(", ")
    );
    binds.push(rusqlite::types::Value::Integer(section_id));
    binds.push(rusqlite::types::Value::Integer(report_id));
    // stmt 借用了 tx，而 commit() 要 move 掉 tx —— 把 stmt 收在内层作用域里，
    // 取出 changed 就让它先 Drop，否则 borrow checker 会认为借用活到函数末尾
    let changed = {
        let mut stmt = tx.prepare(&sql)?;
        let refs: Vec<&dyn rusqlite::ToSql> =
            binds.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        stmt.execute(refs.as_slice())?
    };
    // AND report_id 是越权护栏：别的报告的 id 传进来不该改到
    if changed > 0 {
        tx.execute("UPDATE report SET updated_at = ?1 WHERE id = ?2", params![now(), report_id])?;
    }
    tx.commit()?;
    Ok(changed > 0)
}

/// 删章节。**子章节升为顶级而不是连带删除**（parent_id → NULL）。
///
/// Oracle 靠 FK 的 `ON DELETE SET NULL` 做到这一点，但那只保证「不级联删掉」；
/// 子章节的 parent_id 变 NULL 后会不会与真正的顶级章节顺序打架，它没管。
/// 这里显式把提升上来的子章节排到父章节原来的位置之后，避免它们插到目录中间去。
pub fn delete_section(conn: &Connection, report_id: i64, section_id: i64) -> Result<bool> {
    let tx = conn.unchecked_transaction()?;
    let changed = tx.execute(
        "DELETE FROM report_section WHERE id = ?1 AND report_id = ?2",
        params![section_id, report_id],
    )?;
    if changed > 0 {
        // 子章节升为顶级，并整体后移（+1000 偏移）保证不与既有顶级混序；
        // 随后 reindex 归一成连续整数，偏移不会越积越大。
        // （不需要先读父章节的 order_index：reindex 按「parent_id IS NOT NULL 后排」
        //  的稳定次序重排，子章节自然会接到一组，位置确定。）
        let promoted = tx.execute(
            "UPDATE report_section
             SET parent_id = NULL, order_index = order_index + 1000
             WHERE parent_id = ?1 AND report_id = ?2",
            params![section_id, report_id],
        )?;
        if promoted > 0 {
            reindex_sections(&tx, report_id)?;
        }
        tx.execute("UPDATE report SET updated_at = ?1 WHERE id = ?2", params![now(), report_id])?;
    }
    tx.commit()?;
    Ok(changed > 0)
}

/// 把报告的章节顺序重排成连续的 1..n（保持现有相对次序）。
///
/// 为什么需要：`add_section` 用 MAX+1、`delete_section` 用 +1000 偏移，
/// 长期增删后 order_index 会变成很大的稀疏整数。界面排序不受影响（相对序还在），
/// 但用户手动拖拽排序时若基于这些数做插值，很快就会撞上 i64 上界。
/// 定期归一化让这个隐患不存在。
fn reindex_sections(tx: &Connection, report_id: i64) -> Result<()> {
    let mut stmt = tx.prepare(
        "SELECT id FROM report_section WHERE report_id = ?1
         ORDER BY order_index ASC, parent_id IS NOT NULL ASC, id ASC",
    )?;
    let ids: Vec<i64> = stmt.query_map(params![report_id], |r| r.get(0))?.collect::<Result<_>>()?;
    drop(stmt);
    for (i, id) in ids.iter().enumerate() {
        tx.execute(
            "UPDATE report_section SET order_index = ?1 WHERE id = ?2",
            params![(i + 1) as i64, id],
        )?;
    }
    Ok(())
}

/// 整批重排章节顺序（拖拽排序落库），同事务。
pub fn reorder_sections(conn: &Connection, report_id: i64, ordered_ids: &[i64]) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    for (i, id) in ordered_ids.iter().enumerate() {
        // AND report_id：只重排属于本报告的行，传进来的别的报告的 id 不会被改
        tx.execute(
            "UPDATE report_section SET order_index = ?1, updated_at = ?2
             WHERE id = ?3 AND report_id = ?4",
            params![(i + 1) as i64, now(), id, report_id],
        )?;
    }
    tx.execute("UPDATE report SET updated_at = ?1 WHERE id = ?2", params![now(), report_id])?;
    tx.commit()
}

// ---------------------------------------------------------------------------
// 引文
// ---------------------------------------------------------------------------

/// 登记**一次引用**（每次一行，不做来源去重）。
///
/// 这里曾经错写成「按 (source_type, source_id) 复用旧行」，理由是「同一来源反复引用
/// 不该产生多条 citation 行」。那个理由是错的，而且错得很隐蔽：
/// `locator`（第几段/第几页）、`snippet`（引了哪句）、`confidence`（核验结果）
/// 都是**这次引用**的属性，不是来源的属性。同一份笔记引第 1 段和第 5 段，
/// locator 与 snippet 必然不同——压成一行时后一次的信息被静默丢弃，
/// 导出的参考文献就只剩第一条 snippet，**看起来正常、实际少了出处细节**。
/// （被 `citations_flow_from_storage_into_normalized_export` 测试抓到。）
///
/// 正确的分工：**存储层保留每次引用的完整信息，同源合并交给导出层**
/// （`report_export::normalize` 按 source_key 归并 snippet 并重编号）。
/// 这也与 Oracle 一致——它的 citation 每次引用一行。
///
/// 代价：删报告后这些行可能成为孤儿（没有 report_citation 再指向它）。
/// 这是有意的取舍——`report_citation` 的级联只删关联、不删来源行，
/// 因为同一来源常被多份报告引用。孤儿行只占空间、不影响任何正确性，
/// 而「为了省空间丢用户引文信息」是反过来的代价。
pub fn insert_citation(
    conn: &Connection,
    source_type: &str,
    source_id: &str,
    locator: &str,
    snippet: &str,
    confidence: Option<f64>,
) -> Result<i64> {
    let uid = new_uid("cit");
    conn.execute(
        "INSERT INTO citation (uid, source_type, source_id, locator, snippet, confidence, captured_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![uid, source_type, source_id, locator, snippet, confidence, now()],
    )?;
    Ok(conn.last_insert_rowid())
}

/// 把引文挂到报告（section_id = 0）或某章节。
///
/// 重复挂载不报错也不产生第二行：主键 `(report_id, section_id, citation_id, position)`
/// 用 `ON CONFLICT DO NOTHING`——这正是 section_id 用 0 而非 NULL 才拿到的效果
///（NULL 参与主键时 SQLite 认为互不相等，去重失效，Oracle 的原缺陷）。
pub fn attach_citation(
    conn: &Connection,
    report_id: i64,
    section_id: i64,
    citation_id: i64,
    position: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO report_citation (report_id, section_id, citation_id, position)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT DO NOTHING",
        params![report_id, section_id, citation_id, position],
    )?;
    Ok(())
}

/// 报告的全部引文（含来源详情），按章节与位置排序。
///
/// 一次 JOIN 取回，不让界面「先查关联、再逐条查来源」——那是 N+1 查询，
/// 报告引文几十条时会有可感知的卡顿。
pub fn citations_of_report(conn: &Connection, report_id: i64) -> Result<Vec<(Section0, Citation)>> {
    let mut stmt = conn.prepare(
        "SELECT rc.section_id, rc.position, c.id, c.uid, c.source_type, c.source_id,
                c.locator, c.snippet, c.confidence, c.captured_at
         FROM report_citation rc JOIN citation c ON c.id = rc.citation_id
         WHERE rc.report_id = ?1
         ORDER BY rc.section_id ASC, rc.position ASC, c.id ASC",
    )?;
    let rows = stmt.query_map(params![report_id], |r| {
        let sec: i64 = r.get(0)?;
        let pos: i64 = r.get(1)?;
        let cit = Citation {
            id: r.get(2)?,
            uid: r.get(3)?,
            source_type: r.get(4)?,
            source_id: r.get(5)?,
            locator: r.get(6)?,
            snippet: r.get(7)?,
            confidence: r.get(8)?,
            captured_at: r.get(9)?,
        };
        Ok((Section0 { section_id: sec, position: pos }, cit))
    })?;
    rows.collect()
}

/// 引文关联的定位信息（章节 0 = 报告级）。
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Section0 {
    pub section_id: i64,
    pub position: i64,
}

/// 整批替换某章节的引文（AI 重写章节后引文要跟着换），同事务。
///
/// 「先删后插」必须原子：只删成功、插失败，章节就变成**没有任何出处**的样子，
/// 而界面上看不出它曾经有引文——用户会以为 AI 凭空编的。
pub fn replace_citations(
    conn: &Connection,
    report_id: i64,
    section_id: i64,
    citation_ids: &[i64],
) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM report_citation WHERE report_id = ?1 AND section_id = ?2",
        params![report_id, section_id],
    )?;
    for (i, cid) in citation_ids.iter().enumerate() {
        tx.execute(
            "INSERT INTO report_citation (report_id, section_id, citation_id, position)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
            params![report_id, section_id, cid, (i + 1) as i64],
        )?;
    }
    tx.execute("UPDATE report SET updated_at = ?1 WHERE id = ?2", params![now(), report_id])?;
    tx.commit()
}

// ---------------------------------------------------------------------------
// 版本快照
// ---------------------------------------------------------------------------

/// 建版本快照：整个报告（title/status/config/materials/sections）序列化成 JSON 存一行。
///
/// 版本号在**事务内**用 `MAX + 1` 算，并靠 `UNIQUE(report_id, version_no)` 兜底：
/// Oracle 是先查 MAX、再在事务外 INSERT 两步裸写，并发时两个请求算出同一个号，
/// 后到的那个会静默覆盖前一个的版本内容（它的表没有唯一约束，插得进去）。
pub fn create_version(conn: &Connection, report_id: i64, description: &str) -> Result<i64> {
    let report = get(conn, report_id)?.ok_or(rusqlite::Error::InvalidParameterName(
        format!("报告不存在: {report_id}")
    ))?;
    let sections = sections(conn, report_id)?;
    let snapshot = serde_json::json!({
        "title": report.title,
        "status": report.status,
        "config": report.config,
        "materials": report.materials,
        "sections": sections,
    });
    let tx = conn.unchecked_transaction()?;
    let next: i64 = tx.query_row(
        "SELECT COALESCE(MAX(version_no), 0) + 1 FROM report_version WHERE report_id = ?1",
        params![report_id],
        |r| r.get(0),
    )?;
    tx.execute(
        "INSERT INTO report_version (report_id, version_no, content, description, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![report_id, next, snapshot.to_string(), description, now()],
    )?;
    let id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(id)
}

pub fn list_versions(conn: &Connection, report_id: i64) -> Result<Vec<Version>> {
    let mut stmt = conn.prepare(
        "SELECT id, report_id, version_no, description, created_at FROM report_version
         WHERE report_id = ?1 ORDER BY version_no DESC",
    )?;
    let rows = stmt.query_map(params![report_id], |r| {
        Ok(Version {
            id: r.get(0)?,
            report_id: r.get(1)?,
            version_no: r.get(2)?,
            description: r.get(3)?,
            created_at: r.get(4)?,
        })
    })?;
    rows.collect()
}

/// 恢复到某版本，**全程单事务**，且恢复前先自动备份当前状态。
///
/// 这是本模块最需要事务的地方，也是 Oracle 的真实缺陷所在：
/// 它是「UPDATE report → DELETE 全部章节 → INSERT 章节」三步裸写、无事务。
/// 中途失败（磁盘满 / 锁冲突 / 进程被杀）就留下**半恢复状态**——
/// report 已是旧版本的标题与状态、章节却被删光了。而恢复旧版本恰恰是用户
/// 最不想再丢数据的时刻，这个失败模式的代价比其他地方大得多。
///
/// 「恢复前自动备份」也要在同一事务里：否则备份成功、恢复失败时，
/// 用户会得到一个莫名其妙的多余版本，还以为是自己存的。
pub fn restore_version(conn: &Connection, report_id: i64, version_id: i64) -> Result<bool> {
    let content: String = match conn.query_row(
        "SELECT content FROM report_version WHERE id = ?1 AND report_id = ?2",
        params![version_id, report_id],
        |r| r.get(0),
    ) {
        Ok(c) => c,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(false),
        Err(e) => return Err(e),
    };
    let parsed: Value = serde_json::from_str(&content)
        .map_err(|e| rusqlite::Error::InvalidParameterName(format!("版本内容不是 JSON: {e}")))?;

    let tx = conn.unchecked_transaction()?;
    // 1) 先备份当前状态（在同一事务里，失败就一起回滚）
    {
        let cur = get(&tx, report_id)?.ok_or(rusqlite::Error::InvalidParameterName(
            format!("报告不存在: {report_id}")
        ))?;
        let secs = sections(&tx, report_id)?;
        let snap = serde_json::json!({
            "title": cur.title, "status": cur.status,
            "config": cur.config, "materials": cur.materials, "sections": secs,
        });
        let next: i64 = tx.query_row(
            "SELECT COALESCE(MAX(version_no), 0) + 1 FROM report_version WHERE report_id = ?1",
            params![report_id],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO report_version (report_id, version_no, content, description, created_at)
             VALUES (?1, ?2, ?3, '恢复前自动备份', ?4)",
            params![report_id, next, snap.to_string(), now()],
        )?;
    }
    // 2) 恢复报告主体
    tx.execute(
        "UPDATE report SET title = ?1, status = ?2, config = ?3, materials = ?4, updated_at = ?5
         WHERE id = ?6",
        params![
            parsed.get("title").and_then(Value::as_str).unwrap_or(""),
            parsed.get("status").and_then(Value::as_str).unwrap_or("drafting"),
            parsed.get("config").map(Value::to_string).unwrap_or_else(|| "{}".into()),
            parsed.get("materials").map(Value::to_string).unwrap_or_else(|| "{}".into()),
            now(),
            report_id,
        ],
    )?;
    // 3) 章节整体替换：先删后插，同一事务
    tx.execute("DELETE FROM report_section WHERE report_id = ?1", params![report_id])?;
    if let Some(arr) = parsed.get("sections").and_then(Value::as_array) {
        for s in arr {
            let gaps = s.get("evidenceGaps").or_else(|| s.get("evidence_gaps"));
            let gaps_json = match gaps {
                Some(v) if v.as_array().map(|a| !a.is_empty()).unwrap_or(false) => v.to_string(),
                _ => "[]".into(),
            };
            tx.execute(
                "INSERT INTO report_section (uid, report_id, parent_id, title, outline, content, order_index, evidence_gaps, created_at, updated_at)
                 VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
                params![
                    new_uid("sec"),
                    report_id,
                    s.get("title").and_then(Value::as_str).unwrap_or(""),
                    s.get("outline").and_then(Value::as_str).unwrap_or(""),
                    s.get("content").and_then(Value::as_str).unwrap_or(""),
                    s.get("orderIndex").or_else(|| s.get("order_index")).and_then(Value::as_i64).unwrap_or(0),
                    gaps_json,
                    now(),
                ],
            )?;
        }
    }
    tx.commit()?;
    Ok(true)
}

pub fn delete_version(conn: &Connection, report_id: i64, version_id: i64) -> Result<bool> {
    Ok(conn.execute(
        "DELETE FROM report_version WHERE id = ?1 AND report_id = ?2",
        params![version_id, report_id],
    )? > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        crate::db::init_in_memory().unwrap()
    }

    #[test]
    fn create_report_seeds_template_sections_atomically() {
        let c = conn();
        let id = create(&c, "对拍周报", "weekly", None, None).unwrap();
        let r = get(&c, id).unwrap().expect("报告该存在");
        assert_eq!(r.status, "drafting");
        assert_eq!(r.template, "weekly");
        // config 默认值对齐 Oracle：tone / length 在 config 里，不是独立列
        assert_eq!(r.config["tone"], "professional");
        assert_eq!(r.config["length"], "medium");
        assert_eq!(r.config["template"], "weekly");
        // materials 的默认结构
        assert_eq!(r.materials["captures"], serde_json::json!([]));
        assert!(r.materials["active_workspace_id"].is_null());
        // 周报 4 个章节，order_index 从 1 开始
        let secs = sections(&c, id).unwrap();
        assert_eq!(secs.len(), 4);
        assert_eq!(secs[0].title, "本周工作概述");
        assert_eq!(secs[0].outline, "核心工作方向、整体完成情况");
        assert_eq!(secs[0].order_index, 1);
        assert_eq!(secs[3].title, "下周计划");
        assert_eq!(secs[3].order_index, 4);
    }

    /// 未知模板回退到 custom，不报错（对齐 Oracle 的 `?? TEMPLATE_DEFINITIONS.custom`）。
    /// 这是「15 个模板」那条事实的直接后果：不能拿过时注释去 CHECK 拒掉合法值。
    #[test]
    fn unknown_template_falls_back_to_custom_without_error() {
        let c = conn();
        let id = create(&c, "未来的模板", "some_new_template", None, None).unwrap();
        let secs = sections(&c, id).unwrap();
        let custom: Vec<&str> = secs.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(custom, ["概述", "主要内容", "总结"], "未登记模板该回退到 custom 的 3 个章节");
        // 模板 key 原样保留（不静默改写成 custom），用户以后能看到自己选了什么
        assert_eq!(get(&c, id).unwrap().unwrap().template, "some_new_template");
    }

    /// 未登记模板的显示名回退到 key 本身（对齐 Oracle 的 `?? template`），
    /// 不能回退成空串——那会让界面的模板名列看起来像数据丢了。
    #[test]
    fn template_name_falls_back_to_key_for_unknown() {
        assert_eq!(template_name("weekly"), "周报");
        assert_eq!(template_name("competitor"), "竞品分析");
        assert_eq!(template_name("custom"), "自定义");
        assert_eq!(template_name("some_new_template"), "some_new_template", "未登记要原样显示 key");
        assert_eq!(template_name(""), "", "空 key 也只能回退成空，不能 panic");
    }

    #[test]
    fn all_15_templates_seed_their_own_sections() {
        let c = conn();
        // 15 个模板都要能建出报告，且章节数与定义一致
        let expected = [
            ("weekly", 4), ("monthly", 4), ("quarterly", 5), ("annual", 5),
            ("meeting", 5), ("proposal", 4), ("industry_research", 5),
            ("data_analysis", 5), ("market_research", 5), ("user_research", 5),
            ("project_initiation", 5), ("feasibility_analysis", 5),
            ("review", 4), ("competitor", 4), ("custom", 3),
        ];
        let mut total_sections = 0;
        for (tpl, n) in expected {
            let id = create(&c, &format!("报告-{tpl}"), tpl, None, None).unwrap();
            let secs = sections(&c, id).unwrap();
            assert_eq!(secs.len(), n, "模板 {tpl} 应有 {n} 个章节，实际 {}", secs.len());
            total_sections += n;
        }
        assert_eq!(total_sections, 68, "15 模板共 68 章节（与 Oracle 抽取结果一致）");
        assert_eq!(TEMPLATE_SECTIONS.len(), 15);
    }

    #[test]
    fn status_check_rejects_invalid_value() {
        let c = conn();
        let id = create(&c, "x", "weekly", None, None).unwrap();
        // CHECK 约束要真的挡住非法状态，而不是静默写进去
        assert!(
            patch(&c, id, None, Some("archived"), None, None).is_err(),
            "非法 status 必须被 CHECK 拒绝"
        );
        // 合法值可以通过
        assert!(patch(&c, id, None, Some("reviewing"), None, None).unwrap());
        assert_eq!(get(&c, id).unwrap().unwrap().status, "reviewing");
    }

    #[test]
    fn citation_source_type_check_rejects_invalid() {
        let c = conn();
        assert!(
            insert_citation(&c, "not_a_source", "id1", "", "", None).is_err(),
            "非法 source_type 必须被 CHECK 拒绝"
        );
        assert!(insert_citation(&c, "web", "https://example.com", "p.3", "片段", Some(0.9)).is_ok());
    }

    /// **每次引用一行**：locator / snippet / confidence 是「这次引用」的属性，
    /// 不是来源的属性。同一份笔记引第 1 段与第 5 段，两次的 snippet 与 locator 都不同，
    /// 复用旧行会把后一次的信息静默丢掉（曾经的错误实现就是这样，已由导出链路测试抓到）。
    #[test]
    fn insert_citation_keeps_one_row_per_reference() {
        let c = conn();
        let a = insert_citation(&c, "note", "42", "第1段", "第一次", Some(0.9)).unwrap();
        let b = insert_citation(&c, "note", "42", "第5段", "第二次", Some(0.3)).unwrap();
        assert_ne!(a, b, "同来源的两次引用是两行，各自的 locator/snippet 都要保住");
        let n: i64 = c.query_row("SELECT COUNT(*) FROM citation", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
        // 逐行核对信息没丢
        let rows: Vec<(String, String, f64)> = c
            .prepare("SELECT locator, snippet, confidence FROM citation ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows[0], ("第1段".to_string(), "第一次".to_string(), 0.9));
        assert_eq!(rows[1], ("第5段".to_string(), "第二次".to_string(), 0.3));
        // 同源合并是导出层的职责，不是存储层的
        let ordered = vec![(1, "甲[M1]乙[M2]".to_string())];
        let cites = vec![
            crate::report_export::CitationRow {
                section_id: 1, position: 1, source_type: "note".into(), source_id: "42".into(),
                locator: "第1段".into(), snippet: "第一次".into(), title: "笔记42".into(), url: None,
            },
            crate::report_export::CitationRow {
                section_id: 1, position: 2, source_type: "note".into(), source_id: "42".into(),
                locator: "第5段".into(), snippet: "第二次".into(), title: "笔记42".into(), url: None,
            },
        ];
        let norm = crate::report_export::normalize(&ordered, &cites);
        assert_eq!(norm.bibliography.len(), 1, "导出层才把同源并成一条参考文献");
        assert_eq!(norm.bibliography[0].snippet, "第一次 | 第二次", "两条 snippet 都在，没丢");
    }

    /// section_id 用 0 而不是 NULL 的回报：报告级引文的重复挂载真的被主键去重。
    /// Oracle 的表在这里是失效的（NULL 参与主键 → 互不相等 → 可无限重复插入）。
    #[test]
    fn report_level_citation_attach_is_idempotent() {
        let c = conn();
        let rid = create(&c, "x", "weekly", None, None).unwrap();
        let cid = insert_citation(&c, "web", "https://a", "", "", None).unwrap();
        attach_citation(&c, rid, 0, cid, 1).unwrap();
        attach_citation(&c, rid, 0, cid, 1).unwrap();
        attach_citation(&c, rid, 0, cid, 1).unwrap();
        let n: i64 = c.query_row(
            "SELECT COUNT(*) FROM report_citation WHERE report_id = ?1",
            params![rid],
            |r| r.get(0),
        )
        .unwrap();
        assert_eq!(n, 1, "同 (报告, 0, 引文, 位置) 重复挂载必须只有一行");
    }

    #[test]
    fn citations_join_source_details_in_one_query() {
        let c = conn();
        let rid = create(&c, "x", "weekly", None, None).unwrap();
        let secs = sections(&c, rid).unwrap();
        let c1 = insert_citation(&c, "note", "7", "第2段", "用户偏好中文", Some(0.95)).unwrap();
        let c2 = insert_citation(&c, "web", "https://b", "", "市场数据", None).unwrap();
        attach_citation(&c, rid, secs[0].id, c1, 1).unwrap();
        attach_citation(&c, rid, 0, c2, 1).unwrap();

        let all = citations_of_report(&c, rid).unwrap();
        assert_eq!(all.len(), 2);
        // 章节级排在报告级之前（section_id 升序：章节 id > 0，报告级 = 0）
        assert_eq!(all[0].1.source_type, "web", "报告级(section_id=0) 应排在最前");
        assert_eq!(all[0].0.section_id, 0);
        assert_eq!(all[1].1.snippet, "用户偏好中文");
        assert_eq!(all[1].1.confidence, Some(0.95));
    }

    /// 整批替换引文必须原子：删成功而插失败不该留下「无出处」的章节。
    #[test]
    fn replace_citations_swaps_whole_set() {
        let c = conn();
        let rid = create(&c, "x", "weekly", None, None).unwrap();
        let sid = sections(&c, rid).unwrap()[0].id;
        let a = insert_citation(&c, "note", "1", "", "", None).unwrap();
        let b = insert_citation(&c, "note", "2", "", "", None).unwrap();
        let d = insert_citation(&c, "web", "https://x", "", "", None).unwrap();
        attach_citation(&c, rid, sid, a, 1).unwrap();
        attach_citation(&c, rid, sid, b, 2).unwrap();
        assert_eq!(citations_of_report(&c, rid).unwrap().len(), 2);

        replace_citations(&c, rid, sid, &[d]).unwrap();
        let after = citations_of_report(&c, rid).unwrap();
        assert_eq!(after.len(), 1, "旧的整批消失、新的只剩一条");
        assert_eq!(after[0].1.source_type, "web");
        assert_eq!(after[0].0.position, 1, "位置从 1 开始重新编号");
    }

    /// 版本恢复：先自动备份当前状态，再整体替换章节，全程原子。
    /// 这条同时验的是「恢复不会把用户数据吃掉」——备份版本必须存在。
    #[test]
    fn restore_version_backs_up_current_state_first() {
        let c = conn();
        let rid = create(&c, "初稿", "weekly", None, None).unwrap();
        // v1 = 初稿状态
        create_version(&c, rid, "第一版").unwrap();
        // 改成 v2 的样子
        patch(&c, rid, Some("改过标题"), Some("done"), None, None).unwrap();
        let secs = sections(&c, rid).unwrap();
        update_section(&c, rid, secs[0].id, Some("改过的章节标题"), None, Some("正文"), None, None).unwrap();
        assert_eq!(sections(&c, rid).unwrap()[0].title, "改过的章节标题");

        // 恢复到 v1
        let v1 = list_versions(&c, rid).unwrap().into_iter().find(|v| v.version_no == 1).unwrap();
        assert!(restore_version(&c, rid, v1.id).unwrap());

        // 报告回到初稿
        let r = get(&c, rid).unwrap().unwrap();
        assert_eq!(r.title, "初稿");
        assert_eq!(r.status, "drafting");
        assert_eq!(sections(&c, rid).unwrap()[0].title, "本周工作概述", "章节要恢复成 v1 的内容");
        // 恢复前自动备份产生了 v2：显式存的 v1（「第一版」）+ 自动备份的 v2，共 2 个
        let vers = list_versions(&c, rid).unwrap();
        assert_eq!(vers.len(), 2, "实际 {:?}", vers.iter().map(|v| (v.version_no, &v.description)).collect::<Vec<_>>());
        let auto = vers.iter().find(|v| v.description == "恢复前自动备份").expect("自动备份版本要存在");
        let snapshot: Value = serde_json::from_str(
            &c.query_row::<String, _, _>(
                "SELECT content FROM report_version WHERE id = ?1",
                params![auto.id],
                |r| r.get(0),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(snapshot["title"], "改过标题", "自动备份存的是恢复前的状态，用户没丢数据");
        assert_eq!(snapshot["status"], "done");
    }

    #[test]
    fn restore_missing_version_returns_false_without_touching_data() {
        let c = conn();
        let rid = create(&c, "x", "weekly", None, None).unwrap();
        let before = sections(&c, rid).unwrap().len();
        assert!(!restore_version(&c, rid, 9999).unwrap(), "版本不存在要返回 false 而不是 panic");
        assert_eq!(sections(&c, rid).unwrap().len(), before, "数据不能被碰");
        assert_eq!(list_versions(&c, rid).unwrap().len(), 0, "也不该产生自动备份");
    }

    /// 版本号唯一约束：并发下不能算出同一个号（Oracle 无约束，会静默覆盖）。
    #[test]
    fn version_numbers_are_unique_per_report() {
        let c = conn();
        let rid = create(&c, "x", "weekly", None, None).unwrap();
        create_version(&c, rid, "a").unwrap();
        create_version(&c, rid, "b").unwrap();
        create_version(&c, rid, "c").unwrap();
        let vers = list_versions(&c, rid).unwrap();
        assert_eq!(vers.len(), 3);
        let mut nos: Vec<i64> = vers.iter().map(|v| v.version_no).collect();
        nos.sort();
        assert_eq!(nos, vec![1, 2, 3], "版本号连续且不重复");
        // 手动插一个撞号的必须失败（约束真的在）
        assert!(c
            .execute(
                "INSERT INTO report_version (report_id, version_no, content, created_at) VALUES (?1, 2, '{}', ?2)",
                params![rid, now()],
            )
            .is_err());
        // 别的报告用同一个版本号不受影响
        let rid2 = create(&c, "y", "weekly", None, None).unwrap();
        assert!(create_version(&c, rid2, "另一个报告").is_ok());
    }

    #[test]
    fn delete_report_cascades_sections_and_citations() {
        let c = conn();
        let rid = create(&c, "x", "weekly", None, None).unwrap();
        let sid = sections(&c, rid).unwrap()[0].id;
        let cid = insert_citation(&c, "note", "1", "", "", None).unwrap();
        attach_citation(&c, rid, sid, cid, 1).unwrap();
        create_version(&c, rid, "v1").unwrap();

        assert!(delete(&c, rid).unwrap());
        assert!(get(&c, rid).unwrap().is_none());
        assert_eq!(sections(&c, rid).unwrap().len(), 0, "章节随报告删除");
        assert_eq!(citations_of_report(&c, rid).unwrap().len(), 0, "引文关联随报告删除");
        assert_eq!(list_versions(&c, rid).unwrap().len(), 0, "版本随报告删除");
        // citation 本体不删：它描述的是来源，别的报告可能也在引用
        let n: i64 = c.query_row("SELECT COUNT(*) FROM citation", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "来源登记要保留，其它报告可能还在引用");
    }

    #[test]
    fn delete_section_promotes_children_instead_of_cascading() {
        let c = conn();
        let rid = create(&c, "x", "weekly", None, None).unwrap();
        let secs = sections(&c, rid).unwrap();
        let parent = secs[0].id;
        let child = add_section(&c, rid, Some(parent), "子章节", "大纲", "正文", None, None).unwrap();
        let grand = add_section(&c, rid, Some(child), "孙章节", "", "正文", None, None).unwrap();
        let before = sections(&c, rid).unwrap();
        // weekly 4 章 + 子 + 孙 = 6
        assert_eq!(
            before.len(),
            6,
            "删除前应有 6 章：{:?}",
            before.iter().map(|s| (s.id, &s.title, s.parent_id)).collect::<Vec<_>>()
        );

        assert!(delete_section(&c, rid, parent).unwrap());
        let after = sections(&c, rid).unwrap();
        // 删掉父剩 5（子与孙都还在，内容不丢）
        assert_eq!(
            after.len(),
            5,
            "实际 {:?}",
            after.iter().map(|s| (s.id, &s.title, s.parent_id)).collect::<Vec<_>>()
        );
        let child_row = after.iter().find(|s| s.id == child).expect("子章节不能被连带删除");
        assert!(child_row.parent_id.is_none(), "子章节升为顶级");
        let grand_row = after.iter().find(|s| s.id == grand).expect("孙章节也要在");
        assert_eq!(grand_row.parent_id, Some(child), "孙仍挂在子下");
    }

    #[test]
    fn add_section_orders_by_next_in_same_level() {
        let c = conn();
        let rid = create(&c, "x", "custom", None, None).unwrap();
        let base = sections(&c, rid).unwrap().len() as i64; // custom 有 3 个
        let a = add_section(&c, rid, None, "顶级A", "", "", None, None).unwrap();
        let b = add_section(&c, rid, None, "顶级B", "", "", None, None).unwrap();
        let secs = sections(&c, rid).unwrap();
        assert_eq!(secs.len() as i64, base + 2);
        // 同级递增，不撞号
        let oa = secs.iter().find(|s| s.id == a).unwrap().order_index;
        let ob = secs.iter().find(|s| s.id == b).unwrap().order_index;
        assert!(ob > oa, "后加的排在后面：{oa} vs {ob}");
        // 子章节的 order 与顶级独立（同级各自算）
        let child = add_section(&c, rid, Some(a), "子1", "", "", None, None).unwrap();
        let co = sections(&c, rid).unwrap().iter().find(|s| s.id == child).unwrap().order_index;
        assert_eq!(co, 1, "子章节在自己的层级里从 1 开始");
    }

    #[test]
    fn reorder_sections_only_touches_owning_report() {
        let c = conn();
        let r1 = create(&c, "a", "custom", None, None).unwrap();
        let r2 = create(&c, "b", "custom", None, None).unwrap();
        let s2 = sections(&c, r2).unwrap();
        let mut ids: Vec<i64> = sections(&c, r1).unwrap().iter().map(|s| s.id).collect();
        ids.reverse();
        // 恶意/失误把别的报告的章节 id 也塞进来：不能被改到
        let foreign = s2[0].id;
        let polluted = {
            let mut v = ids.clone();
            v.push(foreign);
            v
        };
        reorder_sections(&c, r1, &polluted).unwrap();
        let after_foreign = sections(&c, r2).unwrap();
        assert_eq!(after_foreign[0].id, foreign, "别的报告章节顺序不能被串改");
        let after = sections(&c, r1).unwrap();
        // ids 已 reverse 过，所以 ids[0] 是原来排在最后的那条；重排后它该排第一
        assert_eq!(after[0].id, ids[0], "本报告的顺序真的反转了");
        assert_eq!(after[2].id, ids[2], "第三条该是原来排第一的那条");
        // 顺序归一成连续整数
        let orders: Vec<i64> = after.iter().map(|s| s.order_index).collect();
        assert_eq!(orders, vec![1, 2, 3], "重排后是连续的 1..n，不是稀疏大数：{orders:?}");
    }

    #[test]
    fn patch_bumps_updated_at_and_empty_patch_does_not() {
        let c = conn();
        let rid = create(&c, "x", "weekly", None, None).unwrap();
        let before = get(&c, rid).unwrap().unwrap().updated_at.clone();
        // 空 patch：不写库、不 bump
        assert!(patch(&c, rid, None, None, None, None).unwrap());
        assert_eq!(get(&c, rid).unwrap().unwrap().updated_at, before, "没改字段就不该动时间戳");
        // 真改才 bump
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert!(patch(&c, rid, Some("新标题"), None, None, None).unwrap());
        assert!(get(&c, rid).unwrap().unwrap().updated_at > before);
    }

    #[test]
    fn stats_group_by_status_with_total() {
        let c = conn();
        let a = create(&c, "a", "weekly", None, None).unwrap();
        let b = create(&c, "b", "weekly", None, None).unwrap();
        create(&c, "c", "weekly", None, None).unwrap();
        patch(&c, a, None, Some("done"), None, None).unwrap();
        patch(&c, b, None, Some("reviewing"), None, None).unwrap();
        let s = stats(&c).unwrap();
        assert_eq!(s, ReportStats { drafting: 1, reviewing: 1, done: 1, total: 3 });
    }

    #[test]
    fn list_filters_by_status_and_template_with_pagination() {
        let c = conn();
        for i in 0..5 {
            let id = create(&c, &format!("r{i}"), "weekly", None, None).unwrap();
            if i % 2 == 0 {
                patch(&c, id, None, Some("done"), None, None).unwrap();
            }
        }
        create(&c, "竞品", "competitor", None, None).unwrap();

        let all = list(&c, &[], None, 100, 0).unwrap();
        assert_eq!(all.len(), 6);
        let done = list(&c, &["done".to_string()], None, 100, 0).unwrap();
        assert_eq!(done.len(), 3);
        // 多状态 IN 一次查：本例只有 done(3) 与 drafting(2)，没有 reviewing，
        // 所以 done+reviewing = 3（这条主要验的是 IN 列表能拼出正确数量的占位符，
        // 而不是结果里必须出现第二种状态）
        let mixed = list(&c, &["done".to_string(), "reviewing".to_string()], None, 100, 0).unwrap();
        assert_eq!(mixed.len(), 3, "done 的 3 条 + reviewing 的 0 条");
        // drafting+done 是全覆盖：5 个 weekly 里 i=0,2,4 → done(3)、i=1,3 → drafting(2)，
        // 外加那个 competitor 报告默认 drafting ⇒ drafting(3) + done(3) = 6
        let both = list(&c, &["drafting".to_string(), "done".to_string()], None, 100, 0).unwrap();
        assert_eq!(both.len(), 6, "两个状态一次查回应覆盖全部 6 个报告");
        // 只筛 drafting：要能排除掉 done 的 3 个，且把 competitor 那条也算进来
        let onlyDraft = list(&c, &["drafting".to_string()], None, 100, 0).unwrap();
        assert_eq!(onlyDraft.len(), 3, "drafting 3 条（weekly 2 + competitor 1）");
        let by_tpl = list(&c, &[], Some("competitor"), 100, 0).unwrap();
        assert_eq!(by_tpl.len(), 1);
        // 分页
        let page = list(&c, &[], None, 2, 1).unwrap();
        assert_eq!(page.len(), 2, "limit 生效");
    }

    #[test]
    fn uid_is_stable_and_distinct_while_id_autoincrements() {
        let c = conn();
        let a = create(&c, "a", "weekly", None, None).unwrap();
        let b = create(&c, "b", "weekly", None, None).unwrap();
        let ra = get(&c, a).unwrap().unwrap();
        let rb = get(&c, b).unwrap().unwrap();
        assert!(rb.id > ra.id, "内部 id 自增");
        assert_ne!(ra.uid, rb.uid, "uid 互不相同");
        assert!(ra.uid.starts_with("rpt_"), "uid 带前缀便于日志辨认");
        // 章节也有自己的 uid（citation 指向它，而不是指向会漂移的 rowid）
        let secs = sections(&c, a).unwrap();
        assert!(secs[0].uid.starts_with("sec_"));
        assert_ne!(secs[0].uid, secs[1].uid);
    }

    #[test]
    fn evidence_gaps_empty_array_is_stored_as_brackets_not_null() {
        let c = conn();
        let rid = create(&c, "x", "weekly", None, None).unwrap();
        let sid = sections(&c, rid).unwrap()[0].id;
        // 空数组 → '[]'（读取端不判空）
        update_section(&c, rid, sid, None, None, None, None, Some(&serde_json::json!([]))).unwrap();
        let s = sections(&c, rid).unwrap().remove(0);
        assert_eq!(s.evidence_gaps, serde_json::json!([]));
        // 非空 → 原样存
        let gaps = serde_json::json!([{"desc": "缺 Q3 销售数据", "priority": "high"}]);
        update_section(&c, rid, sid, None, None, None, None, Some(&gaps)).unwrap();
        let s2 = sections(&c, rid).unwrap().remove(0);
        assert_eq!(s2.evidence_gaps[0]["priority"], "high");
    }

    /// **引文从落库到导出的完整链路**（M2-C 的核心回归）。
    ///
    /// 这条链曾经断过：生成章节时 `store_citations` 只进了返回 JSON、从没写库，
    /// 于是 `report_citation` 永远是空表，导出的参考文献列表也就是空的——
    /// 正文里的 `[M1]` 看着正常，实际没有任何可追溯的出处，而且**表面看不出来**。
    /// 这个测试把「落库 → 读回 → 规范化 → 渲染」串起来钉住，防止再悄悄断掉。
    #[test]
    fn citations_flow_from_storage_into_normalized_export() {
        let c = conn();
        let rid = create(&c, "Q3 复盘", "weekly", None, None).unwrap();
        let secs = sections(&c, rid).unwrap();
        let (s1, s2) = (secs[0].id, secs[1].id);

        // 章节 1 引两条（笔记11 + capture），章节 2 再引一次同一份笔记11
        let note_a = insert_citation(&c, "note", "11", "第一段", "营收增长 23%", Some(0.9)).unwrap();
        let cap_b = insert_citation(&c, "capture", "cap-1", "", "客户访谈记录", Some(0.3)).unwrap();
        replace_citations(&c, rid, s1, &[note_a, cap_b]).unwrap();
        // 同源的第二次引用是**独立一行**：locator 与 snippet 都不同，不能被覆盖
        let note_a2 = insert_citation(&c, "note", "11", "第二段", "新客户签约驱动", Some(0.9)).unwrap();
        assert_ne!(note_a, note_a2, "每次引用一行（同源合并是导出层的职责）");
        replace_citations(&c, rid, s2, &[note_a2]).unwrap();

        // 读回（命令层导出时就是这么组装 CitationRow 的）
        let raw = citations_of_report(&c, rid).unwrap();
        assert_eq!(raw.len(), 3, "章节1 两条 + 章节2 一条，共 3 条关联");

        let rows: Vec<crate::report_export::CitationRow> = raw
            .iter()
            .map(|(loc, cit)| crate::report_export::CitationRow {
                section_id: loc.section_id,
                position: loc.position,
                source_type: cit.source_type.clone(),
                source_id: cit.source_id.clone(),
                locator: cit.locator.clone(),
                snippet: cit.snippet.clone(),
                // 标题按来源类型给（真实导出会回查实体标题，见 resolve_citation_source）
                title: match cit.source_type.as_str() {
                    "note" => format!("笔记{}", cit.source_id),
                    _ => format!("记录{}", cit.source_id),
                },
                url: None,
            })
            .collect();
        let ordered: Vec<(i64, String)> = vec![
            (s1, "营收向好[M1]，客户声音[M2]".to_string()),
            (s2, "再看同一份笔记[M1]".to_string()),
        ];
        let norm = crate::report_export::normalize(&ordered, &rows);

        // 同源（笔记11）被两章各引一次 → 参考文献只一条，snippet 合并
        assert_eq!(norm.bibliography.len(), 2, "笔记11 与 capture 各一条");
        let note_entry = norm
            .bibliography
            .iter()
            .find(|e| e.source_type == "note")
            .expect("笔记来源要在");
        assert_eq!(
            note_entry.snippet, "营收增长 23% | 新客户签约驱动",
            "同源 snippet 要合并（导出阶段做合并，存储阶段保留位置）"
        );
        // 编号按首次出现顺序：章节 1 的 note 是 [1]、capture 是 [2]；章节 2 复用 [1]
        assert_eq!(norm.bibliography[0].index, 1);
        assert_eq!(norm.contents[0].1, "营收向好[1]，客户声音[2]");
        assert_eq!(norm.contents[1].1, "再看同一份笔记[1]", "第二章的局部 [M1] 要映射到全局 [1]");
    }

    #[test]
    fn update_section_cannot_touch_another_reports_section() {
        let c = conn();
        let r1 = create(&c, "a", "weekly", None, None).unwrap();
        let r2 = create(&c, "b", "weekly", None, None).unwrap();
        let s2 = sections(&c, r2).unwrap()[0].id;
        // 拿 r2 的章节 id 去 r1 上报改：AND report_id 护栏要拦住
        assert!(!update_section(&c, r1, s2, Some("串改"), None, None, None, None).unwrap());
        assert_eq!(sections(&c, r2).unwrap()[0].title, "本周工作概述", "别人的章节没被改");
    }
}
