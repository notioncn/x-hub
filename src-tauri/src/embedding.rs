//! embedding 通道与后台向量化 worker（M1 记忆地基）。
//!
//! **为什么是独立模块 + DB 队列，而不是在 agent 工具里直接发请求**：
//! `agent::tools::AgentTool::execute` 是**同步**契约（turn.rs 在工具循环里直接调用，
//! 拿的是 `ToolCtx{conn}`）。在这里做网络 IO 会阻塞整个回合循环，也拿不到 async runtime。
//! 所以口径与 ClawclAI 的 `jobs/embedding-service.ts` 一致：
//! - `save_memory` 同步写 `semantic_memory`（status=pending）并挂一行 `embedding_job`；
//! - 本模块的常驻 worker 消费队列，向量化后回写 BLOB 并置 ready；
//! - 队列落在 DB 而非内存：**进程重启不丢任务**，这是 ClawclAI 用内存队列做不到的。
//!
//! **锁纪律**：`DbState(Mutex<Connection>)` 是全应用共享的，rusqlite 的 `Connection` 既非
//! `Sync` 也不该跨 await 持有。本模块所有 DB 访问都走 [`with_db`]——闭包内拿锁、返回即放锁，
//! 网络 await 发生在锁外。否则一次远程 embedding 的几秒超时会冻住整个工作台。
//!
//! 本地优先：`base_url` 指向回环（Ollama `/v1/embeddings`、LM Studio 等）时
//! `net::ensure_url_allowed` 天然放行，**无云模式下也能向量化**；远程 API 需显式开启在线。
//! 未配置 embedding 模型时本模块完全不发请求，`recall_memory` 走 importance/recency 回落。

use crate::config;
use crate::models::EmbeddingModelConfig;
use crate::repo::memory as mem;
use crate::commands::DbState;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{AppHandle, Manager};

/// 每轮最多取多少条一起向量化。批量能省往返，但过大容易撞上提供商的单请求 token 上限。
const BATCH: i64 = 16;
/// 单条任务的最大重试次数，超过转 dead（终态），不再无限占队列。
const MAX_ATTEMPTS: i64 = 5;
/// 空闲轮询间隔：没活儿的时候别空转烧 CPU。
const IDLE_SLEEP: tokio::time::Duration = tokio::time::Duration::from_secs(5);
/// 有活儿时的间隔：一批做完稍歇即续，避免对本地/远程服务打出连续洪峰。
const BUSY_SLEEP: tokio::time::Duration = tokio::time::Duration::from_millis(250);

/// 退出旗标：宿主收尾时置位，worker 在下一个检查点自行结束循环。
static WORKER_STOP: AtomicBool = AtomicBool::new(false);

pub fn stop_worker() {
    WORKER_STOP.store(true, Ordering::SeqCst);
}

/// 钥匙串键位：与 chat 模型共用 `chat::save_api_key` / `get_api_key` 的存储，
/// 加 `emb:` 前缀隔离命名空间，避免 embedding 模型 id 与对话模型 id 相撞互相覆盖 Key。
///
/// **全应用唯一入口**：写 Key（`commands::save_embedding_model`）与读 Key（worker、
/// `recall_memory`）都必须走这里。两处各写一遍前缀字符串，一旦漂移就是
/// 「存进去用一个键位、读出来用另一个」的疑难杂症——表面像 Key 没生效，实际是键位不一致。
pub fn keyslot(model_id: &str) -> String {
    format!("emb:{model_id}")
}

/// 在 DB 锁内完成一次同步操作。guard 随本函数返回立即释放，**绝不跨 await**。
fn with_db<T, F>(app: &AppHandle, f: F) -> Result<T, String>
where
    F: FnOnce(&Connection) -> Result<T, String>,
{
    let db = app.state::<DbState>();
    let conn = db.0.lock().map_err(|_| "数据库锁异常".to_string())?;
    f(&conn)
}

/// 启动常驻 worker（lib.rs setup 里调用一次）。重复调用只会多出一个循环，
/// 由调用方保证单次；这里不额外加互斥，保持与其它后台 ticker 一致的写法。
pub fn spawn_worker(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            if WORKER_STOP.load(Ordering::SeqCst) {
                log::info!("embedding worker 收到退出信号，结束循环");
                break;
            }
            match tick(&app).await {
                Ok(0) => tokio::time::sleep(IDLE_SLEEP).await,
                Ok(_) => tokio::time::sleep(BUSY_SLEEP).await,
                Err(e) => {
                    // 单轮失败不终止 worker：配置修好后队列能自动继续消化
                    log::warn!("embedding 轮次失败：{e}");
                    tokio::time::sleep(IDLE_SLEEP).await;
                }
            }
        }
    });
}

/// 一轮：读开关与模型配置 → 取一批任务 → 锁外发网络 → 锁内回写。
/// 返回本轮处理的任务数（0 = 无事可做，调用方据此决定 sleep 时长）。
async fn tick(app: &AppHandle) -> Result<usize, String> {
    // 周期性事件一律用**节流**打点：worker 空闲时每 5 秒一轮，
    // 无节流的话 200 条缓冲十几分钟就被同一条空转原因刷满，
    // 把真正要看的偶发降级记录全挤掉（见 memory_telemetry::record_throttled）。
    if !memory_enabled() {
        crate::memory_telemetry::record_throttled(
            crate::memory_telemetry::op::EMBEDDING,
            crate::memory_telemetry::Status::Skipped,
            "disabled_by_config",
        );
        return Ok(0);
    }
    let (Some(model), api_key) = current_embedding() else {
        // 未配置 embedding 模型：不发任何请求，pending 行留在队列里等用户配置。
        // 这是「本地优先 + 无云可用」的正面设计，不是错误，所以不记 warn；
        // 但要记埋点：用户报「记忆一直是待向量化」时，这就是答案。
        crate::memory_telemetry::record_throttled(
            crate::memory_telemetry::op::EMBEDDING,
            crate::memory_telemetry::Status::Skipped,
            "no_model",
        );
        return Ok(0);
    };

    let jobs = with_db(app, |conn| mem::claim_jobs(conn, BATCH).map_err(|e| e.to_string()))?;
    if jobs.is_empty() {
        return Ok(0);
    }

    let texts: Vec<String> = jobs.iter().map(|j| j.content.clone()).collect();
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();

    let started = std::time::Instant::now();
    // 估算值只在「上游确实解析了 input」的分支使用（成功 / 条数不符）；
    // 网络层失败的分支传 0，见 record_usage 的注释。
    let estimated_input = crate::repo::usage::estimate_tokens(&refs.join(""));
    match embed_texts(&refs, &model, api_key.as_deref()).await {
        Ok(vecs) if vecs.len() == jobs.len() => {
            let dur = started.elapsed().as_millis() as i64;
            let _ = with_db(app, |conn| {
                record_usage(conn, &model, estimated_input, dur, None);
                Ok(())
            });
            for (job, vec) in jobs.iter().zip(vecs.iter()) {
                let (id, mid) = (job.id.clone(), job.memory_id.clone());
                let v = vec.clone();
                let m = model.model.clone();
                let _ = with_db(app, |conn| {
                    mem::mark_job_ready(conn, &id, &mid, &v, &m).map_err(|e| e.to_string())
                });
            }
            // 首次成功时把实际维度回填进配置：维度是检索的正确性字段，不能一直靠猜
            if model.dim.is_none() {
                if let Some(dim) = vecs.first().map(|v| v.len() as i64) {
                    persist_dim(app, dim);
                }
            }
        }
        Ok(vecs) => {
            // 返回条数与请求不符（某些提供商会静默丢条目）：整批按失败处理，绝不错位回写。
            // 单独记一个原因：它说明**提供商行为异常**而不是网络不通，
            // 处置是换模型/换提供商，与 embed_error 的「等它恢复」完全不同。
            crate::memory_telemetry::record_throttled(
                crate::memory_telemetry::op::EMBEDDING,
                crate::memory_telemetry::Status::Failed,
                "count_mismatch",
            );
            let err = format!("返回条数不匹配：请求 {} 条，得到 {} 条", jobs.len(), vecs.len());
            // 条数不符也是一次真实消耗（上游已解析了整个 input 才返回残缺结果），
            // 所以批量层留一行失败记录并带上估算 token，再由 fail_batch 记降级重试的消耗。
            let dur = started.elapsed().as_millis() as i64;
            let _ = with_db(app, |conn| {
                record_usage(conn, &model, estimated_input, dur, Some(&err));
                Ok(())
            });
            if let Err(e) = fail_batch(app, &jobs, &err).await {
                log::warn!("embedding 失败记账出错：{e}");
            }
        }
        Err(e) => {
            // 网络/端点失败：与 count_mismatch 分开记，两者的处置方向不同
            // （前者等模型服务恢复即可，后者要换提供商）
            crate::memory_telemetry::record_throttled(
                crate::memory_telemetry::op::EMBEDDING,
                crate::memory_telemetry::Status::Degraded,
                "embed_request_failed",
            );
            // 网络层失败传 0：连接被拒 / 超时时请求可能根本没到达服务端，
            // 消耗未知。记一行 0 token 的失败行而不是不记，是为了让「调用次数」
            // 与「失败率」能看见这批重试（它们往往是额度异常的真因），
            // 同时不把没发生的消耗算进总量。
            let dur = started.elapsed().as_millis() as i64;
            let _ = with_db(app, |conn| {
                record_usage(conn, &model, 0, dur, Some(&e));
                Ok(())
            });
            if let Err(e2) = fail_batch(app, &jobs, &e).await {
                log::warn!("embedding 失败记账出错：{e2}");
            }
        }
    }
    Ok(jobs.len())
}

/// 把一次 embedding 请求记进用量流水（M3-B）。
///
/// **一次 HTTP 请求记一行，不按 job 逐条记**：`/embeddings` 的 `input` 是数组，
/// 一批 N 条文本是一个请求。按 job 记会把一次调用虚构成 N 次，
/// 界面的「调用次数」与上游账单就对不上（而这两个数本该能互相印证）。
///
/// **usage 一律是估算**（`is_estimated=true`）：`embed_texts` 的返回类型是
/// `Vec<Vec<f32>>`，把上游的 `usage` 字段丢掉了。这里不假装拿到真值——
/// 宁可如实标估算，让用户知道这份统计的精度。要成真值得改 `embed_texts` 的签名
/// （它有 5 处调用点 + 2 个 `#[ignore]` 真实端到端），那是 M3 范围外的结构变更；
/// 而 Oracle 侧的 embedding 打点同样是估算（`estimated ? 1 : 0`），口径并不落后。
///
/// `output_tokens` 恒为 0：embedding 没有补全，上游返回的就是 0。
/// `total_tokens` 由 `repo::usage::record` 按 input+output 算，所以等于 input。
///
/// **token 量由调用方传入而不是本函数算**，因为「这次到底消耗了没有」只有调用点知道：
/// - 成功 / 条数不符：上游确实解析了整个 input → 传估算值
/// - 网络层失败（连接被拒、超时）：请求可能根本没到达服务端，消耗未知 → 传 0
/// 一律填估算值会把没发生的消耗算进总量，而「用量比预期高」正是这套统计要回答的问题，
/// 自己先把答案污染掉就没有意义了。chat 路径的失败行也是 0（`stream_chat` 返回 Err 时
/// 没有 usage），两边口径由此保持一致。
///
/// `err` 为 Some 表示这次请求失败。失败也要记一行（哪怕 0 token）：
/// 漏记会让「调用次数」与「失败率」都看不见这批重试，而它们往往是额度异常的真因。
///
/// **收 `&Connection` 而不是 `&AppHandle`**：底座没有任何测试能构造 AppHandle
/// （全仓 grep 无先例），绑上去这段打点逻辑就永远测不到。调用方用既有的 `with_db`
/// 包裹即可，锁纪律不变。
fn record_usage(
    conn: &rusqlite::Connection,
    model: &EmbeddingModelConfig,
    input_tokens: i64,
    duration_ms: i64,
    err: Option<&str>,
) {
    crate::repo::usage::record(
        conn,
        &crate::repo::usage::UsageRecord {
            caller: crate::repo::usage::CALLER_EMBEDDING,
            operation: crate::repo::usage::OP_EMBED,
            model: model.model.clone(),
            // embedding 模型是用户自己配的（钥匙串 Key），不存在平台额度那条路
            platform: false,
            session_id: None,
            report_id: None,
            usage: crate::chat::ChatUsage {
                input: input_tokens.max(0),
                output: 0,
                cache_read: 0,
                reasoning: 0,
            },
            is_estimated: true,
            rounds: 1,
            duration_ms,
            stream_mode: false,
            success: err.is_none(),
            error: err.map(str::to_string),
        },
    );
}

/// 批量失败的处理：逐条降级重试一次。
///
/// 有些提供商不接受 `input` 数组（只吃单条 string）。整批报错就没人受益，
/// 所以先降级单条；单条仍失败的才计 attempts。
async fn fail_batch(app: &AppHandle, jobs: &[mem::EmbeddingJob], err: &str) -> Result<(), String> {
    let (Some(model), api_key) = current_embedding() else {
        record_failures(app, jobs, err).await?;
        return Ok(());
    };

    let mut recovered_dim: Option<i64> = None;
    for job in jobs {
        // 降级重试是**另一次真实 HTTP 请求**，不是批量请求的延续：不打点的话，
        // 「批量失败 → 逐条成功」这条路上消耗的 token 一行都不留，
        // 而这恰恰是提供商不支持 input 数组时的**常态路径**（本函数存在的理由）。
        let single_started = std::time::Instant::now();
        let single_input = crate::repo::usage::estimate_tokens(job.content.as_str());
        match embed_texts(&[job.content.as_str()], &model, api_key.as_deref()).await {
            Ok(mut vecs) if !vecs.is_empty() => {
                let dur = single_started.elapsed().as_millis() as i64;
                let _ = with_db(app, |conn| {
                    record_usage(conn, &model, single_input, dur, None);
                    Ok(())
                });
                let v = vecs.remove(0);
                recovered_dim.get_or_insert(v.len() as i64);
                let (id, mid) = (job.id.clone(), job.memory_id.clone());
                let m = model.model.clone();
                let _ = with_db(app, |conn| {
                    mem::mark_job_ready(conn, &id, &mid, &v, &m).map_err(|e| e.to_string())
                });
            }
            other => {
                // 单条也失败：传 0 token（不知是否到达服务端），但留一行失败记录
                let msg = match &other {
                    Err(e) => e.clone(),
                    // Ok 但空结果：上游返回了 200 却没有向量，同样是残缺
                    Ok(_) => "降级请求返回空结果".to_string(),
                };
                let dur = single_started.elapsed().as_millis() as i64;
                let _ = with_db(app, |conn| {
                    record_usage(conn, &model, 0, dur, Some(&msg));
                    Ok(())
                });
                // 交回 record_failures 统一计 attempts / 转 dead（用外层批量错误文本，
                // 保持既有行为：用户看到的是「为什么整批先失败了」而不是单条重试的错误）
                record_failures(app, std::slice::from_ref(job), err).await?;
            }
        }
    }
    // 降级成功同样拿得到真实维度，顺手回填，别让配置一直停在「未知」
    if let Some(dim) = recovered_dim {
        if model.dim.is_none() {
            persist_dim(app, dim);
        }
    }
    Ok(())
}

/// 记一次失败：attempts+1；达到上限转 dead（记忆标 failed，不再占队列）。
async fn record_failures(app: &AppHandle, jobs: &[mem::EmbeddingJob], err: &str) -> Result<(), String> {
    for job in jobs {
        let id = job.id.clone();
        let mid = job.memory_id.clone();
        let attempts = job.attempts;
        let e = err.to_string();
        let _ = with_db(app, move |conn| {
            if attempts + 1 >= MAX_ATTEMPTS {
                // dead 是**终态**：这条记忆永久标 failed、不再占队列，用户看到的
                // 就是「一直是失败」。它稀缺（每条记忆最多一次）且信息量最大，
                // 所以不节流、并且带上具体错误文本供排查。
                crate::memory_telemetry::record(
                    crate::memory_telemetry::op::EMBEDDING,
                    crate::memory_telemetry::Status::Failed,
                    Some("dead_after_max_attempts"),
                );
                mem::mark_job_dead(conn, &id, &mid, &e).map_err(|x| x.to_string())
            } else {
                // failed 会随重试反复触发（attempts 1..MAX_ATTEMPTS），用节流：
                // 我们要知道「正在失败」，不需要知道它失败了几轮——轮次在 job.attempts 里已经有了
                crate::memory_telemetry::record_throttled(
                    crate::memory_telemetry::op::EMBEDDING,
                    crate::memory_telemetry::Status::Degraded,
                    "retry_scheduled",
                );
                mem::mark_job_failed(conn, &id, &e).map_err(|x| x.to_string())
            }
        });
    }
    Ok(())
}

fn persist_dim(app: &AppHandle, dim: i64) {
    let mut cfg = config::load();
    if let Some(m) = cfg.embedding_model.as_mut() {
        if m.dim != Some(dim) {
            m.dim = Some(dim);
            if let Err(e) = config::save(&cfg) {
                log::warn!("回填 embedding 维度失败：{e}");
            }
        }
    }
}

/// 调 OpenAI 兼容的 `POST {base_url}/embeddings`，返回与输入同序的向量组。
///
/// 前置校验与 `chat::stream_chat_ex` 保持同一链条：先 `net::ensure_url_allowed`
///（回环放行 / 公网受 `online_enabled` 约束），再 `credentials::validate_endpoint`
///（禁内嵌凭据与 # 片段）。**不传 `dimensions` 参数**：让模型返回原生维度并记录下来，
/// 比请求投影更不容易在不同提供商之间产生兼容差异。
pub async fn embed_texts(
    texts: &[&str],
    model: &EmbeddingModelConfig,
    api_key: Option<&str>,
) -> Result<Vec<Vec<f32>>, String> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    crate::net::ensure_url_allowed(&model.base_url)?;
    crate::credentials::validate_endpoint(&model.base_url)?;

    let url = format!("{}/embeddings", model.base_url.trim_end_matches('/'));
    let body = json!({ "model": model.model, "input": texts });

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|e| format!("HTTP 客户端构造失败: {e}"))?;

    let mut req = client.post(&url).json(&body);
    if let Some(key) = api_key.filter(|k| !k.trim().is_empty()) {
        req = req.bearer_auth(key.trim());
    }

    let resp = req.send().await.map_err(|e| format!("embedding 请求失败: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| format!("读取响应失败: {e}"))?;
    if !status.is_success() {
        return Err(format!("embedding 返回 {status}：{}", truncate(&text, 300)));
    }

    let parsed: Value = serde_json::from_str(&text).map_err(|e| format!("响应不是 JSON: {e}"))?;
    let arr = parsed
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "响应缺少 data 数组".to_string())?;

    let mut out: Vec<Option<Vec<f32>>> = vec![None; arr.len()];
    for item in arr {
        // 按 index 归位：OpenAI 规范允许 data 乱序，直接 push 会和输入错位
        let Some(idx) = item.get("index").and_then(Value::as_i64) else {
            return Err("data 条目缺少 index".into());
        };
        let Some(vals) = item.get("embedding").and_then(Value::as_array) else {
            return Err("data 条目缺少 embedding".into());
        };
        let mut vec = Vec::with_capacity(vals.len());
        for v in vals {
            let Some(f) = v.as_f64() else {
                return Err("embedding 含非数值元素".into());
            };
            vec.push(f as f32);
        }
        let i = idx as usize;
        if i >= out.len() {
            return Err(format!("index 越界：{idx}（共 {} 条）", out.len()));
        }
        out[i] = Some(vec);
    }
    // 有洞 = 提供商返回了不完整的结果；宁可整批判失败重试，也不回写错位的向量
    if out.iter().any(Option::is_none) {
        return Err("data 存在缺失 index，结果不完整".into());
    }
    Ok(out.into_iter().map(Option::unwrap).collect())
}

/// 同步向量化一条文本，供 `recall_memory` 工具在**同步** execute 里做 query 编码。
///
/// 为什么不直接 `block_on`：turn 循环跑在 tokio worker 上，同步 execute 里 block_on 会 panic
/// ——这是 `agent::ext_tools` 早就踩过的坑，本函数沿用它的解法：
/// 独立线程 + 自建 current_thread 运行时阻塞等待，主线程轮询 rx，
/// 让用户点「停止」后立刻返回，不必等 embedding 超时。
///
/// 失败（未配置模型 / 无云被拦 / 网络错误）返回 Err，调用方按「无向量回落」处理，
/// 不把整次召回判失败——记忆功能在没有 embedding 时也必须可用，只是精度低一档。
pub fn embed_sync(
    text: &str,
    model: &EmbeddingModelConfig,
    api_key: Option<&str>,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Vec<f32>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let owned = text.to_string();
    let m = model.clone();
    let key = api_key.map(str::to_string);
    std::thread::spawn(move || {
        let res = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt.block_on(async move {
                match embed_texts(&[owned.as_str()], &m, key.as_deref()).await {
                    Ok(mut vecs) => vecs.pop().ok_or_else(|| "空结果".to_string()),
                    Err(e) => Err(e),
                }
            }),
            Err(e) => Err(format!("INTERNAL: HTTP 运行时初始化失败: {e}")),
        };
        let _ = tx.send(res);
    });
    // 轮询而非一次性 recv_timeout：取消要秒级响应
    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(res) => return res,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if is_cancelled() {
                    return Err("已中断".to_string());
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err("向量化线程意外结束".to_string())
            }
        }
    }
}

/// 召回与写入共用的前置：读配置、拿 embedding 模型（可能为 None）。
/// 返回 (模型, 钥匙串 Key)；未配置时模型为 None，调用方走回落路径。
pub fn current_embedding() -> (Option<EmbeddingModelConfig>, Option<String>) {
    let cfg = config::load();
    let Some(m) = cfg.embedding_model.clone() else {
        return (None, None);
    };
    let key = crate::chat::get_api_key(&keyslot(&m.id));
    (Some(m), key)
}

/// 记忆功能总开关（worker 用：关掉后向量化停摆）。
pub fn memory_enabled() -> bool {
    config::load().memory_enabled
}

/// 记忆**写入**子开关（`save_memory` 工具用）：关闭后 AI 无法存新记忆，但读取不受影响。
pub fn memory_learn_enabled() -> bool {
    let c = config::load();
    c.memory_enabled && c.memory_learn_enabled
}

/// 记忆**读取**子开关（`recall_memory` 工具用）：关闭后 AI 无法检索历史记忆，但写入不受影响。
pub fn memory_read_enabled() -> bool {
    let c = config::load();
    c.memory_enabled && c.memory_read_enabled
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        // 按字符边界截断，避免在多字节中文中间切断产生非法 UTF-8
        let mut end = max;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> EmbeddingModelConfig {
        EmbeddingModelConfig {
            id: "e1".into(),
            name: "本地".into(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            model: "bge-m3".into(),
            dim: None,
            api_key: String::new(),
            has_api_key: false,
        }
    }

    #[test]
    fn keyslot_is_isolated_from_chat_models() {
        // 与对话模型 id 相同也不能撞 Key
        assert_eq!(keyslot("deepseek-v4-flash"), "emb:deepseek-v4-flash");
        assert_ne!(keyslot("x"), "x");
    }

    #[test]
    fn embed_rejects_empty_input_without_network() {
        // 空输入必须在发请求前短路：这里没有 AppHandle，真发请求会直接 panic
        // enable_all：reqwest 的 timeout() 需要 timer，没启用会在 block_on 时直接 panic
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let v = rt.block_on(embed_texts(&[], &model(), None)).unwrap();
        assert!(v.is_empty());
    }

    #[test]
    fn embed_rejects_non_http_scheme_before_any_request() {
        // 非法 scheme 必须在发请求前被拦：不依赖全局 online_enabled 配置，测试才确定
        // enable_all：reqwest 的 timeout() 需要 timer，没启用会在 block_on 时直接 panic
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut m = model();
        m.base_url = "file:///etc/passwd".into();
        assert!(rt.block_on(embed_texts(&["hi"], &m, None)).is_err());
    }

    #[test]
    fn embed_rejects_endpoint_with_embedded_credentials() {
        // enable_all：reqwest 的 timeout() 需要 timer，没启用会在 block_on 时直接 panic
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut m = model();
        m.base_url = "http://user:pass@127.0.0.1:11434/v1".into();
        assert!(rt.block_on(embed_texts(&["hi"], &m, None)).is_err());
    }

    #[test]
    fn embed_parses_openai_shape_and_restores_order() {
        // 用真实响应体走一遍解析：乱序 data 必须按 index 归位
        let body = r#"{"data":[{"index":1,"embedding":[0.5,0.25]},{"index":0,"embedding":[1.0,0.0]}]}"#;
        let parsed: Value = serde_json::from_str(body).unwrap();
        let arr = parsed.get("data").and_then(Value::as_array).unwrap();
        assert_eq!(arr.len(), 2);
        // 归位逻辑与 embed_texts 内一致：index 0 → [1.0, 0.0]
        let mut out: Vec<Option<Vec<f32>>> = vec![None; arr.len()];
        for item in arr {
            let i = item.get("index").unwrap().as_i64().unwrap() as usize;
            let v: Vec<f32> = item
                .get("embedding")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_f64().unwrap() as f32)
                .collect();
            out[i] = Some(v);
        }
        assert_eq!(out[0].clone().unwrap(), vec![1.0, 0.0]);
        assert_eq!(out[1].clone().unwrap(), vec![0.5, 0.25]);
    }

    // ------------------------------------------------------------- 用量打点

    /// 一次批量请求只记**一行**，不按 job 逐条记。
    ///
    /// 这条断言守的是统计口径的正确性：`/embeddings` 的 `input` 是数组，一批 N 条
    /// 是一个 HTTP 请求。按 job 记会把一次调用虚构成 N 次，界面的「调用次数」与
    /// 上游账单就对不上——而这两个数本该能互相印证。
    #[test]
    fn record_usage_writes_one_row_per_request_not_per_job() {
        let c = crate::db::init_in_memory().unwrap();
        let m = model();
        record_usage(&c, &m, 300, 42, None);
        let s = crate::repo::usage::summary(&c, crate::repo::usage::Range::ALL).unwrap();
        assert_eq!(s.calls, 1, "一次请求一行，不管 input 里几条文本");
        assert_eq!(s.total_tokens, 300);
        assert_eq!(s.estimated_calls, 1, "embedding 的 usage 一律是估算");
        assert_eq!(s.failed_calls, 0);
    }

    /// 网络层失败记 0 token 但仍留一行。
    ///
    /// 两个方向都要断言：不记这一行，「失败率」就看不见这批重试（它们往往是额度
    /// 异常的真因）；记了却填估算值，就把没发生的消耗算进总量。
    #[test]
    fn record_usage_network_failure_keeps_row_with_zero_tokens() {
        let c = crate::db::init_in_memory().unwrap();
        let m = model();
        record_usage(&c, &m, 0, 7, Some("embedding 请求失败: connection refused"));
        let s = crate::repo::usage::summary(&c, crate::repo::usage::Range::ALL).unwrap();
        assert_eq!(s.calls, 1, "失败也要留一行");
        assert_eq!(s.total_tokens, 0, "消耗未知就不能记估算值");
        assert_eq!(s.failed_calls, 1);
        let rows = crate::repo::usage::detail(
            &c,
            &crate::repo::usage::Filter::default(),
            crate::repo::usage::Range::ALL,
            None,
            None,
        )
        .unwrap()
        .rows;
        assert_eq!(rows[0].caller, "embedding");
        assert_eq!(rows[0].operation, "embed");
        assert_eq!(rows[0].billing, "byok", "embedding 模型是用户自配 Key，不走平台额度");
        assert_eq!(rows[0].output_tokens, 0, "embedding 没有补全");
        assert_eq!(rows[0].stream_mode, false);
        assert!(rows[0].error.as_deref().unwrap().contains("connection refused"));
    }

    /// 条数不符是**真实消耗**（上游解析了整个 input 才返回残缺结果），
    /// 所以那个分支传估算值而不是 0。与网络层失败的差别就在这里。
    #[test]
    fn record_usage_count_mismatch_carries_estimated_tokens() {
        let c = crate::db::init_in_memory().unwrap();
        let m = model();
        record_usage(&c, &m, 500, 9, Some("返回条数不匹配"));
        let s = crate::repo::usage::summary(&c, crate::repo::usage::Range::ALL).unwrap();
        assert_eq!(s.failed_calls, 1);
        assert_eq!(s.total_tokens, 500, "上游确实解析了 input");
    }

    /// M3 真实端到端：一次**真实** embedding 请求后，用量流水里确实有一行。
    ///
    /// 为什么必须有真实测试而不是只靠上面三个单测：单测喂给 `record_usage` 的
    /// token 数是**手写常量**，只能证明「传什么记什么」。中间的真实缝隙一个都盖不到：
    /// - `refs.join("")` 拼出来的文本是否真的非空（拼成空串会让估算恒为 0，
    ///   而统计看起来「一切正常、只是没用」）
    /// - 真实模型返回后走哪个分支（成功 / 条数不符），即 `estimated_input` 到底有没有被用到
    /// - `estimate_tokens` 对**真实记忆内容**（中英混排、含标点）算出的量级是否合理
    ///   —— 全 0 或大到离谱都说明口径错了
    #[test]
    #[ignore = "需要本机 Ollama 真实服务"]
    fn real_ollama_usage_row_is_written() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let c = crate::db::init_in_memory().unwrap();
        let m = EmbeddingModelConfig {
            id: "emb-real".into(),
            name: "真实模型".into(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            model: "qwen3-embedding:0.6b".into(),
            dim: None,
            api_key: String::new(),
            has_api_key: false,
        };
        // 用真实形态的记忆内容：中英混排 + 标点 + 一条较长的
        let texts = [
            "用户偏好用柱状图展示季度营收对比",
            "项目部署走 GitHub Actions，产物上传到内网镜像仓 registry.example.com:5000",
            "用户的妹妹叫小满，十岁，在读小学四年级",
        ];
        let refs: Vec<&str> = texts.iter().copied().collect();
        let started = std::time::Instant::now();
        let vecs = rt
            .block_on(embed_texts(&refs, &m, None))
            .expect("真实向量化应成功");
        let dur = started.elapsed().as_millis() as i64;
        assert_eq!(vecs.len(), texts.len());

        // 复刻 worker 的打点调用形状（批量成功分支）
        let estimated_input = crate::repo::usage::estimate_tokens(&refs.join(""));
        record_usage(&c, &m, estimated_input, dur, None);

        // 1) 一次请求一行，不管 input 里几条文本
        let s = crate::repo::usage::summary(&c, crate::repo::usage::Range::ALL).unwrap();
        assert_eq!(s.calls, 1, "批量请求必须只记一行");
        assert_eq!(s.failed_calls, 0);
        assert_eq!(s.estimated_calls, 1, "embedding 的 usage 一律是估算");

        // 2) token 量级要合理：非 0、且与文本长度同阶
        //    三条共约 60 字符（含 40 余个中文），按 cjk/1.5 + other/4 应在 30 上下
        assert!(s.total_tokens > 0, "真实文本估算不该是 0，实际 {}", s.total_tokens);
        assert!(
            (15..120).contains(&s.total_tokens),
            "量级异常（太小时拼接错了、太大时公式错了），实际 {}",
            s.total_tokens
        );
        println!("真实 embedding 用量：input={} duration={}ms dim={}", s.total_tokens, dur, vecs[0].len());

        // 3) 归因字段在真实路径上也对
        let rows = crate::repo::usage::detail(
            &c,
            &crate::repo::usage::Filter::default(),
            crate::repo::usage::Range::ALL,
            None,
            None,
        )
        .unwrap()
        .rows;
        assert_eq!(rows[0].model, "qwen3-embedding:0.6b", "记的是真模型名");
        assert_eq!(rows[0].billing, "byok");
        assert_eq!(rows[0].output_tokens, 0);
        assert_eq!(rows[0].total_tokens, rows[0].input_tokens, "embedding 的 total 就是 input");
        assert!(rows[0].duration_ms > 0, "真实请求耗时不该是 0");
    }

    /// 真实端到端（M1 验收）：打本机 Ollama 的 `/v1/embeddings`，走完
    /// embed → BLOB 落库 → 余弦检索 的完整链路，并验证**语义相似度确实有意义**。
    ///
    /// 标 `#[ignore]`：依赖外部服务，CI 与日常 `cargo test` 不该因此红。
    /// 手动跑：`cargo test --lib embedding::tests::real_ollama -- --ignored --nocapture`
    /// （需要 `127.0.0.1:11434` 上有 qwen3-embedding:0.6b 或等价的 OpenAI 兼容服务）
    #[test]
    #[ignore = "需要本机 Ollama 真实服务"]
    fn real_ollama_end_to_end_vector_search() {
        // enable_all：reqwest 的 timeout() 需要 timer，没启用会在 block_on 时直接 panic
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let m = EmbeddingModelConfig {
            id: "qwen3-embedding".into(),
            name: "本地 qwen3".into(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            model: "qwen3-embedding:0.6b".into(),
            dim: None,
            api_key: String::new(),
            has_api_key: false,
        };

        // 1) 批量向量化（三条：两条同义、一条无关）
        let texts = [
            "用户偏好紧凑的界面布局",
            "界面喜欢挤一些、别留太多空白",
            "今天股市涨了百分之二",
        ];
        let vecs = rt.block_on(embed_texts(&texts, &m, None)).expect("真实服务应响应");
        assert_eq!(vecs.len(), 3);
        let dim = vecs[0].len() as i64;
        assert!(dim > 0);
        assert!(vecs.iter().all(|v| v.len() as i64 == dim), "同批次维度必须一致");

        // 2) 语义相似度要有意义：同义对的余弦必须明显高于无关对
        let sim_related = mem::cosine(&vecs[0], &vecs[1]);
        let sim_unrelated = mem::cosine(&vecs[0], &vecs[2]);
        println!("同义对余弦 = {sim_related:.4}｜无关对余弦 = {sim_unrelated:.4}");
        assert!(
            sim_related > sim_unrelated + 0.1,
            "同义对（{sim_related:.4}）应明显高于无关对（{sim_unrelated:.4}），否则向量没意义"
        );

        // 3) 落库 → 检索：走真实 DB 路径，验证 BLOB 往返与 (model,dim) 过滤
        let c = crate::db::init_in_memory().unwrap();
        for t in texts {
            let id = mem::insert_semantic_pending(&c, t, "{}", 0.5).unwrap();
            let jid = mem::claim_jobs(&c, 10).unwrap()[0].id.clone();
            let v = match t {
                "用户偏好紧凑的界面布局" => vecs[0].clone(),
                "界面喜欢挤一些、别留太多空白" => vecs[1].clone(),
                _ => vecs[2].clone(),
            };
            mem::mark_job_ready(&c, &jid, &id, &v, &m.model).unwrap();
        }
        assert_eq!(mem::pending_count(&c).unwrap(), 0);

        let res = mem::search_semantic(&c, &vecs[0], &m.model, 3).unwrap();
        // 用引用而不是 move：后面还要读 res.pool_limited 与 res.items.len()
        let hits = &res.items;
        // 排名与阈值行为（综合分 = similarity*0.7 + importance*0.3，importance 一律 0.5）：
        //   自身  sim=1.0    → 0.700 + 0.150 = 0.850
        //   同义  sim≈0.692  → 0.484 + 0.150 = 0.634
        //   无关  sim≈0.243  → 0.170 + 0.150 = 0.320  ← 刚过 0.3 阈值
        // 也就是说阈值的真实含义是「sim > (0.3 − 0.3*importance) / 0.7」：
        // importance=0.5 时约等于 sim > 0.214。这是 Oracle 调过的平衡点——
        // importance 提供 0.15 的固定地板，所以中等重要度的条目只要沾一点边就能进来。
        // 记录这个事实而不是掩盖它：它决定了「为什么这条无关句还在结果里」。
        assert_eq!(hits.len(), 3, "三条都该过阈值；实际 {}", res.items.len());
        assert_eq!(hits[0].item.content, texts[0], "排名第一必须是查询自身");
        assert!((hits[0].score - 0.85f32).abs() < 1e-3, "加权分应为 0.85，实际 {}", hits[0].score);
        assert_eq!(hits[1].item.content, texts[1], "同义句应排在无关句之前");
        assert_eq!(hits[2].item.content, texts[2]);
        // 排序单调递减，且无关句确实是垫底那条
        assert!(hits[0].score > hits[1].score && hits[1].score > hits[2].score);
        assert!(hits[2].score > mem::MIN_SEMANTIC_SCORE as f32);

        // 4) 维度不匹配的查询必须一无所获（正确性护栏：不可比的向量不参与检索）
        let mut wrong = vecs[0].clone();
        wrong.push(0.5);
        assert_eq!(mem::search_semantic(&c, &wrong, &m.model, 3).unwrap().items.len(), 0);
        // 模型名不匹配同样为空
        assert_eq!(mem::search_semantic(&c, &vecs[0], "别的模型", 3).unwrap().items.len(), 0);
    }

    /// 真实端到端之二：`embed_sync` —— `recall_memory` 工具实际走的同步包装。
    ///
    /// 它比 `embed_texts` 多了跨线程 + mpsc 轮询这一层，也正是最容易出错的地方
    /// （turn 循环在 tokio worker 上，同步 execute 里不能 block_on，只能另起线程自建运行时）。
    /// 这里同时验证「未取消」与「立即取消」两条路径。
    #[test]
    #[ignore = "需要本机 Ollama 真实服务"]
    fn real_embed_sync_tool_path_and_cancel() {
        let m = EmbeddingModelConfig {
            id: "qwen3-embedding".into(),
            name: "本地 qwen3".into(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            model: "qwen3-embedding:0.6b".into(),
            dim: None,
            api_key: String::new(),
            has_api_key: false,
        };
        let no_cancel = || false;
        let v = embed_sync("用户偏好用中文回复", &m, None, &no_cancel).expect("embed_sync 应成功");
        assert!(v.len() > 0, "应拿到非空向量");
        assert!(v.iter().all(|x| x.is_finite()), "向量含 NaN/Inf 会污染余弦计算");

        // 与 embed_texts 同向：同步包装不该改变语义结果。
        // 用余弦判等而非逐位 assert_eq —— Ollama 在 GPU 上浮点求和非确定性，
        // 同一输入两次请求可能差 1e-7 量级；逐位比较是拿测试去赌推理后端的确定性。
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let direct = rt.block_on(embed_texts(&["用户偏好用中文回复"], &m, None)).unwrap()[0].clone();
        assert_eq!(v.len(), direct.len(), "维度必须一致");
        let sim = mem::cosine(&v, &direct);
        println!("embed_sync vs embed_texts 余弦 = {sim:.6}");
        assert!(sim > 0.9999, "同一文本的两次向量化应同向，实际余弦 {sim}");

        // 取消路径：is_cancelled 恒 true → 应在轮询超时后立即返回「已中断」，而不是等请求完成。
        // 必须用**足够长的输入**把请求拖过 100ms 的 recv_timeout 窗口，否则本地服务太快、
        // 第一次轮询就拿到 Ok —— 那是正确行为（不为响应取消丢弃已完成的结果），但命中不了取消点。
        // 用一段长文本确保 embedding 耗时 > 100ms，取消检查点才被轮到。
        let long_text = "工作台记忆系统的端到端验收文本，重复以拉长输入。".repeat(400);
        let always_cancel = || true;
        let started = std::time::Instant::now();
        let err = embed_sync(&long_text, &m, None, &always_cancel).unwrap_err();
        let elapsed = started.elapsed();
        println!("取消耗时 {elapsed:?}｜错误信息「{err}」");
        assert!(err.contains("中断") || err.contains("取消"), "实际：{err}");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "取消不该等完整请求，实际耗时 {elapsed:?}"
        );
    }

    #[test]
    fn truncated_error_text_stays_valid_utf8() {
        let s = "中文很长的错误信息，需要安全截断，不能切断多字节字符。".repeat(20);
        let t = truncate(&s, 10);
        // 正文按字符边界回退（≤ max 字节）+ 省略号 3 字节；断的是「不越界且仍是合法 UTF-8」，
        // 不是某个固定长度——中文 3 字节/字符，回退后正文长度本就随内容变化
        assert!(t.len() <= 10 + 3, "实际字节数 {}", t.len());
        assert!(std::str::from_utf8(t.as_bytes()).is_ok());
        assert!(t.ends_with('…'));
    }

    #[test]
    fn truncate_leaves_short_text_untouched() {
        assert_eq!(truncate("短", 100), "短");
        assert_eq!(truncate("", 10), "");
    }

    #[test]
    fn loopback_base_url_passes_the_same_gate_as_chat() {
        // 本地优先的根据：回环地址在无云模式下也放行
        // 本地优先的根据：回环放行；远程地址不是回环，是否放行由 online_enabled 决定
        assert!(crate::net::is_loopback_url(&model().base_url));
        assert!(!crate::net::is_loopback_url("https://api.openai.com/v1"));
    }
}
