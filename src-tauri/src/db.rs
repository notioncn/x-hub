use rusqlite::{Connection, Result};
use std::path::Path;

pub fn init(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    // 云同步墓碑依赖级联删除也触发 DELETE 触发器（删父待办时子待办要留墓碑）：
    // SQLite 默认 recursive_triggers=OFF，级联动作不触发触发器，必须显式打开。
    conn.pragma_update(None, "recursive_triggers", "ON")?;
    migrate(&conn)?;
    Ok(conn)
}

#[cfg(test)]
pub fn init_in_memory() -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "recursive_triggers", "ON")?;
    migrate(&conn)?;
    Ok(conn)
}

/// Agent 工具执行用短连接（#t44）：主连接被 DbState 互斥锁保护，而 agent 循环跨 await，
/// 不能持锁执行工具。WAL 模式下多连接读写安全；工具执行频率远低于模型调用，
/// 每次调用开一条短连接（本地文件，成本可忽略）换取零锁竞争。
pub fn open_tool_connection() -> Result<Connection> {
    let path = crate::paths::data_root().join("app.db");
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(conn)
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        rusqlite::params![name],
        |row| row.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .unwrap_or(false)
}

fn migrate(conn: &Connection) -> Result<()> {
    // 全新安装：直接建合一的 resources 表（kind 含 app/web/file，不再有分组）
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS resources (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          kind TEXT NOT NULL CHECK (kind IN ('app', 'web', 'file')),
          name TEXT NOT NULL,
          target TEXT NOT NULL,
          category TEXT,
          icon TEXT,
          args TEXT,
          description TEXT,
          remark TEXT,
          remark_label TEXT,
          sort_order INTEGER NOT NULL DEFAULT 0,
          last_launched_at TEXT,
          created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
          updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
        );

        CREATE TABLE IF NOT EXISTS notes (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          title TEXT NOT NULL DEFAULT '',
          content TEXT NOT NULL DEFAULT '',
          created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
          updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
          sort_order INTEGER
        );

        CREATE TABLE IF NOT EXISTS tags (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          name TEXT NOT NULL UNIQUE,
          created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
        );

        CREATE TABLE IF NOT EXISTS note_tags (
          note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
          tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
          PRIMARY KEY (note_id, tag_id)
        );

        CREATE TABLE IF NOT EXISTS todos (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          title TEXT NOT NULL,
          done INTEGER NOT NULL DEFAULT 0,
          priority INTEGER NOT NULL DEFAULT 0,
          -- 截止 / 提醒时刻（毫秒时间戳，均可空）；remind_fired 防重复提醒
          due_at INTEGER,
          remind_at INTEGER,
          remind_fired INTEGER NOT NULL DEFAULT 0,
          -- 子待办父级（删除父条目时经外键级联删除子条目）
          parent_id INTEGER REFERENCES todos(id) ON DELETE CASCADE,
          -- 手动拖拽排序位（分组内升序；NULL = 未手动排序，组内按创建时间倒序）
          sort_order INTEGER,
          -- 乐观锁版本号（局域网同步冲突检测：每次写回 +1）
          version INTEGER NOT NULL DEFAULT 0,
          created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
          updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
          completed_at TEXT,
          -- 轻量 Markdown 正文（勾选一律用子待办，正文不放 checklist）
          description TEXT NOT NULL DEFAULT '',
          -- 置顶：脱离日期分组，固定排在列表最顶部「置顶」区
          pinned INTEGER NOT NULL DEFAULT 0,
          -- 周期规则总开关：once 一次性 / daily / weekly / monthly / yearly / weekdays / custom
          repeat_mode TEXT NOT NULL DEFAULT 'once',
          -- custom：每 N 个 repeat_unit
          repeat_every INTEGER,
          repeat_unit TEXT,
          -- 位掩码 bit0=周一 … bit6=周日（weekly 多选、custom+week 用）
          repeat_weekdays INTEGER,
          -- monthly：1..31，-1 = 月末
          repeat_month_day INTEGER,
          -- monthly：第几个（1..5，-1 = 最后一个），非空时与 repeat_weekdays 组合表达「第几个星期几」
          repeat_month_nth INTEGER,
          -- 结束条件：never / until / count
          repeat_end_mode TEXT,
          repeat_end_at INTEGER,
          repeat_count INTEGER,
          -- 累计完成次数与上次完成时间（统计用，不逐次留历史）
          repeat_done_count INTEGER NOT NULL DEFAULT 0,
          repeat_last_done_at TEXT
        );

        -- 待办标签：与笔记标签（tags / note_tags）是两套独立定义，互不同步
        CREATE TABLE IF NOT EXISTS todo_tags (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          name TEXT NOT NULL UNIQUE,
          -- '' = 用默认色；否则 #rrggbb
          color TEXT NOT NULL DEFAULT '',
          sort_order INTEGER NOT NULL DEFAULT 0,
          created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
        );

        CREATE TABLE IF NOT EXISTS todo_tag_links (
          todo_id INTEGER NOT NULL REFERENCES todos(id) ON DELETE CASCADE,
          tag_id INTEGER NOT NULL REFERENCES todo_tags(id) ON DELETE CASCADE,
          PRIMARY KEY (todo_id, tag_id)
        );

        CREATE TABLE IF NOT EXISTS stickies (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          slot INTEGER NOT NULL UNIQUE CHECK (slot IN (1, 2)),
          content TEXT NOT NULL DEFAULT '',
          -- 乐观锁版本号
          version INTEGER NOT NULL DEFAULT 0,
          created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
          updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
        );

        CREATE TABLE IF NOT EXISTS detached_stickies (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          slot INTEGER NOT NULL UNIQUE CHECK (slot IN (1, 2)),
          content TEXT NOT NULL DEFAULT '',
          x REAL,
          y REAL,
          always_on_top INTEGER NOT NULL DEFAULT 1,
          -- 乐观锁版本号
          version INTEGER NOT NULL DEFAULT 0,
          created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
          updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
        );

        CREATE TABLE IF NOT EXISTS snippets (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          title TEXT NOT NULL,
          content TEXT NOT NULL,
          is_pinned INTEGER NOT NULL DEFAULT 0,
          copy_count INTEGER NOT NULL DEFAULT 0,
          last_copied_at TEXT NOT NULL DEFAULT '',
          created_at TEXT NOT NULL,
          updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS countdowns (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          name TEXT NOT NULL,
          -- 重复模式：once 一次性 / daily 每天固定时刻 / interval 每隔 N 分钟
          repeat_mode TEXT NOT NULL DEFAULT 'once' CHECK (repeat_mode IN ('once', 'daily', 'interval')),
          -- 下一次到点时刻（毫秒时间戳）；once 为绝对时刻，daily 为当天 HH:MM，interval 为当前轮结束时刻
          end_at INTEGER NOT NULL,
          -- 周期总长（毫秒）：once 为创建时长，daily 为 24h，interval 为 interval_minutes*60000；用于水位进度计算
          total_ms INTEGER NOT NULL DEFAULT 0,
          -- interval 专用：间隔分钟数
          interval_minutes INTEGER,
          -- 暂停：once 冻结剩余时长，daily/interval 到点不提醒
          paused INTEGER NOT NULL DEFAULT 0,
          -- once 暂停时冻结的剩余毫秒（恢复时 end_at = now + paused_remaining_ms）
          paused_remaining_ms INTEGER,
          -- 工作台卡片不可见导致的自动冻结（区别于手动暂停；卡片恢复显示或浮窗浮起时自动恢复）
          auto_paused INTEGER NOT NULL DEFAULT 0,
          -- once 到点后置 1（卡片灰态，等手动删除）；daily/interval 永不置 1
          finished INTEGER NOT NULL DEFAULT 0,
          -- 浮窗状态与位置（浮起时创建独立透明圆窗，位置随拖动持久化）
          floated INTEGER NOT NULL DEFAULT 0,
          float_x REAL,
          float_y REAL,
          created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
          updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
        );

        CREATE TABLE IF NOT EXISTS chat_sessions (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          title TEXT NOT NULL DEFAULT '新对话',
          model_name TEXT NOT NULL DEFAULT '',
          created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
          updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
          -- 会话级累计 token（每轮回复完成后累加，用于面板顶部实时统计）
          tokens_input INTEGER NOT NULL DEFAULT 0,
          tokens_output INTEGER NOT NULL DEFAULT 0,
          tokens_cache_read INTEGER NOT NULL DEFAULT 0,
          tokens_reasoning INTEGER NOT NULL DEFAULT 0,
          -- 会话级累计生成耗时（毫秒），用于计算 TPS（输出 token / 秒）
          elapsed_ms INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS chat_messages (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          session_id INTEGER NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
          -- 一次用户输入 = 一个 turn：时间线 UI 分组（§7）、上下文截断（§4）、服务端积分计费（§8）共用
          turn_id TEXT,
          role TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'tool')),
          content TEXT NOT NULL DEFAULT '',
          -- assistant 消息携带的工具调用请求（JSON 数组 [{id, name, arguments}]）
          tool_calls TEXT,
          -- tool 消息：对应的调用 id / 工具名 / 结果状态（ok / error / denied）
          tool_call_id TEXT,
          tool_name TEXT,
          tool_status TEXT,
          created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
        );

        CREATE TABLE IF NOT EXISTS clipboard_history (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          content TEXT NOT NULL,
          html TEXT,
          source_app TEXT,
          is_pinned INTEGER NOT NULL DEFAULT 0,
          kind TEXT NOT NULL DEFAULT 'text',
          image_path TEXT,
          file_paths TEXT,
          created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
          updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
        );

        CREATE INDEX IF NOT EXISTS idx_notes_updated ON notes(updated_at DESC);
        CREATE INDEX IF NOT EXISTS idx_note_tags_tag ON note_tags(tag_id);
        CREATE INDEX IF NOT EXISTS idx_todos_created ON todos(created_at DESC);
        -- 注意：idx_todos_parent / idx_todos_remind 不能放进本批次——老库的 todos 表
        -- 尚无 parent_id/remind_at 列，CREATE INDEX 会在补列迁移前失败；
        -- 两者统一在 migrate() 尾部（ALTER 补列之后）创建。
        CREATE INDEX IF NOT EXISTS idx_countdowns_end ON countdowns(end_at);
        CREATE INDEX IF NOT EXISTS idx_chat_messages_session ON chat_messages(session_id, id);
        CREATE INDEX IF NOT EXISTS idx_clipboard_updated ON clipboard_history(updated_at DESC);
        ",
    )?;

    // ---- 旧版本迁移（分组模型 -> 合一模型） ----

    // 旧 resources 表含 group_id 列：重建为合一表，去掉分组外键
    let cols: Vec<String> = conn
        .prepare("PRAGMA table_info(resources)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if cols.iter().any(|c| c == "group_id") {
        // 旧表可能缺 last_launched_at（极早期版本），重建前先补上，保证 SELECT 不失败
        if !cols.iter().any(|c| c == "last_launched_at") {
            conn.execute("ALTER TABLE resources ADD COLUMN last_launched_at TEXT", [])?;
        }
        conn.execute_batch(
            "
            ALTER TABLE resources RENAME TO resources_old;
            CREATE TABLE resources (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              kind TEXT NOT NULL CHECK (kind IN ('app', 'web', 'file')),
              name TEXT NOT NULL,
              target TEXT NOT NULL,
              category TEXT,
              icon TEXT,
              args TEXT,
              sort_order INTEGER NOT NULL DEFAULT 0,
              last_launched_at TEXT,
              created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
              updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
            );
            INSERT INTO resources (id, kind, name, target, icon, args, sort_order, last_launched_at, created_at, updated_at)
              SELECT id, kind, name, target, icon, args, sort_order, last_launched_at, created_at, updated_at FROM resources_old;
            DROP TABLE resources_old;
            ",
        )?;
    }

    // 旧 files 表：全部并入 resources（kind='file'，target=path，category 保留），然后删除
    if table_exists(conn, "files") {
        conn.execute(
            "INSERT INTO resources (kind, name, target, category, created_at, updated_at)
             SELECT 'file', name, path, category, created_at, updated_at FROM files",
            [],
        )?;
        conn.execute("DROP TABLE files", [])?;
    }

    // 旧 groups 表及其索引：数据层已合一，不再使用
    if table_exists(conn, "groups") {
        conn.execute("DROP TABLE groups", [])?;
    }
    conn.execute("DROP INDEX IF EXISTS idx_resources_group", [])?;
    conn.execute("DROP INDEX IF EXISTS idx_files_category", [])?;

    // 旧 ai_usage 表：AI 用量统计已拆分为扩展（com.x-hub.token-stats），宿主不再使用，删表清残留
    if table_exists(conn, "ai_usage") {
        conn.execute("DROP TABLE ai_usage", [])?;
    }
    conn.execute("DROP INDEX IF EXISTS idx_ai_usage_time", [])?;

    // 兜底：resources 表缺 last_launched_at 列时补充
    let cols: Vec<String> = conn
        .prepare("PRAGMA table_info(resources)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if !cols.iter().any(|c| c == "last_launched_at") {
        conn.execute("ALTER TABLE resources ADD COLUMN last_launched_at TEXT", [])?;
    }

    // 索引建立在迁移完成之后（旧表重建前没有 category 列，不能提前建）
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_resources_category ON resources(category)",
        [],
    )?;

    // 速达小类（ADR 0012）：大类（resources.kind）下单归属的小类库。
    // 文件大类的 7 个内置 category 直接作为初始小类并入（名称与前端 utils/categories.ts
    // 逐字一致），「其他」暂承接默认小类（细则待用户确认）；应用/网页初始为空、按需新建。
    // INSERT OR IGNORE + UNIQUE(kind,name) 保证幂等，老库升级与新装库都只补缺、不覆盖。
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS resource_subcategories (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          kind TEXT NOT NULL CHECK (kind IN ('app', 'web', 'file')),
          name TEXT NOT NULL,
          sort_order INTEGER NOT NULL DEFAULT 0,
          is_default INTEGER NOT NULL DEFAULT 0,
          UNIQUE (kind, name)
        );

        INSERT OR IGNORE INTO resource_subcategories (kind, name, sort_order, is_default) VALUES
          ('file', '文件夹', 0, 0),
          ('file', '文档', 1, 0),
          ('file', '图片', 2, 0),
          ('file', '视频', 3, 0),
          ('file', '音频', 4, 0),
          ('file', '压缩包', 5, 0),
          ('file', '其他', 6, 1);
        ",
    )?;

    // 速达分区：「全部」tab 的自定义成组陈列，独立于小类（无 kind 维度、无层级、跨大类混居）。
    // 一个分区都没有时「全部」保持平铺，行为与分区功能引入前完全一致；成员经
    // resources.zone_id 关联（NULL = 未分区），不设外键约束，级联在 repo::zone 单事务手工做。
    // cols/rows = 分区框尺寸（卡片格数，新建默认 3×2）：是**下限**——内容超出时前端按行自动
    // 膨胀，尺寸只决定空框的最小占位与拖拽缩放的吸附单元。
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS resource_zones (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          name TEXT NOT NULL UNIQUE,
          sort_order INTEGER NOT NULL DEFAULT 0,
          cols INTEGER NOT NULL DEFAULT 3,
          rows INTEGER NOT NULL DEFAULT 2,
          scale REAL
        );
        ",
    )?;
    // 老库（分区功能首版建的表）补尺寸列，默认 3×2；scale 为分区级图标缩放覆盖
    // （NULL = 跟随全局 suda_icon_scale，issue #37）
    let zone_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(resource_zones)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if !zone_cols.iter().any(|c| c == "cols") {
        conn.execute(
            "ALTER TABLE resource_zones ADD COLUMN cols INTEGER NOT NULL DEFAULT 3",
            [],
        )?;
    }
    if !zone_cols.iter().any(|c| c == "rows") {
        conn.execute(
            "ALTER TABLE resource_zones ADD COLUMN rows INTEGER NOT NULL DEFAULT 2",
            [],
        )?;
    }
    if !zone_cols.iter().any(|c| c == "scale") {
        conn.execute("ALTER TABLE resource_zones ADD COLUMN scale REAL", [])?;
    }
    let cols: Vec<String> = conn
        .prepare("PRAGMA table_info(resources)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if !cols.iter().any(|c| c == "zone_id") {
        conn.execute("ALTER TABLE resources ADD COLUMN zone_id INTEGER", [])?;
    }
    // 速达「说明 / 备注 / 备注标签」（备注为 DPAPI 密文，见 secret.rs）：幂等补列
    for (col, def) in [
        ("description", "TEXT"),
        ("remark", "TEXT"),
        ("remark_label", "TEXT"),
    ] {
        if !cols.iter().any(|c| c == col) {
            conn.execute(&format!("ALTER TABLE resources ADD COLUMN {col} {def}"), [])?;
        }
    }

    // 旧 chat_sessions 表缺 token 累计列：逐列补齐（ALTER TABLE ADD COLUMN 幂等）
    let chat_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(chat_sessions)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    for (col, def) in [
        ("tokens_input", "INTEGER NOT NULL DEFAULT 0"),
        ("tokens_output", "INTEGER NOT NULL DEFAULT 0"),
        ("tokens_cache_read", "INTEGER NOT NULL DEFAULT 0"),
        ("tokens_reasoning", "INTEGER NOT NULL DEFAULT 0"),
        ("elapsed_ms", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !chat_cols.iter().any(|c| c == col) {
            conn.execute(
                &format!("ALTER TABLE chat_sessions ADD COLUMN {col} {def}"),
                [],
            )?;
        }
    }

    // ---- Agent 底座（#t42 / 计划 §6）：chat_messages 重建表 ----
    // 老表 CHECK 只放行 user/assistant 且无 turn_id/tool_* 列，CHECK 无法 ALTER →
    // 照 resources 重建表的既有模式：识别「无 turn_id 列」的老库，整表重建 + 老数据搬迁。
    let chat_msg_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(chat_messages)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if !chat_msg_cols.iter().any(|c| c == "turn_id") {
        // 整段包一个事务：SQLite DDL 可事务化，中途崩溃（断电/被杀）时整体回滚——
        // 不包的话停在中间态（新表已带 turn_id 列）会让幂等判定跳过重建，
        // 老数据永久滞留在 chat_messages_old 里无人再读
        conn.execute_batch(
            "
            BEGIN;
            ALTER TABLE chat_messages RENAME TO chat_messages_old;
            CREATE TABLE chat_messages (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              session_id INTEGER NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
              turn_id TEXT,
              role TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'tool')),
              content TEXT NOT NULL DEFAULT '',
              tool_calls TEXT,
              tool_call_id TEXT,
              tool_name TEXT,
              tool_status TEXT,
              created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
            );
            INSERT INTO chat_messages (id, session_id, turn_id, role, content, created_at)
              SELECT id, session_id, NULL, role, content, created_at FROM chat_messages_old;
            DROP TABLE chat_messages_old;

            -- 老数据回填 turn：user 消息开新 turn（legacy_<id>），其后 assistant 归入
            -- 最近一条 user 的 turn。老对话在时间线 UI（按 turn 分组）里同样成组；
            -- 老库没有工具消息，tool_* 列保持 NULL。连跑两次时 turn_id 已非 NULL，天然幂等。
            UPDATE chat_messages
               SET turn_id = 'legacy_' || id
             WHERE role = 'user' AND turn_id IS NULL;
            UPDATE chat_messages
               SET turn_id = 'legacy_' || (
                     SELECT MAX(p.id) FROM chat_messages p
                      WHERE p.session_id = chat_messages.session_id
                        AND p.role = 'user' AND p.id <= chat_messages.id
                   )
             WHERE role = 'assistant' AND turn_id IS NULL;
            COMMIT;
            ",
        )?;
    }
    // turn 索引在重建之后创建：重建把旧表连同其索引一起删了（session 索引也要补回）
    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_chat_messages_session ON chat_messages(session_id, id);
        CREATE INDEX IF NOT EXISTS idx_chat_messages_turn ON chat_messages(session_id, turn_id, id);
        ",
    )?;

    // 剪贴板历史从「纯文本」升级为「文本/图片/文件」三类型：逐列补齐（ALTER TABLE ADD COLUMN 幂等）
    let clip_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(clipboard_history)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    for (col, def) in [
        ("kind", "TEXT NOT NULL DEFAULT 'text'"),
        ("image_path", "TEXT"),
        ("file_paths", "TEXT"),
    ] {
        if !clip_cols.iter().any(|c| c == col) {
            conn.execute(
                &format!("ALTER TABLE clipboard_history ADD COLUMN {col} {def}"),
                [],
            )?;
        }
    }

    // 倒计时表补 auto_paused 列（工作台卡片不可见时的自动冻结标记，ALTER TABLE ADD COLUMN 幂等）
    let cd_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(countdowns)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if !cd_cols.iter().any(|c| c == "auto_paused") {
        conn.execute(
            "ALTER TABLE countdowns ADD COLUMN auto_paused INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }

    // 待办表补截止/提醒/子待办列（v0.3.4，ALTER TABLE ADD COLUMN 幂等；
    // parent_id 带 REFERENCES 子句时 SQLite 要求默认值为 NULL，恰好就是所需默认）
    let todo_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(todos)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if !todo_cols.iter().any(|c| c == "due_at") {
        conn.execute("ALTER TABLE todos ADD COLUMN due_at INTEGER", [])?;
    }
    if !todo_cols.iter().any(|c| c == "remind_at") {
        conn.execute("ALTER TABLE todos ADD COLUMN remind_at INTEGER", [])?;
    }
    if !todo_cols.iter().any(|c| c == "remind_fired") {
        conn.execute(
            "ALTER TABLE todos ADD COLUMN remind_fired INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    // 提醒通知方式（弹窗/声音组合；'' = 老数据按 popup 处理，历史行为零变化）
    if !todo_cols.iter().any(|c| c == "remind_notify_mode") {
        conn.execute(
            "ALTER TABLE todos ADD COLUMN remind_notify_mode TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    if !todo_cols.iter().any(|c| c == "parent_id") {
        conn.execute(
            "ALTER TABLE todos ADD COLUMN parent_id INTEGER REFERENCES todos(id) ON DELETE CASCADE",
            [],
        )?;
    }
    // 待办手动排序位（v0.4.3，拖拽排序；NULL = 未手动排序）
    if !todo_cols.iter().any(|c| c == "sort_order") {
        conn.execute("ALTER TABLE todos ADD COLUMN sort_order INTEGER", [])?;
    }
    // 乐观锁版本号（局域网同步冲突检测：写回时 WHERE version 比对，每次 +1）
    if !todo_cols.iter().any(|c| c == "version") {
        conn.execute(
            "ALTER TABLE todos ADD COLUMN version INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    // 待办 v1（标签 / 置顶 / 周期）：描述 / 置顶 / 周期规则列。全部可空或带 DEFAULT，
    // 老库启动即补齐，零数据改造（与 v0.3.4 补列的既有模式一致）。
    if !todo_cols.iter().any(|c| c == "description") {
        conn.execute(
            "ALTER TABLE todos ADD COLUMN description TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    if !todo_cols.iter().any(|c| c == "pinned") {
        conn.execute(
            "ALTER TABLE todos ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    if !todo_cols.iter().any(|c| c == "repeat_mode") {
        conn.execute(
            "ALTER TABLE todos ADD COLUMN repeat_mode TEXT NOT NULL DEFAULT 'once'",
            [],
        )?;
    }
    for col in [
        "repeat_every",
        "repeat_weekdays",
        "repeat_month_day",
        "repeat_month_nth",
        "repeat_end_at",
        "repeat_count",
    ] {
        if !todo_cols.iter().any(|c| c == col) {
            conn.execute(&format!("ALTER TABLE todos ADD COLUMN {col} INTEGER"), [])?;
        }
    }
    for col in ["repeat_unit", "repeat_end_mode", "repeat_last_done_at"] {
        if !todo_cols.iter().any(|c| c == col) {
            conn.execute(&format!("ALTER TABLE todos ADD COLUMN {col} TEXT"), [])?;
        }
    }
    if !todo_cols.iter().any(|c| c == "repeat_done_count") {
        conn.execute(
            "ALTER TABLE todos ADD COLUMN repeat_done_count INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    // 便签/浮窗便签表补乐观锁版本号
    let sticky_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(stickies)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if !sticky_cols.iter().any(|c| c == "version") {
        conn.execute(
            "ALTER TABLE stickies ADD COLUMN version INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    let detached_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(detached_stickies)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if !detached_cols.iter().any(|c| c == "version") {
        conn.execute(
            "ALTER TABLE detached_stickies ADD COLUMN version INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_todos_parent ON todos(parent_id)",
        [],
    )?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_todos_remind ON todos(remind_at)",
        [],
    )?;
    // 待办升级新增索引：同样必须在补列之后创建（老库此时才具备这些列）
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_todo_tag_links_tag ON todo_tag_links(tag_id)",
        [],
    )?;
    // 曾建的 idx_todos_repeat 已移除：全工程没有按 repeat_mode 等值过滤的查询
    // （周期展开用 `repeat_mode <> 'once'`，SQLite 不走索引），它只让每次写 todos
    // 多维护一棵 B 树。老库在这里顺手删掉。
    conn.execute("DROP INDEX IF EXISTS idx_todos_repeat", [])?;

    // ---- 速记改造（docs/speednote-plan.md）：文件夹树 / 回收站 / 剪藏来源 / 双链 ----
    // 文件夹树（ADR 0015：单归属、可嵌套不限深度、删除不级联——笔记与子文件夹在
    // repo 层事务内上移一级，这里的 ON DELETE SET NULL 只是兜底）；builtin=1 不可改名/删除。
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS note_folders (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          name TEXT NOT NULL,
          parent_id INTEGER REFERENCES note_folders(id) ON DELETE SET NULL,
          sort_order INTEGER NOT NULL DEFAULT 0,
          builtin INTEGER NOT NULL DEFAULT 0,
          created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
        );

        -- 双链轻量版：引用键 = 标题（不落块 id）。to_note_id 解析到已存在标题时补上；
        -- 引用了不存在的标题保留为「未链接提及」（to_note_id NULL），不算错。
        CREATE TABLE IF NOT EXISTS note_links (
          from_note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
          to_note_id INTEGER REFERENCES notes(id) ON DELETE SET NULL,
          to_title TEXT NOT NULL,
          PRIMARY KEY (from_note_id, to_title)
        );
        ",
    )?;
    // notes 补列（老库幂等）：folder_id=NULL=树根；source_url 剪藏来源兼去重键；deleted_at 有值=在回收站
    let note_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(notes)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if !note_cols.iter().any(|c| c == "folder_id") {
        conn.execute(
            "ALTER TABLE notes ADD COLUMN folder_id INTEGER REFERENCES note_folders(id) ON DELETE SET NULL",
            [],
        )?;
    }
    if !note_cols.iter().any(|c| c == "source_url") {
        conn.execute(
            "ALTER TABLE notes ADD COLUMN source_url TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    if !note_cols.iter().any(|c| c == "deleted_at") {
        conn.execute("ALTER TABLE notes ADD COLUMN deleted_at TEXT", [])?;
    }
    // 笔记自定义树图标（emoji，用户在标题旁设置；NULL = 默认文件图标）
    if !note_cols.iter().any(|c| c == "icon") {
        conn.execute("ALTER TABLE notes ADD COLUMN icon TEXT", [])?;
    }
    // 笔记手动排序位（组内拖拽；NULL = 未手动排序，同 todos.sort_order 口径）
    if !note_cols.iter().any(|c| c == "sort_order") {
        conn.execute("ALTER TABLE notes ADD COLUMN sort_order INTEGER", [])?;
    }
    // 笔记形态（'text' 文本笔记 / 'sheet' 表格笔记）：表格笔记的 content 存
    // xhub-sheet 协议 URL，文件本体在 notes/files/（见 commands::import_note_sheet）
    if !note_cols.iter().any(|c| c == "kind") {
        conn.execute(
            "ALTER TABLE notes ADD COLUMN kind TEXT NOT NULL DEFAULT 'text'",
            [],
        )?;
    }
    // 标签内置位（「剪藏」标签不可改删；老库无此列）
    let tag_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(tags)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if !tag_cols.iter().any(|c| c == "builtin") {
        conn.execute(
            "ALTER TABLE tags ADD COLUMN builtin INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    // 内置项种子（幂等）：「剪藏」文件夹（树根）+「剪藏」标签。
    // 标签种子必须先认领同名再插入：tags.name UNIQUE，老用户手动建过「剪藏」时
    // 只查 builtin 会撞 UNIQUE → 迁移失败 → 启动死循环。
    conn.execute_batch(
        "
        INSERT INTO note_folders (name, parent_id, sort_order, builtin)
        SELECT '剪藏', NULL, 0, 1
        WHERE NOT EXISTS (SELECT 1 FROM note_folders WHERE builtin = 1);
        UPDATE tags SET builtin = 1 WHERE name = '剪藏' AND builtin = 0;
        INSERT INTO tags (name, builtin)
        SELECT '剪藏', 1
        WHERE NOT EXISTS (SELECT 1 FROM tags WHERE name = '剪藏');
        ",
    )?;
    // 索引必须在补列之后创建（老库此时才具备这些列）
    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_note_links_to ON note_links(to_note_id);
        CREATE INDEX IF NOT EXISTS idx_notes_folder ON notes(folder_id);
        CREATE INDEX IF NOT EXISTS idx_notes_deleted ON notes(deleted_at);
        CREATE INDEX IF NOT EXISTS idx_notes_source_url ON notes(source_url);
        CREATE INDEX IF NOT EXISTS idx_notes_title ON notes(title);
        ",
    )?;

    migrate_sync(conn)?;
    migrate_memory(conn)?;
    migrate_report(conn)?;

    migrate_usage(conn)?;

    Ok(())
}

/// AI 报告数据层（M2-A，源自 ClawclAI 的 report 七表，按 Tauri 底座改造）。
///
/// 三处与 Oracle 的刻意差异，理由见 M2-报告层方案 §1 与 §3：
///
/// 1. **`template` 不加 CHECK**。Oracle `schema.sql` 那行
///    `template TEXT NOT NULL,  -- weekly|review|competitor|proposal` 是**过时注释**——
///    真相源 `report-repository.ts::TEMPLATE_DEFINITIONS` 实际有 15 个模板，
///    且对未知 key 回退到 `custom` 而不是报错。照抄注释写 CHECK 会把 11 个合法模板全部拒掉。
///    教训：schema 的行内注释不是真相源，代码里的定义表才是。
/// 2. **不发明 `style` 列**。Oracle 的文风与篇幅在 `config` JSON 里
///    （`{ template, tone: 'professional', length: 'medium' }`）；
///    `ReportStyle` 是 AI 服务层的入参类型、不是持久化字段。加一列等于造出第二个真相源。
/// 3. **`report_citation.section_id` 用 0 表示「报告级」而不是 NULL**。
///    Oracle 的 `report_citation` 主键是 `(report_id, section_id, citation_id, position)`
///    而 `section_id` 可空——SQLite 里 NULL 互不相等，同一引文同一位置可以无限重复插入，
///    主键约束在这条路径上完全失效。0 是确定值，去重才真正生效。
///    （Oracle 另外还有一张 `section_citation` 是它的非空特例，两张表语义重叠、
///    多一处可能不同步的地方，这里合并成一张。）
///
/// id 口径：`report` / `report_section` 用底座惯例的 `INTEGER PRIMARY KEY`，
/// 同时各带一列 `uid TEXT NOT NULL UNIQUE`（ULID）专供 citation 引用——
/// 内部 rowid 会随表重建漂移，引文不能指向它。记忆四层本来就是 TEXT 主键，可直接被引用。
///
/// `report_asset`（图表/配图）本轮不建：它要与截图、录屏的产物文件打通，依赖 recorder.rs
/// 的落盘约定，与数据层分开做更稳。不建半张表留空壳。
fn migrate_report(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS report (
            id         INTEGER PRIMARY KEY,
            uid        TEXT NOT NULL UNIQUE,
            title      TEXT NOT NULL,
            template   TEXT NOT NULL,
            status     TEXT NOT NULL DEFAULT 'drafting'
                           CHECK(status IN ('drafting','reviewing','done')),
            -- 文风与篇幅在 config 里（对齐 Oracle：tone / length 不是独立列）
            config     TEXT NOT NULL DEFAULT '{}',
            materials  TEXT NOT NULL DEFAULT '{}',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_report_status   ON report(status, updated_at DESC);
        CREATE INDEX IF NOT EXISTS idx_report_template ON report(template);

        CREATE TABLE IF NOT EXISTS report_section (
            id            INTEGER PRIMARY KEY,
            uid           TEXT NOT NULL UNIQUE,
            report_id     INTEGER NOT NULL REFERENCES report(id) ON DELETE CASCADE,
            -- 删父章节不连带删子章节内容（子章节升为顶级，内容保住）
            parent_id     INTEGER REFERENCES report_section(id) ON DELETE SET NULL,
            title         TEXT NOT NULL,
            outline       TEXT NOT NULL DEFAULT '',
            content       TEXT NOT NULL DEFAULT '',
            order_index   INTEGER NOT NULL DEFAULT 0,
            -- AI 标记的「还缺哪些材料」（JSON 数组）。报告功能里最有产品价值的一列：
            -- 它让 AI 明确说出「这段证据不足」，而不是把幻觉伪装成结论。
            -- 默认 '[]' 而不是 NULL：读取端不用处处判空（Oracle 用 NULL + 序列化函数处理，
            -- 每次读都要 safeJsonParse 兜底）。
            evidence_gaps TEXT NOT NULL DEFAULT '[]',
            created_at    TEXT NOT NULL,
            updated_at    TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_section_report ON report_section(report_id, order_index);
        CREATE INDEX IF NOT EXISTS idx_section_parent ON report_section(parent_id);

        -- 来源登记：一条 citation 说明「某个结论是从哪里来的」。
        -- source_id 是 TEXT：可能装 URL、文件路径、report.uid、记忆主键——不是内部 rowid。
        CREATE TABLE IF NOT EXISTS citation (
            id          INTEGER PRIMARY KEY,
            uid         TEXT NOT NULL UNIQUE,
            source_type TEXT NOT NULL CHECK(source_type IN
                ('note','todo','memory','capture','report','local_file_chunk',
                 'external_rag_chunk','external_kg_node','web','ai_generated','manual','platform_answer')),
            source_id   TEXT NOT NULL,
            -- 定位信息：页码 / 行号 / URL 片段 / 章节 uid，供用户回溯原文
            locator     TEXT NOT NULL DEFAULT '',
            snippet     TEXT NOT NULL DEFAULT '',
            confidence  REAL,
            captured_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_citation_source ON citation(source_type, source_id);

        -- 报告/章节 ↔ 来源 关联。section_id = 0 表示报告级引文（不属于某一章），
        -- 用 0 而非 NULL 的理由见函数顶部注释第 3 点。
        CREATE TABLE IF NOT EXISTS report_citation (
            report_id   INTEGER NOT NULL REFERENCES report(id) ON DELETE CASCADE,
            section_id  INTEGER NOT NULL DEFAULT 0,
            citation_id INTEGER NOT NULL REFERENCES citation(id) ON DELETE CASCADE,
            position    INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (report_id, section_id, citation_id, position)
        );
        CREATE INDEX IF NOT EXISTS idx_rc_citation ON report_citation(citation_id);
        CREATE INDEX IF NOT EXISTS idx_rc_section  ON report_citation(report_id, section_id);

        -- 版本快照。UNIQUE(report_id, version_no) 防并发下版本号撞车
        -- （Oracle 靠「先查 MAX 再 +1」两步裸写，并发时两个请求会算出同一个号）。
        CREATE TABLE IF NOT EXISTS report_version (
            id         INTEGER PRIMARY KEY,
            report_id  INTEGER NOT NULL REFERENCES report(id) ON DELETE CASCADE,
            version_no INTEGER NOT NULL,
            -- 整个报告的 JSON 快照：title / status / config / materials / sections
            content    TEXT NOT NULL,
            description TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL,
            UNIQUE (report_id, version_no)
        );
        CREATE INDEX IF NOT EXISTS idx_version_report ON report_version(report_id, version_no DESC);
        ",
    )?;
    Ok(())
}

/// 记忆系统数据层（M1，源自 ClawclAI v8→v9 迁移，按 Tauri 底座改造）。
///
/// 与 ClawclAI 原表的三处差异（理由见 M1 设计 §2）：
/// - `semantic_memory.embedding` 从 TEXT(JSON) 改为 **BLOB**（f32 小端），并拆出
///   `embedding_model` / `embedding_dim` / `embedding_status`。原仓用 `backend:model:dim`
///   字符串 key 防止不同模型的向量混比，底座用显式列表达：余弦检索只取
///   `status='ready' AND embedding_model=? AND embedding_dim=?` 的行。
/// - 新增 `embedding_job` 队列表：`save_memory` 同步落 pending 行，后台 worker 消费——
///   把 ClawclAI `jobs/embedding-service.ts` 的语义落到 DB，进程重启不丢任务。
/// - 时间列沿用底座惯例（TEXT，`repo::now()` 的纳秒 UTC，字典序即时间序）。
fn migrate_memory(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS working_memory (
            id            TEXT PRIMARY KEY,
            session_id    TEXT NOT NULL,
            content       TEXT NOT NULL,
            metadata      TEXT NOT NULL DEFAULT '{}',
            importance    REAL NOT NULL DEFAULT 0.5,
            created_at    TEXT NOT NULL,
            last_accessed TEXT NOT NULL,
            access_count  INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_working_memory_session    ON working_memory(session_id);
        CREATE INDEX IF NOT EXISTS idx_working_memory_importance ON working_memory(importance DESC);

        CREATE TABLE IF NOT EXISTS episodic_memory (
            id          TEXT PRIMARY KEY,
            thread_id   TEXT,
            summary     TEXT NOT NULL,
            key_facts   TEXT NOT NULL DEFAULT '[]',
            topics      TEXT NOT NULL DEFAULT '[]',
            importance  REAL NOT NULL DEFAULT 0.5,
            created_at  TEXT NOT NULL,
            expires_at  TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_episodic_importance ON episodic_memory(importance DESC);
        CREATE INDEX IF NOT EXISTS idx_episodic_thread     ON episodic_memory(thread_id);

        CREATE TABLE IF NOT EXISTS semantic_memory (
            id               TEXT PRIMARY KEY,
            content          TEXT NOT NULL,
            embedding        BLOB,
            embedding_model  TEXT,
            embedding_dim    INTEGER,
            embedding_status TEXT NOT NULL DEFAULT 'pending',
            metadata         TEXT NOT NULL DEFAULT '{}',
            importance       REAL NOT NULL DEFAULT 0.5,
            created_at       TEXT NOT NULL,
            last_accessed    TEXT NOT NULL,
            access_count     INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_semantic_importance ON semantic_memory(importance DESC);
        -- 检索主路径：先按 (status, model, dim) 缩小到「可与本查询向量相比」的集合
        CREATE INDEX IF NOT EXISTS idx_semantic_embedded
            ON semantic_memory(embedding_status, embedding_model, embedding_dim);

        CREATE TABLE IF NOT EXISTS user_profile (
            key        TEXT PRIMARY KEY,
            value      TEXT NOT NULL,
            confidence REAL NOT NULL DEFAULT 0.5,
            source     TEXT NOT NULL DEFAULT 'inferred',
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS embedding_job (
            id         TEXT PRIMARY KEY,
            memory_id  TEXT NOT NULL UNIQUE,
            content    TEXT NOT NULL,
            created_at TEXT NOT NULL,
            attempts   INTEGER NOT NULL DEFAULT 0,
            last_error TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_embedding_job_created ON embedding_job(created_at);
        ",
    )?;
    Ok(())
}

/// AI 用量流水（M3-A）：每次模型调用一行的观测数据。
///
/// ## 为什么不建 credit 表（用户已确认的范围）
///
/// ClawclAI 有一套本地积分账本（`credit-ledger.ts` 648 行 + `billing-policy.ts` 133 行），
/// 但**底座不需要它**：平台额度的权威在服务端（`account.rs::credit_total/remaining` 来自 `/me`，
/// 429 `insufficient_credits` 由服务端判定），本地再建一套就是第二个真相源。
///
/// 更决定性的事实是：**Oracle 那套账本在生产库里根本不工作**。穷尽搜索
/// （schema.sql 799 行 / 41 张表、migrate.ts 迁移链、ensureEmbeddingMetadataSchema）后确认
/// `token_usage` / `credit_account` / `credit_ledger` 三张表**都没有建表语句**，
/// 只有 `tests/unit/p4b-helpers.ts` 建了。而生产代码在读写它们：
/// `index.ts:115` 装配 `billingPolicy` → `authorize` → `SELECT * FROM credit_account`；
/// `registerTokenUsageIpc` → `SUM(...) FROM token_usage`；
/// `embedding-service.ts:247` 的 INSERT 被**空 try/catch 吞掉**
/// （注释 `Token accounting must never break embedding or search`）。
/// ⇒ 真实运行时必然 `no such table`，用量统计从来没真正落库过。
/// 所以 Oracle 侧只能当**设计规格**，不是可运行基线；表结构按底座自己定。
///
/// ## 与 Oracle 表结构的四处刻意差异
///
/// 1. **`ts` 用 INTEGER epoch 毫秒**，不用 Oracle 的 TEXT ISO 串。底座的时间列
///    （`sync_tombstones.deleted_at_ms`、`chat_sessions`）都是数值口径；且
///    `date(timestamp,'localtime')` 对 TEXT 与 INTEGER 行为不同，混用会让「按天聚合」
///    在跨版本时悄悄变结果。本表的按天聚合写成 `date(ts/1000,'unixepoch','localtime')`。
/// 2. **多 `cache_read_tokens` / `reasoning_tokens` 两列**。Oracle 只有 prompt/completion，
///    会把缓存命中与推理 token 全额算进消耗；底座的 `usage_from_json` 早已分离这四个维度，
///    流水不该退化回去。
/// 3. **不建 `estimated_cost` 列、不迁 `MODEL_PRICES`**。Oracle 的成本估算靠硬编码 25 个
///    模型单价，而底座是多供应商 + 平台负载切换（清单由服务端下发、用户自备 Key 任意），
///    硬编码表必然过时且覆盖不全；「算出来的钱」比「没算」更危险，用户会拿它做决策。
///    Oracle 这个字段本来也是死的——生产两处 INSERT 都不写它，统计却去 SUM 它。
/// 4. **`billing` 用 'byok' / 'platform' 而不是 Oracle 的 'managed'**：底座的既有词汇是
///    「平台额度」（`PLATFORM_ENTRY_NAME` / 界面「积分」），引进 Oracle 的说法会让界面两套称呼。
///
/// `report_id` 保留（M2 报告已落地，生成消耗需归因）；Oracle 的 `capture_id` **不建**——
/// capture 触发 AI 在本底座尚不存在，不建空列（Oracle 建了，然后连表都没建成）。
///
/// CHECK 只加在 `billing` 这个真正封闭的枚举上。`caller` / `operation` 会随功能扩展
/// （M2-A 的教训：Oracle `report.template` 的 CHECK 是按过时注释写的，会拒掉 11 个合法模板）。
fn migrate_usage(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS token_usage (
            id                INTEGER PRIMARY KEY,
            call_uid          TEXT NOT NULL UNIQUE,      -- ULID：跨设备/备份合并时的稳定身份
            ts                INTEGER NOT NULL,          -- epoch 毫秒
            caller            TEXT NOT NULL,             -- chat-service / report-ai / memory-consolidate / embedding
            operation         TEXT NOT NULL,             -- chat / agent / section-generate / consolidate / embed / rerank
            model             TEXT NOT NULL,             -- 实际用的模型名（平台负载切换后的真值）
            billing           TEXT NOT NULL DEFAULT 'byok'
                                  CHECK(billing IN ('byok','platform')),
            session_id        INTEGER,                   -- 对话类归因；NULL = 非会话
            report_id         INTEGER,                   -- 报告类归因；NULL = 非报告
            input_tokens      INTEGER NOT NULL DEFAULT 0,
            output_tokens     INTEGER NOT NULL DEFAULT 0,
            cache_read_tokens INTEGER NOT NULL DEFAULT 0,
            reasoning_tokens  INTEGER NOT NULL DEFAULT 0,
            total_tokens      INTEGER NOT NULL DEFAULT 0, -- 冗余列：四处聚合各自求和迟早漂，写时算好
            is_estimated      INTEGER NOT NULL DEFAULT 0, -- 0=上游 usage 真值，1=本地按字符估算
            rounds            INTEGER NOT NULL DEFAULT 1, -- agent 多轮循环的真实轮数
            duration_ms       INTEGER NOT NULL DEFAULT 0,
            stream_mode       INTEGER NOT NULL DEFAULT 0,
            success           INTEGER NOT NULL DEFAULT 1,
            error             TEXT                       -- 失败原因，写时截 500 字；成功行留 NULL
        );
        CREATE INDEX IF NOT EXISTS idx_token_usage_ts      ON token_usage(ts DESC);
        CREATE INDEX IF NOT EXISTS idx_token_usage_caller  ON token_usage(caller, ts DESC);
        CREATE INDEX IF NOT EXISTS idx_token_usage_model   ON token_usage(model, ts DESC);
        CREATE INDEX IF NOT EXISTS idx_token_usage_session ON token_usage(session_id, ts DESC);
        ",
    )?;
    Ok(())
}

/// 云同步数据层（docs/sync-protocol.md §8.1/§8.2）：补列 + outbox/墓碑/透传表 + 触发器。
///
/// 设计要点：
/// - outbox 以 **本地行 id**（不是 uid）为键：新行插入时 sync_uid 还是 NULL（SQLite 无法在
///   触发器里生成 ULID），uid 由同步引擎在推送前惰性回填（repo::sync::ensure_uids）。
/// - 删除墓碑只在 sync_uid 非空时产生——没拿到过 uid = 从未上过云 = 不需要墓碑。
/// - sync_updated_at 的单调递增放在 UPDATE 触发器里，用
///   `WHEN NEW.sync_updated_at IS OLD.sync_updated_at` 防递归：内层 UPDATE 写完新值后
///   再次触发本触发器时条件不成立，自然终止。
/// - sync_guard 有行 = 引擎正在应用远端数据，触发器全部静默（远端数据不能被当成自己的改动回推）。
fn migrate_sync(conn: &Connection) -> Result<()> {
    let todo_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(todos)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if !todo_cols.iter().any(|c| c == "sync_uid") {
        conn.execute("ALTER TABLE todos ADD COLUMN sync_uid TEXT", [])?;
    }
    if !todo_cols.iter().any(|c| c == "sync_updated_at") {
        conn.execute("ALTER TABLE todos ADD COLUMN sync_updated_at INTEGER", [])?;
    }
    let note_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(notes)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if !note_cols.iter().any(|c| c == "sync_uid") {
        conn.execute("ALTER TABLE notes ADD COLUMN sync_uid TEXT", [])?;
    }
    if !note_cols.iter().any(|c| c == "sync_updated_at") {
        conn.execute("ALTER TABLE notes ADD COLUMN sync_updated_at INTEGER", [])?;
    }

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS sync_outbox (
          entity TEXT NOT NULL,          -- todo / note
          rowid_ref INTEGER NOT NULL,    -- 业务表的本地 id（新行此时还没有 sync_uid）
          op TEXT NOT NULL,              -- upsert / delete
          uid TEXT,                      -- delete 时由触发器写入 OLD.sync_uid（行已删，uid 只在这里）
          PRIMARY KEY (entity, rowid_ref)
        );
        CREATE TABLE IF NOT EXISTS sync_tombstones (
          entity TEXT NOT NULL,
          uid TEXT NOT NULL,             -- 已上过云的行才留墓碑
          deleted_at_ms INTEGER NOT NULL,
          PRIMARY KEY (entity, uid)
        );
        CREATE TABLE IF NOT EXISTS sync_x (
          entity TEXT NOT NULL,
          uid TEXT NOT NULL,
          json TEXT NOT NULL,            -- 手机专有键（x）的透传缓存
          PRIMARY KEY (entity, uid)
        );
        CREATE TABLE IF NOT EXISTS sync_guard (on_ INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS sync_meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
        ",
    )?;

    // 脏追踪触发器：任何写路径（commands / 扩展桥 / agent 工具 / 周期滚动）都逃不过。
    // outbox 以 rowid 为键，op 取"当前期望状态"——先增后删收敛为一条 delete，不堆事件日志。
    conn.execute_batch(
        "
        CREATE TRIGGER IF NOT EXISTS trg_todo_sync_ins AFTER INSERT ON todos
        WHEN NOT EXISTS (SELECT 1 FROM sync_guard)
        BEGIN
          INSERT INTO sync_outbox(entity, rowid_ref, op, uid) VALUES ('todo', NEW.id, 'upsert', NULL)
            ON CONFLICT(entity, rowid_ref) DO UPDATE SET op = 'upsert';
        END;

        CREATE TRIGGER IF NOT EXISTS trg_todo_sync_upd AFTER UPDATE ON todos
        WHEN NOT EXISTS (SELECT 1 FROM sync_guard)
        BEGIN
          INSERT INTO sync_outbox(entity, rowid_ref, op, uid) VALUES ('todo', NEW.id, 'upsert', NULL)
            ON CONFLICT(entity, rowid_ref) DO UPDATE SET op = 'upsert';
        END;

        CREATE TRIGGER IF NOT EXISTS trg_todo_sync_ts AFTER UPDATE ON todos
        WHEN NEW.sync_updated_at IS OLD.sync_updated_at
           AND NOT EXISTS (SELECT 1 FROM sync_guard)
        BEGIN
          UPDATE todos
             SET sync_updated_at = MAX(CAST(strftime('%s','now') AS INTEGER) * 1000,
                                       COALESCE(OLD.sync_updated_at, 0) + 1)
           WHERE id = NEW.id;
        END;

        CREATE TRIGGER IF NOT EXISTS trg_todo_sync_del AFTER DELETE ON todos
        WHEN NOT EXISTS (SELECT 1 FROM sync_guard)
        BEGIN
          INSERT INTO sync_outbox(entity, rowid_ref, op, uid) VALUES ('todo', OLD.id, 'delete', OLD.sync_uid)
            ON CONFLICT(entity, rowid_ref) DO UPDATE SET op = 'delete', uid = excluded.uid;
          INSERT OR REPLACE INTO sync_tombstones(entity, uid, deleted_at_ms)
            SELECT 'todo', OLD.sync_uid, CAST(strftime('%s','now') AS INTEGER) * 1000
            WHERE OLD.sync_uid IS NOT NULL;
        END;

        CREATE TRIGGER IF NOT EXISTS trg_note_sync_ins AFTER INSERT ON notes
        WHEN NOT EXISTS (SELECT 1 FROM sync_guard)
        BEGIN
          INSERT INTO sync_outbox(entity, rowid_ref, op, uid) VALUES ('note', NEW.id, 'upsert', NULL)
            ON CONFLICT(entity, rowid_ref) DO UPDATE SET op = 'upsert';
        END;

        CREATE TRIGGER IF NOT EXISTS trg_note_sync_upd AFTER UPDATE ON notes
        WHEN NOT EXISTS (SELECT 1 FROM sync_guard)
        BEGIN
          INSERT INTO sync_outbox(entity, rowid_ref, op, uid) VALUES ('note', NEW.id, 'upsert', NULL)
            ON CONFLICT(entity, rowid_ref) DO UPDATE SET op = 'upsert';
        END;

        CREATE TRIGGER IF NOT EXISTS trg_note_sync_ts AFTER UPDATE ON notes
        WHEN NEW.sync_updated_at IS OLD.sync_updated_at
           AND NOT EXISTS (SELECT 1 FROM sync_guard)
        BEGIN
          UPDATE notes
             SET sync_updated_at = MAX(CAST(strftime('%s','now') AS INTEGER) * 1000,
                                       COALESCE(OLD.sync_updated_at, 0) + 1)
           WHERE id = NEW.id;
        END;

        CREATE TRIGGER IF NOT EXISTS trg_note_sync_del AFTER DELETE ON notes
        WHEN NOT EXISTS (SELECT 1 FROM sync_guard)
        BEGIN
          INSERT INTO sync_outbox(entity, rowid_ref, op, uid) VALUES ('note', OLD.id, 'delete', OLD.sync_uid)
            ON CONFLICT(entity, rowid_ref) DO UPDATE SET op = 'delete', uid = excluded.uid;
          INSERT OR REPLACE INTO sync_tombstones(entity, uid, deleted_at_ms)
            SELECT 'note', OLD.sync_uid, CAST(strftime('%s','now') AS INTEGER) * 1000
            WHERE OLD.sync_uid IS NOT NULL;
        END;
        ",
    )?;

    // 老数据回填：sync_uid 发 ULID（首次启动一次性；新行由引擎惰性回填）。
    // sync_updated_at 取 updated_at 解析出的 ms，保证首推的 LWW 时间与本地展示一致。
    // 回填必须用 guard 静默执行——它不是"改动"，触发全量推送的初始同步由引擎用 meta 标记显式发起。
    //
    // ⚠️ 整段必须在**同一个事务**里：中途任何一步失败，事务回滚会把 guard 行一起带走。
    // 旧实现逐句 `?` 且不在事务内，启动过程中出错/被杀就会永久留下 sync_guard 行——
    // 之后所有脏追踪触发器一律静默，云同步彻底不工作且没有任何报错。
    let tx = conn.unchecked_transaction()?;
    tx.execute("INSERT INTO sync_guard (on_) VALUES (1)", [])?;
    let need_uid = |conn: &Connection, table: &str| -> Result<Vec<i64>> {
        let mut stmt = conn.prepare(&format!("SELECT id FROM {table} WHERE sync_uid IS NULL ORDER BY id"))?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        rows.collect()
    };
    for table in ["todos", "notes"] {
        for id in need_uid(&tx, table)? {
            let uid = ulid::Ulid::new().to_string();
            tx.execute(&format!("UPDATE {table} SET sync_uid = ? WHERE id = ?"), [uid, id.to_string()])?;
        }
        let ts_rows: Vec<(i64, String)> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT id, updated_at FROM {table} WHERE sync_updated_at IS NULL ORDER BY id"
            ))?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<(i64, String)>>>()?
        };
        for (id, updated_at) in ts_rows {
            let ms = parse_local_ts_ms(&updated_at).unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
            tx.execute(
                &format!("UPDATE {table} SET sync_updated_at = ? WHERE id = ?"),
                rusqlite::params![ms, id],
            )?;
        }
    }
    tx.execute_batch(
        "
        CREATE UNIQUE INDEX IF NOT EXISTS idx_todos_sync_uid ON todos(sync_uid) WHERE sync_uid IS NOT NULL;
        CREATE UNIQUE INDEX IF NOT EXISTS idx_notes_sync_uid ON notes(sync_uid) WHERE sync_uid IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_sync_outbox_entity ON sync_outbox(entity, rowid_ref);
        ",
    )?;
    tx.execute("DELETE FROM sync_guard", [])?;
    tx.commit()?;

    Ok(())
}

/// 解析桌面库的时间戳（repo::now 的 UTC `%Y-%m-%d %H:%M:%S%.6f`）为毫秒；解析失败返回 None
pub fn parse_local_ts_ms(s: &str) -> Option<i64> {
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f")
        .ok()
        .map(|t| t.and_utc().timestamp_millis())
}

/// ms → 桌面库时间戳文本（UTC，与 repo::now 同格式）
pub fn format_local_ts_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_else(|| chrono::Utc::now())
        .format("%Y-%m-%d %H:%M:%S%.6f")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    // ---- 云同步触发器（docs/sync-protocol.md §8.2）----

    fn outbox_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM sync_outbox", [], |r| r.get(0)).unwrap()
    }

    fn todo_uid(conn: &Connection, id: i64) -> Option<String> {
        conn.query_row("SELECT sync_uid FROM todos WHERE id = ?1", params![id], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn sync_insert_marks_outbox_and_backfill_stays_quiet() {
        let conn = init_in_memory().unwrap();
        // 回填后 outbox 必须是空的（老数据静默获得 uid；初始全量推送由引擎显式发起）
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM todos", [], |r| r.get(0)).unwrap();
        if n > 0 {
            assert_eq!(outbox_count(&conn), 0, "回填不得触发 outbox");
        }

        conn.execute("INSERT INTO todos (title) VALUES ('买牛奶')", []).unwrap();
        let id: i64 = conn.last_insert_rowid();
        assert!(todo_uid(&conn, id).is_none(), "新行 uid 由引擎惰性回填");
        assert_eq!(outbox_count(&conn), 1, "新行必须进 outbox");

        // 更新：仍是一条 upsert（收敛，不堆事件）；sync_updated_at 被触发器单调解析
        conn.execute("UPDATE todos SET title = '买牛奶 x2' WHERE id = ?1", params![id]).unwrap();
        assert_eq!(outbox_count(&conn), 1, "重复更新收敛为一条");
        let ts: i64 = conn
            .query_row("SELECT sync_updated_at FROM todos WHERE id = ?1", params![id], |r| r.get(0))
            .unwrap();
        assert!(ts > 0, "sync_updated_at 必须被触发器写入");

        // 再次更新：单调 +1（时钟回拨也不能倒退）
        conn.execute("UPDATE todos SET done = 1 WHERE id = ?1", params![id]).unwrap();
        let ts2: i64 = conn
            .query_row("SELECT sync_updated_at FROM todos WHERE id = ?1", params![id], |r| r.get(0))
            .unwrap();
        assert!(ts2 > ts, "sync_updated_at 必须严格单调");
    }

    #[test]
    fn sync_delete_writes_tombstone_only_for_synced_rows() {
        let conn = init_in_memory().unwrap();
        conn.execute("INSERT INTO todos (title) VALUES ('已同步过的')", []).unwrap();
        let id: i64 = conn.last_insert_rowid();
        conn.execute("UPDATE todos SET sync_uid = '01ARZ3NDEKTSV4RRFFQ69G5FAV' WHERE id = ?1", params![id])
            .unwrap();

        conn.execute("INSERT INTO todos (title) VALUES ('从没上过云的')", []).unwrap();
        let fresh_id: i64 = conn.last_insert_rowid();

        conn.execute("DELETE FROM todos WHERE id = ?1", params![id]).unwrap();
        conn.execute("DELETE FROM todos WHERE id = ?1", params![fresh_id]).unwrap();

        let tombs: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_tombstones", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tombs, 1, "只有上过云的行才留墓碑");
        let op: String = conn
            .query_row("SELECT op FROM sync_outbox WHERE rowid_ref = ?1 AND entity='todo'", params![id], |r| r.get(0))
            .unwrap();
        assert_eq!(op, "delete", "outbox op 收敛为 delete");
    }

    #[test]
    fn sync_cascade_delete_tombstones_children() {
        let conn = init_in_memory().unwrap();
        conn.execute("INSERT INTO todos (title) VALUES ('父')", []).unwrap();
        let parent: i64 = conn.last_insert_rowid();
        conn.execute("INSERT INTO todos (title, parent_id) VALUES ('子', ?1)", params![parent]).unwrap();
        let child: i64 = conn.last_insert_rowid();
        // 给父子都发 uid（模拟已同步）
        conn.execute("UPDATE todos SET sync_uid = '01ARZ3NDEKTSV4RRFFQ69G5FAV' WHERE id = ?1", params![parent])
            .unwrap();
        conn.execute("UPDATE todos SET sync_uid = '01ARZ3NDEKTSV4RRFFQ69G5FAW' WHERE id = ?1", params![child])
            .unwrap();

        conn.execute("DELETE FROM todos WHERE id = ?1", params![parent]).unwrap();

        let tombs: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_tombstones", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tombs, 2, "级联删除的子待办也必须留墓碑（recursive_triggers=ON）");
    }

    #[test]
    fn sync_guard_silences_triggers() {
        let conn = init_in_memory().unwrap();
        conn.execute("INSERT INTO todos (title) VALUES ('远端来的')", []).unwrap();
        let before = outbox_count(&conn);
        conn.execute("INSERT INTO sync_guard (on_) VALUES (1)", []).unwrap();
        conn.execute("UPDATE todos SET title = '远端应用' WHERE title = '远端来的'", []).unwrap();
        conn.execute("DELETE FROM sync_guard", []).unwrap();
        assert_eq!(outbox_count(&conn), before, "guard 期间不得进 outbox");
        let ts: Option<i64> = conn
            .query_row("SELECT sync_updated_at FROM todos WHERE title = '远端应用'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ts, None, "guard 期间 sync_updated_at 保持 NULL（远端应用时才写远端值）");
    }

    #[test]
    fn sync_timestamp_conversion_roundtrips() {
        let ms = 1_730_000_123_456i64;
        let text = format_local_ts_ms(ms);
        assert_eq!(parse_local_ts_ms(&text), Some(ms));
        assert_eq!(parse_local_ts_ms("不是时间"), None);
    }

    #[test]
    fn fresh_db_has_unified_resources() {
        let conn = init_in_memory().unwrap();
        conn.execute(
            "INSERT INTO resources (kind, name, target, category) VALUES ('app', 'VS Code', '/x/code.exe', NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO resources (kind, name, target, category) VALUES ('file', '报告', 'C:/docs/report.pdf', '文档')",
            [],
        )
        .unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM resources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
        assert!(!table_exists(&conn, "groups"));
        assert!(!table_exists(&conn, "files"));
    }

    #[test]
    fn legacy_group_files_schema_migrates() {
        // 构造旧版库：groups + 带 group_id 的 resources + files
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "
            CREATE TABLE groups (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              name TEXT NOT NULL,
              sort_order INTEGER NOT NULL DEFAULT 0,
              created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
              updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
            );
            CREATE TABLE resources (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              group_id INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
              kind TEXT NOT NULL CHECK (kind IN ('app', 'web')),
              name TEXT NOT NULL,
              target TEXT NOT NULL,
              icon TEXT,
              args TEXT,
              sort_order INTEGER NOT NULL DEFAULT 0,
              created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
              updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
            );
            CREATE TABLE files (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              name TEXT NOT NULL,
              path TEXT NOT NULL,
              category TEXT NOT NULL DEFAULT '其他',
              created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
              updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
            );
            INSERT INTO groups (id, name) VALUES (1, '开发');
            INSERT INTO resources (id, group_id, kind, name, target) VALUES (1, 1, 'app', 'VS Code', '/x/code.exe');
            INSERT INTO resources (id, group_id, kind, name, target) VALUES (2, 1, 'web', 'GitHub', 'https://github.com');
            INSERT INTO files (id, name, path, category) VALUES (1, '报告', 'C:/docs/report.pdf', '文档');
            INSERT INTO files (id, name, path, category) VALUES (2, '照片', 'C:/pics/a.png', '图片');
            ",
        )
        .unwrap();

        migrate(&conn).unwrap();

        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM resources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 4);
        assert!(!table_exists(&conn, "groups"));
        assert!(!table_exists(&conn, "files"));

        // 文件已并入，kind='file' 且分类保留
        let files: Vec<(String, String, Option<String>)> = conn
            .prepare("SELECT name, kind, category FROM resources WHERE kind = 'file' ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].1, "file");
        assert_eq!(files[0].2.as_deref(), Some("文档"));
        assert_eq!(files[1].2.as_deref(), Some("图片"));

        // 原 app/web 资源保留
        let apps: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM resources WHERE kind IN ('app', 'web')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(apps, 2);
    }

    #[test]
    fn legacy_todos_schema_migrates() {
        // 构造旧版库：todos 表无 due_at/remind_at/remind_fired/parent_id 列（v0.3.3 及更早），
        // 且已有数据。迁移必须先补列、后建引用新列的索引——若 CREATE INDEX 混在
        // migrate() 开头的建表批次里，老库会因「no such column: parent_id」启动崩溃。
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "
            CREATE TABLE todos (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              title TEXT NOT NULL,
              done INTEGER NOT NULL DEFAULT 0,
              priority INTEGER NOT NULL DEFAULT 0,
              created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
              updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
              completed_at TEXT
            );
            INSERT INTO todos (title, done) VALUES ('迁移前的老待办', 0);
            ",
        )
        .unwrap();

        migrate(&conn).unwrap();

        // 新列已补齐
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(todos)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<String>>>()
            .unwrap();
        for col in ["due_at", "remind_at", "remind_fired", "parent_id", "sort_order"] {
            assert!(cols.iter().any(|c| c == col), "缺列 {col}");
        }

        // 引用新列的索引已创建
        for idx in ["idx_todos_parent", "idx_todos_remind"] {
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
                    params![idx],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "缺索引 {idx}");
        }

        // 老数据完好，且新列取默认值
        let (title, due, parent): (String, Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT title, due_at, parent_id FROM todos WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(title, "迁移前的老待办");
        assert_eq!(due, None);
        assert_eq!(parent, None);
    }

    #[test]
    fn legacy_v033_full_schema_migrates_twice_and_works() {
        // v0.3.3 → v0.4.1 直接升级路径：0.3.3 与 0.4.1 的建表差异只有两处——
        // todos 缺 due_at/remind_at/remind_fired/parent_id，countdowns 缺 auto_paused；
        // 其余表结构相同（由 IF NOT EXISTS 兜底）。本测试构造这两张差异表 + 存量数据，
        // 验证：migrate 连跑两次都成功（幂等）、老数据无损、业务层 repo 正常读写、级联删除生效。
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(
            "
            CREATE TABLE todos (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              title TEXT NOT NULL,
              done INTEGER NOT NULL DEFAULT 0,
              priority INTEGER NOT NULL DEFAULT 0,
              created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
              updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
              completed_at TEXT
            );
            CREATE TABLE countdowns (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              name TEXT NOT NULL,
              repeat_mode TEXT NOT NULL DEFAULT 'once' CHECK (repeat_mode IN ('once', 'daily', 'interval')),
              end_at INTEGER NOT NULL,
              total_ms INTEGER NOT NULL DEFAULT 0,
              interval_minutes INTEGER,
              paused INTEGER NOT NULL DEFAULT 0,
              paused_remaining_ms INTEGER,
              finished INTEGER NOT NULL DEFAULT 0,
              floated INTEGER NOT NULL DEFAULT 0,
              float_x REAL,
              float_y REAL,
              created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
              updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
            );
            INSERT INTO todos (title, done) VALUES ('升级前待办A', 0);
            INSERT INTO todos (title, done, completed_at) VALUES ('升级前待办B', 1, '2026-08-01 10:00:00.000');
            INSERT INTO countdowns (name, end_at, total_ms) VALUES ('升级前倒计时', 9999999999999, 60000);
            ",
        )
        .unwrap();

        // 连跑两次：第二次验证已迁移库上的幂等性（不重复加列/建索引报错）
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();

        // 差异列全部补齐
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(todos)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<String>>>()
            .unwrap();
        for col in ["due_at", "remind_at", "remind_fired", "parent_id", "sort_order"] {
            assert!(cols.iter().any(|c| c == col), "todos 缺列 {col}");
        }
        let cd_cols: Vec<String> = conn
            .prepare("PRAGMA table_info(countdowns)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<String>>>()
            .unwrap();
        assert!(cd_cols.iter().any(|c| c == "auto_paused"), "countdowns 缺 auto_paused");

        // 存量数据无损
        let todo_n: i64 = conn
            .query_row("SELECT COUNT(*) FROM todos", [], |r| r.get(0))
            .unwrap();
        assert_eq!(todo_n, 2);
        let cd_n: i64 = conn
            .query_row("SELECT COUNT(*) FROM countdowns", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cd_n, 1);

        // 业务层读取正常（SELECT 引用全部新列，迁移不完整会在此暴露）
        let todos = crate::repo::todo::list(&conn).unwrap();
        assert_eq!(todos.len(), 2);
        assert!(todos.iter().all(|t| t.due_at.is_none() && t.parent_id.is_none()));

        // 新能力可用：父子级联删除（外键 ON DELETE CASCADE 经 ALTER 补列后生效）
        let parent = crate::repo::todo::create(&conn, "父待办", None, None).unwrap();
        let child = crate::repo::todo::create(&conn, "子待办", Some(parent.id), None).unwrap();
        let removed = crate::repo::todo::delete(&conn, parent.id).unwrap();
        assert_eq!(removed, vec![child.id]);
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM todos WHERE id IN (?1, ?2)", params![parent.id, child.id], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn legacy_notes_schema_migrates_and_seeds_builtin() {
        // 速记改造迁移：老库（notes/tags 无新列、无 note_folders/note_links）补列 + 内置种子 +
        // 索引，连跑两次幂等；业务层 SELECT 引用新列能通过（迁移不完整会在此暴露）。
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(
            "
            CREATE TABLE notes (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              title TEXT NOT NULL DEFAULT '',
              content TEXT NOT NULL DEFAULT '',
              created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
              updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
            );
            CREATE TABLE tags (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              name TEXT NOT NULL UNIQUE,
              created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
            );
            CREATE TABLE note_tags (
              note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
              tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
              PRIMARY KEY (note_id, tag_id)
            );
            INSERT INTO notes (title, content) VALUES ('老笔记', '正文');
            INSERT INTO tags (name) VALUES ('工作');
            ",
        )
        .unwrap();

        migrate(&conn).unwrap();
        migrate(&conn).unwrap();

        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(notes)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<String>>>()
            .unwrap();
        for col in ["folder_id", "source_url", "deleted_at"] {
            assert!(cols.iter().any(|c| c == col), "notes 缺列 {col}");
        }
        assert!(table_exists(&conn, "note_folders"));
        assert!(table_exists(&conn, "note_links"));

        // 内置种子只一份
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM note_folders WHERE builtin = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "内置文件夹应只有一条");
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM tags WHERE builtin = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "内置标签应只有一条");

        // 老数据无损 + 新列默认值
        let notes = crate::repo::note::list(&conn).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].folder_id, None);
        assert_eq!(notes[0].source_url, "");
        assert_eq!(notes[0].deleted_at, None);

        // 新能力可用：建文件夹 + 移笔记进去（外键生效）
        let f = crate::repo::note_folder::create(&conn, "项目", None).unwrap();
        crate::repo::note::set_folder(&conn, notes[0].id, Some(f.id)).unwrap();
        let got = crate::repo::note::get(&conn, notes[0].id).unwrap();
        assert_eq!(got.folder_id, Some(f.id));
    }

    #[test]
    fn legacy_chat_messages_rebuilds_and_backfills_turns() {
        // Agent 底座（#t42）：老库 chat_messages（CHECK 只放行 user/assistant、无 turn_id/tool_*）
        // 重建为新结构，老数据搬迁 + turn 回填（user 开 turn、assistant 跟随），连跑两次幂等；
        // 新 CHECK 放行 role='tool'，turn 索引建立。
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(
            "
            CREATE TABLE chat_sessions (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              title TEXT NOT NULL DEFAULT '新对话',
              model_name TEXT NOT NULL DEFAULT '',
              created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now')),
              updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
            );
            CREATE TABLE chat_messages (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              session_id INTEGER NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
              role TEXT NOT NULL CHECK (role IN ('user', 'assistant')),
              content TEXT NOT NULL DEFAULT '',
              created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f','now'))
            );
            CREATE INDEX idx_chat_messages_session ON chat_messages(session_id, id);
            INSERT INTO chat_sessions (id, title) VALUES (1, '旧会话');
            INSERT INTO chat_messages (id, session_id, role, content) VALUES
              (1, 1, 'user', '你好'),
              (2, 1, 'assistant', '你好！'),
              (3, 1, 'user', '再问'),
              (4, 1, 'assistant', '再答');
            ",
        )
        .unwrap();

        migrate(&conn).unwrap();
        migrate(&conn).unwrap(); // 幂等

        // 新列齐备
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(chat_messages)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<String>>>()
            .unwrap();
        for col in ["turn_id", "tool_calls", "tool_call_id", "tool_name", "tool_status"] {
            assert!(cols.iter().any(|c| c == col), "chat_messages 缺列 {col}");
        }

        // 老数据无损 + turn 回填成组
        let rows: Vec<(i64, String, Option<String>)> = conn
            .prepare("SELECT id, role, turn_id FROM chat_messages ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].2.as_deref(), Some("legacy_1"));
        assert_eq!(rows[1].2, rows[0].2, "assistant 应跟随前一条 user 的 turn");
        assert_eq!(rows[2].2.as_deref(), Some("legacy_3"));
        assert_eq!(rows[3].2, rows[2].2);

        // 新 CHECK 放行 role='tool'（老 CHECK 会拒绝）
        conn.execute(
            "INSERT INTO chat_messages (session_id, turn_id, role, content, tool_call_id, tool_name, tool_status)
             VALUES (1, 'turn_x', 'tool', '[]', 'call_1', 'list_todos', 'ok')",
            [],
        )
        .unwrap();

        // turn 索引存在（重建会连带删掉旧索引，迁移后必须补回）
        for idx in ["idx_chat_messages_session", "idx_chat_messages_turn"] {
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
                    params![idx],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "缺索引 {idx}");
        }
    }

    #[test]
    fn ai_usage_table_is_dropped_on_migrate() {
        // 构造旧版库：含 ai_usage 表（旧版 token 统计专用）及其索引，模拟老用户升级
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "
            CREATE TABLE ai_usage (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              session_id TEXT NOT NULL DEFAULT '',
              provider TEXT,
              model TEXT,
              tokens_input INTEGER NOT NULL DEFAULT 0,
              tokens_cache_read INTEGER NOT NULL DEFAULT 0,
              tokens_cache_write INTEGER NOT NULL DEFAULT 0,
              tokens_output INTEGER NOT NULL DEFAULT 0,
              tokens_reasoning INTEGER NOT NULL DEFAULT 0,
              cost REAL NOT NULL DEFAULT 0,
              time_created INTEGER NOT NULL,
              source TEXT NOT NULL DEFAULT 'remote'
            );
            CREATE INDEX idx_ai_usage_time ON ai_usage(time_created);
            INSERT INTO ai_usage (session_id, tokens_input, tokens_output, time_created)
              VALUES ('s1', 100, 200, 1);
            ",
        )
        .unwrap();

        migrate(&conn).unwrap();

        // ai_usage 表与索引被清除，核心表正常建立（其它数据不受影响）
        assert!(!table_exists(&conn, "ai_usage"));
        assert!(table_exists(&conn, "resources"));
        assert!(table_exists(&conn, "notes"));
        let idx: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_ai_usage_time'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(idx, 0);
    }
}
