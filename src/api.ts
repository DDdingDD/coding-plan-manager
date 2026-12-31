import { invoke } from "@tauri-apps/api/core";
import type {
  AggregatorView,
  CodingPlan,
  DbInfo,
  ImportResult,
  MessagePage,
  MessageRow,
  MessageSummary,
  PlanView,
  SessionPage,
  SessionSummary,
  StatsBucket,
  TranscriptRow,
  TripStats,
  UsageStats,
} from "./types";

// 注意：tauri v2 命令参数在 JS 侧使用 camelCase 键名（Rust 侧 snake_case 自动映射）

// ---------------------------------------------------------------------------
// Coding Plans
// ---------------------------------------------------------------------------

export const listPlans = () => invoke<PlanView[]>("list_plans");

/** 提交前归一化模型列表：拆分单个 tag 中误输入的逗号，trim 并去空 */
export function normalizeModels(models: string[]): string[] {
  return models
    .flatMap((m) => m.split(","))
    .map((m) => m.trim())
    .filter((m) => m.length > 0);
}

export const createPlan = (p: {
  name: string;
  baseUrl: string;
  authToken: string;
  remark?: string;
  models?: string[];
}) =>
  invoke<CodingPlan>("create_plan", {
    name: p.name,
    baseUrl: p.baseUrl,
    authToken: p.authToken,
    remark: p.remark,
    models: p.models ? normalizeModels(p.models) : [],
  });

export const updatePlan = (p: {
  id: number;
  name: string;
  baseUrl: string;
  authToken: string;
  remark?: string;
  enabled?: boolean;
  models?: string[];
}) =>
  invoke<CodingPlan>("update_plan", {
    id: p.id,
    name: p.name,
    baseUrl: p.baseUrl,
    authToken: p.authToken,
    remark: p.remark,
    enabled: p.enabled,
    models: p.models ? normalizeModels(p.models) : undefined,
  });

export const deletePlan = (id: number) => invoke<void>("delete_plan", { id });

// ---------------------------------------------------------------------------
// Aggregators
// ---------------------------------------------------------------------------

export const listAggregators = () => invoke<AggregatorView[]>("list_aggregators");

export const createAggregator = (p: {
  name: string;
  port?: number | null;
  tokenThreshold?: number | null;
  strategy?: string;
}) =>
  invoke<AggregatorView>("create_aggregator", {
    name: p.name,
    port: p.port,
    tokenThreshold: p.tokenThreshold,
    strategy: p.strategy,
  });

export const updateAggregator = (p: {
  id: number;
  name: string;
  port: number;
  tokenThreshold: number;
  strategy?: string;
}) =>
  invoke<AggregatorView>("update_aggregator", {
    id: p.id,
    name: p.name,
    port: p.port,
    tokenThreshold: p.tokenThreshold,
    strategy: p.strategy,
  });

/** 手动设置模型匹配策略的「当前计划」（须为绑定且启用的计划） */
export const setAggregatorCurrentPlan = (aggregatorId: number, planId: number | null) =>
  invoke<AggregatorView>("set_current_plan", { aggregatorId, planId });

export const deleteAggregator = (id: number) => invoke<void>("delete_aggregator", { id });

export const setAggregatorPlans = (aggregatorId: number, planIds: number[]) =>
  invoke<AggregatorView>("set_aggregator_plans", {
    aggregatorId,
    planIds,
  });

export const resetAggregatorUsage = (aggregatorId: number) =>
  invoke<AggregatorView>("reset_aggregator_usage", { aggregatorId });

export const startAggregator = (id: number) =>
  invoke<AggregatorView>("start_aggregator", { id });

export const stopAggregator = (id: number) =>
  invoke<AggregatorView>("stop_aggregator", { id });

// ---------------------------------------------------------------------------
// 配置导入导出
// ---------------------------------------------------------------------------

/** 导出全部计划与聚合器配置；返回写入路径（用户取消文件选择时为 null） */
export const exportConfig = () => invoke<string | null>("export_config");

/** 导入配置文件（mode：merge 追加 / replace 清空后复现）；返回导入结果（取消为 null） */
export const importConfig = (mode: "merge" | "replace") =>
  invoke<ImportResult | null>("import_config", { mode });

// ---------------------------------------------------------------------------
// Messages & stats
// ---------------------------------------------------------------------------

export const listMessages = (p: {
  aggregatorId?: number | null;
  page?: number;
  pageSize?: number;
}) =>
  invoke<MessagePage>("list_messages", {
    aggregatorId: p.aggregatorId ?? null,
    page: p.page ?? 1,
    pageSize: p.pageSize ?? 20,
  });

export const getMessage = (id: number) => invoke<MessageRow>("get_message", { id });

export const clearMessages = (aggregatorId?: number | null) =>
  invoke<number>("clear_messages", { aggregatorId: aggregatorId ?? null });

/** 按会话分组（最近有请求的在前）；search 匹配标题包含 / 键前缀 */
export const listSessions = (p: {
  aggregatorId?: number | null;
  search?: string | null;
  page?: number;
  pageSize?: number;
} = {}) =>
  invoke<SessionPage>("list_sessions", {
    aggregatorId: p.aggregatorId ?? null,
    search: p.search ?? null,
    page: p.page ?? 1,
    pageSize: p.pageSize ?? 20,
  });

export const getSession = (aggregatorId: number, sessionKey: string) =>
  invoke<SessionSummary>("get_session", { aggregatorId, sessionKey });

export const listSessionMessages = (p: {
  aggregatorId: number;
  sessionKey: string;
  page?: number;
  pageSize?: number;
}) =>
  invoke<MessagePage>("list_session_messages", {
    aggregatorId: p.aggregatorId,
    sessionKey: p.sessionKey,
    page: p.page ?? 1,
    pageSize: p.pageSize ?? 20,
  });

/** 对话回放源（会话最近一条主循环请求的完整请求体 + 响应体） */
export const getSessionTranscript = (aggregatorId: number, sessionKey: string) =>
  invoke<TranscriptRow>("get_session_transcript", { aggregatorId, sessionKey });

/** 数据库路径、文件大小、页级统计与维护任务状态（配置页轮询） */
export const getDbInfo = () => invoke<DbInfo>("get_db_info");

/** 启动历史消息压缩（后台、无损、可取消续跑；同一时刻只允许一个维护任务） */
export const startCompressMessages = () => invoke<void>("start_compress_messages");

/** 回填会话归属：给旧库消息归属会话（只读请求体尾部，不改消息内容；可取消续跑） */
export const startSessionBackfill = () => invoke<void>("start_session_backfill");

/** 整理数据库文件（VACUUM）：需先停止全部聚合器，期间数据库完全锁定 */
export const startVacuum = () => invoke<void>("start_vacuum");

/** 取消当前维护任务，返回是否确有任务在运行 */
export const cancelMaintenance = () => invoke<boolean>("cancel_maintenance");

export const globalStats = () => invoke<UsageStats>("global_stats");

/** 小计里程（自上次重置以来；未重置时为全部历史） */
export const tripStats = () => invoke<TripStats>("trip_stats");

/** 重置小计里程（不影响累计统计） */
export const resetTrip = () => invoke<TripStats>("reset_trip");

/** 暂停/继续小计里程（暂停期间的用量不补计） */
export const toggleTripPause = () => invoke<TripStats>("toggle_trip_pause");

/** 按天统计（近 days 天） */
export const dailyStats = (p: { aggregatorId?: number | null; days?: number } = {}) =>
  invoke<StatsBucket[]>("daily_stats", {
    aggregatorId: p.aggregatorId ?? null,
    days: p.days ?? 30,
  });

/** 按月统计（近 months 个月，含当月） */
export const monthlyStats = (p: { aggregatorId?: number | null; months?: number } = {}) =>
  invoke<StatsBucket[]>("monthly_stats", {
    aggregatorId: p.aggregatorId ?? null,
    months: p.months ?? 12,
  });

/** 按年统计（全部历史年份） */
export const yearlyStats = (p: { aggregatorId?: number | null } = {}) =>
  invoke<StatsBucket[]>("yearly_stats", {
    aggregatorId: p.aggregatorId ?? null,
  });

/** 按小时统计（date 为 YYYY-MM-DD，缺省今天） */
export const hourlyStats = (p: { aggregatorId?: number | null; date?: string } = {}) =>
  invoke<StatsBucket[]>("hourly_stats", {
    aggregatorId: p.aggregatorId ?? null,
    date: p.date ?? null,
  });

/** 按模型统计（days 缺省为全部时间） */
export const modelStats = (p: { aggregatorId?: number | null; days?: number | null } = {}) =>
  invoke<StatsBucket[]>("model_stats", {
    aggregatorId: p.aggregatorId ?? null,
    days: p.days ?? null,
  });

// ---------------------------------------------------------------------------
// 事件订阅
// ---------------------------------------------------------------------------

import { listen, type UnlistenFn } from "@tauri-apps/api/event";

/** 订阅新消息推送（载荷为不含请求/响应体的摘要；监听方仅将其作为刷新触发器） */
export function onNewMessage(cb: (msg: MessageSummary) => void): Promise<UnlistenFn> {
  return listen<MessageSummary>("message:new", (e) => cb(e.payload));
}
