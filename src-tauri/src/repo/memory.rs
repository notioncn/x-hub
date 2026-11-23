//! 记忆仓储（M1）：四层记忆的读写 + 向量 BLOB 编解码 + 余弦检索 + embedding 待办队列。
//!
//! 行为基线是 ClawclAI 的 `memory/memory-manager.ts`（working / episodic / semantic / profile
//! 四层，`retrieve` 并发查四层再合并）。本模块只做**同步**的 DB 操作——向量化是网络活，
//! 由 `crate::embedding` 的后台 worker 消费 `embedding_job` 队列，不在这里发请求。
//!
//! 向量存储口径（见 M1 设计 §2）：`semantic_memory.embedding` 是 f32 小端 BLOB；
//! 只有 `embedding_status='ready'` 且 `(embedding_model, embedding_dim)` 与查询向量一致的
//! 行才参与余弦比较——不同模型/维度的向量空间不可比，混比会得到毫无意义的相似度。

use crate::repo::now;
use rusqlite::{params, Connection, Result};

// ---------------------------------------------------------------------------
// 向量编解码与余弦
// ---------------------------------------------------------------------------

/// f32 序列 → 小端字节 BLOB。维度由 `Vec<f32>` 长度隐含，落库时另存 `embedding_dim` 做校验。
pub fn encode_embedding(vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vec.len() * 4);
    for v in vec {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// 小端字节 BLOB → f32 序列。长度不是 4 的整数倍（脏数据）返回 None，调用方按「未向量化」处理。
pub fn decode_embedding(bytes: &[u8]) -> Option<Vec<f32>> {
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        // unwrap 安全：chunks_exact(4) 保证切片长度恰为 4
        out.push(f32::from_le_bytes(chunk.try_into().ok()?));
    }
    Some(out)
}

/// 余弦相似度。维度不等、任一方为零向量 → 0.0（不可比 = 不相干，不猜）。
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

/// 生成带前缀的记忆 id（对齐 ClawclAI 的 `generateId('wmem')` 习惯，便于日志里一眼看出层）。
fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", ulid::Ulid::new())
}

// ---------------------------------------------------------------------------
// 行结构
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkingMemory {
    pub id: String,
    pub session_id: String,
    pub content: String,
    pub metadata: String,
    pub importance: f64,
    pub created_at: String,
    pub last_accessed: String,
    pub access_count: i64,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EpisodicMemory {
    pub id: String,
    pub thread_id: Option<String>,
    pub summary: String,
    pub key_facts: String,
    pub topics: String,
    pub importance: f64,
    pub created_at: String,
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SemanticMemory {
    pub id: String,
    pub content: String,
    pub embedding_status: String,
    pub embedding_model: Option<String>,
    pub embedding_dim: Option<i64>,
    pub metadata: String,
    pub importance: f64,
    pub created_at: String,
    pub last_accessed: String,
    pub access_count: i64,
}

/// 余弦检索命中：语义行 + 相似度分。
#[derive(Debug, Clone)]
pub struct ScoredMemory {
    pub item: SemanticMemory,
    pub score: f32,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileEntry {
    pub key: String,
    pub value: String,
    pub confidence: f64,
    pub source: String,
    pub updated_at: String,
}

// ---------------------------------------------------------------------------
// working_memory
// ---------------------------------------------------------------------------

const WORKING_LIMIT: i64 = 50;

pub fn insert_working(
    conn: &Connection,
    session_id: &str,
    content: &str,
    metadata: &str,
    importance: f64,
) -> Result<String> {
    let id = new_id("wmem");
    let ts = now();
    conn.execute(
        "INSERT INTO working_memory (id, session_id, content, metadata, importance, created_at, last_accessed, access_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, 0)",
        params![id, session_id, content, metadata, importance, ts],
    )?;
    // 会话内滚动淘汰：只留最近访问的 WORKING_LIMIT 条（ClawclAI 同口径）
    conn.execute(
        "DELETE FROM working_memory
         WHERE session_id = ?1 AND id NOT IN (
             SELECT id FROM working_memory WHERE session_id = ?1
             ORDER BY last_accessed DESC LIMIT ?2
         )",
        params![session_id, WORKING_LIMIT],
    )?;
    Ok(id)
}

const WORKING_COLS: &str =
    "id, session_id, content, metadata, importance, created_at, last_accessed, access_count";

fn row_to_working(r: &rusqlite::Row) -> Result<WorkingMemory> {
    Ok(WorkingMemory {
        id: r.get(0)?,
        session_id: r.get(1)?,
        content: r.get(2)?,
        metadata: r.get(3)?,
        importance: r.get(4)?,
        created_at: r.get(5)?,
        last_accessed: r.get(6)?,
        access_count: r.get(7)?,
    })
}

/// 带相关性分的工作记忆命中。
#[derive(Debug, Clone)]
pub struct ScoredWorking {
    pub item: WorkingMemory,
    /// 综合分 = importance*0.35 + relevance*0.45（对齐 Oracle retrieveWorking）
    pub score: f64,
}

/// 工作层召回：限定当前会话 + 关键词相关性过滤 + 命中刷新访问计数。
///
/// 工作记忆本来就按会话滚动淘汰（上限 `WORKING_LIMIT` 条），**不需要候选池护栏**：
/// 单会话最多 50 条，全读进内存逐条算相关性是廉价的。这一点与情景层不同
/// （情景表跨会话累积，可以到几万条）。
///
/// 命中的条目要 `touch`（last_accessed + access_count）：淘汰策略按 last_accessed 排序，
/// 被召回过却没刷新的记忆会被当成冷的淘汰掉——用户下次问同样的事就找不回来了。
/// 工作层打分：读 + 算相关性 + 排序截断，**不写库**。
///
/// 与 [`retrieve_working`] 拆开是为了消除重复实现：召回路径要刷新访问计数
/// （否则被召回过却没标记的冷门记忆会被淘汰策略当冷的删掉），而检索质量评估
/// 必须只读——评估每跑一次都去改 `last_accessed`，等于观测者篡改被观测系统，
/// 淘汰顺序就失真了。两条路径共用本函数，打分口径不可能漂。
pub fn score_working_rows(
    conn: &Connection,
    session_id: &str,
    query: &str,
    limit: i64,
) -> Result<Vec<ScoredWorking>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {WORKING_COLS} FROM working_memory WHERE session_id = ?1
         ORDER BY last_accessed DESC"
    ))?;
    let rows = stmt.query_map(params![session_id], row_to_working)?;
    let mut scored: Vec<ScoredWorking> = Vec::new();
    for row in rows {
        let item = row?;
        let relevance = crate::repo::relevance::compute_relevance(&item.content, query);
        if relevance < crate::repo::relevance::MIN_RELEVANCE {
            continue;
        }
        scored.push(ScoredWorking {
            score: item.importance * 0.35 + relevance * 0.45,
            item,
        });
    }
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.item.created_at.cmp(&b.item.created_at))
    });
    scored.truncate(limit.max(0) as usize);
    Ok(scored)
}

pub fn retrieve_working(
    conn: &Connection,
    session_id: &str,
    query: &str,
    limit: i64,
) -> Result<Vec<ScoredWorking>> {
    let scored = score_working_rows(conn, session_id, query, limit)?;
    // 命中刷新：必须在 truncate 之后，只标记真正进了结果的那些
    let ts = now();
    for hit in &scored {
        conn.execute(
            "UPDATE working_memory SET last_accessed = ?1, access_count = access_count + 1 WHERE id = ?2",
            params![ts, hit.item.id],
        )?;
    }
    Ok(scored)
}

// ---------------------------------------------------------------------------
// episodic_memory
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn insert_episodic(
    conn: &Connection,
    thread_id: Option<&str>,
    summary: &str,
    key_facts: &str,
    topics: &str,
    importance: f64,
    expires_at: Option<&str>,
) -> Result<String> {
    let id = new_id("emem");
    conn.execute(
        "INSERT INTO episodic_memory (id, thread_id, summary, key_facts, topics, importance, created_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![id, thread_id, summary, key_facts, topics, importance, now(), expires_at],
    )?;
    Ok(id)
}

fn row_to_episodic(r: &rusqlite::Row) -> Result<EpisodicMemory> {
    Ok(EpisodicMemory {
        id: r.get(0)?,
        thread_id: r.get(1)?,
        summary: r.get(2)?,
        key_facts: r.get(3)?,
        topics: r.get(4)?,
        importance: r.get(5)?,
        created_at: r.get(6)?,
        expires_at: r.get(7)?,
    })
}

const EPISODIC_COLS: &str =
    "id, thread_id, summary, key_facts, topics, importance, created_at, expires_at";

/// 情景记忆的召回结果。
#[derive(Debug, Clone)]
pub struct EpisodicResult {
    pub items: Vec<ScoredEpisodic>,
    pub pool_limited: bool,
}

/// 带相关性分的情景命中。
#[derive(Debug, Clone)]
pub struct ScoredEpisodic {
    pub item: EpisodicMemory,
    /// 综合分 = importance*0.35 + relevance*0.55（对齐 Oracle retrieveEpisodic）
    pub score: f64,
    pub relevance: f64,
}

/// 情景层召回：未过期 + 有界候选池 + 关键词相关性过滤。
///
/// **为什么情景记忆要走关键词而不是向量**：只有语义层做了向量化，
/// 情景层与工作层存的是摘要与要点、没有向量。如果这两层不参与相关性判断，
/// `recall_memory` 就会把「所有未过期的情景记忆」按重要度一股脑塞给模型——
/// 用户问图表偏好，模型却收到一堆无关会议摘要，白烧上下文还容易得错结论。
/// `compute_relevance` 是纯计算、零网络，无云模式与未配 embedding 时照样工作。
///
/// 候选池同样有界（`MAX_SCAN_ROWS`）：情景表没有 4KB 向量，但十万行摘要读进内存
/// 逐条算相关性同样是把工作台拖死的量级。
pub fn retrieve_episodic(conn: &Connection, query: &str, limit: i64) -> Result<EpisodicResult> {
    let active = "WHERE expires_at IS NULL OR expires_at > ?1";
    let total: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM episodic_memory {active}"),
        params![now()],
        |r| r.get(0),
    )?;
    let pool_limited = total > MAX_SCAN_ROWS;

    // 与语义层同款：只有一条 SQL 形状（都带 LIMIT ?2），避免 if/else 各造一个闭包类型不兼容。
    // 未降级时 LIMIT 给 MAX_SCAN_ROWS —— 此时 total 在上限内，截不掉任何东西。
    let fetch = |order: &str, cap: i64| -> Result<Vec<EpisodicMemory>> {
        let sql = format!(
            "SELECT {EPISODIC_COLS} FROM episodic_memory {active} ORDER BY {order} LIMIT ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![now(), cap], row_to_episodic)?;
        rows.collect()
    };

    let candidates: Vec<EpisodicMemory> = if !pool_limited {
        fetch("importance DESC, created_at DESC", MAX_SCAN_ROWS)?
    } else {
        log::warn!("情景召回候选池降级：未过期 {total} 条 > {MAX_SCAN_ROWS}");
        let important = fetch("importance DESC, created_at DESC", SCAN_HALF)?;
        let recent = fetch("created_at DESC", SCAN_HALF)?;
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut merged = Vec::with_capacity(important.len() + recent.len());
        for row in important.into_iter().chain(recent) {
            if seen.insert(row.id.clone()) {
                merged.push(row);
            }
        }
        merged
    };

    let mut scored: Vec<ScoredEpisodic> = Vec::new();
    for item in candidates {
        // 相关性看 summary + key_facts + topics 三处（对齐 Oracle：用户记得的往往是
        // 一个关键词而不是整句摘要）
        let haystack = format!("{} {} {}", item.summary, item.key_facts, item.topics);
        let relevance = crate::repo::relevance::compute_relevance(&haystack, query);
        if relevance < crate::repo::relevance::MIN_RELEVANCE {
            continue;
        }
        let score = item.importance * 0.35 + relevance * 0.55;
        scored.push(ScoredEpisodic { item, score, relevance });
    }
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.item.created_at.cmp(&b.item.created_at))
    });
    scored.truncate(limit.max(0) as usize);
    Ok(EpisodicResult { items: scored, pool_limited })
}

// ---------------------------------------------------------------------------
// semantic_memory
// ---------------------------------------------------------------------------

const SEMANTIC_COLS: &str =
    "id, content, embedding_status, embedding_model, embedding_dim, metadata, importance, created_at, last_accessed, access_count";

fn row_to_semantic(r: &rusqlite::Row) -> Result<SemanticMemory> {
    Ok(SemanticMemory {
        id: r.get(0)?,
        content: r.get(1)?,
        embedding_status: r.get(2)?,
        embedding_model: r.get(3)?,
        embedding_dim: r.get(4)?,
        metadata: r.get(5)?,
        importance: r.get(6)?,
        created_at: r.get(7)?,
        last_accessed: r.get(8)?,
        access_count: r.get(9)?,
    })
}

/// 写入一条待向量化的语义记忆：status=pending，同时挂一个 embedding_job。
/// 向量化不在这里做——工具是同步的，网络请求交给后台 worker。
pub fn insert_semantic_pending(
    conn: &Connection,
    content: &str,
    metadata: &str,
    importance: f64,
) -> Result<String> {
    let id = new_id("smem");
    let ts = now();
    // 同事务：记忆行与队列行要么一起落，要么一起不落。拆开写会留下
    // 「pending 记忆但没有 job」的孤儿——它永远不会被向量化，也永远不会被检索命中。
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO semantic_memory (id, content, embedding_status, metadata, importance, created_at, last_accessed, access_count)
         VALUES (?1, ?2, 'pending', ?3, ?4, ?5, ?5, 0)",
        params![id, content, metadata, importance, ts],
    )?;
    tx.execute(
        "INSERT INTO embedding_job (id, memory_id, content, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![new_id("ejob"), id, content, ts],
    )?;
    tx.commit()?;
    Ok(id)
}

/// 暴力扫描的候选池上限（对齐 ClawclAI `MAX_RELEVANCE_SCAN_ROWS`）。
///
/// 为什么必须有界：一条 1024 维向量 ≈4KB，十万条就是 ≈400MB 读进内存再逐条算余弦——
/// 单次召回就能把工作台卡死。超过上限时降级成「重要的 N 条 + 最近的 N 条」去重后的
/// 有界集合：宁可漏掉几条冷门记忆，也不能让检索变成 OOM 风险。
const MAX_SCAN_ROWS: i64 = 1000;
/// 降级时重要度半边与新旧半边各取一半，合起来不超过 `MAX_SCAN_ROWS`。
const SCAN_HALF: i64 = MAX_SCAN_ROWS / 2;

/// 语义层的综合排序权重与下限（逐字对齐 Oracle `retrieveSemantic`）。
///
/// `score = similarity * 0.7 + importance * 0.3`，且 `score > 0.3` 才进结果。
///
/// **为什么不能只按纯余弦排序**：纯相似度会让一条「措辞很像但用户根本没说过」的记忆
/// 排在一句「表述平淡但是核心事实」之前；更重要的是，毫不相关的噪声（余弦 0.05）
/// 也会被塞进 top_k 喂给模型——白烧上下文，还容易让模型据此得出错误结论。
/// 掺入 importance 是让「用户明确强调过的事」有优先权，阈值是把噪声挡在外面。
pub const SIMILARITY_WEIGHT: f64 = 0.7;
pub const IMPORTANCE_WEIGHT: f64 = 0.3;
pub const MIN_SEMANTIC_SCORE: f64 = 0.3;

/// 余弦检索结果 + 是否发生了候选池降级。
///
/// `pool_limited` 要一路传到模型：召回变窄是**结果质量的改变**，
/// 悄悄少召回几条而不说明，模型会拿着一份不完整的记忆下结论。
#[derive(Debug, Clone)]
pub struct SearchResult {
    pub items: Vec<ScoredMemory>,
    pub pool_limited: bool,
}

/// 余弦检索：只取与查询向量同 (model, dim) 且已 ready 的行，逐条算余弦后取 top_k。
///
/// M1 是**暴力扫描**（设计 §3 决策 A）：千级万级够用，零外部依赖；量大再换 sqlite-vec，
/// 届时把本函数抽成 trait 即可，调用方不受影响。候选池超过 `MAX_SCAN_ROWS` 时按
/// 重要度 + 新近各取一半做有界降级（对齐 ClawclAI `selectBoundedCandidates`）。
pub fn search_semantic(
    conn: &Connection,
    query: &[f32],
    model: &str,
    top_k: i64,
) -> Result<SearchResult> {
    let dim = query.len() as i64;
    const WHERE: &str =
        "WHERE embedding_status = 'ready' AND embedding_model = ?1 AND embedding_dim = ?2";

    let total: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM semantic_memory {WHERE}"),
        params![model, dim],
        |r| r.get(0),
    )?;
    let pool_limited = total > MAX_SCAN_ROWS;

    // 统一的取候选闭包：**只有一条 SQL 形状**（都带 LIMIT ?3）。
    // 未降级时 LIMIT 给 MAX_SCAN_ROWS —— 此时 total <= 上限，这个 LIMIT 截不掉任何东西，
    // 语义与全量扫描完全一致。这样两个分支共用同一个闭包，不会出现
    // `MappedRows<{closure A}>` 与 `MappedRows<{closure B}>` 类型不兼容（Rust 里
    // 不同位置的闭包是不同类型，if/else 各写一个闭包就无法统一返回）。
    let fetch = |order: &str, half: i64| -> Result<Vec<(SemanticMemory, Vec<u8>)>> {
        let sql = format!(
            "SELECT {SEMANTIC_COLS}, embedding FROM semantic_memory {WHERE} ORDER BY {order} LIMIT ?3"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![model, dim, half], |r| {
            Ok((row_to_semantic(r)?, r.get::<_, Vec<u8>>(10)?))
        })?;
        rows.collect()
    };

    let candidates: Vec<(SemanticMemory, Vec<u8>)> = if !pool_limited {
        // 不排序也行，但给个确定的序能让「未降级」与「降级」两条路径的行为可预期
        fetch("importance DESC, created_at DESC", MAX_SCAN_ROWS)?
    } else {
        log::warn!(
            "语义检索候选池降级：可比向量 {total} 条 > {MAX_SCAN_ROWS}，各取重要/最近 {SCAN_HALF} 条"
        );
        let important = fetch("importance DESC, created_at DESC", SCAN_HALF)?;
        let recent = fetch("created_at DESC", SCAN_HALF)?;
        // 按 id 去重合并：同一条既重要又最近时不能算两次
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut merged: Vec<(SemanticMemory, Vec<u8>)> =
            Vec::with_capacity(important.len() + recent.len());
        for row in important.into_iter().chain(recent) {
            if seen.insert(row.0.id.clone()) {
                merged.push(row);
            }
        }
        merged
    };

    let mut scored: Vec<ScoredMemory> = Vec::with_capacity(candidates.len());
    for (item, bytes) in candidates {
        // 脏向量必须跳过，不能让它污染排序：
        // - decode 失败（字节数非 4 的倍数）= 记录损坏；
        // - 含 NaN/Inf = 余弦会变成 NaN，`partial_cmp` 对 NaN 返回 None，
        //   一条 NaN 能把整个排序搅乱（对齐 ClawclAI retrieveSemantic 的 Number.isFinite 过滤）。
        let Some(vec) = decode_embedding(&bytes) else { continue };
        if !vec.iter().all(|x| x.is_finite()) {
            continue;
        }
        let similarity = cosine(query, &vec) as f64;
        // 综合分：相似度为主、重要度为辅（权重见常量注释）
        let score = similarity * SIMILARITY_WEIGHT + item.importance * IMPORTANCE_WEIGHT;
        // 阈值挡噪声：毫不相关的记忆不该进模型上下文
        if score > MIN_SEMANTIC_SCORE {
            scored.push(ScoredMemory { score: score as f32, item });
        }
    }
    // 分数降序；同分按重要度、再按新旧（稳定可预期，不靠 SQLite 行序）
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(
                b.item
                    .importance
                    .partial_cmp(&a.item.importance)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then(a.item.created_at.cmp(&b.item.created_at))
    });
    scored.truncate(top_k.max(0) as usize);
    Ok(SearchResult { items: scored, pool_limited })
}

/// 无向量回落：按 importance + 新旧取 top_k（embedding 未配置 / 全部 pending 时用）。
pub fn list_semantic_fallback(conn: &Connection, top_k: i64) -> Result<Vec<SemanticMemory>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SEMANTIC_COLS} FROM semantic_memory
         ORDER BY importance DESC, created_at DESC LIMIT ?1"
    ))?;
    let rows = stmt.query_map(params![top_k], row_to_semantic)?;
    rows.collect()
}

pub fn touch_semantic(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "UPDATE semantic_memory SET last_accessed = ?1, access_count = access_count + 1 WHERE id = ?2",
        params![now(), id],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// user_profile
// ---------------------------------------------------------------------------

pub fn set_profile(
    conn: &Connection,
    key: &str,
    value: &str,
    confidence: f64,
    source: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO user_profile (key, value, confidence, source, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(key) DO UPDATE SET
            value = excluded.value,
            confidence = excluded.confidence,
            source = excluded.source,
            updated_at = excluded.updated_at",
        params![key, value, confidence, source, now()],
    )?;
    Ok(())
}

pub fn list_profile(conn: &Connection) -> Result<Vec<ProfileEntry>> {
    let mut stmt = conn.prepare(
        "SELECT key, value, confidence, source, updated_at FROM user_profile ORDER BY updated_at DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(ProfileEntry {
            key: r.get(0)?,
            value: r.get(1)?,
            confidence: r.get(2)?,
            source: r.get(3)?,
            updated_at: r.get(4)?,
        })
    })?;
    rows.collect()
}

// ---------------------------------------------------------------------------
// 界面视图：跨会话、按关键词过滤的分层列表
// ---------------------------------------------------------------------------

/// LIKE 的转义：`%` 与 `_` 是通配符，用户输入的关键词里出现它们时会误匹配
/// （搜「100%」本该找字面量，不转义就成了「100 后面跟任意串」）。
/// 用 `\` 作 ESCAPE 字符，三个元字符都要转义。
fn like_pattern(query: Option<&str>) -> String {
    let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) else {
        return "%".to_string();
    };
    let escaped = q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
    format!("%{escaped}%")
}

/// 工作记忆的全量列表（跨会话；界面要看到所有会话的，不只当前这个）。
pub fn list_working_all(conn: &Connection, query: Option<&str>, limit: i64) -> Result<Vec<WorkingMemory>> {
    let mut stmt = conn.prepare(
        "SELECT id, session_id, content, metadata, importance, created_at, last_accessed, access_count
         FROM working_memory WHERE content LIKE ?1 ESCAPE '\\'
         ORDER BY importance DESC, created_at DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![like_pattern(query), limit], |r| {
        Ok(WorkingMemory {
            id: r.get(0)?,
            session_id: r.get(1)?,
            content: r.get(2)?,
            metadata: r.get(3)?,
            importance: r.get(4)?,
            created_at: r.get(5)?,
            last_accessed: r.get(6)?,
            access_count: r.get(7)?,
        })
    })?;
    rows.collect()
}

/// 情景记忆全量列表（**含已过期的**：过期项不再被召回，但用户要能在界面上看见并删掉）。
pub fn list_episodic_all(conn: &Connection, query: Option<&str>, limit: i64) -> Result<Vec<EpisodicMemory>> {
    let pat = like_pattern(query);
    let mut stmt = conn.prepare(
        "SELECT id, thread_id, summary, key_facts, topics, importance, created_at, expires_at
         FROM episodic_memory
         WHERE summary LIKE ?1 ESCAPE '\\' OR key_facts LIKE ?1 ESCAPE '\\' OR topics LIKE ?1 ESCAPE '\\'
         ORDER BY importance DESC, created_at DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![pat, limit], |r| {
        Ok(EpisodicMemory {
            id: r.get(0)?,
            thread_id: r.get(1)?,
            summary: r.get(2)?,
            key_facts: r.get(3)?,
            topics: r.get(4)?,
            importance: r.get(5)?,
            created_at: r.get(6)?,
            expires_at: r.get(7)?,
        })
    })?;
    rows.collect()
}

/// 语义记忆全量列表（不含 embedding BLOB：二进制塞 JSON 既无意义又巨大）。
pub fn list_semantic_all(conn: &Connection, query: Option<&str>, limit: i64) -> Result<Vec<SemanticMemory>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SEMANTIC_COLS} FROM semantic_memory WHERE content LIKE ?1 ESCAPE '\\'
         ORDER BY importance DESC, created_at DESC LIMIT ?2"
    ))?;
    let rows = stmt.query_map(params![like_pattern(query), limit], row_to_semantic)?;
    rows.collect()
}

/// 档案按关键词过滤（key 或 value 命中即算）。
pub fn list_profile_filtered(conn: &Connection, query: Option<&str>) -> Result<Vec<ProfileEntry>> {
    let pat = like_pattern(query);
    let mut stmt = conn.prepare(
        "SELECT key, value, confidence, source, updated_at FROM user_profile
         WHERE key LIKE ?1 ESCAPE '\\' OR value LIKE ?1 ESCAPE '\\'
         ORDER BY updated_at DESC",
    )?;
    let rows = stmt.query_map(params![pat], |r| {
        Ok(ProfileEntry {
            key: r.get(0)?,
            value: r.get(1)?,
            confidence: r.get(2)?,
            source: r.get(3)?,
            updated_at: r.get(4)?,
        })
    })?;
    rows.collect()
}

// ---------------------------------------------------------------------------
// 删除（用户在界面上管理自己的记忆）
// ---------------------------------------------------------------------------

/// 删一条语义记忆，**同事务删掉它挂着的 embedding_job**。
///
/// 不清队列行会怎样：worker 下一轮 claim 到这条孤儿 job，拿不存在的 memory_id 去
/// `mark_job_ready` —— UPDATE 影响 0 行但**静默成功**，随后 DELETE 才把 job 清掉。
/// 看起来能自愈，实际期间白跑了一次网络请求烧额度；而若 UPDATE 先报错（锁竞争等），
/// job 就永久留在队列里被反复重试。删记忆与删它的待办任务必须是一个动作。
///
/// 返回是否真删到了行（false = id 不存在，调用方据此给「未找到」而不是谎报成功）。
pub fn delete_semantic(conn: &Connection, id: &str) -> Result<bool> {
    let tx = conn.unchecked_transaction()?;
    let removed = tx.execute("DELETE FROM semantic_memory WHERE id = ?1", params![id])?;
    tx.execute("DELETE FROM embedding_job WHERE memory_id = ?1", params![id])?;
    tx.commit()?;
    Ok(removed > 0)
}

pub fn delete_working(conn: &Connection, id: &str) -> Result<bool> {
    Ok(conn.execute("DELETE FROM working_memory WHERE id = ?1", params![id])? > 0)
}

pub fn delete_episodic(conn: &Connection, id: &str) -> Result<bool> {
    Ok(conn.execute("DELETE FROM episodic_memory WHERE id = ?1", params![id])? > 0)
}

pub fn delete_profile(conn: &Connection, key: &str) -> Result<bool> {
    Ok(conn.execute("DELETE FROM user_profile WHERE key = ?1", params![key])? > 0)
}

/// 四层删除计数（界面清空后要向用户如实报告删了多少）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearCounts {
    pub working: usize,
    pub episodic: usize,
    pub semantic: usize,
    pub profile: usize,
    pub jobs: usize,
}

/// 清空全部记忆 + 待办队列，单事务。
///
/// 这是「删光我的记忆」的隐私出口：要么全删成功、要么全不动，
/// 不允许出现「semantic 删了、profile 还在」的半清空状态（用户会以为删干净了）。
pub fn clear_all(conn: &Connection) -> Result<ClearCounts> {
    let tx = conn.unchecked_transaction()?;
    let counts = ClearCounts {
        working: tx.execute("DELETE FROM working_memory", [])?,
        episodic: tx.execute("DELETE FROM episodic_memory", [])?,
        semantic: tx.execute("DELETE FROM semantic_memory", [])?,
        profile: tx.execute("DELETE FROM user_profile", [])?,
        jobs: tx.execute("DELETE FROM embedding_job", [])?,
    };
    tx.commit()?;
    Ok(counts)
}

/// 按天数淘汰过期情景记忆（M1 隐私分层）。
///
/// 删除条件：**未设 `expires_at`** 且 `created_at` 超过 `retention_days` 天。
/// 设了显式 `expires_at` 的不受此约束（用户或 AI 明确指定了过期时间，以那个为准）。
/// `retention_days = 0` 时直接返回 0（永久保留，直到用户手动删）。
///
/// 为什么要这个：情景记忆是「过往会话要点」，时间一长大多已失去参考价值；
/// 留着只会让召回候选池变大、相关性下降。自动淘汰比让用户逐条删现实得多。
///
/// 时间比较用 ISO-8601 字符串的字典序（底座惯例：`repo::now()` 的纳秒 UTC，
/// 同一格式下字典序即时间序，索引与 `>` 比较都成立）。
pub fn prune_expired_episodic(conn: &Connection, retention_days: i64) -> Result<usize> {
    if retention_days <= 0 {
        return Ok(0);
    }
    //  cutoff = 当前时间往前推 retention_days 天
    let cutoff = chrono::Utc::now()
        .checked_sub_signed(chrono::Duration::days(retention_days))
        .map(|t| t.format("%Y-%m-%d %H:%M:%S%.6f").to_string())
        .unwrap_or_default();
    // 只删「未设 expires_at 且 created_at < cutoff」的：设了显式过期时间的由 expires_at 管
    conn.execute(
        "DELETE FROM episodic_memory
         WHERE expires_at IS NULL AND created_at < ?1",
        params![cutoff],
    )
}

/// 取某会话最近 N 条工作记忆，**按时间正序**返回（最早的在前）。
///
/// 两层查询是刻意的：内层 `ORDER BY created_at DESC LIMIT n` 先截出「最近 n 条」，
/// 外层再 `ORDER BY created_at ASC` 把它们还原成正序——模型读对话顺序才连贯，
/// 倒序会把结论放在前提前面，摘要质量明显变差（对齐 Oracle consolidateSessionInternal）。
/// `sequence` 用 rowid 兜底同一时间戳的多条，保证顺序稳定可复现。
pub fn recent_working_ordered(conn: &Connection, session_id: &str, limit: i64) -> Result<Vec<WorkingMemory>> {
    let mut stmt = conn.prepare(
        "SELECT id, session_id, content, metadata, importance, created_at, last_accessed, access_count
         FROM (
             SELECT rowid AS seq, id, session_id, content, metadata, importance, created_at, last_accessed, access_count
             FROM working_memory WHERE session_id = ?1
             ORDER BY created_at DESC, rowid DESC LIMIT ?2
         )
         ORDER BY created_at ASC, seq ASC",
    )?;
    // 外层 SELECT 只有 8 列（seq 在内层、没往外传），索引必须从 0 起。
    // 先前按内层 9 列写成 get(1)..get(8)，get(8) 直接越界 panic。
    let rows = stmt.query_map(params![session_id, limit], |r| {
        Ok(WorkingMemory {
            id: r.get(0)?,
            session_id: r.get(1)?,
            content: r.get(2)?,
            metadata: r.get(3)?,
            importance: r.get(4)?,
            created_at: r.get(5)?,
            last_accessed: r.get(6)?,
            access_count: r.get(7)?,
        })
    })?;
    rows.collect()
}

/// consolidation 的原子提交结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsolidationCommit {
    /// 是否写入了会话摘要（episodic 层）
    pub episodic_created: bool,
    /// 沉淀成语义记忆（待向量化）的条数
    pub semantic_stored: usize,
    /// 被清掉的工作记忆条数
    pub working_cleared: usize,
}

/// 固化提交：**插 episodic + 插 semantic + 删 working 必须在同一事务**。
///
/// 这是整个记忆生命周期里最需要原子的动作。拆开写的失败模式都很糟：
/// - 删 working 成功、插 episodic 失败 → 这段对话的**全部上下文凭空消失**；
/// - 插 episodic 成功、删 working 失败 → working 不被淘汰，下次固化又把同样的内容
///   再摘要一遍，episodic 层堆重复条目，而用户看不出哪些是旧的。
///
/// Oracle 正是用 `db.transaction(() => {...})` 包这三步的。
/// semantic 走 `insert_semantic_pending` 的同一口径（status=pending + 挂 embedding_job），
/// 向量化由后台 worker 异步做——比 Oracle 在固化里同步向量化更好：固化不该因为
/// embedding 服务慢而被拖住，而且进程重启队列不丢。
///
/// `semantic_rows` 是已筛过的候选（importance 阈值与可信类别由调用层判定），
/// 本函数只负责「要么全写要么全不写」，不再做业务过滤。
#[allow(clippy::too_many_arguments)]
pub fn commit_consolidation(
    conn: &Connection,
    session_id: &str,
    summary: Option<&str>,
    key_facts: &str,
    topics: &str,
    importance: f64,
    expires_at: Option<&str>,
    semantic_rows: &[(String, String, f64)], // (content, metadata_json, importance)
) -> Result<ConsolidationCommit> {
    let tx = conn.unchecked_transaction()?;
    let mut out = ConsolidationCommit::default();

    // ① episodic：只在真有摘要时插（空摘要写进去是垃圾条目，还不如没有）
    if let Some(s) = summary.map(str::trim).filter(|s| !s.is_empty()) {
        tx.execute(
            "INSERT INTO episodic_memory (id, thread_id, summary, key_facts, topics, importance, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![new_id("emem"), session_id, s, key_facts, topics, importance, now(), expires_at],
        )?;
        out.episodic_created = true;
    }

    // ② semantic：逐条插成 pending（同时挂 embedding_job，向量化交后台 worker）
    for (content, metadata, imp) in semantic_rows {
        let id = new_id("smem");
        let ts = now();
        tx.execute(
            "INSERT INTO semantic_memory (id, content, embedding_status, metadata, importance, created_at, last_accessed, access_count)
             VALUES (?1, ?2, 'pending', ?3, ?4, ?5, ?5, 0)",
            params![id, content, metadata, imp, ts],
        )?;
        tx.execute(
            "INSERT INTO embedding_job (id, memory_id, content, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![new_id("ejob"), id, content, ts],
        )?;
        out.semantic_stored += 1;
    }

    // ③ 删 working：只有前两步都成功后才清。一条都没沉淀时也要清——
    //    否则这段对话永远留在 working 层占着 50 条的坑位，却再也不会被固化。
    out.working_cleared =
        tx.execute("DELETE FROM working_memory WHERE session_id = ?1", params![session_id])?;

    tx.commit()?;
    Ok(out)
}

/// 各层条数（界面「AI 记住了 N 条」的概览，不必把内容全拉出来）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryCounts {
    pub working: i64,
    pub episodic: i64,
    pub semantic: i64,
    pub profile: i64,
    pub jobs_pending: i64,
}

pub fn counts(conn: &Connection) -> Result<MemoryCounts> {
    let mut one = |sql: &str| -> Result<i64> {
        conn.query_row(sql, [], |r| r.get(0))
    };
    Ok(MemoryCounts {
        working: one("SELECT COUNT(*) FROM working_memory")?,
        episodic: one("SELECT COUNT(*) FROM episodic_memory")?,
        semantic: one("SELECT COUNT(*) FROM semantic_memory")?,
        profile: one("SELECT COUNT(*) FROM user_profile")?,
        jobs_pending: one("SELECT COUNT(*) FROM embedding_job")?,
    })
}

// ---------------------------------------------------------------------------
// embedding_job 队列
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct EmbeddingJob {
    pub id: String,
    pub memory_id: String,
    pub content: String,
    pub attempts: i64,
}

/// 取一批待处理任务（按创建顺序）。worker 每轮调用；空队列返回空 vec，worker 据此 sleep。
pub fn claim_jobs(conn: &Connection, limit: i64) -> Result<Vec<EmbeddingJob>> {
    let mut stmt = conn.prepare(
        "SELECT id, memory_id, content, attempts FROM embedding_job ORDER BY created_at ASC LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![limit], |r| {
        Ok(EmbeddingJob {
            id: r.get(0)?,
            memory_id: r.get(1)?,
            content: r.get(2)?,
            attempts: r.get(3)?,
        })
    })?;
    rows.collect()
}

pub fn pending_count(conn: &Connection) -> Result<i64> {
    conn.query_row("SELECT COUNT(*) FROM embedding_job", [], |r| r.get(0))
}

/// 向量化成功：回写 BLOB + 置 ready，并删除已完成的队列行。
///
/// **两条写必须在同一事务**：宿主退出路径紧跟 `std::process::exit(0)`，worker 来不及优雅收尾。
/// 拆开写会留下半截状态——要么「记忆已 ready 但队列行还在」（下一轮重复向量化、白烧额度），
/// 要么「队列已删但记忆仍 pending」（这条记忆永远不会被检索到）。事务让两者要么全成要么全无。
pub fn mark_job_ready(
    conn: &Connection,
    job_id: &str,
    memory_id: &str,
    vec: &[f32],
    model: &str,
) -> Result<()> {
    let blob = encode_embedding(vec);
    let dim = vec.len() as i64;
    // unchecked_transaction：只需 &Connection（worker 拿的是 MutexGuard 的不可变借用），
    // 且本模块不与外层事务嵌套，语义上等价于普通事务但省掉 &mut 的连锁改动。
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE semantic_memory
         SET embedding = ?1, embedding_model = ?2, embedding_dim = ?3, embedding_status = 'ready'
         WHERE id = ?4",
        params![blob, model, dim, memory_id],
    )?;
    tx.execute("DELETE FROM embedding_job WHERE id = ?1", params![job_id])?;
    tx.commit()
}

/// 失败：attempts+1 并记错误。达到上限的行由 worker 转 dead（见 mark_job_dead），
/// 未达上限的留在队列里等下一轮重试。
pub fn mark_job_failed(conn: &Connection, job_id: &str, error: &str) -> Result<()> {
    conn.execute(
        "UPDATE embedding_job SET attempts = attempts + 1, last_error = ?2 WHERE id = ?1",
        params![job_id, error],
    )?;
    Ok(())
}

/// 彻底放弃：记忆标 failed（不再参与检索、也不再重试），队列行删除。
///
/// `semantic_memory` 没有错误列（失败态是一次性终态，不值得为它扩表），
/// 最后一次错误只进日志，供排查「为什么这条记忆一直没向量」。
pub fn mark_job_dead(conn: &Connection, job_id: &str, memory_id: &str, error: &str) -> Result<()> {
    log::warn!("embedding 任务放弃（{memory_id}）：{error}");
    // 同事务：否则「队列已删、记忆仍 pending」会让这条记忆永远悬在半途
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE semantic_memory SET embedding_status = 'failed' WHERE id = ?1",
        params![memory_id],
    )?;
    tx.execute("DELETE FROM embedding_job WHERE id = ?1", params![job_id])?;
    tx.commit()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_zero_retention_deletes_nothing() {
        let c = conn();
        // 很久以前的记录，但 retention_days=0 = 永久保留
        insert_episodic(&c, None, "远古记忆", "[]", "[]", 0.5, None).unwrap();
        // 手动把 created_at 改到 10 年前
        c.execute(
            "UPDATE episodic_memory SET created_at = '2016-01-01 00:00:00.000000'",
            [],
        ).unwrap();
        let n = prune_expired_episodic(&c, 0).unwrap();
        assert_eq!(n, 0, "retention_days=0 时不该删任何东西");
        assert_eq!(list_episodic_all(&c, None, 10).unwrap().len(), 1, "记录要还在");
    }

    #[test]
    fn prune_deletes_old_records_without_explicit_expiry() {
        let c = conn();
        // 两条：一条 10 年前、一条刚刚插入，都没设 expires_at
        insert_episodic(&c, None, "远古", "[]", "[]", 0.5, None).unwrap();
        c.execute(
            "UPDATE episodic_memory SET created_at = '2016-01-01 00:00:00.000000' WHERE summary = '远古'",
            [],
        ).unwrap();
        insert_episodic(&c, None, "新鲜", "[]", "[]", 0.5, None).unwrap();

        let n = prune_expired_episodic(&c, 90).unwrap();
        assert_eq!(n, 1, "只删超期的那条");
        let after = list_episodic_all(&c, None, 10).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].summary, "新鲜", "新鲜的要留下");
    }

    #[test]
    fn prune_respects_explicit_expiry_over_retention_days() {
        let c = conn();
        // 远古记录，但设了 expires_at 在未来（用户明确指定了保留期）
        insert_episodic(&c, None, "有显式过期", "[]", "[]", 0.5, Some("2099-01-01 00:00:00.000000")).unwrap();
        c.execute(
            "UPDATE episodic_memory SET created_at = '2016-01-01 00:00:00.000000'",
            [],
        ).unwrap();
        let n = prune_expired_episodic(&c, 90).unwrap();
        assert_eq!(n, 0, "设了显式 expires_at 的不受 retention_days 约束");
        assert_eq!(list_episodic_all(&c, None, 10).unwrap().len(), 1, "记录要还在");
    }

    #[test]
    fn prune_only_touches_episodic_not_other_layers() {
        let c = conn();
        // 各层都插一条远古记录
        insert_working(&c, "s1", "远古工作", "{}", 0.5).unwrap();
        insert_episodic(&c, None, "远古情景", "[]", "[]", 0.5, None).unwrap();
        insert_semantic_pending(&c, "远古语义", "{}", 0.5).unwrap();
        set_profile(&c, "k", "远古档案", 0.5, "manual").unwrap();
        // 把全部 created_at 改到 10 年前
        c.execute("UPDATE working_memory SET created_at = '2016-01-01 00:00:00.000000'", []).unwrap();
        c.execute("UPDATE episodic_memory SET created_at = '2016-01-01 00:00:00.000000'", []).unwrap();
        c.execute("UPDATE semantic_memory SET created_at = '2016-01-01 00:00:00.000000'", []).unwrap();
        c.execute("UPDATE user_profile SET updated_at = '2016-01-01 00:00:00.000000'", []).unwrap();

        let n = prune_expired_episodic(&c, 90).unwrap();
        assert_eq!(n, 1, "只删情景层那条");
        // 其余三层不受影响
        assert_eq!(list_working_all(&c, None, 10).unwrap().len(), 1, "工作层不动");
        assert_eq!(list_semantic_all(&c, None, 10).unwrap().len(), 1, "语义层不动");
        assert_eq!(list_profile(&c).unwrap().len(), 1, "档案层不动");
    }

    #[test]
    fn prune_negative_days_treated_as_zero() {
        let c = conn();
        insert_episodic(&c, None, "远古", "[]", "[]", 0.5, None).unwrap();
        c.execute("UPDATE episodic_memory SET created_at = '2016-01-01 00:00:00.000000'", []).unwrap();
        // 负数是脏配置，按 0 处理（不删）
        let n = prune_expired_episodic(&c, -10).unwrap();
        assert_eq!(n, 0, "负数 retention_days 不删任何东西");
        assert_eq!(list_episodic_all(&c, None, 10).unwrap().len(), 1);
    }

    fn conn() -> Connection {
        let c = crate::db::init_in_memory().unwrap();
        c
    }

    #[test]
    fn embedding_blob_roundtrip_is_lossless() {
        let v = vec![0.0f32, 1.0, -1.0, 0.5, f32::MIN, f32::MAX, 3.14159];
        let bytes = encode_embedding(&v);
        assert_eq!(bytes.len(), v.len() * 4);
        assert_eq!(decode_embedding(&bytes).unwrap(), v);
    }

    #[test]
    fn decode_rejects_dirty_bytes() {
        assert!(decode_embedding(&[1, 2, 3]).is_none()); // 非 4 倍数
        assert_eq!(decode_embedding(&[]).unwrap().len(), 0);
    }

    #[test]
    fn cosine_matches_known_values() {
        let a = vec![1.0f32, 0.0];
        let b = vec![1.0f32, 0.0];
        assert!((cosine(&a, &b) - 1.0).abs() < 1e-6);
        let c = vec![0.0f32, 1.0];
        assert!(cosine(&a, &c).abs() < 1e-6);
        let d = vec![-1.0f32, 0.0];
        assert!((cosine(&a, &d) + 1.0).abs() < 1e-6);
    }

    #[test]
    fn cosine_is_zero_for_mismatched_or_zero_vectors() {
        assert_eq!(cosine(&[1.0, 0.0], &[1.0]), 0.0); // 维度不等
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 1.0]), 0.0); // 零向量
        assert_eq!(cosine(&[], &[]), 0.0);
    }

    #[test]
    fn semantic_search_only_compares_same_model_and_dim() {
        let c = conn();
        // 同模型同维度：可比
        let id_a = insert_semantic_pending(&c, "用户喜欢 Go", "{}", 0.8).unwrap();
        mark_job_ready(&c, &job_id(&c, &id_a), &id_a, &[1.0, 0.0, 0.0], "m1").unwrap();
        // 同模型不同维度：不可比
        let id_b = insert_semantic_pending(&c, "另一段二维文本", "{}", 0.9).unwrap();
        mark_job_ready(&c, &job_id(&c, &id_b), &id_b, &[1.0, 1.0], "m1").unwrap();
        // 不同模型：不可比
        let id_c2 = insert_semantic_pending(&c, "别的模型的三维", "{}", 0.9).unwrap();
        mark_job_ready(&c, &job_id(&c, &id_c2), &id_c2, &[1.0, 0.0, 0.0], "m2").unwrap();
        // pending：还没向量
        insert_semantic_pending(&c, "还没向量化", "{}", 0.5).unwrap();

        let res = search_semantic(&c, &[1.0, 0.0, 0.0], "m1", 10).unwrap();
        assert_eq!(res.items.len(), 1, "只有同模型同维度且 ready 的行参与比较");
        assert_eq!(res.items[0].item.id, id_a);
        // 综合分 = similarity*0.7 + importance*0.3 = 1.0*0.7 + 0.8*0.3 = 0.94
        // （不再是纯余弦 1.0：加权是刻意的，见 SIMILARITY_WEIGHT 注释）
        assert!((res.items[0].score - 0.94f32).abs() < 1e-6, "实际 {}", res.items[0].score);
    }

    /// 阈值挡噪声：正交向量（毫不相关）即使 importance 拉满也不该进结果。
    ///
    /// 这是纯余弦排序做不到的——它会把这种条当「低分命中」照样塞给模型，
    /// 白烧上下文还容易让模型据此得错结论。
    #[test]
    fn semantic_threshold_blocks_orthogonal_noise() {
        let c = conn();
        // 与查询正交：similarity = 0；importance 顶格 1.0 → 综合分 = 0*0.7 + 1.0*0.3 = 0.3
        // 0.3 不满足 `> 0.3`（严格大于，对齐 Oracle），所以被挡
        let noise = insert_semantic_pending(&c, "完全无关但标得很重要", "{}", 1.0).unwrap();
        mark_job_ready(&c, &job_id(&c, &noise), &noise, &[0.0, 1.0], "m1").unwrap();
        let res = search_semantic(&c, &[1.0, 0.0], "m1", 10).unwrap();
        assert!(res.items.is_empty(), "正交噪声不该进结果，实际 {:?}", res.items.iter().map(|r| &r.item.content).collect::<Vec<_>>());

        // 同一条改成与查询同向就能被召回（证明它没被别的条件误杀）。
        // 这里**不能再调 mark_job_ready**：第一次调用已经把 embedding_job 行删了，
        // 第二次查 job_id 会 QueryReturnedNoRows。直接 UPDATE 语义行的向量列即可。
        c.execute(
            "UPDATE semantic_memory SET embedding = ?1 WHERE id = ?2",
            params![encode_embedding(&[1.0f32, 0.0]), noise],
        )
        .unwrap();
        let res2 = search_semantic(&c, &[1.0, 0.0], "m1", 10).unwrap();
        assert_eq!(res2.items.len(), 1, "同向后该能召回");
        // 同向 + importance 1.0 → 综合分 1.0
        assert!((res2.items[0].score - 1.0f32).abs() < 1e-6, "实际 {}", res2.items[0].score);
    }

    /// 候选池护栏（对齐 ClawclAI「候选池超过 1000 条时降级为有界的重要与最近候选」）。
    ///
    /// 验证手法：让**唯一一条与查询完全同向的记忆**处在「既不重要、也不最近」的中间位置。
    /// 其余条目与查询近似同向（相似度 ≈1）但 importance 很低，所以：
    /// - 未降级 → 目标条在池内，靠 importance 更高排到最前；
    /// - 降级 → 目标条被排除在有界集合之外，结果里根本没有它。
    ///
    /// 关键是**所有条目都能过 MIN_SEMANTIC_SCORE**：否则「漏掉目标」既可以由候选池解释、
    /// 也可以由阈值解释，对照就不成立。（上一版用正交向量做陪衬，加了阈值后陪衬全被挡掉、
    /// 结果恒为空，同样证不出候选池的作用。）
    #[test]
    fn semantic_scan_pool_is_bounded_when_over_limit() {
        let c = conn();
        let target = format!("第{}", MAX_SCAN_ROWS / 2);
        // 分数设计（综合分 = 相似度*0.7 + importance*0.3）：
        //   目标条：相似度 1.0、importance 0.9 → 0.700 + 0.270 = 0.970（严格最高）
        //   陪衬条：相似度 0.9、importance 0.5 → 0.630 + 0.150 = 0.780（过阈值，但低于目标）
        // 这样「未降级 → 目标排第一」「降级 → 目标不在池内、结果全是陪衬」两种情形
        // 的差别**只能由候选池边界解释**：既不是阈值挡掉的，也不是 top_k 截掉的。
        for i in 0..=MAX_SCAN_ROWS {
            let content = format!("第{i}条");
            let is_target = content == target;
            let importance = if is_target { 0.9 } else { 0.5 };
            let id = insert_semantic_pending(&c, &content, "{}", importance).unwrap();
            let jid = job_id(&c, &id);
            // 余弦只看方向不看模长：陪衬必须是与查询夹角的单位向量才能得到 0.9，
            // 写成 [0.9, 0.0] 会与 [1.0, 0.0] 同向、相似度仍是 1.0（模长不影响余弦）
            let vec = if is_target { [1.0f32, 0.0] } else { [0.9f32, 0.43589] };
            mark_job_ready(&c, &jid, &id, &vec, "m1").unwrap();
        }
        let res = search_semantic(&c, &[1.0, 0.0], "m1", 10).unwrap();
        assert!(res.pool_limited, "可比向量 {} 条 > {MAX_SCAN_ROWS}，必须标记降级", MAX_SCAN_ROWS + 1);
        assert_eq!(res.items.len(), 10, "陪衬都过阈值，top_k 应取满 10 条");
        assert!(
            res.items.iter().all(|r| r.item.content != target),
            "降级后有界集合不含这条居中记忆，它该被漏掉；实际 {:?}",
            res.items.iter().map(|r| &r.item.content).collect::<Vec<_>>()
        );
    }

    /// 未超限时不降级：同一条目标记忆必须能被召回。
    /// 与上一个测试构成对照——数据形状相同，差别只在总量是否越过上限。
    #[test]
    fn semantic_scan_is_unbounded_below_limit() {
        let c = conn();
        let target = "目标记忆";
        // 与降级测试同一套分数：陪衬 0.9/0.5 → 0.780，目标 1.0/0.9 → 0.970
        for i in 0..MAX_SCAN_ROWS - 1 {
            let id = insert_semantic_pending(&c, &format!("filler{i}"), "{}", 0.5).unwrap();
            let jid = job_id(&c, &id);
            // 单位向量、与查询夹角余弦 = 0.9（同降级测试的口径）
            mark_job_ready(&c, &jid, &id, &[0.9, 0.43589], "m1").unwrap();
        }
        let tid = insert_semantic_pending(&c, target, "{}", 0.9).unwrap();
        mark_job_ready(&c, &job_id(&c, &tid), &tid, &[1.0, 0.0], "m1").unwrap();

        let res = search_semantic(&c, &[1.0, 0.0], "m1", 10).unwrap();
        assert!(!res.pool_limited, "总量未越过 {MAX_SCAN_ROWS}，不该触发降级");
        assert_eq!(res.items.len(), 10);
        // 目标条在池内 → 综合分最高 → 排第一（对照：降级后它就消失了）
        assert_eq!(res.items[0].item.content, target, "在池内的目标记忆必须排第一");
        let expect = (1.0f64 * SIMILARITY_WEIGHT + 0.9 * IMPORTANCE_WEIGHT) as f32;
        assert!((res.items[0].score - expect).abs() < 1e-5, "实际 {}", res.items[0].score);
    }

    #[test]
    fn semantic_fallback_orders_by_importance_then_recency() {
        let c = conn();
        insert_semantic_pending(&c, "低重要", "{}", 0.1).unwrap();
        insert_semantic_pending(&c, "高重要", "{}", 0.9).unwrap();
        let rows = list_semantic_fallback(&c, 10).unwrap();
        assert_eq!(rows[0].content, "高重要");
    }

    #[test]
    fn working_memory_evicts_oldest_beyond_limit() {
        let c = conn();
        for i in 0..(WORKING_LIMIT + 10) {
            insert_working(&c, "s1", &format!("第{i}条"), "{}", 0.5).unwrap();
        }
        // 淘汰结果直接用 SQL 计数：这个测试要验的是「滚动淘汰到上限」，
        // 与相关性过滤无关，不该依赖某个召回版的实现细节
        let count = |sid: &str| -> i64 {
            c.query_row(
                "SELECT COUNT(*) FROM working_memory WHERE session_id = ?1",
                params![sid],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(count("s1"), WORKING_LIMIT);
        // 其它会话不受影响
        insert_working(&c, "s2", "别的会话", "{}", 0.5).unwrap();
        assert_eq!(count("s2"), 1);
    }

    #[test]
    fn profile_upsert_overwrites_same_key() {
        let c = conn();
        set_profile(&c, "城市", "上海", 0.9, "manual").unwrap();
        set_profile(&c, "城市", "北京", 0.7, "inferred").unwrap();
        let rows = list_profile(&c).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].value, "北京");
        assert_eq!(rows[0].source, "inferred");
    }

    #[test]
    fn job_queue_flows_pending_to_ready_and_deletes_row() {
        let c = conn();
        let id = insert_semantic_pending(&c, "待向量化文本", "{}", 0.5).unwrap();
        assert_eq!(pending_count(&c).unwrap(), 1);
        let jobs = claim_jobs(&c, 10).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].memory_id, id);

        mark_job_ready(&c, &jobs[0].id, &id, &[0.1, 0.2], "m1").unwrap();
        assert_eq!(pending_count(&c).unwrap(), 0, "完成后队列行删除");
        let hits = search_semantic(&c, &[0.1, 0.2], "m1", 5).unwrap().items;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].item.embedding_status, "ready");
    }

    #[test]
    fn failed_job_retries_then_goes_dead() {
        let c = conn();
        let id = insert_semantic_pending(&c, "总是失败", "{}", 0.5).unwrap();
        let job = claim_jobs(&c, 10).unwrap().remove(0);
        mark_job_failed(&c, &job.id, "超时").unwrap();
        assert_eq!(claim_jobs(&c, 10).unwrap().len(), 1, "未达上限仍在队列");
        assert_eq!(job_attempts(&c, &job.id), 1);

        mark_job_dead(&c, &job.id, &id, "超过重试上限").unwrap();
        assert_eq!(pending_count(&c).unwrap(), 0);
        let rows = list_semantic_fallback(&c, 10).unwrap();
        assert_eq!(rows[0].embedding_status, "failed");
    }

    #[test]
    fn pending_insert_leaves_no_orphan_semantic_without_job() {
        let c = conn();
        let id = insert_semantic_pending(&c, "有记忆就该有队列行", "{}", 0.5).unwrap();
        // 队列行必须存在，否则这条记忆永远不会被向量化（查不到会直接 panic）
        assert!(!job_id(&c, &id).is_empty());
        assert_eq!(pending_count(&c).unwrap(), 1);
        // 反向也成立：不存在「有 job 但记忆不是 pending」
        let status: String = c
            .query_row(
                "SELECT embedding_status FROM semantic_memory WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "pending");
    }

    #[test]
    fn search_skips_nan_and_infinite_vectors_without_breaking_ranking() {
        let c = conn();
        // 正常向量
        let ok = insert_semantic_pending(&c, "有效记忆", "{}", 0.9).unwrap();
        mark_job_ready(&c, &job_id(&c, &ok), &ok, &[1.0, 0.0], "m1").unwrap();
        // NaN 向量：直接写库绕过 mark_job_ready 的正常路径（模拟脏数据）
        let nan_id = insert_semantic_pending(&c, "NaN 脏数据", "{}", 0.95).unwrap();
        c.execute(
            "UPDATE semantic_memory SET embedding = ?1, embedding_model = 'm1', embedding_dim = 2, embedding_status = 'ready' WHERE id = ?2",
            params![encode_embedding(&[f32::NAN, 0.0]), nan_id],
        ).unwrap();
        // Inf 向量同理
        let inf_id = insert_semantic_pending(&c, "Inf 脏数据", "{}", 0.99).unwrap();
        c.execute(
            "UPDATE semantic_memory SET embedding = ?1, embedding_model = 'm1', embedding_dim = 2, embedding_status = 'ready' WHERE id = ?2",
            params![encode_embedding(&[f32::INFINITY, 1.0]), inf_id],
        ).unwrap();
        // 字节数非法（非 4 倍数）：decode 失败
        let bad = insert_semantic_pending(&c, "字节损坏", "{}", 0.98).unwrap();
        c.execute(
            "UPDATE semantic_memory SET embedding = ?1, embedding_model = 'm1', embedding_dim = 2, embedding_status = 'ready' WHERE id = ?2",
            params![vec![1u8, 2, 3], bad],
        ).unwrap();

        let hits = search_semantic(&c, &[1.0, 0.0], "m1", 10).unwrap().items;
        // 三条脏数据全部被跳过，只剩有效那条；且排序没被 NaN 搅乱
        assert_eq!(hits.len(), 1, "NaN/Inf/损坏字节都不该进入结果");
        assert_eq!(hits[0].item.id, ok);
        assert!(hits[0].score.is_finite(), "分数必须是有限值，否则下游排序会错乱");
    }

    #[test]
    fn delete_semantic_also_removes_its_queued_job() {
        let c = conn();
        let id = insert_semantic_pending(&c, "要删掉", "{}", 0.5).unwrap();
        assert_eq!(pending_count(&c).unwrap(), 1);
        assert!(delete_semantic(&c, &id).unwrap(), "删到了要返回 true");
        assert_eq!(pending_count(&c).unwrap(), 0, "队列行必须跟着消失");
        // 再删同一 id：返回 false，不谎报成功
        assert!(!delete_semantic(&c, &id).unwrap());
    }

    #[test]
    fn delete_semantic_of_ready_row_leaves_no_dangling_job() {
        let c = conn();
        let id = insert_semantic_pending(&c, "已向量化后要删", "{}", 0.5).unwrap();
        let jid = job_id(&c, &id);
        mark_job_ready(&c, &jid, &id, &[0.2, 0.3], "m1").unwrap();
        assert_eq!(pending_count(&c).unwrap(), 0);
        assert!(delete_semantic(&c, &id).unwrap());
        // ready 行的 job 早已删除，删除动作不该报错
        assert_eq!(pending_count(&c).unwrap(), 0);
        assert_eq!(search_semantic(&c, &[0.2, 0.3], "m1", 5).unwrap().items.len(), 0);
    }

    #[test]
    fn clear_all_is_atomic_and_reports_counts() {
        let c = conn();
        insert_working(&c, "s1", "工作", "{}", 0.5).unwrap();
        insert_episodic(&c, None, "情景", "[]", "[]", 0.5, None).unwrap();
        insert_semantic_pending(&c, "语义", "{}", 0.5).unwrap();
        set_profile(&c, "k", "v", 0.5, "manual").unwrap();

        let got = clear_all(&c).unwrap();
        assert_eq!(
            got,
            ClearCounts { working: 1, episodic: 1, semantic: 1, profile: 1, jobs: 1 }
        );
        // 四层都空了
        let after = counts(&c).unwrap();
        assert_eq!(
            after,
            MemoryCounts { working: 0, episodic: 0, semantic: 0, profile: 0, jobs_pending: 0 }
        );
    }

    #[test]
    fn counts_reflect_pending_jobs_separately() {
        let c = conn();
        let id = insert_semantic_pending(&c, "排队中", "{}", 0.5).unwrap();
        let before = counts(&c).unwrap();
        assert_eq!(before.semantic, 1);
        assert_eq!(before.jobs_pending, 1, "待向量化条数要单独可查，界面才知道还要等多久");
        let jid = job_id(&c, &id);
        mark_job_ready(&c, &jid, &id, &[0.1], "m1").unwrap();
        assert_eq!(counts(&c).unwrap().jobs_pending, 0);
    }

    #[test]
    fn list_filters_escape_like_wildcards() {
        let c = conn();
        insert_semantic_pending(&c, "覆盖率 100% 达标", "{}", 0.5).unwrap();
        insert_semantic_pending(&c, "覆盖率 100abc 不达标", "{}", 0.5).unwrap();
        insert_semantic_pending(&c, "无关内容", "{}", 0.5).unwrap();
        // 用户搜字面量「100%」：不转义的话 % 成了通配，第二条会被误命中
        let rows = list_semantic_all(&c, Some("100%"), 50).unwrap();
        assert_eq!(rows.len(), 1, "只该命中字面量含 100% 的那条");
        assert!(rows[0].content.contains("达标"));
    }

    #[test]
    fn list_episodic_all_includes_expired_but_recall_excludes() {
        let c = conn();
        // 两条摘要都含查询词：这样召回只剩一条时，排除原因**只能是过期**，
        // 不会被相关性过滤混淆（上一版查询词写成「知识」而摘要里没有，
        // 两条都被 relevance 挡掉，测试就什么也没证明）
        insert_episodic(&c, None, "架构评审的会议纪要", "[]", "[]", 0.5, None).unwrap();
        // 过期时间设在很久以前 → 已过期；importance 反而更高，
        // 证明「被排除」不是因为排序靠后
        insert_episodic(
            &c,
            None,
            "架构评审的会议纪要（旧）",
            "[]",
            "[]",
            0.9,
            Some("2000-01-01 00:00:00.000000"),
        )
        .unwrap();

        // 界面列表要看得见过期项（用户得能删它）
        let all = list_episodic_all(&c, None, 50).unwrap();
        assert_eq!(all.len(), 2, "界面要能看到含过期的全部情景记忆");
        // 召回路径必须排除过期项
        let live = retrieve_episodic(&c, "架构评审", 50).unwrap();
        assert_eq!(live.items.len(), 1, "实际 {:?}", live.items.iter().map(|r| &r.item.summary).collect::<Vec<_>>());
        assert_eq!(live.items[0].item.summary, "架构评审的会议纪要");
    }

    // ---- consolidation：原子提交 ----

    #[test]
    fn recent_working_ordered_returns_oldest_first_within_cap() {
        let c = conn();
        // 插 60 条（超过 WORKING_LIMIT=50 与 MAX 取 20 的双重边界）
        for i in 0..60 {
            insert_working(&c, "sx", &format!("第{i}条"), "{}", 0.5).unwrap();
        }
        let got = recent_working_ordered(&c, "sx", 20).unwrap();
        assert_eq!(got.len(), 20, "取最近 20 条");
        // 正序：最早在前。working 层按 WORKING_LIMIT 淘汰后只剩最近 50 条，
        // 再取其最近 20 → 应是第 40..59 条，且按插入顺序（时间正序）排列
        let contents: Vec<&str> = got.iter().map(|w| w.content.as_str()).collect();
        assert_eq!(contents[0], "第40条", "内层 DESC LIMIT 20 + 外层 ASC 要还原成正序");
        assert_eq!(*contents.last().unwrap(), "第59条");
        // 严格递增，证明不是靠 SQLite 行序碰巧对了
        for w in contents.windows(2) {
            assert!(w[0] < w[1], "顺序必须正序：{} 不在 {} 之前", w[0], w[1]);
        }
    }

    #[test]
    fn recent_working_ordered_isolates_sessions() {
        let c = conn();
        insert_working(&c, "sa", "甲会话", "{}", 0.5).unwrap();
        insert_working(&c, "sb", "乙会话", "{}", 0.5).unwrap();
        let got = recent_working_ordered(&c, "sa", 20).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].content, "甲会话", "按会话隔离，不能串");
    }

    #[test]
    fn commit_consolidation_writes_all_three_layers_atomically() {
        let c = conn();
        // 先攒 3 条 working（其中 2 条够重要且可信，该沉淀成 semantic）
        insert_working(&c, "s1", "上下文一", r#"{"type":"explicit_user_fact"}"#, 0.9).unwrap();
        insert_working(&c, "s1", "上下文二", r#"{"type":"user_confirmed"}"#, 0.7).unwrap();
        insert_working(&c, "s1", "上下文三", "{}", 0.2).unwrap();

        let semantics = vec![
            ("上下文一".to_string(), r#"{"type":"explicit_user_fact"}"#.to_string(), 0.9),
            ("上下文二".to_string(), r#"{"type":"user_confirmed"}"#.to_string(), 0.7),
        ];
        let out = commit_consolidation(
            &c,
            "s1",
            Some("这段定了向量方案"),
            "[\"用 BLOB\"]",
            "[\"M1\"]",
            0.8,
            Some("2099-01-01 00:00:00.000000"),
            &semantics,
        )
        .unwrap();

        assert!(out.episodic_created);
        assert_eq!(out.semantic_stored, 2);
        assert_eq!(out.working_cleared, 3, "该会话的 working 全清");
        // episodic 落库且带 expires_at
        let eps = list_episodic_all(&c, None, 10).unwrap();
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].summary, "这段定了向量方案");
        assert_eq!(eps[0].thread_id.as_deref(), Some("s1"), "要记住是哪次会话");
        assert!(eps[0].expires_at.is_some());
        // semantic 落成 pending 并挂上向量化队列（向量化交后台 worker，不在固化里同步做）
        let sems = list_semantic_all(&c, None, 10).unwrap();
        assert_eq!(sems.len(), 2);
        assert!(sems.iter().all(|s| s.embedding_status == "pending"));
        assert_eq!(pending_count(&c).unwrap(), 2, "每条 semantic 都要排队向量化");
        // working 清空
        assert_eq!(count_working(&c, "s1"), 0);
    }

    /// 空摘要不插 episodic：写进去是垃圾条目，还不如没有。
    #[test]
    fn commit_consolidation_skips_blank_summary() {
        let c = conn();
        insert_working(&c, "s1", "只有上下文", "{}", 0.3).unwrap();
        let out = commit_consolidation(&c, "s1", Some("   "), "[]", "[]", 0.5, None, &[]).unwrap();
        assert!(!out.episodic_created, "空白摘要不该产生 episodic 条目");
        assert_eq!(out.working_cleared, 1, "working 仍要清掉（否则永远占着坑位再也不会被固化）");
        assert_eq!(list_episodic_all(&c, None, 10).unwrap().len(), 0);
    }

    /// 一条都没沉淀时也要清 working：否则这段对话永远留在 working 层
    /// 占着 50 条的坑位，却再也不会被固化（Oracle 的同一口径）。
    #[test]
    fn commit_consolidation_clears_working_even_with_nothing_to_keep() {
        let c = conn();
        insert_working(&c, "s1", "闲聊一", "{}", 0.1).unwrap();
        insert_working(&c, "s1", "闲聊二", "{}", 0.1).unwrap();
        let out = commit_consolidation(&c, "s1", None, "[]", "[]", 0.5, None, &[]).unwrap();
        assert!(!out.episodic_created);
        assert_eq!(out.semantic_stored, 0);
        assert_eq!(out.working_cleared, 2);
        assert_eq!(count_working(&c, "s1"), 0);
    }

    /// 只影响目标会话：别的会话与别的层的记忆不能被连带清掉。
    #[test]
    fn commit_consolidation_does_not_touch_other_sessions() {
        let c = conn();
        insert_working(&c, "target", "目标会话", "{}", 0.5).unwrap();
        insert_working(&c, "other", "别的会话", "{}", 0.5).unwrap();
        let before_sem = {
            let id = insert_semantic_pending(&c, "既有语义", "{}", 0.5).unwrap();
            id
        };
        commit_consolidation(&c, "target", Some("摘要"), "[]", "[]", 0.5, None, &[]).unwrap();
        assert_eq!(count_working(&c, "other"), 1, "别的会话 working 不动");
        assert!(get_semantic_exists(&c, &before_sem), "既有 semantic 不动");
        assert_eq!(pending_count(&c).unwrap(), 1, "既有向量化队列不动");
    }

    fn count_working(c: &Connection, sid: &str) -> i64 {
        c.query_row(
            "SELECT COUNT(*) FROM working_memory WHERE session_id = ?1",
            params![sid],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn get_semantic_exists(c: &Connection, id: &str) -> bool {
        c.query_row(
            "SELECT COUNT(*) FROM semantic_memory WHERE id = ?1",
            params![id],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            > 0
    }

    #[test]
    fn mark_ready_leaves_no_job_behind() {
        let c = conn();
        let id = insert_semantic_pending(&c, "准备回写", "{}", 0.5).unwrap();
        let jid = job_id(&c, &id);
        mark_job_ready(&c, &jid, &id, &[0.3, 0.4], "m1").unwrap();
        // 事务提交后两侧都到位：记忆 ready、队列空
        assert_eq!(pending_count(&c).unwrap(), 0);
        let (status, dim): (String, i64) = c
            .query_row(
                "SELECT embedding_status, embedding_dim FROM semantic_memory WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "ready");
        assert_eq!(dim, 2);
    }

    fn job_id(c: &Connection, memory_id: &str) -> String {
        c.query_row(
            "SELECT id FROM embedding_job WHERE memory_id = ?1",
            params![memory_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn job_attempts(c: &Connection, job_id: &str) -> i64 {
        c.query_row(
            "SELECT attempts FROM embedding_job WHERE id = ?1",
            params![job_id],
            |r| r.get(0),
        )
        .unwrap()
    }
}
