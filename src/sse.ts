// 对话回放的报文解析：把 Anthropic / OpenAI 两种格式的请求 messages 与响应
// （JSON 或 SSE）整理成按顺序排列的内容块。纯函数，不依赖组件。
//
// 落库副本上限 2MB、可能以「…[已截断]」结尾：SSE 只解析到最后一个完整事件，
// 非法的片段直接跳过（incomplete=true 提示回放不完整），不报错。

export interface TextBlock {
  kind: "text";
  text: string;
}
export interface ThinkingBlock {
  kind: "thinking";
  text: string;
}
export interface ToolUseBlock {
  kind: "tool_use";
  id: string;
  name: string;
  /** 入参（能解析则美化，否则原样） */
  input: string;
}
export interface ToolResultBlock {
  kind: "tool_result";
  tool_use_id: string;
  content: string;
  is_error?: boolean;
}
export interface ImageBlock {
  kind: "image";
  media_type?: string;
}
export type ContentBlock = TextBlock | ThinkingBlock | ToolUseBlock | ToolResultBlock | ImageBlock;

export type ReplayRole = "system" | "user" | "assistant" | "tool" | "other";

export interface ReplayMessage {
  role: ReplayRole;
  blocks: ContentBlock[];
}

export interface ParsedRequest {
  system: ContentBlock[];
  messages: ReplayMessage[];
}

export interface ParsedResponse {
  blocks: ContentBlock[];
  /** 用量摘要（可展示的短句） */
  usage: string;
  stop_reason: string;
  /** 响应被截断 / 有解析不了的片段 */
  incomplete: boolean;
  /** 上游返回的错误信息 */
  error: string;
}

const TRUNCATED_MARK = "…[已截断]";

/** JSON 字符串美化；不是 JSON 则原样 */
function prettyJsonOrRaw(s: string): string {
  if (!s) return "";
  try {
    return JSON.stringify(JSON.parse(s), null, 2);
  } catch {
    return s;
  }
}

function textBlock(text: unknown): TextBlock | null {
  return typeof text === "string" && text ? { kind: "text", text } : null;
}

/** Anthropic content 块 / OpenAI 内容片段 → 回放块 */
function fromContentBlock(b: any): ContentBlock[] {
  if (!b || typeof b !== "object") return [];
  switch (b.type) {
    case "text":
    case "output_text":
    case "input_text":
      return compact([textBlock(b.text)]);
    case "thinking":
      return typeof b.thinking === "string" && b.thinking ? [{ kind: "thinking", text: b.thinking }] : [];
    case "redacted_thinking":
      return [{ kind: "thinking", text: "［已编辑的思考内容］" }];
    case "tool_use":
      return [
        {
          kind: "tool_use",
          id: String(b.id ?? b.tool_use_id ?? ""),
          name: String(b.name ?? ""),
          input: prettyJsonOrRaw(typeof b.input === "string" ? b.input : JSON.stringify(b.input ?? {})),
        },
      ];
    case "tool_result":
      return [
        {
          kind: "tool_result",
          tool_use_id: String(b.tool_use_id ?? ""),
          content: contentToText(b.content),
          is_error: b.is_error === true,
        },
      ];
    case "image":
      return [{ kind: "image", media_type: b.media_type }];
    case "image_url":
      return [{ kind: "image", media_type: b.image_url?.url?.slice(0, 40) }];
    default:
      // 未知块（server_tool_use、web_search_tool_result 等）：以 JSON 展示
      return compact([textBlock(JSON.stringify(b, null, 2))]);
  }
}

function compact<T>(items: (T | null)[]): T[] {
  return items.filter((x): x is T => x != null);
}

/** tool_result 的 content：字符串或块数组 → 纯文本 */
function contentToText(content: unknown): string {
  if (typeof content === "string") return content;
  if (Array.isArray(content)) {
    return content
      .map((c) => (typeof c === "string" ? c : fromContentBlock(c).map((b) => (b.kind === "text" ? b.text : `［${b.kind}］`)).join("")))
      .join("\n");
  }
  return content == null ? "" : JSON.stringify(content, null, 2);
}

/** 一条 message（Anthropic 的 messages[] 元素或 OpenAI 的 choices[].message）→ 回放消息 */
function toReplayMessage(m: any): ReplayMessage | null {
  if (!m || typeof m !== "object") return null;
  const role: ReplayRole =
    m.role === "system" || m.role === "user" || m.role === "assistant" || m.role === "tool" ? m.role : "other";
  let blocks: ContentBlock[] = [];
  if (typeof m.content === "string") blocks = compact([textBlock(m.content)]);
  else if (Array.isArray(m.content)) blocks = m.content.flatMap(fromContentBlock);
  // OpenAI 风格：reasoning_content / tool_calls 挂在消息上而不在 content 里
  const thinking = textBlock(m.reasoning_content);
  if (thinking) blocks.push(thinking);
  if (Array.isArray(m.tool_calls)) {
    for (const tc of m.tool_calls) {
      blocks.push({
        kind: "tool_use",
        id: String(tc?.id ?? ""),
        name: String(tc?.function?.name ?? ""),
        input: prettyJsonOrRaw(String(tc?.function?.arguments ?? "")),
      });
    }
  }
  return { role, blocks };
}

/** 请求体 → 系统提示词 + 按顺序的对话消息；解析不出 → null */
export function parseRequestBody(body: string): ParsedRequest | null {
  let obj: any;
  try {
    obj = JSON.parse(body);
  } catch {
    return null;
  }
  if (!obj || typeof obj !== "object" || !Array.isArray(obj.messages)) return null;
  let system: ContentBlock[] = [];
  if (typeof obj.system === "string") system = compact([textBlock(obj.system)]);
  else if (Array.isArray(obj.system)) system = obj.system.flatMap(fromContentBlock);
  const messages = compact<ReplayMessage>(obj.messages.map(toReplayMessage));
  return { system, messages };
}

interface UsageParts {
  input?: number;
  output?: number;
  cacheRead?: number;
  cacheCreation?: number;
}

function usageText(u: UsageParts | undefined): string {
  if (!u) return "";
  const parts: string[] = [];
  const n = (v?: number) => (v == null ? "" : v.toLocaleString());
  const input = (u.input ?? 0) + (u.cacheRead ?? 0) + (u.cacheCreation ?? 0);
  parts.push(`入 ${n(input)}`);
  parts.push(`出 ${n(u.output)}`);
  if (u.cacheRead) parts.push(`缓存读 ${n(u.cacheRead)}`);
  if (u.cacheCreation) parts.push(`缓存写 ${n(u.cacheCreation)}`);
  return parts.join(" ｜ ");
}

/** 响应体（Anthropic / OpenAI 的 JSON 或 SSE）→ 回放块 + 用量 */
export function parseResponseBody(body: string): ParsedResponse {
  const text = body ?? "";
  const trimmed = text.trim();
  if (!trimmed) {
    return { blocks: [], usage: "", stop_reason: "", incomplete: false, error: "" };
  }
  const sse = looksLikeSse(trimmed);
  const result = sse ? parseSse(trimmed) : parseJsonResponse(trimmed);
  // 截断副本的尾标：不是报文的一部分
  const cut = text.lastIndexOf(TRUNCATED_MARK);
  if (cut >= 0) result.incomplete = true;
  return result;
}

function looksLikeSse(text: string): boolean {
  const firstLine = text.split(/\r?\n/, 1)[0].trim();
  return /^(?:data|event|id|retry):/.test(firstLine) || firstLine.startsWith(":");
}

function parseJsonResponse(text: string): ParsedResponse {
  const empty: ParsedResponse = { blocks: [], usage: "", stop_reason: "", incomplete: false, error: "" };
  let obj: any;
  try {
    obj = JSON.parse(text);
  } catch {
    // 不是 JSON（被截断的 JSON、纯文本）：原样展示
    return { ...empty, blocks: compact([textBlock(text)]), incomplete: text.includes(TRUNCATED_MARK) };
  }
  if (obj?.type === "error" || obj?.error) {
    const err = obj?.error ?? obj;
    return { ...empty, error: typeof err === "string" ? err : (err.message ?? JSON.stringify(err, null, 2)) };
  }
  // OpenAI chat completion
  if (Array.isArray(obj?.choices)) {
    const choice = obj.choices[0] ?? {};
    const m = toReplayMessage(choice.message ?? choice.delta ?? {}) ?? { role: "assistant", blocks: [] };
    return {
      ...empty,
      blocks: m.blocks,
      usage: usageText({
        input: obj.usage?.prompt_tokens,
        output: obj.usage?.completion_tokens,
        cacheRead: obj.usage?.prompt_tokens_details?.cached_tokens,
      }),
      stop_reason: choice.finish_reason ?? "",
    };
  }
  // Anthropic message
  if (Array.isArray(obj?.content)) {
    return {
      ...empty,
      blocks: obj.content.flatMap(fromContentBlock),
      usage: usageText({
        input: obj.usage?.input_tokens,
        output: obj.usage?.output_tokens,
        cacheRead: obj.usage?.cache_read_input_tokens,
        cacheCreation: obj.usage?.cache_creation_input_tokens,
      }),
      stop_reason: obj.stop_reason ?? "",
    };
  }
  // 其它 JSON（上游自定义格式）：美化后展示
  return { ...empty, blocks: compact([textBlock(JSON.stringify(obj, null, 2))]) };
}

interface SseEvent {
  event: string;
  data: string;
}

/** 按空行切事件；data 多行以换行拼接。最后一段没有空行收尾的也收下（截断的流） */
function splitSseEvents(text: string): SseEvent[] {
  const events: SseEvent[] = [];
  let event = "";
  const dataLines: string[] = [];
  const flush = () => {
    if (dataLines.length) events.push({ event, data: dataLines.join("\n") });
    event = "";
    dataLines.length = 0;
  };
  for (const rawLine of text.split(/\r?\n/)) {
    const line = rawLine.replace(/\r$/, "");
    if (line === "") {
      flush();
      continue;
    }
    if (line.startsWith(TRUNCATED_MARK)) continue;
    if (line.startsWith("event:")) event = line.slice(6).trim();
    else if (line.startsWith("data:")) dataLines.push(line.slice(5).replace(/^ /, ""));
    // 其余（id:、retry:、注释）忽略
  }
  flush();
  return events;
}

function parseSse(text: string): ParsedResponse {
  const result: ParsedResponse = { blocks: [], usage: "", stop_reason: "", incomplete: false, error: "" };
  const usage: UsageParts = {};
  let current: ContentBlock | null = null;
  const openAiToolArgs = new Map<number, ToolUseBlock>();
  let sawEvent = false;

  for (const ev of splitSseEvents(text)) {
    if (ev.data === "[DONE]") continue;
    let d: any;
    try {
      d = JSON.parse(ev.data);
    } catch {
      // 截断的最后一个事件：标记不完整
      result.incomplete = true;
      continue;
    }
    sawEvent = true;
    if (d?.type === "error" || ev.event === "error") {
      const err = d?.error ?? d;
      result.error = typeof err === "string" ? err : (err.message ?? JSON.stringify(err, null, 2));
      continue;
    }
    switch (d?.type) {
      case "message_start": {
        const u = d.message?.usage ?? {};
        usage.input = u.input_tokens;
        usage.cacheRead = u.cache_read_input_tokens;
        usage.cacheCreation = u.cache_creation_input_tokens;
        usage.output = u.output_tokens;
        break;
      }
      case "content_block_start": {
        const b = d.content_block ?? {};
        if (b.type === "tool_use") {
          current = { kind: "tool_use", id: String(b.id ?? ""), name: String(b.name ?? ""), input: "" };
        } else if (b.type === "thinking") {
          current = { kind: "thinking", text: b.thinking ?? "" };
        } else if (b.type === "text") {
          current = { kind: "text", text: b.text ?? "" };
        } else {
          current = null;
          result.blocks.push(...fromContentBlock(b));
        }
        if (current) result.blocks.push(current);
        break;
      }
      case "content_block_delta": {
        const delta = d.delta ?? {};
        if (delta.type === "input_json_delta" && current?.kind === "tool_use") {
          current.input += delta.partial_json ?? "";
        } else if (delta.type === "text_delta" && current?.kind === "text") {
          current.text += delta.text ?? "";
        } else if (delta.type === "thinking_delta" && current?.kind === "thinking") {
          current.text += delta.thinking ?? "";
        }
        break;
      }
      case "message_delta": {
        if (d.usage?.output_tokens != null) usage.output = d.usage.output_tokens;
        if (d.delta?.stop_reason) result.stop_reason = d.delta.stop_reason;
        break;
      }
      // OpenAI chat completion chunk
      case "chat.completion.chunk":
      case undefined: {
        const choice = d?.choices?.[0];
        if (!choice) break;
        const delta = choice.delta ?? choice.message ?? {};
        const t = textBlock(delta.content);
        if (t) appendText(result, t.text);
        const th = textBlock(delta.reasoning_content);
        if (th) appendThinking(result, th.text);
        for (const tc of delta.tool_calls ?? []) {
          const idx = tc.index ?? 0;
          let b = openAiToolArgs.get(idx);
          if (!b) {
            b = { kind: "tool_use", id: String(tc.id ?? ""), name: String(tc.function?.name ?? ""), input: "" };
            openAiToolArgs.set(idx, b);
            result.blocks.push(b);
          }
          if (tc.function?.arguments) b.input += tc.function.arguments;
        }
        if (choice.finish_reason) result.stop_reason = choice.finish_reason;
        if (d?.usage) {
          usage.input = d.usage.prompt_tokens;
          usage.output = d.usage.completion_tokens;
          usage.cacheRead = d.usage.prompt_tokens_details?.cached_tokens;
        }
        break;
      }
    }
  }
  for (const b of result.blocks) {
    if (b.kind === "tool_use") b.input = prettyJsonOrRaw(b.input);
  }
  result.usage = usageText(usage);
  if (!sawEvent && !result.blocks.length) result.incomplete = true;
  return result;
}

/** 流式文本块：与上一块同为文本则续接，否则新开一块 */
function appendText(result: ParsedResponse, text: string) {
  const last = result.blocks[result.blocks.length - 1];
  if (last?.kind === "text") last.text += text;
  else result.blocks.push({ kind: "text", text });
}

function appendThinking(result: ParsedResponse, text: string) {
  const last = result.blocks[result.blocks.length - 1];
  if (last?.kind === "thinking") last.text += text;
  else result.blocks.push({ kind: "thinking", text });
}
