use crate::db::{
    self, MessageRow, MessageSummary, SessionSummary, StatsBucket, TranscriptRow, TripStats,
    UsageStats,
};
use crate::state::AppState;
use rusqlite::Connection;
use serde::Serialize;
use std::sync::{Arc, Mutex};

/// list_messages 返回：列表行不含请求/响应体（详情用 get_message 拉全量）
#[derive(Serialize)]
pub struct MessagePage {
    pub total: i64,
    pub page: i64,
    pub page_size: i64,
    pub items: Vec<MessageSummary>,
}

fn e2s(e: rusqlite::Error) -> String {
    format!("数据库错误: {e}")
}

/// 在阻塞线程池执行数据库操作。命令必须是 async fn 才能离开主线程
/// （Tauri v2 同步命令在主线程执行，慢查询会冻结 UI）；统计查询即使已走
/// 覆盖索引，仍可能与代理的大 body 落库在同一个 Mutex 上互斥，
/// 放入 spawn_blocking 避免锁等待占住 tokio worker 线程
async fn run_db<T, F>(state: &tauri::State<'_, AppState>, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> Result<T, rusqlite::Error> + Send + 'static,
{
    let db: Arc<Mutex<Connection>> = state.inner().db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let conn = match db.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&conn)
    })
    .await
    .map_err(|e| format!("后台任务执行失败: {e}"))?
    .map_err(e2s)
}

#[tauri::command]
pub async fn list_messages(
    state: tauri::State<'_, AppState>,
    aggregator_id: Option<i64>,
    page: Option<i64>,
    page_size: Option<i64>,
) -> Result<MessagePage, String> {
    let page = page.unwrap_or(1).max(1);
    let page_size = page_size.unwrap_or(20).clamp(1, 200);
    let offset = (page - 1) * page_size;
    let (total, items) =
        run_db(&state, move |c| db::list_messages(c, aggregator_id, page_size, offset)).await?;
    Ok(MessagePage { total, page, page_size, items })
}

#[tauri::command]
pub async fn get_message(
    state: tauri::State<'_, AppState>,
    id: i64,
) -> Result<MessageRow, String> {
    run_db(&state, move |c| db::get_message(c, id))
        .await?
        .ok_or_else(|| "消息不存在".into())
}

#[tauri::command]
pub async fn clear_messages(
    state: tauri::State<'_, AppState>,
    aggregator_id: Option<i64>,
) -> Result<usize, String> {
    let bodies = state.bodies.clone();
    run_db(&state, move |c| db::clear_messages(c, aggregator_id, &bodies)).await
}

/// list_sessions 返回：会话列表 + 两个提示用的计数（只数索引项，不碰大表）
#[derive(Serialize)]
pub struct SessionPage {
    pub total: i64,
    pub page: i64,
    pub page_size: i64,
    pub items: Vec<SessionSummary>,
    /// 当前筛选范围内已处理但请求体里没有会话标识的行数
    pub ungrouped: i64,
    /// 全库尚未回填会话归属的行数（>0 时提示去配置页执行回填）
    pub pending_backfill: i64,
}

/// 按会话（同一任务的一组请求）分页列出，最近有请求的在前；search 匹配标题包含/键前缀
#[tauri::command]
pub async fn list_sessions(
    state: tauri::State<'_, AppState>,
    aggregator_id: Option<i64>,
    search: Option<String>,
    page: Option<i64>,
    page_size: Option<i64>,
) -> Result<SessionPage, String> {
    let page = page.unwrap_or(1).max(1);
    let page_size = page_size.unwrap_or(20).clamp(1, 200);
    let offset = (page - 1) * page_size;
    run_db(&state, move |c| {
        let (total, items) =
            db::list_sessions(c, aggregator_id, search.as_deref(), page_size, offset)?;
        let ungrouped = db::ungrouped_message_count(c, aggregator_id)?;
        let pending_backfill = db::session_pending_count(c)?;
        Ok(SessionPage {
            total,
            page,
            page_size,
            items,
            ungrouped,
            pending_backfill,
        })
    })
    .await
}

#[tauri::command]
pub async fn get_session(
    state: tauri::State<'_, AppState>,
    aggregator_id: i64,
    session_key: String,
) -> Result<SessionSummary, String> {
    run_db(&state, move |c| db::get_session(c, aggregator_id, &session_key))
        .await?
        .ok_or_else(|| "会话不存在".into())
}

/// 某会话内的请求清单（按 id 倒序分页，不含请求/响应体）
#[tauri::command]
pub async fn list_session_messages(
    state: tauri::State<'_, AppState>,
    aggregator_id: i64,
    session_key: String,
    page: Option<i64>,
    page_size: Option<i64>,
) -> Result<MessagePage, String> {
    let page = page.unwrap_or(1).max(1);
    let page_size = page_size.unwrap_or(20).clamp(1, 200);
    let offset = (page - 1) * page_size;
    let (total, items) = run_db(&state, move |c| {
        db::list_session_messages(c, aggregator_id, &session_key, page_size, offset)
    })
    .await?;
    Ok(MessagePage {
        total,
        page,
        page_size,
        items,
    })
}

/// 对话回放源：会话最近一条主循环请求的完整请求体与响应体
#[tauri::command]
pub async fn get_session_transcript(
    state: tauri::State<'_, AppState>,
    aggregator_id: i64,
    session_key: String,
) -> Result<TranscriptRow, String> {
    run_db(&state, move |c| db::get_session_transcript(c, aggregator_id, &session_key))
        .await?
        .ok_or_else(|| "该会话没有可回放的请求（请求体均已截断或不含对话历史）".into())
}

#[tauri::command]
pub async fn global_stats(state: tauri::State<'_, AppState>) -> Result<UsageStats, String> {
    run_db(&state, db::global_stats).await
}

/// 小计里程：自上次手动重置以来的用量统计（未重置时为全部历史）
#[tauri::command]
pub async fn trip_stats(state: tauri::State<'_, AppState>) -> Result<TripStats, String> {
    run_db(&state, db::trip_stats).await
}

/// 重置小计里程（起点改为当前时间并清除暂停状态，不影响累计统计）
#[tauri::command]
pub async fn reset_trip(state: tauri::State<'_, AppState>) -> Result<TripStats, String> {
    run_db(&state, db::reset_trip).await
}

/// 暂停/继续小计里程（暂停期间的用量不补计，不影响累计统计）
#[tauri::command]
pub async fn toggle_trip_pause(state: tauri::State<'_, AppState>) -> Result<TripStats, String> {
    run_db(&state, db::toggle_trip_pause).await
}

/// 按天统计（近 days 天，缺省 30）
#[tauri::command]
pub async fn daily_stats(
    state: tauri::State<'_, AppState>,
    aggregator_id: Option<i64>,
    days: Option<i64>,
) -> Result<Vec<StatsBucket>, String> {
    let days = days.unwrap_or(30).clamp(1, 365);
    run_db(&state, move |c| db::stats_daily(c, aggregator_id, days)).await
}

/// 按月统计（近 months 个月，缺省 12）
#[tauri::command]
pub async fn monthly_stats(
    state: tauri::State<'_, AppState>,
    aggregator_id: Option<i64>,
    months: Option<i64>,
) -> Result<Vec<StatsBucket>, String> {
    let months = months.unwrap_or(12).clamp(1, 120);
    run_db(&state, move |c| db::stats_monthly(c, aggregator_id, months)).await
}

/// 按年统计（全部历史年份）
#[tauri::command]
pub async fn yearly_stats(
    state: tauri::State<'_, AppState>,
    aggregator_id: Option<i64>,
) -> Result<Vec<StatsBucket>, String> {
    run_db(&state, move |c| db::stats_yearly(c, aggregator_id)).await
}

/// 按小时统计（date 为 "YYYY-MM-DD"，缺省今天）
#[tauri::command]
pub async fn hourly_stats(
    state: tauri::State<'_, AppState>,
    aggregator_id: Option<i64>,
    date: Option<String>,
) -> Result<Vec<StatsBucket>, String> {
    let date = date.unwrap_or_else(|| chrono::Local::now().format("%Y-%m-%d").to_string());
    run_db(&state, move |c| db::stats_hourly(c, aggregator_id, &date)).await
}

/// 按模型统计（days 缺省为全部时间）
#[tauri::command]
pub async fn model_stats(
    state: tauri::State<'_, AppState>,
    aggregator_id: Option<i64>,
    days: Option<i64>,
) -> Result<Vec<StatsBucket>, String> {
    let days = days.map(|d| d.clamp(1, 365));
    run_db(&state, move |c| db::stats_by_model(c, aggregator_id, days)).await
}
