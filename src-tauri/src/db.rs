use crate::body::{self, BodyStore};
use crate::session;
use rusqlite::types::{Value, ValueRef};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Result, ToSql};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// 轮转策略标识：阈值轮转（按绑定顺序 + token 阈值）
pub const STRATEGY_THRESHOLD_ROTATION: &str = "threshold_rotation";
/// 轮转策略标识：模型匹配（按请求模型匹配计划的「支持模型」，粘性当前计划）
pub const STRATEGY_MODEL_MATCH: &str = "model_match";

/// 校验策略标识是否为已知值
pub fn is_known_strategy(s: &str) -> bool {
    s == STRATEGY_THRESHOLD_ROTATION || s == STRATEGY_MODEL_MATCH
}

/// 「支持模型」列的存储格式：逗号分隔的模型名原始串（读取时 split_models 解析）
fn join_models(models: &[String]) -> String {
    models
        .iter()
        .map(|m| m.trim())
        .filter(|m| !m.is_empty())
        .collect::<Vec<_>>()
        .join(",")
}

/// 解析「支持模型」列为模型名列表（trim + 去空，保持顺序）
fn split_models(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|m| m.trim())
        .filter(|m| !m.is_empty())
        .map(|m| m.to_string())
        .collect()
}

// ---------------------------------------------------------------------------
// 数据结构
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodingPlan {
    pub id: i64,
    pub name: String,
    pub base_url: String,
    pub auth_token: String,
    pub remark: String,
    /// 支持的模型名列表（空 = 未配置，模型匹配策略下不参与匹配）
    pub models: Vec<String>,
    pub enabled: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Aggregator {
    pub id: i64,
    pub name: String,
    pub port: i64,
    pub auth_token: String,
    pub strategy: String,
    pub token_threshold: i64,
    /// 「当前计划」：模型匹配策略的粘性路由目标；阈值轮转策略的手动固定计划
    /// （NULL = 未固定，自动轮转）。serde skip：AggregatorView 以 flatten 内嵌本结构
    /// 且自带派生的 current_plan_id / manual_current_plan_id，同时序列化会产生重复 JSON 键
    #[serde(skip)]
    pub current_plan_id: Option<i64>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BindingWithPlan {
    pub binding_id: i64,
    pub position: i64,
    pub used_tokens: i64,
    pub plan: CodingPlan,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageRow {
    pub id: i64,
    pub aggregator_id: i64,
    pub plan_id: Option<i64>,
    pub method: String,
    pub path: String,
    pub status: i64,
    pub request_body: String,
    pub response_body: String,
    pub model: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub total_tokens: i64,
    pub duration_ms: i64,
    pub created_at: String,
    /// 冗余的关联名称，便于前端直接展示
    pub aggregator_name: Option<String>,
    pub plan_name: Option<String>,
    /// 归属的会话键（session 模块）；无标识为空串
    pub session_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewMessage {
    pub aggregator_id: i64,
    pub plan_id: Option<i64>,
    pub method: String,
    pub path: String,
    pub status: i64,
    pub request_body: String,
    pub response_body: String,
    pub model: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub total_tokens: i64,
    pub duration_ms: i64,
    /// 从请求体提取的会话键；为空且有前缀来源时继承来源行的键
    pub session_key: String,
    /// 首轮回合标题（仅在该会话首次出现时写入 sessions）
    pub session_title: Option<String>,
}

/// 消息列表行：不含请求/响应体两个大字段（各上限 2MB），
/// 列表/分页查询专用；完整消息经 get_message 拉取
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageSummary {
    pub id: i64,
    pub aggregator_id: i64,
    pub plan_id: Option<i64>,
    pub method: String,
    pub path: String,
    pub status: i64,
    pub model: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub total_tokens: i64,
    pub duration_ms: i64,
    pub created_at: String,
    /// 冗余的关联名称，便于前端直接展示
    pub aggregator_name: Option<String>,
    pub plan_name: Option<String>,
    /// 归属的会话键；无标识为空串
    pub session_key: String,
}

/// 会话（同一任务的一组请求）的计数与摘要：列表页只读 sessions 小表，
/// 不对 messages 做GROUP BY（body 列在记录中部，全表聚合是分钟级）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub aggregator_id: i64,
    pub session_key: String,
    /// 首轮回合的用户输入前 80 字；没取到为空串
    pub title: String,
    /// 该会话用过的模型（去重，按首次出现顺序）
    pub models: Vec<String>,
    pub first_at: String,
    pub last_at: String,
    pub first_id: i64,
    pub last_id: i64,
    pub requests: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub total_tokens: i64,
    /// 冗余的关联名称，便于前端直接展示
    pub aggregator_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageStats {
    pub total_tokens: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub requests: i64,
}

/// 小计里程：自上次手动重置以来的用量统计（started_at 为 None 表示从未重置，计入全部历史）
/// paused 为 true 时统计冻结在暂停时刻，暂停期间的用量不补计
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TripStats {
    pub started_at: Option<String>,
    pub paused: bool,
    pub stats: UsageStats,
}

/// 分组统计的一个桶（按天 / 按小时 / 按月 / 按年 / 按模型），key 为对应时间粒度或模型名
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsBucket {
    pub key: String,
    pub total_tokens: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub requests: i64,
}

// ---------------------------------------------------------------------------
// 初始化
// ---------------------------------------------------------------------------

/// 统计覆盖索引：五项 token 计数列入索引，统计查询全程不回表。
/// 背景：request_body/response_body（各上限 2MB）位于记录中部，表内读取其后的
/// 统计列必须走到溢出页链尾部，全表扫描成本正比于累计 body 字节而非行数。
/// stat_day/stat_model 纳入普通 created_at 列是覆盖判定的关键——GROUP BY/过滤
/// 表达式引用的原始列不在索引内时 planner 会判非覆盖而回表遍历溢出页链；
/// aggregator_id 打头使带聚合器过滤的查询获得「等值+日期范围+覆盖」完整前缀
/// （否则 planner 偏好 stat_agg 的等值 seek 而放弃覆盖）；表达式索引须与查询
/// 中的表达式逐字节一致才能命中。
const STAT_INDEX_DDL: &[(&str, &str)] = &[
    (
        "idx_messages_stat_agg",
        "CREATE INDEX idx_messages_stat_agg ON messages(aggregator_id, total_tokens, prompt_tokens, completion_tokens, cache_read_tokens, cache_creation_tokens)",
    ),
    (
        "idx_messages_stat_plan",
        "CREATE INDEX idx_messages_stat_plan ON messages(plan_id, total_tokens, prompt_tokens, completion_tokens, cache_read_tokens, cache_creation_tokens)",
    ),
    (
        "idx_messages_stat_time",
        "CREATE INDEX idx_messages_stat_time ON messages(created_at, total_tokens, prompt_tokens, completion_tokens, cache_read_tokens, cache_creation_tokens)",
    ),
    (
        "idx_messages_stat_day",
        "CREATE INDEX idx_messages_stat_day ON messages(aggregator_id, substr(created_at,1,10), substr(created_at,12,2), created_at, total_tokens, prompt_tokens, completion_tokens, cache_read_tokens, cache_creation_tokens)",
    ),
    (
        "idx_messages_stat_model",
        "CREATE INDEX idx_messages_stat_model ON messages(aggregator_id, model, substr(created_at,1,10), created_at, total_tokens, prompt_tokens, completion_tokens, cache_read_tokens, cache_creation_tokens)",
    ),
];

/// 「未压缩行」部分索引：只收录请求体仍为明文（TEXT，旧库写入）的行。新行一律以
/// BLOB 落库、不进本索引，日常写入零写放大。它让三件事不碰大表：
/// 是否还有待压缩行（O(1)）、待压缩行数（只数索引）、回填的游标扫描
/// （WHERE id>? AND typeof(...)='text' ORDER BY id → SEARCH 本索引）。
/// 表达式须与查询逐字节一致才能命中
const LEGACY_INDEX_DDL: &str =
    "CREATE INDEX idx_messages_legacy ON messages(id) WHERE typeof(request_body)='text'";

/// 会话归属索引（见 session 模块）：会话内请求列表（等值 + 按 id 倒序）与「未识别出
/// 会话的行数」都只扫索引项。session_key 打头使不带聚合器过滤的计数也能走索引；
/// 该列在记录尾部且旧行全为 NULL，建索引只读记录头、不读 body 溢出页
const SESSION_INDEX_DDL: &str =
    "CREATE INDEX idx_messages_session ON messages(session_key, aggregator_id)";

/// 「未归属会话」部分索引：收录 session_key 仍为 NULL（尚未回填）的行，仿
/// idx_messages_legacy——待回填行的 O(1) 判定/计数/游标扫描不碰大表。
/// 新写入的行永不写 NULL，日常写入零写放大
const NOSESSION_INDEX_DDL: &str =
    "CREATE INDEX idx_messages_nosession ON messages(id) WHERE session_key IS NULL";

/// DDL 文本空白归一化后比较（sqlite_master 保留多行原文但会剥掉 IF NOT EXISTS）
fn norm_sql(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 确保索引存在且定义与目标 DDL 一致：CREATE INDEX IF NOT EXISTS 不会更新已
/// 存在索引的定义，定义演进过（库里建过旧版形状）时须 DROP 重建
fn ensure_index(conn: &Connection, name: &str, ddl: &str) -> Result<()> {
    let have: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='index' AND name=?1",
            params![name],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(h) = have.as_deref() {
        if norm_sql(h) == norm_sql(ddl) {
            return Ok(());
        }
        conn.execute(&format!("DROP INDEX {name}"), [])?;
    }
    conn.execute(ddl, [])?;
    Ok(())
}

pub fn init_db(path: &str) -> Result<Connection> {
    let conn = Connection::open(path)?;
    init_schema(&conn)?;
    Ok(conn)
}

/// 建表/补列/建索引，作用于给定连接（init_db 与测试共用，便于预置旧库验证升级路径）
fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        PRAGMA journal_mode=WAL;
        PRAGMA foreign_keys=ON;
        -- WAL 下安全：崩溃不损坏库，最坏丢最后一次未 checkpoint 的事务
        PRAGMA synchronous=NORMAL;
        -- 64MB 页缓存（负数=KiB），加速索引扫描
        PRAGMA cache_size=-65536;
        -- GROUP BY/ORDER BY 的临时结构放内存。
        -- 注意 VACUUM 的临时库同样受它支配：整理文件前须临时改回 FILE（见 vacuum）
        PRAGMA temp_store=MEMORY;

        CREATE TABLE IF NOT EXISTS coding_plans (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            name        TEXT NOT NULL,
            base_url    TEXT NOT NULL,
            auth_token  TEXT NOT NULL,
            remark      TEXT NOT NULL DEFAULT '',
            models      TEXT NOT NULL DEFAULT '',
            enabled     INTEGER NOT NULL DEFAULT 1,
            created_at  TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS aggregators (
            id              INTEGER PRIMARY KEY AUTOINCREMENT,
            name            TEXT NOT NULL,
            port            INTEGER NOT NULL,
            auth_token      TEXT NOT NULL,
            strategy        TEXT NOT NULL DEFAULT 'threshold_rotation',
            token_threshold INTEGER NOT NULL DEFAULT 1000000,
            current_plan_id INTEGER,
            created_at      TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS aggregator_plans (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            aggregator_id INTEGER NOT NULL,
            plan_id       INTEGER NOT NULL,
            position      INTEGER NOT NULL DEFAULT 0,
            used_tokens   INTEGER NOT NULL DEFAULT 0,
            UNIQUE(aggregator_id, plan_id)
        );

        CREATE TABLE IF NOT EXISTS messages (
            id                INTEGER PRIMARY KEY AUTOINCREMENT,
            aggregator_id     INTEGER NOT NULL,
            plan_id           INTEGER,
            method            TEXT NOT NULL DEFAULT '',
            path              TEXT NOT NULL DEFAULT '',
            status            INTEGER NOT NULL DEFAULT 0,
            request_body      TEXT NOT NULL DEFAULT '',
            response_body     TEXT NOT NULL DEFAULT '',
            model             TEXT NOT NULL DEFAULT '',
            prompt_tokens     INTEGER NOT NULL DEFAULT 0,
            completion_tokens INTEGER NOT NULL DEFAULT 0,
            cache_read_tokens     INTEGER NOT NULL DEFAULT 0,
            cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
            total_tokens      INTEGER NOT NULL DEFAULT 0,
            duration_ms       INTEGER NOT NULL DEFAULT 0,
            created_at        TEXT NOT NULL,
            -- 前缀增量（见 body 模块）：请求体前缀取自 req_ref_id 行的请求体，
            -- 本行 request_body 只存其后 req_prefix_len 字节起始的后缀；NULL = 整条。
            -- request_body/response_body 列声明仍为 TEXT：编码后的 BLOB 原样存储，
            -- 读取按存储类区分（TEXT = 旧库明文）
            req_ref_id        INTEGER,
            req_prefix_len    INTEGER,
            -- 会话键（见 session 模块）：NULL = 尚未回填；'' = 无标识；否则为 session_id。
            -- 列在表尾：MSG_COLS 按位置取列，旧库经 ALTER 补列后的物理顺序与此一致
            session_key       TEXT
        );

        CREATE INDEX IF NOT EXISTS idx_messages_agg   ON messages(aggregator_id, id DESC);
        -- 旧索引 idx_messages_plan/date/created 的前缀已被统计覆盖索引取代
        -- （缺统计列，保留只会增加写放大）
        DROP INDEX IF EXISTS idx_messages_plan;
        DROP INDEX IF EXISTS idx_messages_date;
        DROP INDEX IF EXISTS idx_messages_created;
        CREATE INDEX IF NOT EXISTS idx_agg_plans_agg  ON aggregator_plans(aggregator_id);

        -- 会话计数器（按 aggregator_id + session_key 一行）：请求数与 token 在落库/
        -- 回填时累加，标题与模型集只增不改。消息被清空时同范围的会话行一并删除
        CREATE TABLE IF NOT EXISTS sessions (
            aggregator_id      INTEGER NOT NULL,
            session_key        TEXT NOT NULL,
            title              TEXT NOT NULL DEFAULT '',
            models             TEXT NOT NULL DEFAULT '',
            first_at           TEXT NOT NULL,
            last_at            TEXT NOT NULL,
            first_id           INTEGER NOT NULL,
            last_id            INTEGER NOT NULL,
            requests           INTEGER NOT NULL DEFAULT 0,
            prompt_tokens      INTEGER NOT NULL DEFAULT 0,
            completion_tokens  INTEGER NOT NULL DEFAULT 0,
            cache_read_tokens  INTEGER NOT NULL DEFAULT 0,
            cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
            total_tokens       INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (aggregator_id, session_key)
        );

        CREATE TABLE IF NOT EXISTS settings (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        ",
    )?;
    // 先补列后建索引：统计覆盖索引引用 cache_read/cache_creation/model 等迁移列，
    // 旧库若先 ensure_index 会因 no such column 直接失败——安装包在装过旧版的机器上
    // 打开即闪退的根因（残留旧 schema 的 cpm.db）
    migrate(conn)?;
    // 统计覆盖索引：定义演进时自动 DROP 重建（见 STAT_INDEX_DDL 注释）
    for (name, ddl) in STAT_INDEX_DDL {
        ensure_index(conn, name, ddl)?;
    }
    // 未压缩行部分索引（旧库首启在此建立：只读各行的记录头，不读 body 溢出页）
    ensure_index(conn, "idx_messages_legacy", LEGACY_INDEX_DDL)?;
    // 会话归属索引：旧库首启建立时 session_key 全为 NULL，同样只读记录头
    ensure_index(conn, "idx_messages_session", SESSION_INDEX_DDL)?;
    ensure_index(conn, "idx_messages_nosession", NOSESSION_INDEX_DDL)?;
    Ok(())
}

/// 旧库增量迁移：缺列则补（messages 的 model/缓存 token、引用列与会话键、
/// coding_plans 的 models、aggregators 的 current_plan_id）
fn migrate(conn: &Connection) -> Result<()> {
    let mut has: Vec<String> = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT name FROM pragma_table_info('messages')")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for r in rows {
            has.push(r?);
        }
    }
    if !has.iter().any(|c| c == "model") {
        conn.execute(
            "ALTER TABLE messages ADD COLUMN model TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    if !has.iter().any(|c| c == "cache_read_tokens") {
        conn.execute(
            "ALTER TABLE messages ADD COLUMN cache_read_tokens INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    if !has.iter().any(|c| c == "cache_creation_tokens") {
        conn.execute(
            "ALTER TABLE messages ADD COLUMN cache_creation_tokens INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    ensure_column(conn, "messages", "req_ref_id", "INTEGER")?;
    ensure_column(conn, "messages", "req_prefix_len", "INTEGER")?;
    // 可空：NULL 表示尚未回填（旧库全部如此），回填任务据此挑行
    ensure_column(conn, "messages", "session_key", "TEXT")?;
    ensure_column(conn, "coding_plans", "models", "TEXT NOT NULL DEFAULT ''")?;
    ensure_column(conn, "aggregators", "current_plan_id", "INTEGER")?;
    Ok(())
}

/// 表缺指定列则补（带类型与默认值的 ADD COLUMN 片段）。
/// 表本身不存在时跳过（由 init_db 的 CREATE TABLE IF NOT EXISTS 负责）。
fn ensure_column(conn: &Connection, table: &str, column: &str, ddl: &str) -> Result<()> {
    let table_exists = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
            params![table],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !table_exists {
        return Ok(());
    }
    let sql = format!("SELECT name FROM pragma_table_info('{table}') WHERE name=?1");
    let present = conn
        .query_row(&sql, params![column], |_| Ok(()))
        .optional()?
        .is_some();
    if !present {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {ddl}"),
            [],
        )?;
    }
    Ok(())
}

pub fn now_str() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

// ---------------------------------------------------------------------------
// Coding Plan
// ---------------------------------------------------------------------------

const PLAN_COLS: &str = "id, name, base_url, auth_token, remark, models, enabled, created_at";

fn row_to_plan(row: &rusqlite::Row) -> Result<CodingPlan> {
    Ok(CodingPlan {
        id: row.get(0)?,
        name: row.get(1)?,
        base_url: row.get(2)?,
        auth_token: row.get(3)?,
        remark: row.get(4)?,
        models: split_models(&row.get::<_, String>(5)?),
        enabled: row.get::<_, i64>(6)? != 0,
        created_at: row.get(7)?,
    })
}

pub fn list_plans(conn: &Connection) -> Result<Vec<CodingPlan>> {
    let sql = format!("SELECT {PLAN_COLS} FROM coding_plans ORDER BY id");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], row_to_plan)?;
    rows.collect()
}

pub fn get_plan(conn: &Connection, id: i64) -> Result<Option<CodingPlan>> {
    let sql = format!("SELECT {PLAN_COLS} FROM coding_plans WHERE id=?1");
    conn.query_row(&sql, params![id], row_to_plan).optional()
}

pub fn create_plan(
    conn: &Connection,
    name: &str,
    base_url: &str,
    auth_token: &str,
    remark: &str,
    models: &[String],
) -> Result<CodingPlan> {
    let created = now_str();
    let models_raw = join_models(models);
    conn.execute(
        "INSERT INTO coding_plans (name, base_url, auth_token, remark, models, enabled, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
        params![name, base_url, auth_token, remark, models_raw, created],
    )?;
    let id = conn.last_insert_rowid();
    Ok(CodingPlan {
        id,
        name: name.to_string(),
        base_url: base_url.to_string(),
        auth_token: auth_token.to_string(),
        remark: remark.to_string(),
        models: split_models(&models_raw),
        enabled: true,
        created_at: created,
    })
}

/// 导入用：与 create_plan 相同，但保留 enabled 状态（create_plan 固定 enabled=1）
pub fn create_plan_full(
    conn: &Connection,
    name: &str,
    base_url: &str,
    auth_token: &str,
    remark: &str,
    models: &[String],
    enabled: bool,
) -> Result<CodingPlan> {
    let created = now_str();
    let models_raw = join_models(models);
    conn.execute(
        "INSERT INTO coding_plans (name, base_url, auth_token, remark, models, enabled, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![name, base_url, auth_token, remark, models_raw, enabled as i64, created],
    )?;
    let id = conn.last_insert_rowid();
    Ok(CodingPlan {
        id,
        name: name.to_string(),
        base_url: base_url.to_string(),
        auth_token: auth_token.to_string(),
        remark: remark.to_string(),
        models: split_models(&models_raw),
        enabled,
        created_at: created,
    })
}

pub fn update_plan(
    conn: &Connection,
    id: i64,
    name: &str,
    base_url: &str,
    auth_token: &str,
    remark: &str,
    enabled: bool,
    models: &[String],
) -> Result<Option<CodingPlan>> {
    let n = conn.execute(
        "UPDATE coding_plans SET name=?2, base_url=?3, auth_token=?4, remark=?5, models=?6, enabled=?7 WHERE id=?1",
        params![id, name, base_url, auth_token, remark, join_models(models), enabled as i64],
    )?;
    if n == 0 {
        return Ok(None);
    }
    get_plan(conn, id)
}

/// 删除计划，并级联解除其在所有聚合器下的绑定
pub fn delete_plan(conn: &Connection, id: i64) -> Result<usize> {
    conn.execute("DELETE FROM aggregator_plans WHERE plan_id=?1", params![id])?;
    let n = conn.execute("DELETE FROM coding_plans WHERE id=?1", params![id])?;
    Ok(n)
}

// ---------------------------------------------------------------------------
// Aggregator
// ---------------------------------------------------------------------------

const AGG_COLS: &str =
    "id, name, port, auth_token, strategy, token_threshold, current_plan_id, created_at";

fn row_to_agg(row: &rusqlite::Row) -> Result<Aggregator> {
    Ok(Aggregator {
        id: row.get(0)?,
        name: row.get(1)?,
        port: row.get(2)?,
        auth_token: row.get(3)?,
        strategy: row.get(4)?,
        token_threshold: row.get(5)?,
        current_plan_id: row.get(6)?,
        created_at: row.get(7)?,
    })
}

pub fn list_aggregators(conn: &Connection) -> Result<Vec<Aggregator>> {
    let sql = format!("SELECT {AGG_COLS} FROM aggregators ORDER BY id");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], row_to_agg)?;
    rows.collect()
}

pub fn get_aggregator(conn: &Connection, id: i64) -> Result<Option<Aggregator>> {
    let sql = format!("SELECT {AGG_COLS} FROM aggregators WHERE id=?1");
    conn.query_row(&sql, params![id], row_to_agg).optional()
}

pub fn create_aggregator(
    conn: &Connection,
    name: &str,
    port: i64,
    auth_token: &str,
    token_threshold: i64,
    strategy: &str,
) -> Result<Aggregator> {
    let created = now_str();
    conn.execute(
        "INSERT INTO aggregators (name, port, auth_token, strategy, token_threshold, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![name, port, auth_token, strategy, token_threshold, created],
    )?;
    let id = conn.last_insert_rowid();
    Ok(Aggregator {
        id,
        name: name.to_string(),
        port,
        auth_token: auth_token.to_string(),
        strategy: strategy.to_string(),
        token_threshold,
        current_plan_id: None,
        created_at: created,
    })
}

pub fn update_aggregator(
    conn: &Connection,
    id: i64,
    name: &str,
    port: i64,
    token_threshold: i64,
    strategy: &str,
) -> Result<Option<Aggregator>> {
    let n = conn.execute(
        "UPDATE aggregators SET name=?2, port=?3, token_threshold=?4, strategy=?5 WHERE id=?1",
        params![id, name, port, token_threshold, strategy],
    )?;
    if n == 0 {
        return Ok(None);
    }
    get_aggregator(conn, id)
}

/// 设置「当前计划」（模型匹配=粘性路由目标；阈值轮转=手动固定，失效后由策略自动清除）。
/// 返回 false 表示聚合器不存在；plan 是否有效由调用方校验。
pub fn set_current_plan(conn: &Connection, id: i64, plan_id: i64) -> Result<bool> {
    let n = conn.execute(
        "UPDATE aggregators SET current_plan_id=?2 WHERE id=?1",
        params![id, plan_id],
    )?;
    Ok(n > 0)
}

/// 清除「当前计划」指定（阈值轮转恢复自动轮转；模型匹配回退首个启用绑定并固化）
pub fn clear_current_plan(conn: &Connection, id: i64) -> Result<bool> {
    let n = conn.execute(
        "UPDATE aggregators SET current_plan_id=NULL WHERE id=?1",
        params![id],
    )?;
    Ok(n > 0)
}

pub fn delete_aggregator(conn: &Connection, id: i64) -> Result<usize> {
    conn.execute(
        "DELETE FROM aggregator_plans WHERE aggregator_id=?1",
        params![id],
    )?;
    let n = conn.execute("DELETE FROM aggregators WHERE id=?1", params![id])?;
    Ok(n)
}

/// 导入（替换模式）用：清空全部配置表（绑定 → 聚合器 → 计划）。
/// messages 与 settings 不受影响（历史记录与小计里程语义独立于配置）
pub fn clear_config(conn: &Connection) -> Result<()> {
    conn.execute("DELETE FROM aggregator_plans", [])?;
    conn.execute("DELETE FROM aggregators", [])?;
    conn.execute("DELETE FROM coding_plans", [])?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 聚合器 <-> 计划 绑定
// ---------------------------------------------------------------------------

pub fn list_bindings(conn: &Connection, aggregator_id: i64) -> Result<Vec<BindingWithPlan>> {
    let mut stmt = conn.prepare(
        "SELECT ap.id, ap.position, ap.used_tokens,
                p.id, p.name, p.base_url, p.auth_token, p.remark, p.models, p.enabled, p.created_at
         FROM aggregator_plans ap
         JOIN coding_plans p ON p.id = ap.plan_id
         WHERE ap.aggregator_id=?1
         ORDER BY ap.position, ap.id",
    )?;
    let rows = stmt.query_map(params![aggregator_id], |row| {
        Ok(BindingWithPlan {
            binding_id: row.get(0)?,
            position: row.get(1)?,
            used_tokens: row.get(2)?,
            plan: CodingPlan {
                id: row.get(3)?,
                name: row.get(4)?,
                base_url: row.get(5)?,
                auth_token: row.get(6)?,
                remark: row.get(7)?,
                models: split_models(&row.get::<_, String>(8)?),
                enabled: row.get::<_, i64>(9)? != 0,
                created_at: row.get(10)?,
            },
        })
    })?;
    rows.collect()
}

/// 重设聚合器绑定的计划（按传入顺序决定轮转次序），已存在的绑定保留 used_tokens
pub fn set_aggregator_plans(conn: &Connection, aggregator_id: i64, plan_ids: &[i64]) -> Result<()> {
    // 先取当前 used_tokens 映射
    let mut old_usage = std::collections::HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT plan_id, used_tokens FROM aggregator_plans WHERE aggregator_id=?1")?;
        let rows = stmt.query_map(params![aggregator_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        for r in rows {
            let (pid, used) = r?;
            old_usage.insert(pid, used);
        }
    }

    conn.execute(
        "DELETE FROM aggregator_plans WHERE aggregator_id=?1",
        params![aggregator_id],
    )?;
    for (idx, pid) in plan_ids.iter().enumerate() {
        let used = old_usage.get(pid).copied().unwrap_or(0);
        conn.execute(
            "INSERT INTO aggregator_plans (aggregator_id, plan_id, position, used_tokens)
             VALUES (?1, ?2, ?3, ?4)",
            params![aggregator_id, pid, idx as i64, used],
        )?;
    }
    Ok(())
}

/// 累加绑定用量，返回影响行数（0 表示绑定已不存在，如转发途中被重新绑定）
pub fn add_binding_usage(conn: &Connection, binding_id: i64, tokens: i64) -> Result<usize> {
    conn.execute(
        "UPDATE aggregator_plans SET used_tokens = used_tokens + ?2 WHERE id=?1",
        params![binding_id, tokens],
    )
}

/// 将聚合器下所有绑定的已用 token 清零
pub fn reset_binding_usage(conn: &Connection, aggregator_id: i64) -> Result<usize> {
    conn.execute(
        "UPDATE aggregator_plans SET used_tokens=0 WHERE aggregator_id=?1",
        params![aggregator_id],
    )
}

// ---------------------------------------------------------------------------
// 统计
// ---------------------------------------------------------------------------

const STATS_SELECT: &str = "SELECT COALESCE(SUM(total_tokens),0), COALESCE(SUM(prompt_tokens),0),
        COALESCE(SUM(completion_tokens),0), COALESCE(SUM(cache_read_tokens),0),
        COALESCE(SUM(cache_creation_tokens),0), COUNT(*)
 FROM messages";

fn row_to_usage(row: &rusqlite::Row) -> Result<UsageStats> {
    Ok(UsageStats {
        total_tokens: row.get(0)?,
        prompt_tokens: row.get(1)?,
        completion_tokens: row.get(2)?,
        cache_read_tokens: row.get(3)?,
        cache_creation_tokens: row.get(4)?,
        requests: row.get(5)?,
    })
}

fn stats_query(
    conn: &Connection,
    where_clause: &str,
    param: Option<&dyn ToSql>,
) -> Result<UsageStats> {
    let sql = format!("{STATS_SELECT} {where_clause}");
    match param {
        Some(v) => conn.query_row(&sql, params![v], row_to_usage),
        None => conn.query_row(&sql, [], row_to_usage),
    }
}

pub fn aggregator_stats(conn: &Connection, aggregator_id: i64) -> Result<UsageStats> {
    stats_query(conn, "WHERE aggregator_id=?1", Some(&aggregator_id))
}

pub fn plan_stats(conn: &Connection, plan_id: i64) -> Result<UsageStats> {
    stats_query(conn, "WHERE plan_id=?1", Some(&plan_id))
}

pub fn global_stats(conn: &Connection) -> Result<UsageStats> {
    stats_query(conn, "", None)
}

// ---------------------------------------------------------------------------
// 小计里程（trip meter）
// ---------------------------------------------------------------------------

/// settings 表中记录小计起点时间的键，值为 created_at 同格式的本地时间串
pub const SETTING_TRIP_STARTED_AT: &str = "trip_started_at";
/// 暂停时刻（键存在即处于暂停中，统计冻结在该时刻之前）
pub const SETTING_TRIP_PAUSED_AT: &str = "trip_paused_at";
/// 已闭合暂停区间的 JSON 数组 [[start, end], ...]，半开区间语义
pub const SETTING_TRIP_PAUSES: &str = "trip_pauses";

pub fn get_setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT value FROM settings WHERE key=?1",
        params![key],
        |row| row.get(0),
    )
    .optional()
}

pub fn set_setting(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn delete_setting(conn: &Connection, key: &str) -> Result<()> {
    conn.execute("DELETE FROM settings WHERE key=?1", params![key])?;
    Ok(())
}

/// 已闭合的暂停区间列表（JSON 损坏时按无区间处理，避免统计整体崩掉）
fn get_trip_pauses(conn: &Connection) -> Result<Vec<(String, String)>> {
    Ok(match get_setting(conn, SETTING_TRIP_PAUSES)? {
        Some(s) => serde_json::from_str(&s).unwrap_or_default(),
        None => Vec::new(),
    })
}

/// 小计统计：从未重置（起点为 NULL）时计入全部历史；暂停区间的用量不计入；
/// 暂停中冻结在暂停时刻（暂停期间的用量即使恢复后也不补计）
pub fn trip_stats(conn: &Connection) -> Result<TripStats> {
    let started_at = get_setting(conn, SETTING_TRIP_STARTED_AT)?;
    let paused_at = get_setting(conn, SETTING_TRIP_PAUSED_AT)?;
    let pauses = get_trip_pauses(conn)?;

    let mut conds: Vec<String> = Vec::new();
    let mut values: Vec<String> = Vec::new();
    if let Some(since) = &started_at {
        values.push(since.clone());
        conds.push(format!("created_at>=?{}", values.len()));
    }
    for (start, end) in &pauses {
        // 半开区间 [start, end)：暂停瞬间的消息不计，恢复瞬间的计
        values.push(start.clone());
        values.push(end.clone());
        conds.push(format!(
            "(created_at<?{} OR created_at>=?{})",
            values.len() - 1,
            values.len()
        ));
    }
    if let Some(pa) = &paused_at {
        values.push(pa.clone());
        conds.push(format!("created_at<?{}", values.len()));
    }
    let where_clause = if conds.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conds.join(" AND "))
    };
    let stats = conn.query_row(
        &format!("{STATS_SELECT} {where_clause}"),
        rusqlite::params_from_iter(values.iter()),
        row_to_usage,
    )?;
    Ok(TripStats {
        started_at,
        paused: paused_at.is_some(),
        stats,
    })
}

/// 暂停/继续小计：暂停时记暂停时刻；继续时把 [paused_at, now) 并入闭合区间
pub fn toggle_trip_pause(conn: &Connection) -> Result<TripStats> {
    match get_setting(conn, SETTING_TRIP_PAUSED_AT)? {
        None => set_setting(conn, SETTING_TRIP_PAUSED_AT, &now_str())?,
        Some(paused_at) => {
            let mut pauses = get_trip_pauses(conn)?;
            pauses.push((paused_at, now_str()));
            let json = serde_json::to_string(&pauses)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            set_setting(conn, SETTING_TRIP_PAUSES, &json)?;
            delete_setting(conn, SETTING_TRIP_PAUSED_AT)?;
        }
    }
    trip_stats(conn)
}

/// 重置小计：起点改为当前时间并清除暂停状态（不改任何消息数据，累计统计不受影响）
pub fn reset_trip(conn: &Connection) -> Result<TripStats> {
    set_setting(conn, SETTING_TRIP_STARTED_AT, &now_str())?;
    delete_setting(conn, SETTING_TRIP_PAUSED_AT)?;
    delete_setting(conn, SETTING_TRIP_PAUSES)?;
    trip_stats(conn)
}

// ---------------------------------------------------------------------------
// 分组统计（按天 / 按小时 / 按模型）
// ---------------------------------------------------------------------------

fn row_to_bucket(row: &rusqlite::Row) -> Result<StatsBucket> {
    Ok(StatsBucket {
        key: row.get(0)?,
        total_tokens: row.get(1)?,
        prompt_tokens: row.get(2)?,
        completion_tokens: row.get(3)?,
        cache_read_tokens: row.get(4)?,
        cache_creation_tokens: row.get(5)?,
        requests: row.get(6)?,
    })
}

/// 通用分组统计：key_sql 为分组表达式（天/小时/月/年/模型），可选聚合器过滤。
/// ordering 为 ORDER BY 表达式（小时/模型分组与 key 顺序不同）。
/// 过滤值一律走参数绑定，占位符序号由调用方在 where_clause 中与 params 一一对应。
fn bucket_query(
    conn: &Connection,
    key_sql: &str,
    where_clause: &str,
    ordering: &str,
    bind: &[&dyn ToSql],
) -> Result<Vec<StatsBucket>> {
    let sql = format!(
        "SELECT {key_sql} AS k, COALESCE(SUM(total_tokens),0), COALESCE(SUM(prompt_tokens),0), \
         COALESCE(SUM(completion_tokens),0), COALESCE(SUM(cache_read_tokens),0), \
         COALESCE(SUM(cache_creation_tokens),0), COUNT(*) \
         FROM messages {where_clause} GROUP BY k ORDER BY {ordering}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(bind, row_to_bucket)?
        .collect::<Result<Vec<_>>>()?;
    Ok(rows)
}

/// 按天统计：最近 days 天（含今天），created_at 为本地时间 "YYYY-MM-DD HH:MM:SS"
pub fn stats_daily(
    conn: &Connection,
    aggregator_id: Option<i64>,
    days: i64,
) -> Result<Vec<StatsBucket>> {
    let cutoff = (chrono::Local::now() - chrono::Duration::days(days - 1))
        .format("%Y-%m-%d")
        .to_string();
    let (where_clause, bind): (&str, Vec<&dyn ToSql>) = match aggregator_id.as_ref() {
        Some(id) => (
            "WHERE aggregator_id=?1 AND substr(created_at,1,10)>=?2",
            vec![id, &cutoff],
        ),
        None => ("WHERE substr(created_at,1,10)>=?1", vec![&cutoff]),
    };
    bucket_query(conn, "substr(created_at,1,10)", where_clause, "k", &bind)
}

/// 最近 N 个月（含当月）的起始日期。先归一到月初，避免月末减月落到不存在的日期。
fn monthly_cutoff(today: chrono::NaiveDate, months: i64) -> chrono::NaiveDate {
    use chrono::Datelike;

    let offset = (months.clamp(1, 120) - 1) as u32;
    today
        .with_day(1)
        .and_then(|first| first.checked_sub_months(chrono::Months::new(offset)))
        .expect("每月 1 日有效，月份偏移已限制在 0..119")
}

/// 按月统计：最近 months 个月（含当月），key 为 "YYYY-MM"
pub fn stats_monthly(
    conn: &Connection,
    aggregator_id: Option<i64>,
    months: i64,
) -> Result<Vec<StatsBucket>> {
    let cutoff = monthly_cutoff(chrono::Local::now().date_naive(), months);
    let cutoff_day = cutoff.format("%Y-%m-%d").to_string();
    let cutoff_time = format!("{cutoff_day} 00:00:00");
    // 指定聚合器时沿用 stat_day 的日期表达式以获得「等值+范围」；全部聚合器时
    // 直接用 created_at 下界走 stat_time 范围扫描，避免为月份分组扫描全部历史。
    let (where_clause, bind): (&str, Vec<&dyn ToSql>) = match aggregator_id.as_ref() {
        Some(id) => (
            "WHERE aggregator_id=?1 AND substr(created_at,1,10)>=?2",
            vec![id, &cutoff_day],
        ),
        None => ("WHERE created_at>=?1", vec![&cutoff_time]),
    };
    bucket_query(conn, "substr(created_at,1,7)", where_clause, "k", &bind)
}

/// 按年统计：全部历史年份，key 为 "YYYY"
pub fn stats_yearly(conn: &Connection, aggregator_id: Option<i64>) -> Result<Vec<StatsBucket>> {
    let (where_clause, bind): (&str, Vec<&dyn ToSql>) = match aggregator_id.as_ref() {
        Some(id) => ("WHERE aggregator_id=?1", vec![id]),
        None => ("", vec![]),
    };
    bucket_query(conn, "substr(created_at,1,4)", where_clause, "k", &bind)
}

/// 按小时统计：指定日期（"YYYY-MM-DD"）内 0-23 点各小时用量
pub fn stats_hourly(
    conn: &Connection,
    aggregator_id: Option<i64>,
    date: &str,
) -> Result<Vec<StatsBucket>> {
    let (where_clause, bind): (&str, Vec<&dyn ToSql>) = match aggregator_id.as_ref() {
        Some(id) => (
            "WHERE aggregator_id=?1 AND substr(created_at,1,10)=?2",
            vec![id, &date],
        ),
        None => ("WHERE substr(created_at,1,10)=?1", vec![&date]),
    };
    bucket_query(
        conn,
        "substr(created_at,12,2)",
        where_clause,
        "CAST(k AS INTEGER)",
        &bind,
    )
}

/// 按模型统计：按总 token 倒序；days 为 Some 时仅统计近 days 天（含今天）
pub fn stats_by_model(
    conn: &Connection,
    aggregator_id: Option<i64>,
    days: Option<i64>,
) -> Result<Vec<StatsBucket>> {
    let cutoff = days.map(|d| {
        (chrono::Local::now() - chrono::Duration::days(d - 1))
            .format("%Y-%m-%d")
            .to_string()
    });

    let mut where_parts: Vec<String> = Vec::new();
    let mut bind: Vec<&dyn ToSql> = Vec::new();
    if let Some(id) = aggregator_id.as_ref() {
        bind.push(id);
        where_parts.push(format!("aggregator_id=?{}", bind.len()));
    }
    if let Some(c) = cutoff.as_ref() {
        bind.push(c);
        where_parts.push(format!("substr(created_at,1,10)>=?{}", bind.len()));
    }
    let where_clause = if where_parts.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_parts.join(" AND "))
    };
    bucket_query(
        conn,
        "model",
        &where_clause,
        "COALESCE(SUM(total_tokens),0) DESC, k",
        &bind,
    )
}

// ---------------------------------------------------------------------------
// 消息
// ---------------------------------------------------------------------------

/// get_message 的列集。两个 body 列排在统计列之前，引用两列与会话键追加在末尾
/// （旧库经 ALTER 补列后的物理顺序与此一致）
const MSG_COLS: &str = "m.id, m.aggregator_id, m.plan_id, m.method, m.path, m.status, \
                        m.request_body, m.response_body, m.model, m.prompt_tokens, \
                        m.completion_tokens, m.cache_read_tokens, m.cache_creation_tokens, \
                        m.total_tokens, m.duration_ms, m.created_at, \
                        a.name, p.name, m.req_ref_id, m.req_prefix_len, m.session_key";

/// 落库的 body 列：原始字节 + 存储类是否为 BLOB（已编码；TEXT 为旧库明文）
#[derive(Debug, Clone)]
struct StoredBody {
    bytes: Vec<u8>,
    encoded: bool,
}

impl StoredBody {
    /// 取一行的第 idx 列。body 列只能这样按原始字节读：`row.get::<_, String>`
    /// 遇到 BLOB 会报 InvalidColumnType
    fn from_row(row: &rusqlite::Row, idx: usize) -> Result<Self> {
        let (bytes, encoded) = match row.get_ref(idx)? {
            ValueRef::Text(b) => (b.to_vec(), false),
            ValueRef::Blob(b) => (b.to_vec(), true),
            // 两列均为 NOT NULL；万一出现 NULL/数值按空体处理，不让整条详情失败
            _ => (Vec::new(), false),
        };
        Ok(Self { bytes, encoded })
    }

    /// 解码为落库前的字节：编码过的走 body::decode，明文原样返回
    fn decode(&self) -> std::result::Result<Vec<u8>, String> {
        if self.encoded {
            body::decode(&self.bytes)
        } else {
            Ok(self.bytes.clone())
        }
    }

    /// 解码为落库前的文本；数据损坏时正文位置给出中文标记
    fn to_text(&self) -> String {
        match self.decode() {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) => format!("…[{e}]\n"),
        }
    }
}

/// get_message 的原始行：两个 body 保持落库形态，由 to_message_row 解码
struct RawMessage {
    id: i64,
    aggregator_id: i64,
    plan_id: Option<i64>,
    method: String,
    path: String,
    status: i64,
    request_body: StoredBody,
    response_body: StoredBody,
    model: String,
    prompt_tokens: i64,
    completion_tokens: i64,
    cache_read_tokens: i64,
    cache_creation_tokens: i64,
    total_tokens: i64,
    duration_ms: i64,
    created_at: String,
    aggregator_name: Option<String>,
    plan_name: Option<String>,
    req_ref_id: Option<i64>,
    req_prefix_len: Option<i64>,
    /// 未回填的旧行为 NULL，读出按空串（无标识）处理
    session_key: String,
}

fn row_to_raw(row: &rusqlite::Row) -> Result<RawMessage> {
    Ok(RawMessage {
        id: row.get(0)?,
        aggregator_id: row.get(1)?,
        plan_id: row.get(2)?,
        method: row.get(3)?,
        path: row.get(4)?,
        status: row.get(5)?,
        request_body: StoredBody::from_row(row, 6)?,
        response_body: StoredBody::from_row(row, 7)?,
        model: row.get(8)?,
        prompt_tokens: row.get(9)?,
        completion_tokens: row.get(10)?,
        cache_read_tokens: row.get(11)?,
        cache_creation_tokens: row.get(12)?,
        total_tokens: row.get(13)?,
        duration_ms: row.get(14)?,
        created_at: row.get(15)?,
        aggregator_name: row.get(16)?,
        plan_name: row.get(17)?,
        req_ref_id: row.get(18)?,
        req_prefix_len: row.get(19)?,
        session_key: row.get::<_, Option<String>>(20)?.unwrap_or_default(),
    })
}

/// 引用链回溯的跳数上限：正常数据链深不超过 body::MAX_DEPTH，超限说明库被异常改动
/// （成环等），到顶即按引用断裂处理
const MAX_REF_HOPS: usize = 256;

/// 按主键取来源行的请求体落库形态及其引用信息（引用链回溯用）。
/// 只读到 request_body 为止的溢出页，不碰其后的 response_body
fn fetch_request(conn: &Connection, id: i64) -> Result<Option<(StoredBody, Option<i64>, Option<i64>)>> {
    conn.query_row(
        "SELECT request_body, req_ref_id, req_prefix_len FROM messages WHERE id=?1",
        params![id],
        |row| {
            Ok((
                StoredBody::from_row(row, 0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        },
    )
    .optional()
}

/// 还原一条消息的完整请求体。
///
/// 增量行的 request_body 只是相对来源行（req_ref_id）请求体前 req_prefix_len 字节的
/// 新增后缀：自本行向根回溯，逐层收集 (来源行, 前缀长度, 本层后缀)，再自根向叶
/// 「截到前缀长度 + 接后缀」拼接。引用断裂（来源行已不在、数据损坏、长度对不上、
/// 链过长）时不报错：正文以中文标记开头，其后是仍可还原的后缀部分
fn resolve_request(
    conn: &Connection,
    req: &StoredBody,
    ref_id: Option<i64>,
    prefix_len: Option<i64>,
) -> Result<String> {
    // levels[0] 为本行所在层，依次向上；每项 (来源行 id, 前缀长度, 本层自有后缀)
    let mut levels: Vec<(i64, usize, Vec<u8>)> = Vec::new();
    let mut cur = req.decode();
    let mut cur_ref = (ref_id, prefix_len);
    // 断裂说明（None = 链完整）
    let mut note: Option<String> = None;
    // 根行（整条存储）的完整请求体
    let mut root: Option<Vec<u8>> = None;
    while root.is_none() {
        let own = match std::mem::replace(&mut cur, Ok(Vec::new())) {
            Ok(b) => b,
            Err(e) => {
                note = Some(format!("…[{e}]\n"));
                break;
            }
        };
        match cur_ref {
            (None, _) => root = Some(own),
            (Some(pid), plen) => {
                let plen = plen.unwrap_or(0).max(0) as usize;
                levels.push((pid, plen, own));
                if levels.len() > MAX_REF_HOPS {
                    note = Some(format!(
                        "…[引用链过长（超过 {MAX_REF_HOPS} 层），前 {plen} 字节不可用]\n"
                    ));
                    break;
                }
                match fetch_request(conn, pid)? {
                    Some((body, r, p)) => {
                        cur = body.decode();
                        cur_ref = (r, p);
                    }
                    None => {
                        note = Some(format!(
                            "…[引用的请求体 #{pid} 已不存在，前 {plen} 字节无法恢复]\n"
                        ));
                        break;
                    }
                }
            }
        }
    }

    // 自根向叶拼接；断裂时 acc 从空开始，能还原多少后缀就给多少
    let mut acc = root.unwrap_or_default();
    for &(pid, plen, ref suffix) in levels.iter().rev() {
        if note.is_none() && plen > acc.len() {
            note = Some(format!(
                "…[引用的请求体 #{pid} 比记录的前缀长度短，前 {plen} 字节不完整]\n"
            ));
        }
        acc.truncate(plen.min(acc.len()));
        acc.extend_from_slice(suffix);
    }
    let mut out = String::new();
    if let Some(n) = note {
        out.push_str(&n);
    }
    out.push_str(&String::from_utf8_lossy(&acc));
    Ok(out)
}

/// 按主键还原一行的完整请求体（沿引用链回溯 + 逐层解压，开销与引用深度成正比）。
/// 行不存在 → None。只解请求体，不碰响应体
fn resolve_request_by_id(conn: &Connection, id: i64) -> Result<Option<String>> {
    match fetch_request(conn, id)? {
        Some((body, r, p)) => resolve_request(conn, &body, r, p).map(Some),
        None => Ok(None),
    }
}

fn to_message_row(conn: &Connection, raw: RawMessage) -> Result<MessageRow> {
    let RawMessage {
        id,
        aggregator_id,
        plan_id,
        method,
        path,
        status,
        request_body,
        response_body,
        model,
        prompt_tokens,
        completion_tokens,
        cache_read_tokens,
        cache_creation_tokens,
        total_tokens,
        duration_ms,
        created_at,
        aggregator_name,
        plan_name,
        req_ref_id,
        req_prefix_len,
        session_key,
    } = raw;
    Ok(MessageRow {
        id,
        aggregator_id,
        plan_id,
        method,
        path,
        status,
        request_body: resolve_request(conn, &request_body, req_ref_id, req_prefix_len)?,
        response_body: response_body.to_text(),
        model,
        prompt_tokens,
        completion_tokens,
        cache_read_tokens,
        cache_creation_tokens,
        total_tokens,
        duration_ms,
        created_at,
        aggregator_name,
        plan_name,
        session_key,
    })
}

/// 列表查询的列集：不含 request_body/response_body（各上限 2MB，
/// 列表页不展示，搬运它们只会白白撑大 IPC 负载）
const MSG_SUMMARY_COLS: &str = "m.id, m.aggregator_id, m.plan_id, m.method, m.path, m.status, \
                                m.model, m.prompt_tokens, m.completion_tokens, \
                                m.cache_read_tokens, m.cache_creation_tokens, m.total_tokens, \
                                m.duration_ms, m.created_at, a.name, p.name, m.session_key";

fn row_to_summary(row: &rusqlite::Row) -> Result<MessageSummary> {
    Ok(MessageSummary {
        id: row.get(0)?,
        aggregator_id: row.get(1)?,
        plan_id: row.get(2)?,
        method: row.get(3)?,
        path: row.get(4)?,
        status: row.get(5)?,
        model: row.get(6)?,
        prompt_tokens: row.get(7)?,
        completion_tokens: row.get(8)?,
        cache_read_tokens: row.get(9)?,
        cache_creation_tokens: row.get(10)?,
        total_tokens: row.get(11)?,
        duration_ms: row.get(12)?,
        created_at: row.get(13)?,
        aggregator_name: row.get(14)?,
        plan_name: row.get(15)?,
        session_key: row.get::<_, Option<String>>(16)?.unwrap_or_default(),
    })
}

/// 落库消息，返回 (行 id, 落库时间串)。created_at 是记录最后一列（在两个大 body
/// 之后），回读它同样要遍历溢出页链，故随返回值带出供调用方构造事件摘要。
///
/// 两个 body 按 body 模块的格式编码后落库；请求体相对近期同聚合器的请求体只存
/// 新增后缀（前缀增量）。store 是近期请求体缓存，须在持有数据库锁期间调用，
/// 锁序恒为 DB → store。
///
/// 会话归属：请求体没有会话键（count_tokens 等）但建立了前缀引用时，继承来源行
/// 登记在 store 里的键；有键则累加 sessions 计数（失败只记日志，不影响落库）。
/// 返回 (行 id, created_at, 生效的会话键)
pub fn insert_message(
    conn: &Connection,
    msg: &NewMessage,
    store: &BodyStore,
) -> Result<(i64, String, String)> {
    let created = now_str();
    let req = msg.request_body.as_bytes();
    let mut enc = body::Encoder::new(body::ONLINE_LEVEL);
    // 来源行落库前再确认仍在库中（与清空消息同处持锁区间，正常不会落空）
    let mut depth = 0;
    let (req_blob, ref_id, prefix_len) = match store.plan_delta(msg.aggregator_id, req) {
        Some(d) if ref_exists(conn, d.ref_id, msg.aggregator_id)? => {
            depth = d.depth;
            (
                enc.encode(&req[d.prefix_len..]),
                Some(d.ref_id),
                Some(d.prefix_len as i64),
            )
        }
        _ => (enc.encode(req), None, None),
    };
    let session_key = if msg.session_key.is_empty() {
        ref_id
            .and_then(|rid| store.session_key(msg.aggregator_id, rid))
            .map(|k| k.to_string())
            .unwrap_or_default()
    } else {
        msg.session_key.clone()
    };
    let resp_blob = enc.encode(msg.response_body.as_bytes());
    conn.execute(
        "INSERT INTO messages (aggregator_id, plan_id, method, path, status, request_body,
                               response_body, model, prompt_tokens, completion_tokens,
                               cache_read_tokens, cache_creation_tokens,
                               total_tokens, duration_ms, created_at,
                               req_ref_id, req_prefix_len, session_key)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
        params![
            msg.aggregator_id,
            msg.plan_id,
            msg.method,
            msg.path,
            msg.status,
            req_blob,
            resp_blob,
            msg.model,
            msg.prompt_tokens,
            msg.completion_tokens,
            msg.cache_read_tokens,
            msg.cache_creation_tokens,
            msg.total_tokens,
            msg.duration_ms,
            &created,
            ref_id,
            prefix_len,
            session_key
        ],
    )?;
    let id = conn.last_insert_rowid();
    store.push(msg.aggregator_id, id, Arc::from(req), depth, &session_key);
    if !session_key.is_empty() {
        if let Err(e) = upsert_session(
            conn,
            msg.aggregator_id,
            &session_key,
            msg.session_title.as_deref(),
            &msg.model,
            id,
            &created,
            &token_counts(
                msg.prompt_tokens,
                msg.completion_tokens,
                msg.cache_read_tokens,
                msg.cache_creation_tokens,
                msg.total_tokens,
            ),
        ) {
            eprintln!("[cpm] 会话计数累加失败: {e}");
        }
    }
    Ok((id, created, session_key))
}

/// 会话计数行的 token 五项（prompt/completion/cache_read/cache_creation/total）
fn token_counts(prompt: i64, completion: i64, cache_read: i64, cache_creation: i64, total: i64) -> [i64; 5] {
    [prompt, completion, cache_read, cache_creation, total]
}

/// 累加会话计数（展示用）：请求数 +1、五项 token 累加、时间范围与 id 范围取并集；
/// 标题只在会话行标题为空时写入，模型集追加去重。
/// 在线落库与历史回填共用；每行恰好调用一次（回填按 session_key IS NULL 挑行，幂等）
fn upsert_session(
    conn: &Connection,
    aggregator_id: i64,
    key: &str,
    title: Option<&str>,
    model: &str,
    id: i64,
    created: &str,
    tokens: &[i64; 5],
) -> Result<()> {
    conn.execute(
        "INSERT INTO sessions (aggregator_id, session_key, title, models, first_at, last_at,
                                first_id, last_id, requests, prompt_tokens, completion_tokens,
                                cache_read_tokens, cache_creation_tokens, total_tokens)
         VALUES (?1,?2,?3,?4,?5,?5,?6,?6,1,?7,?8,?9,?10,?11)
         ON CONFLICT(aggregator_id, session_key) DO UPDATE SET
           title = CASE WHEN sessions.title='' THEN excluded.title ELSE sessions.title END,
           models = CASE WHEN excluded.models='' OR instr(','||sessions.models||',', ','||excluded.models||',')>0
                         THEN sessions.models
                         ELSE sessions.models||CASE WHEN sessions.models='' THEN '' ELSE ',' END||excluded.models END,
           first_at = MIN(sessions.first_at, excluded.first_at),
           last_at  = MAX(sessions.last_at, excluded.last_at),
           first_id = MIN(sessions.first_id, excluded.first_id),
           last_id  = MAX(sessions.last_id, excluded.last_id),
           requests = sessions.requests + 1,
           prompt_tokens = sessions.prompt_tokens + excluded.prompt_tokens,
           completion_tokens = sessions.completion_tokens + excluded.completion_tokens,
           cache_read_tokens = sessions.cache_read_tokens + excluded.cache_read_tokens,
           cache_creation_tokens = sessions.cache_creation_tokens + excluded.cache_creation_tokens,
           total_tokens = sessions.total_tokens + excluded.total_tokens",
        params![
            aggregator_id,
            key,
            title.unwrap_or(""),
            model,
            created,
            id,
            tokens[0],
            tokens[1],
            tokens[2],
            tokens[3],
            tokens[4]
        ],
    )?;
    Ok(())
}

/// 引用来源行是否仍在库中且属于同一聚合器。引用只在同聚合器内建立，
/// 因此按聚合器清空消息删掉的一定是完整的引用闭包
fn ref_exists(conn: &Connection, id: i64, aggregator_id: i64) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM messages WHERE id=?1 AND aggregator_id=?2",
            params![id, aggregator_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// 点查聚合器/计划名（两表主键查找、小表开销为零），供事件摘要构造冗余展示名；
/// 查不到（如计划已删除）时对应名字为 None，不影响统计主流程
pub fn lookup_names(
    conn: &Connection,
    aggregator_id: i64,
    plan_id: Option<i64>,
) -> (Option<String>, Option<String>) {
    let agg = conn
        .query_row(
            "SELECT name FROM aggregators WHERE id=?1",
            params![aggregator_id],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let plan = plan_id
        .and_then(|pid| {
            conn.query_row(
                "SELECT name FROM coding_plans WHERE id=?1",
                params![pid],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
        });
    (agg, plan)
}

pub fn get_message(conn: &Connection, id: i64) -> Result<Option<MessageRow>> {
    let sql = format!(
        "SELECT {MSG_COLS} FROM messages m
         LEFT JOIN aggregators a ON a.id = m.aggregator_id
         LEFT JOIN coding_plans p ON p.id = m.plan_id
         WHERE m.id=?1"
    );
    match conn.query_row(&sql, params![id], row_to_raw).optional()? {
        // 引用链回溯另发点查，不能在JOIN语句的行借用内进行
        Some(raw) => to_message_row(conn, raw).map(Some),
        None => Ok(None),
    }
}

/// 分页列出消息（按 id 倒序，不含请求/响应体），返回 (总数, 本页数据)
pub fn list_messages(
    conn: &Connection,
    aggregator_id: Option<i64>,
    limit: i64,
    offset: i64,
) -> Result<(i64, Vec<MessageSummary>)> {
    let (count_sql, list_sql) = match aggregator_id {
        Some(_agg_id) => (
            "SELECT COUNT(*) FROM messages WHERE aggregator_id=?1".to_string(),
            format!(
                "SELECT {MSG_SUMMARY_COLS} FROM messages m
                 LEFT JOIN aggregators a ON a.id = m.aggregator_id
                 LEFT JOIN coding_plans p ON p.id = m.plan_id
                 WHERE m.aggregator_id=?1 ORDER BY m.id DESC LIMIT ?2 OFFSET ?3"
            ),
        ),
        None => (
            "SELECT COUNT(*) FROM messages".to_string(),
            format!(
                "SELECT {MSG_SUMMARY_COLS} FROM messages m
                 LEFT JOIN aggregators a ON a.id = m.aggregator_id
                 LEFT JOIN coding_plans p ON p.id = m.plan_id
                 ORDER BY m.id DESC LIMIT ?2 OFFSET ?3"
            ),
        ),
    };

    let total = match aggregator_id {
        Some(agg_id) => conn.query_row(&count_sql, params![agg_id], |row| row.get::<_, i64>(0))?,
        None => conn.query_row(&count_sql, [], |row| row.get::<_, i64>(0))?,
    };

    let mut stmt = conn.prepare(&list_sql)?;
    let rows = stmt.query_map(params![aggregator_id, limit, offset], row_to_summary)?;
    let items = rows.collect::<Result<Vec<_>>>()?;
    Ok((total, items))
}

/// 清空消息。引用只在同聚合器内建立，所以按聚合器清空删掉的一定是完整的引用闭包，
/// 幸存行不需要改写。store 是近期请求体缓存：须与 DELETE 同处持锁区间一并清理，
/// 否则被删的行还可能被新行选作前缀来源。同范围的会话计数行一并删除（同一事务）
pub fn clear_messages(
    conn: &Connection,
    aggregator_id: Option<i64>,
    store: &BodyStore,
) -> Result<usize> {
    let tx = conn.unchecked_transaction()?;
    let n = match aggregator_id {
        Some(id) => {
            tx.execute("DELETE FROM sessions WHERE aggregator_id=?1", params![id])?;
            tx.execute("DELETE FROM messages WHERE aggregator_id=?1", params![id])?
        }
        None => {
            tx.execute("DELETE FROM sessions", [])?;
            tx.execute("DELETE FROM messages", [])?
        }
    };
    tx.commit()?;
    match aggregator_id {
        Some(id) => store.remove_aggregator(id),
        None => store.clear(),
    }
    Ok(n)
}

/// 游标之后是否还有未压缩（明文）行：走 idx_messages_legacy，O(1)
pub fn has_legacy_rows(conn: &Connection, after_id: i64) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM messages WHERE id > ?1 AND typeof(request_body)='text' LIMIT 1",
            params![after_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// 未压缩（明文）行数：只数 idx_messages_legacy 的索引项，不碰大表
pub fn legacy_message_count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM messages WHERE typeof(request_body)='text'",
        [],
        |r| r.get(0),
    )?)
}

// ---------------------------------------------------------------------------
// 会话（按任务分组查看）
// ---------------------------------------------------------------------------

const SESSION_COLS: &str = "s.aggregator_id, s.session_key, s.title, s.models, s.first_at, \
                            s.last_at, s.first_id, s.last_id, s.requests, s.prompt_tokens, \
                            s.completion_tokens, s.cache_read_tokens, s.cache_creation_tokens, \
                            s.total_tokens, a.name";

fn row_to_session(row: &rusqlite::Row) -> Result<SessionSummary> {
    Ok(SessionSummary {
        aggregator_id: row.get(0)?,
        session_key: row.get(1)?,
        title: row.get(2)?,
        // 逗号分隔的模型集 → 数组
        models: split_models(&row.get::<_, String>(3)?),
        first_at: row.get(4)?,
        last_at: row.get(5)?,
        first_id: row.get(6)?,
        last_id: row.get(7)?,
        requests: row.get(8)?,
        prompt_tokens: row.get(9)?,
        completion_tokens: row.get(10)?,
        cache_read_tokens: row.get(11)?,
        cache_creation_tokens: row.get(12)?,
        total_tokens: row.get(13)?,
        aggregator_name: row.get(14)?,
    })
}

/// 会话查询的 WHERE 子句与绑定值：可按聚合器过滤、按标题包含 / 键前缀搜索
fn session_where(aggregator_id: Option<i64>, search: Option<&str>) -> (String, Vec<Value>) {
    let mut conds: Vec<String> = Vec::new();
    let mut bind: Vec<Value> = Vec::new();
    if let Some(a) = aggregator_id {
        bind.push(Value::Integer(a));
        conds.push(format!("s.aggregator_id=?{}", bind.len()));
    }
    if let Some(s) = search.map(str::trim).filter(|s| !s.is_empty()) {
        bind.push(Value::Text(format!("%{s}%")));
        let title_param = bind.len();
        bind.push(Value::Text(s.to_string()));
        conds.push(format!(
            "(s.title LIKE ?{title_param} OR s.session_key LIKE ?{}||'%')",
            bind.len()
        ));
    }
    let sql = if conds.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conds.join(" AND "))
    };
    (sql, bind)
}

/// 分页列出会话（最近有请求的在前），返回 (总数, 本页数据)。只查 sessions 小表
pub fn list_sessions(
    conn: &Connection,
    aggregator_id: Option<i64>,
    search: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<(i64, Vec<SessionSummary>)> {
    let (where_sql, bind) = session_where(aggregator_id, search);
    let total = conn.query_row(
        &format!("SELECT COUNT(*) FROM sessions s{where_sql}"),
        params_from_iter(bind.iter()),
        |r| r.get::<_, i64>(0),
    )?;
    let sql = format!(
        "SELECT {SESSION_COLS} FROM sessions s
         LEFT JOIN aggregators a ON a.id = s.aggregator_id
         {where_sql}
         ORDER BY s.last_id DESC LIMIT ?{} OFFSET ?{}",
        bind.len() + 1,
        bind.len() + 2
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut all: Vec<Value> = bind.clone();
    all.push(Value::Integer(limit));
    all.push(Value::Integer(offset));
    let rows = stmt.query_map(params_from_iter(all.iter()), row_to_session)?;
    let items = rows.collect::<Result<Vec<_>>>()?;
    Ok((total, items))
}

pub fn get_session(
    conn: &Connection,
    aggregator_id: i64,
    session_key: &str,
) -> Result<Option<SessionSummary>> {
    let sql = format!(
        "SELECT {SESSION_COLS} FROM sessions s
         LEFT JOIN aggregators a ON a.id = s.aggregator_id
         WHERE s.aggregator_id=?1 AND s.session_key=?2"
    );
    Ok(conn
        .query_row(&sql, params![aggregator_id, session_key], row_to_session)
        .optional()?)
}

/// 会话内请求清单的 SQL（计数 / 列表）。两列等值 + rowid 倒序，走 idx_messages_session；
/// 单测用 EXPLAIN 把关（session_queries_hit_indexes）
const SESSION_MSG_COUNT_SQL: &str =
    "SELECT COUNT(*) FROM messages WHERE aggregator_id=?1 AND session_key=?2";
const SESSION_MSG_LIST_SQL: &str = "SELECT {COLS} FROM messages m
         LEFT JOIN aggregators a ON a.id = m.aggregator_id
         LEFT JOIN coding_plans p ON p.id = m.plan_id
         WHERE m.aggregator_id=?1 AND m.session_key=?2
         ORDER BY m.id DESC LIMIT ?3 OFFSET ?4";

/// 某会话内的消息（按 id 倒序，不含请求/响应体），返回 (总数, 本页数据)
pub fn list_session_messages(
    conn: &Connection,
    aggregator_id: i64,
    session_key: &str,
    limit: i64,
    offset: i64,
) -> Result<(i64, Vec<MessageSummary>)> {
    let total = conn.query_row(
        SESSION_MSG_COUNT_SQL,
        params![aggregator_id, session_key],
        |r| r.get::<_, i64>(0),
    )?;
    let sql = SESSION_MSG_LIST_SQL.replace("{COLS}", MSG_SUMMARY_COLS);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![aggregator_id, session_key, limit, offset], row_to_summary)?;
    let items = rows.collect::<Result<Vec<_>>>()?;
    Ok((total, items))
}

/// 「未识别出会话的行数」SQL（全库 / 按聚合器），只扫 idx_messages_session 的索引项
const UNGROUPED_COUNT_SQL: (&str, &str) = (
    "SELECT COUNT(*) FROM messages WHERE session_key=''",
    "SELECT COUNT(*) FROM messages WHERE session_key='' AND aggregator_id=?1",
);

pub fn ungrouped_message_count(conn: &Connection, aggregator_id: Option<i64>) -> Result<i64> {
    // Option 作为迭代器：None 时不绑定任何参数，与无占位符的 SQL 匹配
    let sql = match aggregator_id {
        Some(_) => UNGROUPED_COUNT_SQL.1,
        None => UNGROUPED_COUNT_SQL.0,
    };
    Ok(conn.query_row(sql, params_from_iter(aggregator_id), |r| r.get(0))?)
}

/// 游标之后是否还有未归属会话（session_key IS NULL）的行：走部分索引，O(1)。
/// INDEXED BY 强制走 idx_messages_nosession：IS NULL 也是 idx_messages_session 首列的
/// 等值条件，planner 会选它（回填中要扫完全部 NULL 段再按 id 过滤）
pub fn has_pending_session_rows(conn: &Connection, after_id: i64) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM messages INDEXED BY idx_messages_nosession
             WHERE id > ?1 AND session_key IS NULL LIMIT 1",
            params![after_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// 尚未回填会话归属的行数：只数 idx_messages_nosession 的索引项，不碰大表
pub fn session_pending_count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM messages INDEXED BY idx_messages_nosession
         WHERE session_key IS NULL",
        [],
        |r| r.get(0),
    )?)
}

/// 回填扫描：按 id 游标取待归属行。INDEXED BY 同上——idx_messages_nosession 以 id 有序，
/// 范围查找直达且无需排序；走 idx_messages_session 则每批都把全部 NULL 段扫一遍再排序
const SESSION_SCAN_SQL: &str = "SELECT id, aggregator_id, req_ref_id, model, created_at, prompt_tokens,
        completion_tokens, cache_read_tokens, cache_creation_tokens, total_tokens, request_body
     FROM messages INDEXED BY idx_messages_nosession
     WHERE id > ?1 AND session_key IS NULL ORDER BY id LIMIT ?2";

/// 对话回放的源行：会话最近一条主循环请求的完整请求体与响应体
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptRow {
    pub message_id: i64,
    pub created_at: String,
    pub model: String,
    pub request_body: String,
    pub response_body: String,
    /// 选片说明：更新的请求因请求体被截断/损坏无法解析而跳过时，告知回放基于哪一条
    pub note: Option<String>,
}

/// 回放选片时最多检查的候选数：自新向旧逐条还原请求体判定，正常第一条就命中；
/// 只有请求体全部被截断/损坏的会话才会走到上限
const TRANSCRIPT_MAX_CANDIDATES: i64 = 64;

/// 取会话的对话回放源：自新向旧找第一条成功、非 count_tokens、承载主循环对话的请求
/// （见 session::is_main_conversation）。落库副本被 2MB 截断的请求体解析不出、会被
/// 跳过，因此超长会话回放的是最近一条**完整**的请求（note 说明跳过了几条）。
/// 没有主循环请求时退到最新一条 messages 非空的请求；都没有 → None
pub fn get_session_transcript(
    conn: &Connection,
    aggregator_id: i64,
    session_key: &str,
) -> Result<Option<TranscriptRow>> {
    // 候选只取 body 之前的列（不读溢出页）
    let candidates: Vec<(i64, String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, model, created_at FROM messages
             WHERE aggregator_id=?1 AND session_key=?2 AND status>=200 AND status<300
               AND path NOT LIKE '%count_tokens%'
             ORDER BY id DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![aggregator_id, session_key, TRANSCRIPT_MAX_CANDIDATES],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        rows.collect::<Result<_>>()?
    };
    // 自新向旧：先找主循环请求；解析不出的（被截断）计数，用来说明回放基于哪一条；
    // 都不是主循环时退到最新一条可解析出对话历史的请求
    let mut truncated = 0_u64;
    let mut fallback: Option<(i64, String, String, String)> = None;
    for (id, model, created_at) in candidates {
        let Some(body) = resolve_request_by_id(conn, id)? else {
            continue;
        };
        if session::is_main_conversation(&body) {
            let note = (truncated > 0).then(|| {
                format!("更新的 {truncated} 条请求的请求体超过落库上限被截断、无法解析，回放基于请求 #{id}")
            });
            return Ok(Some(transcript_row(conn, id, model, created_at, body, note)?));
        }
        if !session::has_messages(&body) {
            truncated += 1;
        } else if fallback.is_none() {
            fallback = Some((id, model, created_at, body));
        }
    }
    let Some((id, model, created_at, body)) = fallback else {
        return Ok(None);
    };
    Ok(Some(transcript_row(
        conn,
        id,
        model,
        created_at,
        body,
        Some(format!(
            "该会话没有可解析的主循环请求，回放基于请求 #{id} 的对话历史"
        )),
    )?))
}

/// 读源行的响应体并拼成回放源（点查单行）
fn transcript_row(
    conn: &Connection,
    id: i64,
    model: String,
    created_at: String,
    request_body: String,
    note: Option<String>,
) -> Result<TranscriptRow> {
    let response_body = conn
        .query_row(
            "SELECT response_body FROM messages WHERE id=?1",
            params![id],
            |r| StoredBody::from_row(r, 0).map(|b| b.to_text()),
        )
        .optional()?
        .unwrap_or_default();
    Ok(TranscriptRow {
        message_id: id,
        created_at,
        model,
        request_body,
        response_body,
        note,
    })
}

// ---------------------------------------------------------------------------
// 存储：页级统计 / 历史消息回填压缩 / 文件整理
// ---------------------------------------------------------------------------

/// 库文件的页级统计。各项都读文件头或数部分索引，不扫表
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageStats {
    pub page_size: i64,
    pub page_count: i64,
    /// 空闲页数：回填压缩把行改小、或删除消息后留下的页，VACUUM 前不计入有效数据
    pub freelist_count: i64,
    /// 仍为明文（未压缩）的消息行数
    pub legacy_rows: i64,
    /// 尚未回填会话归属（session_key IS NULL）的消息行数
    pub session_pending_rows: i64,
}

impl StorageStats {
    /// 库文件字节数
    pub fn file_bytes(&self) -> i64 {
        self.page_size * self.page_count
    }

    /// 可回收字节数（空闲页）
    pub fn reclaimable_bytes(&self) -> i64 {
        self.page_size * self.freelist_count
    }
}

pub fn storage_stats(conn: &Connection) -> Result<StorageStats> {
    let pragma = |name: &str| -> Result<i64> {
        Ok(conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get::<_, i64>(0))?)
    };
    Ok(StorageStats {
        page_size: pragma("page_size")?,
        page_count: pragma("page_count")?,
        freelist_count: pragma("freelist_count")?,
        legacy_rows: legacy_message_count(conn)?,
        session_pending_rows: session_pending_count(conn)?,
    })
}

/// 一批回填压缩的结果。cursor 按 id 单调推进，重复调用直到 finished
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompressStep {
    /// 本批处理到的最后一行 id（下一批从它之后继续；本批无行则原样返回）
    pub cursor: i64,
    /// 本批处理的行数
    pub rows: usize,
    /// 本批处理前 / 后的请求体+响应体字节数
    pub bytes_in: usize,
    pub bytes_out: usize,
    /// cursor 之后已没有明文行
    pub finished: bool,
}

/// 回填一批历史消息：把请求体仍为明文（TEXT，旧库写入）的行改写为编码存储，
/// 规则与在线落库一致（前缀增量 + zstd），对消息内容无损。
///
/// - 按 id 升序每次最多 max_rows 行、约 max_bytes 字节（至少一行），保证单次持锁
///   时间有界；须在持有数据库锁期间调用。
/// - 整批一个事务：中途出错整体回滚，这些行仍是明文，可续跑；已处理的行不再是
///   TEXT，不会被二次处理（幂等）。
/// - cache 是跨批保留的近期请求体缓存（任务私有）；来源行写入前仍逐个确认在库中，
///   批间被清空的消息不会被引用。
/// - level 为压缩级别：回填不在请求路径上，用高于在线的级别换更小体积
pub fn compress_batch(
    conn: &Connection,
    cursor: i64,
    max_rows: usize,
    max_bytes: usize,
    level: i32,
    cache: &BodyStore,
) -> Result<CompressStep> {
    let tx = conn.unchecked_transaction()?;
    let mut step = CompressStep {
        cursor,
        ..Default::default()
    };
    let mut enc = body::Encoder::new(level);
    // 先读完一批再写：UPDATE 会让行离开正在扫描的部分索引，不在扫描途中做
    let mut pending: Vec<(i64, Vec<u8>, Option<i64>, Option<i64>, Vec<u8>)> = Vec::new();
    {
        let mut stmt = tx.prepare(
            "SELECT id, aggregator_id, octet_length(request_body), octet_length(response_body),
                    request_body, response_body
             FROM messages WHERE id > ?1 AND typeof(request_body)='text'
             ORDER BY id LIMIT ?2",
        )?;
        let mut rows = stmt.query(params![cursor, max_rows.max(1) as i64])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let aggregator_id: i64 = row.get(1)?;
            let row_bytes = (row.get::<_, i64>(2)? + row.get::<_, i64>(3)?) as usize;
            // 至少处理一行，否则游标推不动、任务无法前进
            if !pending.is_empty() && step.bytes_in + row_bytes > max_bytes {
                break;
            }
            let req = StoredBody::from_row(row, 4)?;
            let resp = StoredBody::from_row(row, 5)?;
            step.bytes_in += req.bytes.len() + resp.bytes.len();

            let body = req.bytes.as_slice();
            let mut depth = 0;
            let (req_blob, ref_id, prefix_len) = match cache.plan_delta(aggregator_id, body) {
                Some(d) if ref_exists(&tx, d.ref_id, aggregator_id)? => {
                    depth = d.depth;
                    (
                        enc.encode(&body[d.prefix_len..]),
                        Some(d.ref_id),
                        Some(d.prefix_len as i64),
                    )
                }
                _ => (enc.encode(body), None, None),
            };
            let resp_blob = enc.encode(&resp.bytes);
            step.bytes_out += req_blob.len() + resp_blob.len();
            pending.push((id, req_blob, ref_id, prefix_len, resp_blob));
            cache.push(aggregator_id, id, Arc::from(body), depth, "");
            step.cursor = id;
            step.rows += 1;
        }
    }
    for (id, req_blob, ref_id, prefix_len, resp_blob) in &pending {
        tx.execute(
            "UPDATE messages SET request_body=?1, response_body=?2, req_ref_id=?3, req_prefix_len=?4
             WHERE id=?5 AND typeof(request_body)='text'",
            params![req_blob, resp_blob, ref_id, prefix_len, id],
        )?;
    }
    tx.commit()?;
    step.finished = !has_legacy_rows(conn, step.cursor)?;
    Ok(step)
}

/// 一批会话回填的结果。cursor 按 id 单调推进，重复调用直到 finished
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionStep {
    /// 本批处理到的最后一行 id（下一批从它之后继续；本批无行则原样返回）
    pub cursor: i64,
    /// 本批归属的行数
    pub rows: usize,
    /// 本批读过的请求体存储态字节数（预算计账用）
    pub bytes: usize,
    /// cursor 之后已没有待回填行
    pub finished: bool,
}

/// 回填一批会话归属：给 session_key 仍为 NULL 的行提取会话键并累加 sessions 计数。
/// 只改 session_key 一列，不改动请求/响应体。
///
/// - 按 id 升序每次最多 max_rows 行、约 max_bytes 字节（至少一行），单次持锁时间
///   有界；须在持有数据库锁期间调用。
/// - 整批一个事务：中途出错整体回滚、可续跑；已处理的行离开 idx_messages_nosession，
///   不会被二次处理（幂等）。
/// - 只解每行自身那一层请求体：会话键在请求体尾部，增量行的后缀里通常就有
///   metadata；没有则继承来源行的键（来源行 id 必然更小、已被处理）。
///   标题要判定首轮回合、需完整请求体，仅在会话行尚无标题时每会话还原一次
pub fn session_batch(
    conn: &Connection,
    cursor: i64,
    max_rows: usize,
    max_bytes: usize,
) -> Result<SessionStep> {
    struct Pending {
        id: i64,
        aggregator_id: i64,
        key: String,
        title: Option<String>,
        model: String,
        created_at: String,
        tokens: [i64; 5],
    }
    let tx = conn.unchecked_transaction()?;
    let mut step = SessionStep {
        cursor,
        ..Default::default()
    };
    // 先读完一批再写：UPDATE 会让行离开正在扫描的部分索引，不在扫描途中做
    let mut pending: Vec<Pending> = Vec::new();
    // 本批内已探过/已知有标题的会话（避免同一会话的多行各还原一次完整请求体）
    let mut probed: HashSet<(i64, String)> = HashSet::new();
    let mut titled: HashSet<(i64, String)> = HashSet::new();
    // 本批各行的归属结果：写阶段在整批读完之后，同批里更早的行在库中还是 NULL，
    // 增量行的来源行若在本批，继承要从这里拿
    let mut attributed: HashMap<i64, String> = HashMap::new();
    {
        let mut stmt = tx.prepare(SESSION_SCAN_SQL)?;
        let mut rows = stmt.query(params![cursor, max_rows.max(1) as i64])?;
        while let Some(row) = rows.next()? {
            let stored = StoredBody::from_row(row, 10)?;
            // 至少处理一行，否则游标推不动、任务无法前进
            if !pending.is_empty() && step.bytes + stored.bytes.len() > max_bytes {
                break;
            }
            step.bytes += stored.bytes.len();
            let id: i64 = row.get(0)?;
            let aggregator_id: i64 = row.get(1)?;
            let ref_id: Option<i64> = row.get(2)?;
            // 解不开（数据损坏）按无标识处理，不让一行卡住整个任务
            let own = stored
                .decode()
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            // 定位提取：整条行直接得键与标题；增量行只有后缀，键在尾部通常仍在，
            // 标题需完整请求体（见下）。后缀里也没有键 → 继承来源行
            let info = session::inspect(&own);
            let (mut key, mut title) = (info.key, info.title);
            let sk = (aggregator_id, key.clone());
            if key.is_empty() {
                if let Some(rid) = ref_id {
                    // 来源行 id 更小、必在本行之前处理：本批的看 attributed，更早批的已写入库
                    key = match attributed.get(&rid) {
                        Some(k) => k.clone(),
                        None => tx
                            .query_row(
                                "SELECT session_key FROM messages WHERE id=?1",
                                params![rid],
                                |r| r.get::<_, Option<String>>(0),
                            )
                            .optional()?
                            .flatten()
                            .unwrap_or_default(),
                    };
                }
            } else if title.is_some() {
                // 本行给出了标题：同会话后续行不必再探
                titled.insert(sk);
            } else if ref_id.is_some() && !titled.contains(&sk) && probed.insert(sk.clone()) {
                // 增量行的后缀里没有 messages 头、判不出标题：会话行尚无标题时还原一次完整请求体
                // （整条行的标题上面已判定过；每会话每批最多还原一次）
                let has_title = tx
                    .query_row(
                        "SELECT title FROM sessions WHERE aggregator_id=?1 AND session_key=?2",
                        params![aggregator_id, key.as_str()],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                    .is_some_and(|t| !t.is_empty());
                if has_title {
                    titled.insert(sk);
                } else {
                    title = resolve_request_by_id(&tx, id)?
                        .and_then(|full| session::inspect(&full).title);
                }
            }
            step.cursor = id;
            step.rows += 1;
            attributed.insert(id, key.clone());
            pending.push(Pending {
                id,
                aggregator_id,
                key,
                title,
                model: row.get(3)?,
                created_at: row.get(4)?,
                tokens: [
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                ],
            });
        }
    }
    for p in &pending {
        tx.execute(
            "UPDATE messages SET session_key=?1 WHERE id=?2 AND session_key IS NULL",
            params![p.key.as_str(), p.id],
        )?;
        if !p.key.is_empty() {
            upsert_session(
                &tx,
                p.aggregator_id,
                &p.key,
                p.title.as_deref(),
                &p.model,
                p.id,
                &p.created_at,
                &p.tokens,
            )?;
        }
    }
    tx.commit()?;
    step.finished = !has_pending_session_rows(conn, step.cursor)?;
    Ok(step)
}

/// 整理库文件（VACUUM）：把空闲页还给文件系统。全库重写，耗时与库体积成正比，
/// 期间独占连接，调用方须保证此时没有代理在用库。
///
/// cancel 置位则中断：VACUUM 是原子的，中断后库保持原样，返回 Ok(false)。
/// check_every 是进度回调的 VM 指令间隔（仅测试调小）。
///
/// temp_store 必须临时改为 FILE：本连接常态是 MEMORY，而 VACUUM 的临时库（整库副本）
/// 同受 temp_store 支配，不改会把整个新库放进内存。任何出口都恢复原设置
pub fn vacuum(conn: &Connection, cancel: Arc<AtomicBool>, check_every: i32) -> Result<bool> {
    conn.execute_batch("PRAGMA temp_store=FILE")?;
    let flag = Arc::clone(&cancel);
    conn.progress_handler(check_every, Some(move || flag.load(Ordering::Relaxed)));
    let result = conn.execute_batch("VACUUM");
    // 先摘回调：收 WAL 时取消标志可能仍置位
    conn.progress_handler(0, None::<fn() -> bool>);
    // 无论成败都恢复 temp_store、收一次 WAL（中断的 VACUUM 回滚后 WAL 仍可能很大）。
    // 这两步失败不改变 VACUUM 的成败结论，不向上抛
    let _ = conn.execute_batch("PRAGMA temp_store=MEMORY");
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
    match result {
        Ok(()) => Ok(true),
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::OperationInterrupted =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        init_db(":memory:").unwrap()
    }

    #[test]
    fn plan_crud() {
        let conn = mem();
        let p = create_plan(
            &conn,
            "p1",
            "https://a.example",
            "tok1",
            "r",
            &["glm-4.7".into(), "claude-sonnet-5".into()],
        )
        .unwrap();
        assert!(p.enabled);
        assert_eq!(
            p.models,
            vec!["glm-4.7".to_string(), "claude-sonnet-5".to_string()]
        );
        let got = get_plan(&conn, p.id).unwrap().unwrap();
        assert_eq!(got.name, "p1");
        assert_eq!(got.models, p.models);
        // models 写入时 trim + 去空
        update_plan(
            &conn,
            p.id,
            "p1x",
            "https://b.example",
            "tok2",
            "r2",
            false,
            &[" glm-4.7 ".into(), String::new(), ",,".into()],
        )
        .unwrap();
        let got = get_plan(&conn, p.id).unwrap().unwrap();
        assert_eq!(got.name, "p1x");
        assert!(!got.enabled);
        assert_eq!(got.models, vec!["glm-4.7".to_string()]);
        assert_eq!(delete_plan(&conn, p.id).unwrap(), 1);
        assert!(get_plan(&conn, p.id).unwrap().is_none());
    }

    #[test]
    fn plan_full_preserves_disabled() {
        let conn = mem();
        // create_plan 固定 enabled=1，导入路径须能落库 enabled=false
        let p = create_plan_full(
            &conn,
            "p1",
            "https://a.example",
            "tok1",
            "r",
            &["glm-4.7".into()],
            false,
        )
        .unwrap();
        assert!(!p.enabled);
        let got = get_plan(&conn, p.id).unwrap().unwrap();
        assert!(!got.enabled);
        assert_eq!(got.models, vec!["glm-4.7".to_string()]);
        // enabled=true 路径同样往返
        let p2 = create_plan_full(&conn, "p2", "https://b.example", "tok2", "", &[], true)
            .unwrap();
        assert!(get_plan(&conn, p2.id).unwrap().unwrap().enabled);
    }

    #[test]
    fn clear_config_keeps_messages_and_settings() {
        let conn = mem();
        let p = create_plan(&conn, "p1", "https://a", "t1", "", &[]).unwrap();
        let agg =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        set_aggregator_plans(&conn, agg.id, &[p.id]).unwrap();
        set_current_plan(&conn, agg.id, p.id).unwrap();
        set_setting(&conn, "trip_started_at", "2026-10-03 00:00:00").unwrap();
        insert_message(
            &conn,
            &NewMessage {
                aggregator_id: agg.id,
                plan_id: Some(p.id),
                method: "POST".into(),
                path: "/v1/messages".into(),
                status: 200,
                request_body: "{}".into(),
                response_body: "{}".into(),
                model: "glm-4.7".into(),
                prompt_tokens: 1,
                completion_tokens: 2,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                total_tokens: 3,
                duration_ms: 10,
                session_key: String::new(),
                session_title: None,
            },
            &BodyStore::new(),
        )
        .unwrap();

        clear_config(&conn).unwrap();

        assert!(list_plans(&conn).unwrap().is_empty());
        assert!(list_aggregators(&conn).unwrap().is_empty());
        // messages 与 settings 不受影响（replace 导入的语义防线）
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            get_setting(&conn, "trip_started_at").unwrap(),
            Some("2026-10-03 00:00:00".to_string())
        );
    }

    #[test]
    fn bindings_and_reset() {
        let conn = mem();
        let p1 = create_plan(&conn, "p1", "https://a", "t1", "", &["glm-4.7".into()]).unwrap();
        let p2 = create_plan(&conn, "p2", "https://b", "t2", "", &[]).unwrap();
        let agg = create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
            .unwrap();
        set_aggregator_plans(&conn, agg.id, &[p1.id, p2.id]).unwrap();

        let bs = list_bindings(&conn, agg.id).unwrap();
        assert_eq!(bs.len(), 2);
        assert_eq!(bs[0].plan.id, p1.id);
        assert_eq!(bs[0].plan.models, vec!["glm-4.7".to_string()]);
        assert!(bs[1].plan.models.is_empty());
        assert_eq!(bs[0].used_tokens, 0);

        add_binding_usage(&conn, bs[0].binding_id, 40).unwrap();
        add_binding_usage(&conn, bs[0].binding_id, 10).unwrap();
        let bs = list_bindings(&conn, agg.id).unwrap();
        assert_eq!(bs[0].used_tokens, 50);

        // 重排后 used_tokens 保留
        set_aggregator_plans(&conn, agg.id, &[p2.id, p1.id]).unwrap();
        let bs = list_bindings(&conn, agg.id).unwrap();
        assert_eq!(bs[0].plan.id, p2.id);
        assert_eq!(bs[1].used_tokens, 50);

        reset_binding_usage(&conn, agg.id).unwrap();
        let bs = list_bindings(&conn, agg.id).unwrap();
        assert!(bs.iter().all(|b| b.used_tokens == 0));
    }

    #[test]
    fn messages_paging_and_stats() {
        let conn = mem();
        let p1 = create_plan(&conn, "p1", "https://a", "t1", "", &[]).unwrap();
        let agg = create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
            .unwrap();
        for i in 0..5 {
            insert_message(
                &conn,
                &NewMessage {
                    aggregator_id: agg.id,
                    plan_id: Some(p1.id),
                    method: "POST".into(),
                    path: format!("/v1/messages/{i}"),
                    status: 200,
                    request_body: "req".into(),
                    response_body: "resp".into(),
                    model: "claude-sonnet-5".into(),
                    prompt_tokens: 10,
                    completion_tokens: 5,
                    cache_read_tokens: 40,
                    cache_creation_tokens: 20,
                    total_tokens: 75,
                    duration_ms: 3,
                    session_key: String::new(),
                    session_title: None,
                },
                &BodyStore::new(),
            )
            .unwrap();
        }
        let (total, items) = list_messages(&conn, Some(agg.id), 3, 0).unwrap();
        assert_eq!(total, 5);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].path, "/v1/messages/4"); // 倒序
        assert_eq!(items[0].aggregator_name.as_deref(), Some("g1"));
        assert_eq!(items[0].plan_name.as_deref(), Some("p1"));

        let s = aggregator_stats(&conn, agg.id).unwrap();
        assert_eq!(s.requests, 5);
        assert_eq!(s.total_tokens, 375);
        assert_eq!(s.cache_read_tokens, 200);
        assert_eq!(s.cache_creation_tokens, 100);
        let s = plan_stats(&conn, p1.id).unwrap();
        assert_eq!(s.total_tokens, 375);
        let s = global_stats(&conn).unwrap();
        assert_eq!(s.total_tokens, 375);

        assert_eq!(clear_messages(&conn, Some(agg.id), &BodyStore::new()).unwrap(), 5);
        assert_eq!(global_stats(&conn).unwrap().requests, 0);
    }

    /// 索引定义演进时 ensure_index 应 DROP 重建为最新定义；定义一致时幂等
    #[test]
    fn ensure_index_rebuilds_on_definition_change() {
        let conn = mem();
        let (name, ddl) = STAT_INDEX_DDL
            .iter()
            .find(|(n, _)| *n == "idx_messages_stat_day")
            .unwrap();
        // 模拟库里残留旧版定义（缺普通 created_at 列）
        conn.execute("DROP INDEX idx_messages_stat_day", [])
            .unwrap();
        conn.execute(
            "CREATE INDEX idx_messages_stat_day ON messages(aggregator_id, \
             substr(created_at,1,10), substr(created_at,12,2), total_tokens, \
             prompt_tokens, completion_tokens, cache_read_tokens, cache_creation_tokens)",
            [],
        )
        .unwrap();
        ensure_index(&conn, name, ddl).unwrap();
        let cur: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name='idx_messages_stat_day'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(norm_sql(&cur), norm_sql(ddl));
        // 定义已一致，再跑一次应直接返回（重建路径不会触发 DROP）
        ensure_index(&conn, name, ddl).unwrap();
    }

    /// 回归防线：旧版库（messages 无 model/cache 列、coding_plans 无 models、
    /// aggregators 无 current_plan_id）走完整 init_schema 必须先补列再建索引，
    /// 否则 ensure_index 引用不存在列报 "no such column"——安装包在装过旧版的
    /// 机器上打开即闪退的根因
    #[test]
    fn init_schema_on_legacy_db_migrates_before_indexing() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT, aggregator_id INTEGER NOT NULL,
                plan_id INTEGER, method TEXT NOT NULL DEFAULT '', path TEXT NOT NULL DEFAULT '',
                status INTEGER NOT NULL DEFAULT 0, request_body TEXT NOT NULL DEFAULT '',
                response_body TEXT NOT NULL DEFAULT '', prompt_tokens INTEGER NOT NULL DEFAULT 0,
                completion_tokens INTEGER NOT NULL DEFAULT 0, total_tokens INTEGER NOT NULL DEFAULT 0,
                duration_ms INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL);
            CREATE TABLE coding_plans (
                id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, base_url TEXT NOT NULL,
                auth_token TEXT NOT NULL, remark TEXT NOT NULL DEFAULT '',
                enabled INTEGER NOT NULL DEFAULT 1, created_at TEXT NOT NULL);
            CREATE TABLE aggregators (
                id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, port INTEGER NOT NULL,
                auth_token TEXT NOT NULL, strategy TEXT NOT NULL DEFAULT 'threshold_rotation',
                token_threshold INTEGER NOT NULL DEFAULT 1000000, created_at TEXT NOT NULL);
            INSERT INTO messages (aggregator_id, request_body, response_body, created_at)
                VALUES (1, 'legacy 请求体', 'legacy 响应体', '2026-01-01 00:00:00');",
        )
        .unwrap();

        init_schema(&conn).unwrap();
        init_schema(&conn).unwrap(); // 幂等

        let cols = |table: &str| -> Vec<String> {
            let mut v = Vec::new();
            let mut stmt = conn
                .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
                .unwrap();
            for r in stmt.query_map([], |row| row.get::<_, String>(0)).unwrap() {
                v.push(r.unwrap());
            }
            v
        };
        let msg = cols("messages");
        for c in [
            "model",
            "cache_read_tokens",
            "cache_creation_tokens",
            "req_ref_id",
            "req_prefix_len",
        ] {
            assert!(msg.iter().any(|x| x == c), "迁移后 messages 应有列 {c}");
        }
        // 引用两列与会话键依次追加在末尾（与新建表的列序一致，MSG_COLS 按此取列）
        let n = msg.len();
        assert_eq!(&msg[n - 3..], ["req_ref_id", "req_prefix_len", "session_key"]);
        // 旧库全部行尚未回填会话归属：部分索引收录、会话键读出为空串
        assert_eq!(session_pending_count(&conn).unwrap(), 1);
        assert!(has_pending_session_rows(&conn, 0).unwrap());
        // 回填的 O(1) 判定与游标扫描（按 id 有序、免排序）走部分索引而非
        // idx_messages_session 的 NULL 段（IS NULL 也是其首列的等值条件）
        for sql in [
            "SELECT 1 FROM messages INDEXED BY idx_messages_nosession WHERE id > 3 AND session_key IS NULL LIMIT 1",
            "SELECT COUNT(*) FROM messages INDEXED BY idx_messages_nosession WHERE session_key IS NULL",
            // 占位符填上字面量（EXPLAIN QUERY PLAN 不绑定参数）
            &SESSION_SCAN_SQL.replace("?1", "3").replace("?2", "8"),
        ] {
            let plan = plan_of(&conn, sql);
            assert!(plan.contains("idx_messages_nosession"), "{sql} -> {plan}");
            assert!(!plan.contains("TEMP B-TREE"), "{sql} -> {plan}");
        }
        assert_eq!(get_message(&conn, 1).unwrap().unwrap().session_key, "");
        for (name, _) in STAT_INDEX_DDL {
            let exists = conn
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1",
                    params![name],
                    |_| Ok(()),
                )
                .optional()
                .unwrap()
                .is_some();
            assert!(exists, "统计索引 {name} 应已建成");
        }
        // 未压缩行部分索引已建，既有明文行被收录且照常可读
        let plan = plan_of(&conn, "SELECT COUNT(*) FROM messages WHERE typeof(request_body)='text'");
        assert!(plan.contains("idx_messages_legacy"), "{plan}");
        assert_eq!(legacy_message_count(&conn).unwrap(), 1);
        let m = get_message(&conn, 1).unwrap().unwrap();
        assert_eq!(m.request_body, "legacy 请求体");
        assert_eq!(m.response_body, "legacy 响应体");
    }

    /// 回归防线：统计查询必须命中覆盖索引（idx_messages_stat_*），
    /// 防止表达式索引书写与查询失配后悄然退化为遍历溢出页链的全表扫描
    #[test]
    fn stats_queries_hit_covering_indexes() {
        let conn = mem();
        let p1 = create_plan(&conn, "p1", "https://a", "t1", "", &[]).unwrap();
        let agg = create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
            .unwrap();
        // 空表时 planner 可能选全表扫描，先插入少量行
        for i in 0..5 {
            insert_message(
                &conn,
                &NewMessage {
                    aggregator_id: agg.id,
                    plan_id: Some(p1.id),
                    method: "POST".into(),
                    path: format!("/v1/messages/{i}"),
                    status: 200,
                    request_body: "req".into(),
                    response_body: "resp".into(),
                    model: if i % 2 == 0 { "glm-4.7" } else { "claude-sonnet-5" }.into(),
                    prompt_tokens: 10,
                    completion_tokens: 5,
                    cache_read_tokens: 40,
                    cache_creation_tokens: 20,
                    total_tokens: 75,
                    duration_ms: 3,
                    session_key: String::new(),
                    session_title: None,
                },
                &BodyStore::new(),
            )
            .unwrap();
        }

        // 统计查询形状全集（与 bucket_query 实际生成的 SQL 一致，含 ORDER BY 与聚合器过滤变体）：
        // 累计 / 按聚合器 / 按计划 / 小计时间范围 / 按天 / 按月 / 按年 / 按小时 / 按模型
        let cases = [
            STATS_SELECT.to_string(),
            format!("{STATS_SELECT} WHERE aggregator_id=?1"),
            format!("{STATS_SELECT} WHERE plan_id=?1"),
            format!("{STATS_SELECT} WHERE created_at>=?1"),
            "SELECT substr(created_at,1,10) AS k, COALESCE(SUM(total_tokens),0), COUNT(*) \
             FROM messages WHERE substr(created_at,1,10)>=?1 GROUP BY k ORDER BY k"
                .to_string(),
            "SELECT substr(created_at,1,10) AS k, COALESCE(SUM(total_tokens),0), COUNT(*) \
             FROM messages WHERE aggregator_id=?1 AND substr(created_at,1,10)>=?2 \
             GROUP BY k ORDER BY k"
                .to_string(),
            "SELECT substr(created_at,1,7) AS k, COALESCE(SUM(total_tokens),0), COUNT(*) \
             FROM messages WHERE created_at>=?1 GROUP BY k ORDER BY k"
                .to_string(),
            "SELECT substr(created_at,1,7) AS k, COALESCE(SUM(total_tokens),0), COUNT(*) \
             FROM messages WHERE aggregator_id=?1 AND substr(created_at,1,10)>=?2 \
             GROUP BY k ORDER BY k"
                .to_string(),
            "SELECT substr(created_at,1,4) AS k, COALESCE(SUM(total_tokens),0), COUNT(*) \
             FROM messages GROUP BY k ORDER BY k"
                .to_string(),
            "SELECT substr(created_at,1,4) AS k, COALESCE(SUM(total_tokens),0), COUNT(*) \
             FROM messages WHERE aggregator_id=?1 GROUP BY k ORDER BY k"
                .to_string(),
            "SELECT substr(created_at,12,2) AS k, COALESCE(SUM(total_tokens),0), COUNT(*) \
             FROM messages WHERE substr(created_at,1,10)=?1 GROUP BY k \
             ORDER BY CAST(k AS INTEGER)"
                .to_string(),
            "SELECT substr(created_at,12,2) AS k, COALESCE(SUM(total_tokens),0), COUNT(*) \
             FROM messages WHERE aggregator_id=?1 AND substr(created_at,1,10)=?2 \
             GROUP BY k ORDER BY CAST(k AS INTEGER)"
                .to_string(),
            "SELECT model AS k, COALESCE(SUM(total_tokens),0), COUNT(*) \
             FROM messages GROUP BY k ORDER BY COALESCE(SUM(total_tokens),0) DESC, k"
                .to_string(),
            "SELECT model AS k, COALESCE(SUM(total_tokens),0), COUNT(*) \
             FROM messages WHERE aggregator_id=?1 GROUP BY k \
             ORDER BY COALESCE(SUM(total_tokens),0) DESC, k"
                .to_string(),
            "SELECT model AS k, COALESCE(SUM(total_tokens),0), COUNT(*) \
             FROM messages WHERE aggregator_id=?1 AND substr(created_at,1,10)>=?2 GROUP BY k \
             ORDER BY COALESCE(SUM(total_tokens),0) DESC, k"
                .to_string(),
        ];
        for sql in cases {
            // 占位符须绑定哑值才能 EXPLAIN（取一个足够早的日期下界，不影响计划选择）
            let dummies: Vec<&str> = vec!["1970-01-01"; sql.matches('?').count()];
            let plans: Vec<String> = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(rusqlite::params_from_iter(dummies), |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>>>()
                .unwrap();
            assert!(
                plans
                    .iter()
                    .any(|p| p.contains("USING COVERING INDEX idx_messages_stat")),
                "统计查询应命中覆盖索引: {sql} -> {plans:?}"
            );
        }
    }

    #[test]
    fn trip_meter() {
        let conn = mem();
        let agg = create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
            .unwrap();
        // 插入一条 total_tokens=total 的消息；created 为 Some 时改写 created_at 便于构造时间线
        let insert_at = |total: i64, created: Option<&str>| {
            insert_message(
                &conn,
                &NewMessage {
                    aggregator_id: agg.id,
                    plan_id: None,
                    method: "POST".into(),
                    path: "/v1/messages".into(),
                    status: 200,
                    request_body: "".into(),
                    response_body: "".into(),
                    model: "glm-4.7".into(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                    total_tokens: total,
                    duration_ms: 1,
                    session_key: String::new(),
                    session_title: None,
                },
                &BodyStore::new(),
            )
            .unwrap();
            if let Some(c) = created {
                conn.execute(
                    "UPDATE messages SET created_at=?1 WHERE id=(SELECT MAX(id) FROM messages)",
                    params![c],
                )
                .unwrap();
            }
        };

        // settings 读写 + 幂等覆写
        assert_eq!(get_setting(&conn, "k").unwrap(), None);
        set_setting(&conn, "k", "v1").unwrap();
        set_setting(&conn, "k", "v2").unwrap();
        assert_eq!(get_setting(&conn, "k").unwrap().as_deref(), Some("v2"));

        // 未重置：小计与累计一致，计入全部历史
        insert_at(100, Some("2001-01-01 00:00:00"));
        insert_at(50, Some("2020-06-01 12:00:00"));
        let t = trip_stats(&conn).unwrap();
        assert!(t.started_at.is_none());
        assert_eq!(t.stats.total_tokens, 150);
        assert_eq!(t.stats.requests, 2);

        // 重置：起点为当前时间；两条旧时间消息均不计入
        let t = reset_trip(&conn).unwrap();
        assert!(t.started_at.is_some());
        assert_eq!(t.stats.total_tokens, 0);
        assert_eq!(t.stats.requests, 0);

        // 起点之前的不计入，之后（落库即当前时间）的计入
        insert_at(30, Some("2001-01-01 00:00:00"));
        insert_at(70, None);
        let t = trip_stats(&conn).unwrap();
        assert_eq!(t.stats.total_tokens, 70);
        assert_eq!(t.stats.requests, 1);

        // 累计统计不受重置影响
        let g = global_stats(&conn).unwrap();
        assert_eq!(g.total_tokens, 250);
        assert_eq!(g.requests, 4);
    }

    #[test]
    fn trip_pause() {
        let conn = mem();
        let agg = create_aggregator(&conn, "g1", 8301, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
            .unwrap();
        let insert_at = |total: i64, created: &str| {
            insert_message(
                &conn,
                &NewMessage {
                    aggregator_id: agg.id,
                    plan_id: None,
                    method: "POST".into(),
                    path: "/v1/messages".into(),
                    status: 200,
                    request_body: "".into(),
                    response_body: "".into(),
                    model: "glm-4.7".into(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                    total_tokens: total,
                    duration_ms: 1,
                    session_key: String::new(),
                    session_title: None,
                },
                &BodyStore::new(),
            )
            .unwrap();
            conn.execute(
                "UPDATE messages SET created_at=?1 WHERE id=(SELECT MAX(id) FROM messages)",
                params![created],
            )
            .unwrap();
        };

        // 固定 2020 年时间线（手工写 settings，避免真实时钟秒级竞争）：
        //   00:30 计数中 A=100；01:00 暂停（P=10）；02:00 暂停期间 B=50；
        //   03:00 恢复（R=20）；04:00 恢复后 C=70
        set_setting(&conn, SETTING_TRIP_STARTED_AT, "2020-01-01 00:00:00").unwrap();
        insert_at(100, "2020-01-01 00:30:00");
        let t = trip_stats(&conn).unwrap();
        assert!(!t.paused);
        assert_eq!(t.stats.total_tokens, 100);

        // 暂停：冻结在 01:00 之前，之后的消息不计入
        set_setting(&conn, SETTING_TRIP_PAUSED_AT, "2020-01-01 01:00:00").unwrap();
        insert_at(10, "2020-01-01 01:00:00"); // 暂停瞬间（含）
        insert_at(50, "2020-01-01 02:00:00"); // 暂停期间
        let t = trip_stats(&conn).unwrap();
        assert!(t.paused);
        assert_eq!(t.stats.total_tokens, 100);
        assert_eq!(t.stats.requests, 1);

        // 继续：闭合区间 [01:00, 03:00)，区间内消息不补计；恢复瞬间及之后的计入
        set_setting(
            &conn,
            SETTING_TRIP_PAUSES,
            "[[\"2020-01-01 01:00:00\",\"2020-01-01 03:00:00\"]]",
        )
        .unwrap();
        delete_setting(&conn, SETTING_TRIP_PAUSED_AT).unwrap();
        insert_at(20, "2020-01-01 03:00:00"); // 恢复瞬间（含）
        insert_at(70, "2020-01-01 04:00:00");
        let t = trip_stats(&conn).unwrap();
        assert!(!t.paused);
        assert_eq!(t.stats.total_tokens, 190);
        assert_eq!(t.stats.requests, 3);

        // 累计统计不受暂停影响（双轨）
        let g = global_stats(&conn).unwrap();
        assert_eq!(g.total_tokens, 250);
        assert_eq!(g.requests, 5);

        // toggle 状态机（真实时钟，只断言状态与区间记录，不断言 token 边界）
        let t = toggle_trip_pause(&conn).unwrap();
        assert!(t.paused);
        let t = toggle_trip_pause(&conn).unwrap();
        assert!(!t.paused);
        let raw = get_setting(&conn, SETTING_TRIP_PAUSES).unwrap().unwrap();
        let pauses: Vec<(String, String)> = serde_json::from_str(&raw).unwrap();
        assert_eq!(pauses.len(), 2, "手工区间 + toggle 闭合区间");

        // 暂停中重置：清零并回到计数中，暂停状态一并清除
        toggle_trip_pause(&conn).unwrap();
        let t = reset_trip(&conn).unwrap();
        assert!(!t.paused);
        assert_eq!(t.stats.total_tokens, 0);
        assert!(get_setting(&conn, SETTING_TRIP_PAUSED_AT)
            .unwrap()
            .is_none());
        assert!(get_setting(&conn, SETTING_TRIP_PAUSES).unwrap().is_none());
    }

    #[test]
    fn delete_cascades_bindings() {
        let conn = mem();
        let p1 = create_plan(&conn, "p1", "https://a", "t1", "", &[]).unwrap();
        let p2 = create_plan(&conn, "p2", "https://b", "t2", "", &[]).unwrap();
        let agg1 = create_aggregator(&conn, "g1", 8300, "cpm-1", 100, STRATEGY_THRESHOLD_ROTATION)
            .unwrap();
        let agg2 = create_aggregator(&conn, "g2", 8301, "cpm-2", 100, STRATEGY_THRESHOLD_ROTATION)
            .unwrap();

        // 删除计划：其在所有聚合器下的绑定一并解除
        set_aggregator_plans(&conn, agg1.id, &[p1.id, p2.id]).unwrap();
        set_aggregator_plans(&conn, agg2.id, &[p1.id]).unwrap();
        assert_eq!(delete_plan(&conn, p1.id).unwrap(), 1);
        assert_eq!(
            list_bindings(&conn, agg1.id).unwrap().len(),
            1,
            "agg1 应只剩 p2"
        );
        assert!(
            list_bindings(&conn, agg2.id).unwrap().is_empty(),
            "agg2 绑定应全部解除"
        );

        // 删除聚合器：其下绑定解除，其他聚合器不受影响
        set_aggregator_plans(&conn, agg1.id, &[p2.id]).unwrap();
        assert_eq!(delete_aggregator(&conn, agg2.id).unwrap(), 1);
        assert!(list_bindings(&conn, agg2.id).unwrap().is_empty());
        assert_eq!(
            list_bindings(&conn, agg1.id).unwrap().len(),
            1,
            "agg1 的绑定不应受影响"
        );
    }

    #[test]
    fn monthly_cutoff_handles_month_end_and_year_boundary() {
        let date = |y, m, d| chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap();
        assert_eq!(monthly_cutoff(date(2026, 3, 31), 2), date(2026, 2, 1));
        assert_eq!(monthly_cutoff(date(2026, 12, 31), 12), date(2026, 1, 1));
        assert_eq!(monthly_cutoff(date(2026, 1, 15), 2), date(2025, 12, 1));
        assert_eq!(monthly_cutoff(date(2026, 5, 20), 1), date(2026, 5, 1));
        assert_eq!(monthly_cutoff(date(2026, 5, 20), 0), date(2026, 5, 1));
    }

    #[test]
    fn monthly_and_yearly_stats() {
        use chrono::Datelike;

        let conn = mem();
        let agg1 = create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
            .unwrap();
        let agg2 = create_aggregator(&conn, "g2", 8301, "cpm-y", 100, STRATEGY_THRESHOLD_ROTATION)
            .unwrap();
        let this_month = chrono::Local::now().date_naive().with_day(1).unwrap();
        let prev_month = this_month
            .checked_sub_months(chrono::Months::new(1))
            .unwrap();
        let old_month = this_month
            .checked_sub_months(chrono::Months::new(36))
            .unwrap();

        let insert_at = |aggregator_id: i64, created: chrono::NaiveDate, base: i64| {
            insert_message(
                &conn,
                &NewMessage {
                    aggregator_id,
                    plan_id: None,
                    method: "POST".into(),
                    path: "/v1/messages".into(),
                    status: 200,
                    request_body: "req".into(),
                    response_body: "resp".into(),
                    model: "glm-4.7".into(),
                    prompt_tokens: base,
                    completion_tokens: base + 10,
                    cache_read_tokens: base + 20,
                    cache_creation_tokens: base + 30,
                    total_tokens: 4 * base + 60,
                    duration_ms: 1,
                    session_key: String::new(),
                    session_title: None,
                },
                &BodyStore::new(),
            )
            .unwrap();
            conn.execute(
                "UPDATE messages SET created_at=?1 WHERE id=(SELECT MAX(id) FROM messages)",
                params![created.format("%Y-%m-%d 12:00:00").to_string()],
            )
            .unwrap();
        };
        insert_at(agg1.id, this_month, 1);
        insert_at(agg1.id, this_month, 2);
        insert_at(agg1.id, prev_month, 4);
        insert_at(agg2.id, this_month, 8);
        insert_at(agg1.id, old_month, 16);

        // base_sum 与请求数可唯一确定五项 Token 的期望合计，避免字段错序仍碰巧通过。
        let assert_usage = |b: &StatsBucket, base_sum: i64, requests: i64| {
            assert_eq!(b.prompt_tokens, base_sum);
            assert_eq!(b.completion_tokens, base_sum + 10 * requests);
            assert_eq!(b.cache_read_tokens, base_sum + 20 * requests);
            assert_eq!(b.cache_creation_tokens, base_sum + 30 * requests);
            assert_eq!(b.total_tokens, 4 * base_sum + 60 * requests);
            assert_eq!(b.requests, requests);
        };
        fn bucket<'a>(rows: &'a [StatsBucket], key: String) -> &'a StatsBucket {
            rows.iter().find(|b| b.key == key).unwrap_or_else(|| {
                panic!(
                    "缺少统计桶 {key}: {:?}",
                    rows.iter().map(|b| &b.key).collect::<Vec<_>>()
                )
            })
        }

        let monthly = stats_monthly(&conn, Some(agg1.id), 2).unwrap();
        assert_eq!(monthly.len(), 2, "36 个月前的记录应被 cutoff 排除");
        assert_eq!(monthly[0].key, prev_month.format("%Y-%m").to_string());
        assert_eq!(monthly[1].key, this_month.format("%Y-%m").to_string());
        assert_usage(&monthly[0], 4, 1);
        assert_usage(&monthly[1], 3, 2);

        // 全部聚合器包含 agg2；指定未知聚合器则为空。
        let all_monthly = stats_monthly(&conn, None, 2).unwrap();
        assert_usage(
            bucket(&all_monthly, this_month.format("%Y-%m").to_string()),
            11,
            3,
        );
        assert!(stats_monthly(&conn, Some(agg1.id + agg2.id + 100), 2)
            .unwrap()
            .is_empty());

        let yearly = stats_yearly(&conn, Some(agg1.id)).unwrap();
        let current_year = this_month.year();
        let same_year = prev_month.year() == current_year;
        assert_eq!(
            yearly.len(),
            if same_year { 2 } else { 3 },
            "只返回真实年份桶"
        );
        let keys = yearly.iter().map(|b| b.key.clone()).collect::<Vec<_>>();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        assert_usage(
            bucket(&yearly, current_year.to_string()),
            if same_year { 7 } else { 3 },
            if same_year { 3 } else { 2 },
        );
        assert_usage(bucket(&yearly, old_month.year().to_string()), 16, 1);
        if !same_year {
            assert_usage(bucket(&yearly, prev_month.year().to_string()), 4, 1);
        }

        let all_yearly = stats_yearly(&conn, None).unwrap();
        assert_usage(
            bucket(&all_yearly, current_year.to_string()),
            if same_year { 15 } else { 11 },
            if same_year { 4 } else { 3 },
        );
        assert!(stats_yearly(&conn, Some(agg1.id + agg2.id + 100))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn grouped_stats_and_migration() {
        let conn = mem();
        let p1 = create_plan(&conn, "p1", "https://a", "t1", "", &[]).unwrap();
        let agg = create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
            .unwrap();
        // NewMessage 不含 created_at（落库固定用 now_str），插入后用 SQL 改写时间
        let mk = |model: &str, created: &str, prompt: i64, completion: i64| {
            (
                NewMessage {
                    aggregator_id: agg.id,
                    plan_id: Some(p1.id),
                    method: "POST".into(),
                    path: "/v1/messages".into(),
                    status: 200,
                    request_body: "req".into(),
                    response_body: "resp".into(),
                    model: model.into(),
                    prompt_tokens: prompt,
                    completion_tokens: completion,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                    total_tokens: prompt + completion,
                    duration_ms: 1,
                    session_key: String::new(),
                    session_title: None,
                },
                created.to_string(),
            )
        };
        let insert_at = |m: NewMessage, created: String| {
            insert_message(&conn, &m, &BodyStore::new()).unwrap();
            conn.execute(
                "UPDATE messages SET created_at=?1 WHERE id=(SELECT MAX(id) FROM messages)",
                params![created],
            )
            .unwrap();
        };
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let (m, c) = mk("glm-4.7", &format!("{today} 09:30:00"), 100, 50);
        insert_at(m, c);
        let (m, c) = mk("glm-4.7", &format!("{today} 21:05:00"), 200, 100);
        insert_at(m, c);
        let (m, c) = mk("claude-sonnet-5", &format!("{today} 14:00:00"), 10, 5);
        insert_at(m, c);
        let (m, c) = mk("glm-4.7", "2001-01-01 08:00:00", 999, 1); // 超出时间范围
        insert_at(m, c);

        // 按天：cutoff 之外的不计入
        let days = stats_daily(&conn, None, 1).unwrap();
        assert_eq!(days.len(), 1);
        assert_eq!(days[0].key, today);
        assert_eq!(days[0].total_tokens, 100 + 50 + 200 + 100 + 10 + 5);
        assert_eq!(days[0].requests, 3);

        // 按小时：09 点与 21 点
        let hours = stats_hourly(&conn, None, &today).unwrap();
        assert_eq!(hours.len(), 3);
        assert_eq!(hours[0].key, "09");
        assert_eq!(hours[0].total_tokens, 150);
        assert_eq!(hours[2].key, "21");
        assert_eq!(hours[2].total_tokens, 300);

        // 按模型：按总量倒序，glm-4.7（含 cutoff 外的 1000）在前
        let models = stats_by_model(&conn, None, None).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].key, "glm-4.7");
        assert_eq!(models[0].total_tokens, 150 + 300 + 1000);
        assert_eq!(models[1].key, "claude-sonnet-5");
        assert_eq!(models[1].requests, 1);

        // 按模型 + 近 1 天：cutoff 外的 1000 不计入
        let models = stats_by_model(&conn, None, Some(1)).unwrap();
        assert_eq!(models[0].key, "glm-4.7");
        assert_eq!(models[0].total_tokens, 150 + 300);

        // 聚合器过滤（其他聚合器 id 应为空）
        assert!(stats_daily(&conn, Some(agg.id + 100), 1)
            .unwrap()
            .is_empty());

        // 日期按字面量绑定：含 SQL 特殊字符的 date 不会被执行为语法
        let evil = format!("{today}' OR '1'='1");
        assert!(stats_hourly(&conn, None, &evil).unwrap().is_empty());

        // 迁移：旧库（无 model 列）打开后自动补列
        let old = Connection::open_in_memory().unwrap();
        old.execute_batch(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT, aggregator_id INTEGER NOT NULL,
                plan_id INTEGER, method TEXT NOT NULL DEFAULT '', path TEXT NOT NULL DEFAULT '',
                status INTEGER NOT NULL DEFAULT 0, request_body TEXT NOT NULL DEFAULT '',
                response_body TEXT NOT NULL DEFAULT '', prompt_tokens INTEGER NOT NULL DEFAULT 0,
                completion_tokens INTEGER NOT NULL DEFAULT 0, total_tokens INTEGER NOT NULL DEFAULT 0,
                duration_ms INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL);
            CREATE TABLE coding_plans (
                id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, base_url TEXT NOT NULL,
                auth_token TEXT NOT NULL, remark TEXT NOT NULL DEFAULT '',
                enabled INTEGER NOT NULL DEFAULT 1, created_at TEXT NOT NULL);
            CREATE TABLE aggregators (
                id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, port INTEGER NOT NULL,
                auth_token TEXT NOT NULL, strategy TEXT NOT NULL DEFAULT 'threshold_rotation',
                token_threshold INTEGER NOT NULL DEFAULT 1000000, created_at TEXT NOT NULL);",
        )
        .unwrap();
        migrate(&old).unwrap();
        migrate(&old).unwrap(); // 幂等
        let table_cols = |table: &str| -> Vec<String> {
            let mut cols: Vec<String> = Vec::new();
            let mut stmt = old
                .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
                .unwrap();
            let rows = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap();
            for r in rows {
                cols.push(r.unwrap());
            }
            cols
        };
        for c in ["model", "cache_read_tokens", "cache_creation_tokens"] {
            assert!(
                table_cols("messages").iter().any(|x| x == c),
                "迁移后 messages 应有列 {c}"
            );
        }
        assert!(
            table_cols("coding_plans").iter().any(|x| x == "models"),
            "迁移后 coding_plans 应有 models 列"
        );
        assert!(
            table_cols("aggregators")
                .iter()
                .any(|x| x == "current_plan_id"),
            "迁移后 aggregators 应有 current_plan_id 列"
        );
        old.execute(
            "INSERT INTO messages (aggregator_id, created_at) VALUES (1, '2026-08-17 10:00:00')",
            [],
        )
        .unwrap();
        let buckets = stats_by_model(&old, None, None).unwrap();
        assert_eq!(buckets[0].key, ""); // 旧行 model 为空串
    }

    #[test]
    fn strategy_and_current_plan() {
        assert!(is_known_strategy(STRATEGY_THRESHOLD_ROTATION));
        assert!(is_known_strategy(STRATEGY_MODEL_MATCH));
        assert!(!is_known_strategy("model-match"));
        assert!(!is_known_strategy(""));

        let conn = mem();
        let p1 = create_plan(&conn, "p1", "https://a", "t1", "", &[]).unwrap();
        let p2 = create_plan(&conn, "p2", "https://b", "t2", "", &[]).unwrap();
        let agg = create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_MODEL_MATCH).unwrap();
        assert_eq!(agg.strategy, STRATEGY_MODEL_MATCH);
        assert!(agg.current_plan_id.is_none(), "新建聚合器未设置当前计划");

        // 设置当前计划；db 层 update_aggregator 不触碰 current_plan_id
        // （显式切换策略时是否清除由命令层决定）
        assert!(set_current_plan(&conn, agg.id, p1.id).unwrap());
        let got = get_aggregator(&conn, agg.id).unwrap().unwrap();
        assert_eq!(got.current_plan_id, Some(p1.id));
        update_aggregator(&conn, agg.id, "g1x", 8301, 200, STRATEGY_THRESHOLD_ROTATION).unwrap();
        let got = get_aggregator(&conn, agg.id).unwrap().unwrap();
        assert_eq!(got.name, "g1x");
        assert_eq!(got.strategy, STRATEGY_THRESHOLD_ROTATION);
        assert_eq!(
            got.current_plan_id,
            Some(p1.id),
            "改策略/阈值不应清掉当前计划"
        );

        // 覆盖切换；清除；聚合器不存在返回 false
        assert!(set_current_plan(&conn, agg.id, p2.id).unwrap());
        let got = get_aggregator(&conn, agg.id).unwrap().unwrap();
        assert_eq!(got.current_plan_id, Some(p2.id));
        assert!(!set_current_plan(&conn, agg.id + 100, p1.id).unwrap());
        assert!(!clear_current_plan(&conn, agg.id + 100).unwrap());
        assert!(clear_current_plan(&conn, agg.id).unwrap());
        let got = get_aggregator(&conn, agg.id).unwrap().unwrap();
        assert_eq!(got.current_plan_id, None, "清除后恢复自动轮转");
        let _ = p2;
    }

    // -----------------------------------------------------------------------
    // 消息体编码存储：写入 / 读取 / 清空 / 回填
    // -----------------------------------------------------------------------

    /// EXPLAIN QUERY PLAN 的明细行
    fn plan_of(conn: &Connection, sql: &str) -> String {
        conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap()
            .join(" | ")
    }

    fn new_msg(aggregator_id: i64, req: &str, resp: &str) -> NewMessage {
        NewMessage {
            aggregator_id,
            plan_id: None,
            method: "POST".into(),
            path: "/v1/messages".into(),
            status: 200,
            request_body: req.into(),
            response_body: resp.into(),
            model: "glm-4.7".into(),
            prompt_tokens: 1,
            completion_tokens: 1,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            total_tokens: 2,
            duration_ms: 1,
            session_key: String::new(),
            session_title: None,
        }
    }

    /// 旧库形态的明文行：绕过 insert_message，以 TEXT 原样落库
    fn insert_legacy(conn: &Connection, aggregator_id: i64, req: &str, resp: &str) -> i64 {
        conn.execute(
            "INSERT INTO messages (aggregator_id, method, path, request_body, response_body,
                                   model, total_tokens, duration_ms, created_at)
             VALUES (?1,'POST','/v1/messages',?2,?3,'glm-4.7',1,1,'2026-01-01 00:00:00')",
            params![aggregator_id, req, resp],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// 可压缩的伪正文（字母循环），seed 决定相位：不同 seed 的正文首字节即不同
    fn filler(len: usize, seed: u8) -> String {
        (0..len)
            .map(|i| (b'a' + ((i as u8).wrapping_mul(7).wrapping_add(seed)) % 26) as char)
            .collect()
    }

    /// 一行的请求体引用 (req_ref_id, req_prefix_len)
    fn req_ref(conn: &Connection, id: i64) -> (Option<i64>, Option<i64>) {
        conn.query_row(
            "SELECT req_ref_id, req_prefix_len FROM messages WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    /// 全部消息的请求体+响应体落库字节数
    fn stored_bytes(conn: &Connection) -> i64 {
        conn.query_row(
            "SELECT COALESCE(SUM(octet_length(request_body) + octet_length(response_body)),0)
             FROM messages",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// 断言全部行的请求体引用都指向同一聚合器的更早行（引用闭包不变量）
    fn assert_refs_closed(conn: &Connection) -> usize {
        let mut stmt = conn
            .prepare(
                "SELECT m.id, m.req_ref_id FROM messages m
                 LEFT JOIN messages p ON p.id = m.req_ref_id
                 WHERE m.req_ref_id IS NOT NULL
                   AND (p.id IS NULL OR p.aggregator_id <> m.aggregator_id OR p.id >= m.id)",
            )
            .unwrap();
        let broken = stmt
            .query_map([], |r| r.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert!(broken.is_empty(), "这些行的引用越出了同聚合器的更早行：{broken:?}");
        conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE req_ref_id IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn insert_and_get_message_roundtrip_blob_vs_legacy() {
        let conn = mem();
        let agg =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let store = BodyStore::new();
        let long = filler(100_000, 0);
        let bodies = ["req", "", "{}", long.as_str()];
        let ids: Vec<i64> = bodies
            .iter()
            .map(|req| insert_message(&conn, &new_msg(agg.id, req, "resp"), &store).unwrap().0)
            .collect();

        // 新行一律 BLOB：极短的走原始字节（1 字节标签 + 原文）、空体为空 BLOB、
        // 可压缩的走 zstd
        for (id, req) in ids.iter().zip(bodies) {
            let (kind, len): (String, i64) = conn
                .query_row(
                    "SELECT typeof(request_body), octet_length(request_body) FROM messages WHERE id=?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(kind, "blob");
            if req.is_empty() {
                assert_eq!(len, 0);
            } else if req.len() < 16 {
                assert_eq!(len, req.len() as i64 + 1);
            } else {
                assert!(len * 2 < req.len() as i64, "压缩后应显著变小：{len}");
            }
        }
        for (id, req) in ids.iter().zip(bodies) {
            let m = get_message(&conn, *id).unwrap().unwrap();
            assert_eq!(m.request_body, req);
            assert_eq!(m.response_body, "resp");
            assert_eq!(req_ref(&conn, *id).0, None, "不足 16KB 的体不建增量");
        }

        // 旧库明文行（TEXT）照常读出，且只把明文行算作未压缩
        let legacy = insert_legacy(&conn, agg.id, "legacy 请求体", "legacy 响应体");
        let m = get_message(&conn, legacy).unwrap().unwrap();
        assert_eq!(m.request_body, "legacy 请求体");
        assert_eq!(m.response_body, "legacy 响应体");
        assert_eq!(legacy_message_count(&conn).unwrap(), 1);
        assert!(has_legacy_rows(&conn, 0).unwrap());
        assert!(!has_legacy_rows(&conn, legacy).unwrap());
        assert!(get_message(&conn, legacy + 100).unwrap().is_none());
    }

    /// 回归防线：未压缩行的判断/计数/回填扫描必须命中部分索引，
    /// 否则在数十 GB 的库上退化为遍历溢出页链的全表扫描
    #[test]
    fn legacy_queries_use_partial_index() {
        let conn = mem();
        let agg =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        for i in 0..5 {
            insert_legacy(&conn, agg.id, &format!("r{i}"), "p");
        }
        for sql in [
            "SELECT COUNT(*) FROM messages WHERE typeof(request_body)='text'",
            "SELECT 1 FROM messages WHERE id > 3 AND typeof(request_body)='text' LIMIT 1",
            "SELECT id FROM messages WHERE id > 3 AND typeof(request_body)='text' ORDER BY id LIMIT 8",
        ] {
            let plan = plan_of(&conn, sql);
            assert!(plan.contains("idx_messages_legacy"), "{sql} -> {plan}");
        }
    }

    #[test]
    fn get_message_chain_roundtrip() {
        let conn = mem();
        let a1 =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let a2 =
            create_aggregator(&conn, "g2", 8301, "cpm-y", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let store = BodyStore::new();
        // 两个聚合器各有一条逐轮增长的会话，行交错落库
        let sys1 = filler(64 * 1024, 0);
        let sys2 = filler(64 * 1024, 1);
        let mut expected = Vec::new();
        for turn in 0..6 {
            for (agg, sys) in [(&a1, &sys1), (&a2, &sys2)] {
                let req = format!("{sys}\n[turn {turn}]{}", "对话内容".repeat(200));
                let id = insert_message(&conn, &new_msg(agg.id, &req, "r"), &store)
                    .unwrap()
                    .0;
                expected.push((id, req));
            }
        }
        for (id, req) in &expected {
            assert_eq!(get_message(&conn, *id).unwrap().unwrap().request_body, *req);
        }
        // 每个聚合器首行整条，其后均为增量
        let roots = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE req_ref_id IS NULL",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(roots, 2);
        assert_eq!(assert_refs_closed(&conn), expected.len() - 2);
    }

    #[test]
    fn get_message_degrades_on_dangling_ref() {
        let conn = mem();
        let agg =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let store = BodyStore::new();
        let sys = filler(64 * 1024, 0);
        let id = |suffix: &str| {
            insert_message(&conn, &new_msg(agg.id, &format!("{sys} {suffix}"), "r"), &store)
                .unwrap()
                .0
        };
        let root = id("root");
        let child = id("child");
        let grand = id("childgrand");
        // 公共前缀：root/child 到 " " 为止；child/grand 到 " child" 为止
        let prefix = (sys.len() + 1) as i64;
        assert_eq!(req_ref(&conn, child), (Some(root), Some(prefix)));
        assert_eq!(req_ref(&conn, grand), (Some(child), Some(prefix + 5)));

        // 来源行比记录的前缀长度短（标记点名直接来源行；正文不报错，
        // 为「来源行全文 + 自有后缀」）。改回正确长度即恢复
        let great = id("childgrand2");
        assert_eq!(req_ref(&conn, great), (Some(grand), Some(prefix + 10)));
        let full = format!("{sys} childgrand2");
        assert_eq!(get_message(&conn, great).unwrap().unwrap().request_body, full);
        conn.execute(
            "UPDATE messages SET req_prefix_len=999999 WHERE id=?1",
            params![great],
        )
        .unwrap();
        let m = get_message(&conn, great).unwrap().unwrap().request_body;
        assert_eq!(
            m,
            format!(
                "…[引用的请求体 #{grand} 比记录的前缀长度短，前 999999 字节不完整]\n{full}"
            )
        );
        conn.execute(
            "UPDATE messages SET req_prefix_len=?2 WHERE id=?1",
            params![great, prefix + 10],
        )
        .unwrap();
        assert_eq!(get_message(&conn, great).unwrap().unwrap().request_body, full);

        // 根行不在了（正常路径不会发生——按聚合器清空删的是完整闭包；
        // 此处模拟库被异常改动）：不报错，以标记开头 + 仍可还原的后缀
        conn.execute("DELETE FROM messages WHERE id=?1", params![root])
            .unwrap();
        let gone = format!("…[引用的请求体 #{root} 已不存在，前 {prefix} 字节无法恢复]\n");
        assert_eq!(
            get_message(&conn, great).unwrap().unwrap().request_body,
            format!("{gone}childgrand2"),
            "多层同断一个断点：标记只出一次，各层后缀依次拼上"
        );
        assert_eq!(
            get_message(&conn, child).unwrap().unwrap().request_body,
            format!("{gone}child")
        );

        // 数据损坏：解码错误出现在正文标记里，详情其余字段照常
        conn.execute(
            "UPDATE messages SET request_body=X'7F00', response_body=X'0105' WHERE id=?1",
            params![child],
        )
        .unwrap();
        let m = get_message(&conn, child).unwrap().unwrap();
        assert!(m.request_body.starts_with("…[请求/响应体数据损坏：未知编码标签 0x7f]"));
        assert!(m.response_body.starts_with("…[请求/响应体数据损坏：缺少长度前缀]"));
        assert_eq!(m.status, 200);

        // 引用成环：跳数到顶即停，不会死循环
        let a = id("cycle-a");
        let b = id("cycle-b");
        conn.execute("UPDATE messages SET req_ref_id=?2 WHERE id=?1", params![a, b])
            .unwrap();
        conn.execute(
            "UPDATE messages SET req_ref_id=?2, req_prefix_len=100 WHERE id=?1",
            params![b, a],
        )
        .unwrap();
        let m = get_message(&conn, b).unwrap().unwrap().request_body;
        assert!(m.starts_with("…[引用链过长（超过 256 层）"), "{m}");
    }

    #[test]
    fn clear_messages_keeps_refs_closed() {
        let conn = mem();
        let a1 =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let a2 =
            create_aggregator(&conn, "g2", 8301, "cpm-y", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let store = BodyStore::new();
        let sys1 = filler(64 * 1024, 0);
        let sys2 = filler(64 * 1024, 1);
        let mut kept = Vec::new();
        for turn in 0..4 {
            for (agg, sys) in [(&a1, &sys1), (&a2, &sys2)] {
                let req = format!("{sys} [turn {turn}]{}", "内容".repeat(500));
                let id = insert_message(&conn, &new_msg(agg.id, &req, "r"), &store)
                    .unwrap()
                    .0;
                if agg.id == a2.id {
                    kept.push((id, req));
                }
            }
        }
        assert_eq!(assert_refs_closed(&conn), 6);

        // 按聚合器清空：删掉的是完整引用闭包，另一聚合器的详情不受影响
        assert_eq!(clear_messages(&conn, Some(a1.id), &store).unwrap(), 4);
        for (id, req) in &kept {
            assert_eq!(get_message(&conn, *id).unwrap().unwrap().request_body, *req);
        }
        // 缓存随之清空：该聚合器之后的新行不会引用已删除的行
        let req = format!("{sys1} after clear");
        let id = insert_message(&conn, &new_msg(a1.id, &req, "r"), &store)
            .unwrap()
            .0;
        assert_eq!(req_ref(&conn, id).0, None);
        assert_eq!(get_message(&conn, id).unwrap().unwrap().request_body, req);

        // 全部清空
        assert_eq!(clear_messages(&conn, None, &store).unwrap(), kept.len() + 1);
        assert_eq!(legacy_message_count(&conn).unwrap(), 0);
        assert!(list_messages(&conn, None, 10, 0).unwrap().1.is_empty());
    }

    #[test]
    fn compress_batch_lossless_idempotent() {
        let conn = mem();
        let a1 =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let a2 =
            create_aggregator(&conn, "g2", 8301, "cpm-y", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        // 旧库明文行：逐轮增长的会话、完全重复的体、空体、带截断标记的体、多聚合器
        let sys = filler(64 * 1024, 0);
        let mut expected = Vec::new();
        let mut add = |agg: i64, req: String, resp: String| {
            let id = insert_legacy(&conn, agg, &req, &resp);
            expected.push((id, req, resp));
        };
        for turn in 0..5 {
            add(a1.id, format!("{sys}[turn {turn}]{}", "正文".repeat(300)), format!("resp {turn}"));
        }
        add(a1.id, format!("{sys}[turn 0]{}", "正文".repeat(300)), "dup".into());
        add(a1.id, String::new(), String::new());
        add(a1.id, "{\"a\":1}\n…[已截断]".into(), "x".repeat(50_000));
        for turn in 0..3 {
            add(a2.id, format!("{}[b {turn}]", filler(20 * 1024, 3)), "b".into());
        }
        let before = stored_bytes(&conn);
        assert_eq!(legacy_message_count(&conn).unwrap(), expected.len() as i64);

        // 字节预算小于单行：每批一行，多批跑完；中途可续跑（缓存跨批复用）
        let cache = BodyStore::new();
        let mut cursor = 0;
        let (mut rows, mut bytes_in, mut bytes_out) = (0, 0, 0);
        for _ in 0..100 {
            let step = compress_batch(&conn, cursor, 3, 8 * 1024, 3, &cache).unwrap();
            assert!(step.rows <= 3);
            assert!(step.rows > 0, "未完成却没有进展");
            rows += step.rows;
            bytes_in += step.bytes_in;
            bytes_out += step.bytes_out;
            if step.finished {
                break;
            }
            cursor = step.cursor;
        }
        assert_eq!(rows, expected.len());
        assert_eq!(legacy_message_count(&conn).unwrap(), 0);
        assert_eq!(bytes_in as i64, before);
        assert_eq!(bytes_out as i64, stored_bytes(&conn));
        assert!(bytes_out * 4 < before as usize, "压缩后应显著变小：{before} -> {bytes_out}");

        // 无损：逐行与回填前逐字节一致
        for (id, req, resp) in &expected {
            let m = get_message(&conn, *id).unwrap().unwrap();
            assert_eq!(&m.request_body, req, "消息 {id} 请求体");
            assert_eq!(&m.response_body, resp, "消息 {id} 响应体");
        }
        // 全部改为 BLOB；会话行成为增量链，引用不越出同聚合器的更早行
        let text_left = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE typeof(request_body) <> 'blob'
                     OR typeof(response_body) <> 'blob'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(text_left, 0);
        assert!(assert_refs_closed(&conn) >= 4);

        // 幂等：再跑一遍无事可做，数据不变
        let step = compress_batch(&conn, 0, 100, 1 << 30, 3, &BodyStore::new()).unwrap();
        assert_eq!(
            step,
            CompressStep {
                cursor: 0,
                rows: 0,
                bytes_in: 0,
                bytes_out: 0,
                finished: true
            }
        );
        for (id, req, resp) in &expected {
            let m = get_message(&conn, *id).unwrap().unwrap();
            assert_eq!(&m.request_body, req);
            assert_eq!(&m.response_body, resp);
        }
    }

    #[test]
    fn compress_batch_verifies_source_row_exists() {
        // 回填缓存跨批保留：批间被删掉的行仍在缓存里，下一批可能选中它——
        // 落库前确认来源行还在，不在就存整条
        let conn = mem();
        let agg =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let sys = filler(64 * 1024, 0);
        let p = insert_legacy(&conn, agg.id, &format!("{sys} P"), "r");
        let q = insert_legacy(&conn, agg.id, &format!("{sys} Q"), "r");

        let cache = BodyStore::new();
        let step = compress_batch(&conn, 0, 1, 1 << 30, 3, &cache).unwrap();
        assert_eq!((step.rows, step.cursor, step.finished), (1, p, false));
        assert_eq!(req_ref(&conn, p).0, None);
        conn.execute("DELETE FROM messages WHERE id=?1", params![p]).unwrap();

        let step = compress_batch(&conn, step.cursor, 100, 1 << 30, 3, &cache).unwrap();
        assert!(step.finished);
        assert_eq!(req_ref(&conn, q).0, None);
        assert_eq!(
            get_message(&conn, q).unwrap().unwrap().request_body,
            format!("{sys} Q")
        );
    }

    #[test]
    fn storage_stats_reports_freelist() {
        let conn = mem();
        let agg =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let big = filler(200 * 1024, 0);
        for i in 0..4 {
            insert_legacy(&conn, agg.id, &format!("{big}{i}"), &"x".repeat(50_000));
        }
        let s = storage_stats(&conn).unwrap();
        assert_eq!(s.page_size, 4096);
        assert_eq!(s.legacy_rows, 4);
        assert_eq!(s.freelist_count, 0);
        assert_eq!(s.reclaimable_bytes(), 0);
        let file = s.file_bytes();
        assert!(file > 800_000, "四个 250KB 的明文行应占约 1MB：{file}");

        // 回填把行改小：腾出的页进空闲表，整理（VACUUM）前文件不会自己变小
        let step = compress_batch(&conn, 0, 100, 1 << 30, 3, &BodyStore::new()).unwrap();
        assert!(step.finished);
        let s = storage_stats(&conn).unwrap();
        assert_eq!(s.legacy_rows, 0);
        assert!(s.file_bytes() >= file);
        assert!(
            s.reclaimable_bytes() > file / 2,
            "大部分页应已空闲：可回收 {} / {file}",
            s.reclaimable_bytes()
        );
    }

    /// 整理途中被取消：SQLite 原子回滚，页统计与内容不变、temp_store 复原；
    /// 之后正常整理才把空闲页还给文件
    #[test]
    fn vacuum_interrupted_midway_keeps_db_intact() {
        let conn = mem();
        let agg =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let big = filler(200 * 1024, 0);
        let mut rows = Vec::new();
        for i in 0..6 {
            let req = format!("{big}{i}");
            let id = insert_legacy(&conn, agg.id, &req, "p");
            rows.push((id, req));
        }
        compress_batch(&conn, 0, 100, 1 << 30, 3, &BodyStore::new()).unwrap();
        let before = storage_stats(&conn).unwrap();
        let total = list_messages(&conn, None, 100, 0).unwrap().0;

        // 标志已置位 + 回调间隔最小：VACUUM 一开始即被打断
        assert!(!vacuum(&conn, Arc::new(AtomicBool::new(true)), 1).unwrap());

        assert_eq!(storage_stats(&conn).unwrap(), before, "中断的 VACUUM 不改变页统计");
        assert_eq!(list_messages(&conn, None, 100, 0).unwrap().0, total);
        for (id, req) in &rows {
            assert_eq!(get_message(&conn, *id).unwrap().unwrap().request_body, *req);
        }
        let temp_store: i64 = conn
            .query_row("PRAGMA temp_store", [], |r| r.get(0))
            .unwrap();
        assert_eq!(temp_store, 2, "应恢复为 MEMORY");
        let check: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok");

        assert!(vacuum(&conn, Arc::new(AtomicBool::new(false)), 50_000).unwrap());
        let s = storage_stats(&conn).unwrap();
        assert_eq!(s.freelist_count, 0);
        assert!(s.file_bytes() < before.file_bytes());
        assert_eq!(list_messages(&conn, None, 100, 0).unwrap().0, total);
    }

    // -----------------------------------------------------------------------
    // 会话归属
    // -----------------------------------------------------------------------

    /// 带会话标识的请求体：system 打头（可大可小，用于制造前缀关系），metadata 在尾部
    fn sess_body(sys: &str, messages: &str, sess: Option<&str>) -> String {
        let meta = match sess {
            Some(s) => format!(r#","metadata":{{"user_id":"{{\"session_id\":\"{s}\"}}"}}"#),
            None => String::new(),
        };
        format!(r#"{{"system":"{sys}","messages":[{messages}]{meta}}}"#)
    }

    /// 带工具定义的主循环请求体
    fn main_body(sys: &str, messages: &str, sess: Option<&str>) -> String {
        let body = sess_body(sys, messages, sess);
        body.replace(r#","metadata":"#, r#","tools":[{"name":"Bash","input_schema":{"type":"object"}}],"metadata":"#)
    }

    const FIRST_TURN: &str = r#"{"role":"user","content":"帮我修复登录 bug"}"#;
    const SECOND_TURN: &str = r#"{"role":"user","content":"帮我修复登录 bug"},{"role":"assistant","content":"好的"},{"role":"user","content":"继续"}"#;
    const THIRD_TURN: &str = r#"{"role":"user","content":"帮我修复登录 bug"},{"role":"assistant","content":"好的"},{"role":"user","content":"继续"},{"role":"assistant","content":"好的"},{"role":"user","content":"第三问"}"#;

    fn session_row(conn: &Connection, id: i64) -> String {
        get_message(conn, id).unwrap().unwrap().session_key
    }

    #[test]
    fn insert_message_attributes_session_and_counts() {
        let conn = mem();
        let a1 =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let a2 =
            create_aggregator(&conn, "g2", 8301, "cpm-y", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let store = BodyStore::new();
        let sys = filler(32 * 1024, 0);

        // 会话 A（a1）：首轮（整条，带标题）→ 第二轮（增量行，换了模型）→ count_tokens
        // （无 metadata，前缀来源是第二轮 → 继承键）
        let mut first = new_msg(a1.id, &sess_body(&sys, FIRST_TURN, Some("sess-a")), "r");
        first.session_key = "sess-a".into();
        first.session_title = Some("帮我修复登录 bug".into());
        let id1 = insert_message(&conn, &first, &store).unwrap().0;
        let mut second = new_msg(a1.id, &sess_body(&sys, SECOND_TURN, Some("sess-a")), "r");
        second.session_key = "sess-a".into();
        second.model = "glm-4.6".into();
        second.total_tokens = 10;
        let id2 = insert_message(&conn, &second, &store).unwrap().0;
        let count_tokens = new_msg(a1.id, &sess_body(&sys, SECOND_TURN, None), "r");
        let (id3, _, key3) = insert_message(&conn, &count_tokens, &store).unwrap();
        assert_eq!(key3, "sess-a", "无键请求继承前缀来源行的键");
        // 另一个聚合器上的同键会话：各自计数、各自取标题
        let mut other = new_msg(a1.id, &sess_body(&sys, FIRST_TURN, Some("sess-a")), "r");
        other.aggregator_id = a2.id;
        other.session_key = "sess-a".into();
        other.session_title = Some("帮我修复登录 bug".into());
        let id4 = insert_message(&conn, &other, &store).unwrap().0;
        // 无标识也不成前缀 → 未识别
        let loner = new_msg(a1.id, &sess_body("short", FIRST_TURN, None), "r");
        let (_, _, key5) = insert_message(&conn, &loner, &store).unwrap();
        assert_eq!(key5, "");

        let (total, _) = list_sessions(&conn, None, None, 10, 0).unwrap();
        assert_eq!(total, 2, "同键不同聚合器是两个会话");
        let s = get_session(&conn, a1.id, "sess-a").unwrap().unwrap();
        assert_eq!(s.title, "帮我修复登录 bug", "标题取首轮");
        assert_eq!(s.models, ["glm-4.7", "glm-4.6"], "模型集按首次出现去重");
        assert_eq!(s.requests, 3);
        assert_eq!((s.first_id, s.last_id), (id1, id3));
        assert_eq!(s.total_tokens, 2 + 10 + 2);
        assert_eq!(s.aggregator_name.as_deref(), Some("g1"));
        assert!(s.first_at <= s.last_at);
        for id in [id1, id2, id3, id4] {
            assert_eq!(session_row(&conn, id), "sess-a");
        }
        let s2 = get_session(&conn, a2.id, "sess-a").unwrap().unwrap();
        assert_eq!(s2.requests, 1);
        assert_eq!(s2.title, "帮我修复登录 bug");

        // 会话内清单：按 id 倒序、分页、摘要带键
        let (n, items) = list_session_messages(&conn, a1.id, "sess-a", 10, 0).unwrap();
        assert_eq!((n, items.len()), (3, 3));
        assert_eq!((items[0].id, items[2].id), (id3, id1));
        assert!(items.iter().all(|m| m.session_key == "sess-a"));
        let (n, items) = list_session_messages(&conn, a1.id, "sess-a", 2, 2).unwrap();
        assert_eq!((n, items.len()), (3, 1));
        assert_eq!(items[0].id, id1);
        // 平铺列表的摘要同样带键
        let (_, flat) = list_messages(&conn, None, 10, 0).unwrap();
        assert_eq!(flat.iter().filter(|m| m.session_key == "sess-a").count(), 4);
        assert_eq!(flat.iter().filter(|m| m.session_key.is_empty()).count(), 1);

        // 未识别计数按聚合器；新写入的行永不写 NULL
        assert_eq!(ungrouped_message_count(&conn, None).unwrap(), 1);
        assert_eq!(ungrouped_message_count(&conn, Some(a1.id)).unwrap(), 1);
        assert_eq!(ungrouped_message_count(&conn, Some(a2.id)).unwrap(), 0);
        assert_eq!(session_pending_count(&conn).unwrap(), 0);
        assert!(!has_pending_session_rows(&conn, 0).unwrap());
    }

    #[test]
    fn list_sessions_order_search_and_clear() {
        let conn = mem();
        let a1 =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let a2 =
            create_aggregator(&conn, "g2", 8301, "cpm-y", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let store = BodyStore::new();
        let ins = |conn: &Connection, agg_id: i64, key: &str, title: &str| {
            let mut m = new_msg(
                agg_id,
                &sess_body(
                    key,
                    &format!(r#"{{"role":"user","content":"{title}"}}"#),
                    Some(key),
                ),
                "r",
            );
            m.session_key = key.into();
            m.session_title = Some(title.into());
            insert_message(conn, &m, &store).unwrap().0
        };
        let x = ins(&conn, a1.id, "ab-1", "修复登录问题");
        let z = ins(&conn, a2.id, "zz-9", "fix login bug");
        let y = ins(&conn, a1.id, "cd-2", "优化构建速度");

        fn keys(items: &[SessionSummary]) -> Vec<&str> {
            items.iter().map(|s| s.session_key.as_str()).collect()
        }
        // 最近有请求的在前
        let (total, items) = list_sessions(&conn, None, None, 10, 0).unwrap();
        assert_eq!((total, keys(&items)), (3, vec!["cd-2", "zz-9", "ab-1"]));
        assert_eq!(items[0].last_id, y);
        // 分页
        let (total, items) = list_sessions(&conn, None, None, 2, 0).unwrap();
        assert_eq!((total, keys(&items)), (3, vec!["cd-2", "zz-9"]));
        let (_, items) = list_sessions(&conn, None, None, 2, 2).unwrap();
        assert_eq!(keys(&items), vec!["ab-1"]);
        // 按聚合器
        let (total, items) = list_sessions(&conn, Some(a1.id), None, 10, 0).unwrap();
        assert_eq!((total, keys(&items)), (2, vec!["cd-2", "ab-1"]));
        // 搜索：标题包含 / 键前缀；空白搜索等于不搜
        let (total, items) = list_sessions(&conn, None, Some("登录"), 10, 0).unwrap();
        assert_eq!((total, keys(&items)), (1, vec!["ab-1"]));
        let (total, items) = list_sessions(&conn, None, Some("login"), 10, 0).unwrap();
        assert_eq!((total, keys(&items)), (1, vec!["zz-9"]));
        let (total, _) = list_sessions(&conn, None, Some("ab"), 10, 0).unwrap();
        assert_eq!(total, 1, "键前缀");
        let (total, _) = list_sessions(&conn, None, Some("b-1"), 10, 0).unwrap();
        assert_eq!(total, 0, "键只按前缀匹配");
        let (total, _) = list_sessions(&conn, None, Some("   "), 10, 0).unwrap();
        assert_eq!(total, 3);
        let (total, _) = list_sessions(&conn, Some(a2.id), Some("登录"), 10, 0).unwrap();
        assert_eq!(total, 0);
        assert!(get_session(&conn, a1.id, "nope").unwrap().is_none());

        // 清空：同范围会话行一并删除
        assert_eq!(clear_messages(&conn, Some(a1.id), &store).unwrap(), 2);
        let (total, items) = list_sessions(&conn, None, None, 10, 0).unwrap();
        assert_eq!((total, keys(&items)), (1, vec!["zz-9"]));
        assert_eq!(list_session_messages(&conn, a1.id, "ab-1", 10, 0).unwrap().0, 0);
        assert_eq!(clear_messages(&conn, None, &store).unwrap(), 1);
        assert_eq!(list_sessions(&conn, None, None, 10, 0).unwrap().0, 0);
        assert_eq!(ungrouped_message_count(&conn, None).unwrap(), 0);
        let _ = (x, z);
    }

    #[test]
    fn session_batch_attributes_all_storage_shapes() {
        let conn = mem();
        let a1 =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let store = BodyStore::new();
        // 旧库明文行（从未压缩）：两行同会话 + 一行无标识
        let p: Vec<i64> = ["第一问 p", "第二问 p"]
            .iter()
            .map(|t| {
                insert_legacy(
                    &conn,
                    a1.id,
                    &main_body(
                        "p-sys",
                        &format!(r#"{{"role":"user","content":"{t}"}}"#),
                        Some("p-1"),
                    ),
                    "r",
                )
            })
            .collect();
        let nokey = insert_legacy(&conn, a1.id, &sess_body("p-sys", FIRST_TURN, None), "r");
        // 已压缩的行：整条 + 增量 + 无键的增量（count_tokens），模拟回填前的旧库——
        // 键全部置 NULL、会话表为空
        let sys = filler(32 * 1024, 3);
        let mut d = Vec::new();
        for (turn, sess) in [
            (FIRST_TURN, Some("d-1")),
            (SECOND_TURN, Some("d-1")),
            (THIRD_TURN, None),
            (THIRD_TURN, Some("d-1")),
        ] {
            let mut m = new_msg(a1.id, &main_body(&sys, turn, sess), "r");
            // 在线路径的键由 handler 从请求体提取后传入；无 metadata 的行不传、靠继承
            m.session_key = sess.unwrap_or_default().into();
            let id = insert_message(&conn, &m, &store).unwrap().0;
            d.push(id);
        }
        assert!(d[1..].iter().all(|id| req_ref(&conn, *id).0.is_some()), "第二轮起为增量行");
        assert_eq!(session_row(&conn, d[2]), "d-1", "在线归属：count_tokens 行继承来源行的键");
        conn.execute("UPDATE messages SET session_key=NULL", []).unwrap();
        conn.execute("DELETE FROM sessions", []).unwrap();
        assert_eq!(session_pending_count(&conn).unwrap(), 7);
        assert!(has_pending_session_rows(&conn, 0).unwrap());

        // 字节预算小于一行：至少处理一行，游标推进
        let step = session_batch(&conn, 0, 1000, 16).unwrap();
        assert_eq!((step.rows, step.cursor), (1, p[0]));
        assert!(!step.finished);
        // 按行数分批
        let step = session_batch(&conn, step.cursor, 3, 1 << 30).unwrap();
        assert_eq!((step.rows, step.cursor), (3, d[0]));
        assert!(!step.finished);
        assert_eq!(session_pending_count(&conn).unwrap(), 3);
        // 已处理的行带键、计数已累加（中途取消也能看到部分结果）
        assert_eq!(session_row(&conn, p[1]), "p-1");
        assert_eq!(get_session(&conn, a1.id, "p-1").unwrap().unwrap().requests, 2);
        // 余下的到结束：d[2] 的来源行 d[1] 与它同批（库中仍是 NULL），继承走批内结果
        let step = session_batch(&conn, step.cursor, 1000, 1 << 30).unwrap();
        assert_eq!(step.rows, 3);
        assert!(step.finished);
        assert_eq!(session_pending_count(&conn).unwrap(), 0);

        assert_eq!(session_row(&conn, nokey), "", "无标识 → 空串（已处理）");
        for id in &d {
            assert_eq!(session_row(&conn, *id), "d-1", "count_tokens 行继承来源行的键");
        }
        let (total, _) = list_sessions(&conn, None, None, 10, 0).unwrap();
        assert_eq!(total, 2);
        let s = get_session(&conn, a1.id, "d-1").unwrap().unwrap();
        assert_eq!(s.requests, 4);
        assert_eq!(s.total_tokens, 8);
        assert_eq!((s.first_id, s.last_id), (d[0], d[3]));
        // 标题来自首轮的整条行
        assert_eq!(s.title, "帮我修复登录 bug");
        let s = get_session(&conn, a1.id, "p-1").unwrap().unwrap();
        assert_eq!((s.requests, s.title.as_str()), (2, "第一问 p"));
        assert_eq!(ungrouped_message_count(&conn, None).unwrap(), 1);

        // 幂等：没有待处理行时零进展即完成，计数不被重复累加
        let step = session_batch(&conn, 0, 1000, 1 << 30).unwrap();
        assert_eq!((step.rows, step.finished), (0, true));
        assert_eq!(get_session(&conn, a1.id, "d-1").unwrap().unwrap().requests, 4);
    }

    #[test]
    fn session_batch_titles_from_delta_first_turn() {
        // 首轮请求本身就是增量行（与别的会话共享长系统提示词）：标题须还原完整请求体判定
        let conn = mem();
        let a1 =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let store = BodyStore::new();
        let sys = filler(32 * 1024, 5);
        // 另一会话的行先落库（成为前缀来源）
        let mut other = new_msg(a1.id, &sess_body(&sys, SECOND_TURN, Some("other")), "r");
        other.session_key = "other".into();
        insert_message(&conn, &other, &store).unwrap();
        // 新会话首轮：同 system，messages 不同 → 增量行，后缀里没有 tools / messages 头
        let mut first = new_msg(a1.id, &main_body(&sys, FIRST_TURN, Some("late")), "r");
        first.session_key = "late".into();
        let id = insert_message(&conn, &first, &store).unwrap().0;
        assert!(req_ref(&conn, id).0.is_some());
        conn.execute("UPDATE messages SET session_key=NULL", []).unwrap();
        conn.execute("DELETE FROM sessions", []).unwrap();

        let step = session_batch(&conn, 0, 1000, 1 << 30).unwrap();
        assert!(step.finished);
        assert_eq!(get_session(&conn, a1.id, "late").unwrap().unwrap().title, "帮我修复登录 bug");
        // 来源行（另一个会话）自身整条：标题直接得到
        assert_eq!(get_session(&conn, a1.id, "other").unwrap().unwrap().title, "");
    }

    #[test]
    fn get_session_transcript_selection() {
        let conn = mem();
        let a1 =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let store = BodyStore::new();
        let sys = filler(1024, 7);
        let ins = |path: &str, req: &str, resp: &str, status: i64| {
            let mut m = new_msg(a1.id, req, resp);
            m.path = path.into();
            m.status = status;
            m.session_key = "t-1".into();
            insert_message(&conn, &m, &store).unwrap().0
        };
        let json_resp = r#"{"id":"msg_1","role":"assistant","content":[{"type":"text","text":"你好"}]}"#;
        // 首轮主循环（有 tools）→ 旁路请求（无 tools、全 user）→ count_tokens → 主循环第二轮（SSE）
        let _main1 = ins("/v1/messages", &main_body(&sys, FIRST_TURN, Some("t-1")), json_resp, 200);
        let _side = ins("/v1/messages", &sess_body(&sys, FIRST_TURN, Some("t-1")), "{}", 200);
        let _ct = ins("/v1/messages/count_tokens", &main_body(&sys, SECOND_TURN, Some("t-1")), "{\"input_tokens\":1}", 200);
        let main2 = ins(
            "/v1/messages",
            &main_body(&sys, SECOND_TURN, Some("t-1")),
            "event: message_start\ndata: {\"type\":\"message_start\"}\n\n",
            200,
        );
        let t = get_session_transcript(&conn, a1.id, "t-1").unwrap().unwrap();
        assert_eq!(t.message_id, main2, "最新一条主循环请求；count_tokens 与旁路请求被排除");
        assert!(t.note.is_none(), "{:?}", t.note);
        assert_eq!(t.model, "glm-4.7");
        assert_eq!(t.request_body, main_body(&sys, SECOND_TURN, Some("t-1")));
        assert!(t.response_body.starts_with("event: message_start"));

        // 更新的主循环请求被截断（JSON 不完整）：跳过并说明
        let mut cut = main_body(&sys, THIRD_TURN, Some("t-1"));
        cut.truncate(cut.len() / 2);
        let _trunc = ins("/v1/messages", &cut, "{}", 200);
        // 失败状态的主循环请求不在候选里
        let _failed = ins("/v1/messages", &main_body(&sys, THIRD_TURN, Some("t-1")), "{}", 500);
        let t = get_session_transcript(&conn, a1.id, "t-1").unwrap().unwrap();
        assert_eq!(t.message_id, main2);
        let note = t.note.unwrap();
        assert!(note.contains("1 条") && note.contains(&format!("#{main2}")), "{note}");

        // 只有旁路请求的会话（无工具、全 user）：退到最新一条带对话历史的请求
        let mut side_only = new_msg(a1.id, &sess_body(&sys, FIRST_TURN, Some("side-only")), "{}");
        side_only.session_key = "side-only".into();
        let side = insert_message(&conn, &side_only, &store).unwrap().0;
        let t = get_session_transcript(&conn, a1.id, "side-only").unwrap().unwrap();
        assert_eq!(t.message_id, side);
        assert!(t.note.unwrap().contains("没有可解析的主循环请求"));
        // 只有 count_tokens / 不存在的会话 → None
        let mut only_ct = new_msg(a1.id, &main_body(&sys, SECOND_TURN, Some("ct-only")), "{}");
        only_ct.session_key = "ct-only".into();
        only_ct.path = "/v1/messages/count_tokens".into();
        insert_message(&conn, &only_ct, &store).unwrap();
        assert!(get_session_transcript(&conn, a1.id, "ct-only").unwrap().is_none());
        assert!(get_session_transcript(&conn, a1.id, "nope").unwrap().is_none());
    }

    #[test]
    fn session_queries_hit_indexes() {
        let conn = mem();
        let agg =
            create_aggregator(&conn, "g1", 8300, "cpm-x", 100, STRATEGY_THRESHOLD_ROTATION)
                .unwrap();
        let store = BodyStore::new();
        // 空表时 planner 可能选全表扫描，先插入少量行
        for i in 0..5 {
            let mut m = new_msg(agg.id, &format!("req {i}"), "resp");
            m.session_key = if i % 2 == 0 { "s-1".into() } else { String::new() };
            insert_message(&conn, &m, &store).unwrap();
        }
        let list = SESSION_MSG_LIST_SQL.replace("{COLS}", MSG_SUMMARY_COLS);
        for sql in [
            SESSION_MSG_COUNT_SQL.to_string(),
            list,
            UNGROUPED_COUNT_SQL.0.to_string(),
            UNGROUPED_COUNT_SQL.1.to_string(),
        ] {
            let dummies: Vec<Value> = vec![Value::Integer(1); sql.matches('?').count()];
            let plans: Vec<String> = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(rusqlite::params_from_iter(dummies), |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>>>()
                .unwrap();
            assert!(
                plans.iter().any(|p| p.contains("idx_messages_session")),
                "会话查询应走会话索引: {sql} -> {plans:?}"
            );
        }
    }
}
