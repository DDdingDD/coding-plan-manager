//! 会话归属：从请求体提取会话键与会话标题，以及「对话回放」选片用的主循环判定。
//! 纯函数，不依赖 tauri，便于单测。
//!
//! 会话键规则（按优先级，取到即止）：
//! 1. `metadata.user_id`：Claude Code 的 JSON 字符串 `{"device_id":…,"session_id":"<uuid>"}`，
//!    或官方格式 `user_<hex>_account_<uuid>_session_<uuid>`（取 `_session_` 之后的部分）
//! 2. `metadata.session_id`
//! 3. 顶层 `session_id` / `conversation_id` / `prompt_cache_key`（兼容其它客户端，尽力而为）
//! 都没有 → 空串，调用方决定是否继承前缀来源行的键（count_tokens 请求没有 metadata）。
//! 只取 session_id，不存 device_id / account_uuid。
//!
//! 键与标题都用**定位提取**而不是整体解析：请求转发路径上 usage 已对请求体整体解析过
//! 一次，再解析一遍 2MB 是白花的几毫秒；落库副本被 2MB 截断后整体解析必然失败；
//! 回填的增量行只有后缀、根本不是合法 JSON。整体解析的参考实现只留给单测交叉校验。

use serde_json::{Map, Value};

/// 标题最长字符数
const MAX_TITLE_CHARS: usize = 80;
/// 顶层回退键
const TOP_LEVEL_KEYS: [&str; 3] = ["session_id", "conversation_id", "prompt_cache_key"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionInfo {
    /// 会话键（session_id），没有则为空串
    pub key: String,
    /// 带工具定义的请求给出：第一条 user 消息里第一段用户文本的前 80 字
    pub title: Option<String>,
}

/// 从请求体（完整、截断副本或增量后缀均可）提取会话键与标题；拿不到 → 空值
pub fn inspect(body: &str) -> SessionInfo {
    SessionInfo {
        key: extract_key(body),
        title: title_from_head(body),
    }
}

/// 「对话回放」选片：请求是否承载主循环对话（有工具定义，或 messages 里已有 assistant
/// 轮次）。安全审查等旁路请求没有工具且全是 user 角色，据此排除。
/// 整体解析，失败（截断/损坏）视为否——只在打开回放时调用，不在热路径上
pub fn is_main_conversation(body: &str) -> bool {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let has_tools = obj
        .get("tools")
        .and_then(|t| t.as_array())
        .is_some_and(|a| !a.is_empty());
    let has_assistant = obj
        .get("messages")
        .and_then(|m| m.as_array())
        .is_some_and(|a| a.iter().any(|m| role_is(m, "assistant")));
    has_tools || has_assistant
}

/// 兜底选片：请求体可解析且 messages 非空（回放找不到主循环请求时，退到最新一条
/// 带对话历史的请求）
pub fn has_messages(body: &str) -> bool {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    obj.get("messages")
        .and_then(|m| m.as_array())
        .is_some_and(|a| !a.is_empty())
}

// ---------------------------------------------------------------------------
// 键：定位提取
// ---------------------------------------------------------------------------

fn extract_key(body: &str) -> String {
    // 倒着逐个 "metadata" 试：工具的 JSON schema 里也可能出现名为 metadata 的属性，
    // 但那种对象里没有会话键；真的 metadata 在请求体尾部
    let mut rest = body;
    while let Some(pos) = rest.rfind("\"metadata\"") {
        if let Some(k) = json_value_after(rest, pos + "\"metadata\"".len())
            .and_then(|v| match v {
                Value::Object(meta) => key_from_metadata(&meta),
                _ => None,
            })
        {
            return k;
        }
        // 对象本身被截断解析不出：按 "session_id":"…" 字面扫一个
        if let Some(k) = literal_session_id(rest, pos) {
            return k;
        }
        rest = &rest[..pos];
    }
    // 顶层回退键（其它客户端）
    for k in TOP_LEVEL_KEYS {
        let pat = format!("\"{k}\"");
        if let Some(pos) = body.rfind(&pat) {
            if let Some(Value::String(s)) = json_value_after(body, pos + pat.len()) {
                if let Some(k) = non_empty(&s) {
                    return k;
                }
            }
        }
    }
    String::new()
}

/// 从 `start` 起跳过空白，须遇 `:`，再流式解析其后的第一个 JSON 值（后面还有别的键）
fn json_value_after(text: &str, start: usize) -> Option<Value> {
    let rest = text[start..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    serde_json::Deserializer::from_str(rest)
        .into_iter::<Value>()
        .next()?
        .ok()
}

/// 截断兜底：自 `from` 起找 `"session_id":"<值>"` 字面（user_id 嵌在 JSON 字符串里时
/// 引号带转义，键本身写成 `"session_id\"`，两种形态都认）。值必须完整（有结束引号）：
/// 截在值中间的半截键不算标识，否则会生出一个只有一条请求的垃圾会话
fn literal_session_id(text: &str, from: usize) -> Option<String> {
    let mut best: Option<usize> = None;
    for pat in ["\"session_id\\\":", "\"session_id\":"] {
        if let Some(p) = text[from..].find(pat) {
            let at = from + p + pat.len();
            if best.map_or(true, |b| at < b) {
                best = Some(at);
            }
        }
    }
    let rest = text[best?..].trim_start();
    let rest = rest
        .strip_prefix("\\\"")
        .or_else(|| rest.strip_prefix('"'))?;
    let end = rest.find(['\\', '"'])?;
    non_empty(&rest[..end])
}

fn key_from_metadata(meta: &Map<String, Value>) -> Option<String> {
    if let Some(k) = meta
        .get("user_id")
        .and_then(|u| u.as_str())
        .and_then(key_from_user_id)
    {
        return Some(k);
    }
    meta.get("session_id")
        .and_then(|s| s.as_str())
        .and_then(non_empty)
}

/// `metadata.user_id` → 会话键。两种形态：
/// - JSON 字符串 `{"device_id":"…","account_uuid":"","session_id":"<uuid>"}`
/// - 官方格式 `user_<hex>_account_<uuid>_session_<uuid>`
/// 其它形态不当作会话键（可能是设备/账号标识）
fn key_from_user_id(s: &str) -> Option<String> {
    if s.starts_with('{') {
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(s) else {
            return None;
        };
        return map
            .get("session_id")
            .and_then(|v| v.as_str())
            .and_then(non_empty);
    }
    let id = s.rfind("_session_").map(|p| &s[p + "_session_".len()..])?;
    if id.is_empty() || id.contains('_') {
        return None;
    }
    Some(id.to_string())
}

// ---------------------------------------------------------------------------
// 标题：定位提取
// ---------------------------------------------------------------------------

/// 会话标题：取第一条 user 消息里第一段用户自己写的文本（前 80 字）。两个前提：
/// - 请求带非空 `tools`（主循环 / 子代理请求）。同一会话里更早的启动探测（正文只有
///   "Hi"、无工具）、标题生成（`<session>…</session> Write the title…`，tools 为空）、
///   CLAUDE.md 检查等旁路请求都不带工具，不能让它们抢先写下标题
/// - 第一条消息在请求体头部，截断副本里也完整；只解析 messages 数组的第一个元素
///
/// 不要求"首轮回合"：续接的会话首条 user 消息仍是原始任务描述，比没有标题强
fn title_from_head(body: &str) -> Option<String> {
    if !has_tools(body) {
        return None;
    }
    let pos = body.find("\"messages\":")? + "\"messages\":".len();
    let rest = body[pos..].trim_start();
    let rest = rest.strip_prefix('[')?.trim_start();
    let first = serde_json::Deserializer::from_str(rest)
        .into_iter::<Value>()
        .next()?
        .ok()?;
    let Value::Object(msg) = first else {
        return None;
    };
    if msg.get("role").and_then(|r| r.as_str()) != Some("user") {
        return None;
    }
    first_usable_text(msg.get("content"))
}

/// 顶层 `tools` 是否为非空数组：取最后一个 `"tools":` 之后的值（字符串值里的引号
/// 都带转义，不会误匹配；嵌套对象里同名键极少出现在顶层 tools 之后，出现也只是多
/// 给一个标题）
fn has_tools(body: &str) -> bool {
    let Some(pos) = body.rfind("\"tools\":") else {
        return false;
    };
    matches!(
        json_value_after(body, pos + "\"tools\"".len()),
        Some(Value::Array(a)) if !a.is_empty()
    )
}

/// user 消息的 content（字符串或块数组）里第一段可用文本
fn first_usable_text(content: Option<&Value>) -> Option<String> {
    match content {
        Some(Value::String(s)) => clean_title(s),
        Some(Value::Array(blocks)) => blocks.iter().find_map(|b| {
            (b.get("type").and_then(|t| t.as_str()) == Some("text"))
                .then(|| b.get("text").and_then(|t| t.as_str()))
                .flatten()
                .and_then(clean_title)
        }),
        _ => None,
    }
}

/// 去掉前导系统提醒、跳过客户端生成的 `<tag>` 包裹块（`<local-command-caveat>`、
/// `<command-name>`、`<local-command-stdout>` 等）、折叠空白、截到 80 字（按字符边界）；
/// 没有用户文本 → None
fn clean_title(s: &str) -> Option<String> {
    let mut t = s.trim();
    // 同一文本块里系统提醒之后才是用户说的话
    if t.starts_with("<system-reminder>") {
        t = match t.find("</system-reminder>") {
            Some(end) => t[end + "</system-reminder>".len()..].trim(),
            None => "",
        };
    } else if is_tag_wrapped(t) {
        return None;
    }
    if t.is_empty() {
        return None;
    }
    let folded = t.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(folded.chars().take(MAX_TITLE_CHARS).collect())
}

/// `<name>` / `<name-other>` 开头：客户端生成的包裹块，不是用户写的
fn is_tag_wrapped(t: &str) -> bool {
    let Some(rest) = t.strip_prefix('<') else {
        return false;
    };
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    (!name.is_empty()) && rest[name.len()..].starts_with('>')
}

fn role_is(m: &Value, role: &str) -> bool {
    m.get("role").and_then(|r| r.as_str()) == Some(role)
}

fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(extras: &str) -> String {
        format!(r#"{{"model":"m","messages":[{{"role":"user","content":"hi"}}]{extras}}}"#)
    }

    /// 参考实现：整体解析后的语义（定位版必须与之一致）
    fn inspect_parsed(body: &str) -> SessionInfo {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(body) else {
            return SessionInfo::default();
        };
        let key = obj
            .get("metadata")
            .and_then(|m| m.as_object())
            .and_then(key_from_metadata)
            .or_else(|| {
                TOP_LEVEL_KEYS
                    .iter()
                    .filter_map(|k| obj.get(*k).and_then(|v| v.as_str()))
                    .find_map(non_empty)
            })
            .unwrap_or_default();
        let title = obj
            .get("tools")
            .and_then(|t| t.as_array())
            .filter(|a| !a.is_empty())
            .and_then(|_| {
                obj.get("messages")
                    .and_then(|m| m.as_array())
                    .and_then(|a| a.first())
                    .and_then(|m| first_usable_text(m.get("content")))
            });
        SessionInfo { key, title }
    }

    #[test]
    fn key_from_user_id_json_string() {
        let b = body(r#","metadata":{"user_id":"{\"device_id\":\"d\",\"account_uuid\":\"\",\"session_id\":\"11111111-2222-3333-4444-555555555555\"}"},"tools":[{"name":"Bash"}]"#);
        let info = inspect(&b);
        assert_eq!(info.key, "11111111-2222-3333-4444-555555555555");
        assert_eq!(info.title.as_deref(), Some("hi"));
        assert_eq!(info, inspect_parsed(&b));
    }

    #[test]
    fn key_from_user_id_official_format() {
        let b = body(
            r#","metadata":{"user_id":"user_abc123_account_11111111-2222-3333-4444-555555555555_session_aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"}"#,
        );
        assert_eq!(inspect(&b).key, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
    }

    #[test]
    fn key_fallbacks_metadata_then_top_level() {
        // metadata 里没有可用 user_id → metadata.session_id
        let b = body(r#","metadata":{"user_id":"opaque","session_id":" from-metadata "}}"#);
        assert_eq!(inspect(&b).key, "from-metadata");
        // 顶层回退键（其它客户端）
        for k in ["session_id", "conversation_id", "prompt_cache_key"] {
            let b = body(&format!(r#","{k}":"top-{k}""#));
            assert_eq!(inspect(&b).key, format!("top-{k}"));
            assert_eq!(inspect(&b), inspect_parsed(&b));
        }
    }

    #[test]
    fn key_empty_when_absent_or_invalid() {
        assert_eq!(inspect(&body("")).key, "");
        // user_id 是 JSON 但没有 session_id：不拿 device_id 顶替
        let b = body(r#","metadata":{"user_id":"{\"device_id\":\"d\"}"}"#);
        assert_eq!(inspect(&b).key, "");
        assert_eq!(inspect("not json").key, "");
        assert_eq!(inspect("[1,2]").key, "");
        assert_eq!(inspect("").key, "");
    }

    #[test]
    fn key_from_truncated_body() {
        // 落库副本在 metadata 对象里被截断（值已完整、对象没收尾）：流式解析失败，
        // 按字面扫 session_id
        let full = body(r#","metadata":{"user_id":"{\"device_id\":\"d\",\"session_id\":\"trunc-1\"}"},"tools":[]}"#);
        let at = full.find("trunc-1").unwrap();
        let cut = &full[..at + "trunc-1\\\"".len()];
        assert_eq!(inspect(cut).key, "trunc-1");
        // 截在值中间：半截键不算标识（否则会生出一个只有一条请求的垃圾会话）
        assert_eq!(inspect(&full[..at + "trunc".len()]).key, "");
        // 不嵌在字符串里的普通形态
        let cut = r#"{"messages":[],"metadata":{"session_id":"plain-1""#;
        assert_eq!(inspect(cut).key, "plain-1");
    }

    #[test]
    fn key_from_delta_suffix() {
        // 增量行的后缀：从 messages 数组中部开始，metadata 在尾部，之后还有工具定义
        let tail = r#"m4],"metadata":{"user_id":"{\"device_id\":\"d\",\"session_id\":\"sid-1\"}"},"tools":[{"name":"Bash"}]}"#;
        assert_eq!(inspect(tail).key, "sid-1");
        let tail = r#"],"metadata":{"user_id":"user_x_account_a_session_off-1"},"stream":true}"#;
        assert_eq!(inspect(tail).key, "off-1");
    }

    #[test]
    fn key_prefers_real_metadata_over_schema_mention() {
        // 工具 schema 里也有名为 metadata 的属性（在真正的 metadata 之后出现），不含会话键
        let tail = r#","metadata":{"user_id":"{\"session_id\":\"real\"}"},"tools":[{"input_schema":{"properties":{"metadata":{"type":"object"}}}}]}"#;
        assert_eq!(inspect(tail).key, "real");
        // 正文里贴了含 metadata 的 JSON：真键在最后，rfind 取到它
        let b = body(r#","metadata":{"user_id":"{\"session_id\":\"last\"}"},"system":[{"type":"text","text":"... \"metadata\":{\"session_id\":\"in-text\"} ..."}]}"#);
        assert_eq!(inspect(&b).key, "last");
    }

    #[test]
    fn title_rules() {
        const TOOLS: &str = r#","tools":[{"name":"Bash"}]"#;
        // 块数组：跳过系统提醒块与客户端生成的包裹块（本地命令回显等）
        let b = format!(
            r#"{{"messages":[{{"role":"user","content":[
                {{"type":"text","text":"<system-reminder>ignore me</system-reminder>"}},
                {{"type":"text","text":"<local-command-caveat>Caveat: The messages below were generated by the"}},
                {{"type":"text","text":"<command-name>/model</command-name>\n            <command-message>model"}},
                {{"type":"text","text":"  帮我\n  看看这个 bug  "}}
            ]}}]{TOOLS}}}"#
        );
        assert_eq!(inspect(&b).title.as_deref(), Some("帮我 看看这个 bug"));
        assert_eq!(inspect(&b), inspect_parsed(&b));
        // 系统提醒与用户输入在同一块
        let b = format!(r#"{{"messages":[{{"role":"user","content":[{{"type":"text","text":"<system-reminder>x</system-reminder>真实问题"}}]}}]{TOOLS}}}"#);
        assert_eq!(inspect(&b).title.as_deref(), Some("真实问题"));
        // 标题生成请求：tools 为空，正文是 <session>…</session> Write the title… → 不给标题
        let b = r#"{"messages":[{"role":"user","content":"<session>\n帮我审核下文档\n</session>\n\nWrite the title"}],"tools":[]}"#;
        assert_eq!(inspect(b).title, None);
        assert_eq!(inspect(b), inspect_parsed(b));
        // 启动探测（正文只有 "Hi"）、没带 tools 的旁路请求 → 无标题
        assert_eq!(inspect(&body("")).title, None);
        assert_eq!(inspect(&body(r#","metadata":{"user_id":"{\"session_id\":\"s\"}"}"#)).title, None);
        // 续接的会话（已有 assistant 轮次）：首条 user 消息仍是原始任务描述
        let b = format!(r#"{{"messages":[{{"role":"user","content":"原始任务"}},{{"role": "assistant","content":"a"}}]{TOOLS}}}"#);
        assert_eq!(inspect(&b).title.as_deref(), Some("原始任务"));
        // 只有系统提醒 / 首条不是 user（tool_result 打头）→ 无标题
        let b = format!(r#"{{"messages":[{{"role":"user","content":"<system-reminder>only</system-reminder>"}}]{TOOLS}}}"#);
        assert_eq!(inspect(&b).title, None);
        let b = format!(r#"{{"messages":[{{"role":"user","content":[{{"type":"tool_result","content":"ok"}}]}}]{TOOLS}}}"#);
        assert_eq!(inspect(&b).title, None);
        // 空 messages / 不是对象
        assert_eq!(inspect(&format!(r#"{{"messages":[]}}{TOOLS}"#)).title, None);
        assert_eq!(inspect(&format!(r#"{{"messages":"x"}}{TOOLS}"#)).title, None);
        // 字符串值里的 "tools": 带转义引号，不算工具定义；tools 本身被截断也不算
        let b = r#"{"messages":[{"role":"user","content":"x \"tools\":[1]"}]}"#;
        assert_eq!(inspect(b).title, None);
        let b = r#"{"messages":[{"role":"user","content":"hi"}],"tools":[{"name":"Ba"#;
        assert_eq!(inspect(b).title, None);
        // 截到 80 字（多字节按字符计）
        let long = "字".repeat(100);
        let b = format!(r#"{{"messages":[{{"role":"user","content":"{long}"}}]{TOOLS}}}"#);
        assert_eq!(inspect(&b).title.as_deref().map(|t| t.chars().count()), Some(80));
    }

    #[test]
    fn main_conversation_detection() {
        let with_tools = body(r#","tools":[{"name":"Bash"}]"#);
        assert!(is_main_conversation(&with_tools));
        let with_assistant = r#"{"messages":[{"role":"user","content":"q"},{"role":"assistant","content":"a"}]}"#;
        assert!(is_main_conversation(with_assistant));
        // 旁路请求：无工具、全是 user
        assert!(!is_main_conversation(&body("")));
        assert!(!is_main_conversation("not json"));
        assert!(has_messages(&body("")));
        assert!(!has_messages(r#"{"messages":[]}"#));
        assert!(!has_messages("not json"));
    }
}
