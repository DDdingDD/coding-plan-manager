// 与 Rust 侧 serde 序列化结构一一对应（snake_case）

export interface DbInfo {
  db_path: string;
  db_size: number;
  wal_size: number;
  shm_size: number;
  total_size: number;
  /** 页级统计：拿不到数据库锁（整理文件期间）时为 null */
  page_size: number | null;
  page_count: number | null;
  freelist_count: number | null;
  /** 可回收字节数（空闲页）：压缩历史 / 删除消息腾出，整理文件后归还文件系统 */
  reclaimable_bytes: number | null;
  /** 整理后的预计大小 */
  estimated_size: number | null;
  /** 仍为明文（未压缩）的消息行数 */
  legacy_rows: number | null;
  /** 尚未回填会话归属（session_key 为 NULL）的消息行数 */
  session_pending_rows: number | null;
  running_aggregators: number;
  /** 进行中的维护任务（同一时刻最多一个） */
  job: MaintenanceJob | null;
  /** 最近一次维护任务的结局（应用重启后清空） */
  last_result: MaintenanceResult | null;
}

export type MaintenanceKind = "compress" | "session_backfill" | "vacuum";

export interface MaintenanceJob {
  kind: MaintenanceKind;
  elapsed_ms: number;
  /** 估算完成度 0..1；整理文件得知不了总量，恒为 0 */
  fraction: number;
  stage: string;
  rows_done: number;
  bytes_in: number;
  bytes_out: number;
  /** 已请求取消，等待当前批结束 */
  cancelling: boolean;
}

export type MaintenanceOutcome = "completed" | "cancelled" | "failed";

export interface MaintenanceResult {
  kind: MaintenanceKind;
  outcome: MaintenanceOutcome;
  message: string;
  elapsed_ms: number;
}

export interface UsageStats {
  total_tokens: number;
  prompt_tokens: number;
  completion_tokens: number;
  cache_read_tokens: number;
  cache_creation_tokens: number;
  requests: number;
}

/** 分组统计的一个桶（key 为日期、小时、月份、年份或模型名） */
export interface StatsBucket {
  key: string;
  total_tokens: number;
  prompt_tokens: number;
  completion_tokens: number;
  cache_read_tokens: number;
  cache_creation_tokens: number;
  requests: number;
}

/** 小计里程：自上次手动重置以来的用量（started_at 为 null 表示从未重置，计入全部历史；paused 时统计冻结） */
export interface TripStats {
  started_at: string | null;
  paused: boolean;
  stats: UsageStats;
}

export interface CodingPlan {
  id: number;
  name: string;
  base_url: string;
  auth_token: string;
  remark: string;
  /** 支持的模型名列表（空 = 未配置，模型匹配策略下不参与匹配） */
  models: string[];
  enabled: boolean;
  created_at: string;
}

/** list_plans 返回：计划字段 + 统计（serde flatten） */
export interface PlanView extends CodingPlan {
  stats: UsageStats;
}

export interface Aggregator {
  id: number;
  name: string;
  port: number;
  auth_token: string;
  strategy: string;
  token_threshold: number;
  created_at: string;
}

export interface BindingView {
  plan_id: number;
  plan_name: string;
  enabled: boolean;
  position: number;
  used_tokens: number;
  token_threshold: number;
  /** 该计划配置的支持模型（模型匹配策略的路由依据） */
  models: string[];
}

/** list_aggregators 返回：聚合器字段 + 运行状态 + 绑定 + 统计 */
export interface AggregatorView extends Aggregator {
  running: boolean;
  base_url: string;
  bindings: BindingView[];
  stats: UsageStats;
  /** 当前转发的计划（下一个请求将使用）；无可用计划时为 null */
  current_plan_id: number | null;
  /** 手动指定的当前计划（DB 原值）：阈值轮转的固定计划（null=自动轮转）、模型匹配的粘性目标 */
  manual_current_plan_id: number | null;
}

export interface MessageRow {
  id: number;
  aggregator_id: number;
  plan_id: number | null;
  method: string;
  path: string;
  status: number;
  request_body: string;
  response_body: string;
  model: string;
  prompt_tokens: number;
  completion_tokens: number;
  cache_read_tokens: number;
  cache_creation_tokens: number;
  total_tokens: number;
  duration_ms: number;
  created_at: string;
  aggregator_name: string | null;
  plan_name: string | null;
  /** 所属会话键（Claude Code 的 session_id）；空串 = 请求体里没有会话标识 */
  session_key: string;
}

/** 消息列表行（不含请求/响应体两个大字段；详情用 getMessage 拉取完整 MessageRow） */
export interface MessageSummary {
  id: number;
  aggregator_id: number;
  plan_id: number | null;
  method: string;
  path: string;
  status: number;
  model: string;
  prompt_tokens: number;
  completion_tokens: number;
  cache_read_tokens: number;
  cache_creation_tokens: number;
  total_tokens: number;
  duration_ms: number;
  created_at: string;
  aggregator_name: string | null;
  plan_name: string | null;
  session_key: string;
}

export interface MessagePage {
  total: number;
  page: number;
  page_size: number;
  items: MessageSummary[];
}

/** 会话（同一任务的一组请求）的计数与标题，来自 sessions 小表 */
export interface SessionSummary {
  aggregator_id: number;
  session_key: string;
  /** 首轮用户输入前 80 字；没取到为空串 */
  title: string;
  models: string[];
  first_at: string;
  last_at: string;
  first_id: number;
  last_id: number;
  requests: number;
  prompt_tokens: number;
  completion_tokens: number;
  cache_read_tokens: number;
  cache_creation_tokens: number;
  total_tokens: number;
  aggregator_name: string | null;
}

export interface SessionPage {
  total: number;
  page: number;
  page_size: number;
  items: SessionSummary[];
  /** 当前筛选范围内没有会话标识的请求数 */
  ungrouped: number;
  /** 全库尚未回填会话归属的行数（>0 时提示去配置页执行回填） */
  pending_backfill: number;
}

/** 对话回放源：会话最近一条主循环请求的完整请求体（messages 数组）与响应体 */
export interface TranscriptRow {
  message_id: number;
  created_at: string;
  model: string;
  request_body: string;
  response_body: string;
  /** 选片说明（更新的请求被截断而跳过、或没有主循环请求只能退到对话历史时） */
  note: string | null;
}

/** 端口冲突自动改配的明细（导入结果） */
export interface PortChange {
  name: string;
  old_port: number;
  new_port: number;
}

/** import_config 返回：导入计数与提示明细（用户取消文件选择时命令返回 null） */
export interface ImportResult {
  plans_imported: number;
  aggregators_imported: number;
  port_changes: PortChange[];
  stopped_servers: number;
}
