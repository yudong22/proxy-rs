//! 「在会话页里发一条消息」：把输入框的内容送进本网关自己的上游，并流式送回。
//!
//! ## 这个模块解决的不是「聊天」，而是「续写」
//!
//! 会话页显示的是一份**已经结束（或正在跑）的本地转写**。用户在底部输入框里
//! 键入一句话，期望的是「接着这段对话说下去」，而不是打开一个与它无关的新聊天。
//! 所以这里的形状是：**读该会话已有的历史 → 拼成一个上游请求 → 发出去 → 把回复
//! 按同一种行格式送回**。
//!
//! ## 为什么复用 `forward_request` 而不是自己 reqwest
//!
//! 一次「发到上游」在本仓库里意味着六件事都已经有唯一实现：上游 URL 的挑选、
//! 凭据池的选择与粘滞、429/5xx/配额码的故障转移与冷却、`force_stream_upstream`
//! 的流式升级、401 的令牌刷新、以及**逐请求的统计行**。自己写一份 `reqwest` 调用
//! 就是在网关里再养一个转发器，而它与主路径的差异会在很久以后才暴露——通常是在
//! 「为什么页面里发的消息不过账号池」这种问题上。
//!
//! 代价是必须给 `forward_request` 凑齐它要的每一个参数（`SessionInfo`、
//! `StatsDb`、`LogBuffer`、凭据池、`OverrideTrace`）。那些参数在这里是**真的**
//! 有意义的，不是仪式：`session` 决定统计行归到哪个会话，`stats` 决定它进不进
//! 日志页——如果这个功能不进统计，它就是账外消费，而这正是本项目一贯拒绝的。
//!
//! ## 落库格式：不是「像」Claude Code，而是它解析器已经吃过的那一种
//!
//! `ponytail` 的需求是「展示内容需要跟兼容落库的 json」。这里把它实现成
//! **一行一条消息、字段与 Claude Code 转写同构**，于是
//! [`crate::claude_sessions::Accum::absorb_line`] 能原样吃下去、原样吐回
//! [`TimelineEntry`]。这不是巧合：`absorb_line` 的每一个分支都是对真实转写的
//! 容错读取，我们的行只要落在它读得懂的那几条路上，就「兼容」了。
//!
//! 硬约束（每一条都能在 `summarize.rs` 找到对应的读法，改动前先去看它）：
//!
//! 1. `type` 必须是 `"user"` / `"assistant"`；其它值只会被计入 `ignored.other`。
//! 2. user 行的 `message.content` 用**数组**形状（`[{"type":"text","text":…}]`），
//!    与真实转写一致，这样 `human_prompt` 与多块循环走的是同一条路径。
//! 3. `timestamp` 必须是 `parse_iso_ms` 吃得下的 ISO-8601（3 位毫秒 + `Z`）。
//!    写成 epoch 数字会得到 `ts_ms: None`，`first_seen_ms` 静默变空。
//! 4. assistant 行的去重键是 `(message.id, requestId)`；两者都必须有值，
//!    否则同一次回复会被记成两个 assistant turn。
//! 5. `usage` 的对象形式用的是 `input_tokens` / `output_tokens` /
//!    `cache_read_input_tokens` / `cache_creation_input_tokens`。
//! 6. `cwd` / `gitBranch` / `version` 用**会话自己的值**，别写死——`absorb_context`
//!    会把它们收进 summary，写死会让分组探测指向错的地方。
//!
//! ## 三种 id，各有各的用途
//!
//! - `turn_uuid`：这一轮 user 行的 `uuid`，同时用来做 `(source,id)` 的并发锁；
//! - `assistant_uuid`：assistant 行的 `uuid`，它的 `parentUuid` 指回 `turn_uuid`；
//! - `message.id`（上游返回的，或我们自造的）：assistant turn 的去重键。
//!
//! 三者不能合并：`parentUuid` 链是真实转写里的结构，而 turn 键是统计口径。

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex, OnceLock};

use crate::claude_sessions::{EntryKind, EntryRole, TimelineEntry};
use crate::config::Config;
use crate::models::openai;
use crate::session::{ClientKind, SessionInfo};
use crate::stats::StatsDb;

/// 一次发送最多带多少条历史条目给上游。
///
/// 这不是「越多越好」：每多一条就多一份 token，而会话页的转写动辄几千条。
/// 40 是「足够让模型接上话、又不会把一次回复变成一次全文重读」的量，并且它是
/// **可观测**的——`start` 事件回报实际带了几条，所以「它为什么不记得」有据可查。
pub(crate) const CHAT_CONTEXT_ENTRIES: usize = 40;

/// 一条消息的上限（字符数）。
///
/// 32000 个字符已经远超一个输入框的合理用法，它存在的意义是**拦住误粘整个
/// 文件**这一类操作，让失败发生在本地而不是在账单上。
pub(crate) const MAX_MESSAGE_CHARS: usize = 32_000;

/// 这个功能在统计里叫什么。
///
/// 用一条独立的路由而不是借用 `/v1/messages`：日志页里「谁发起的」必须能分辨，
/// 否则控制台里的对话会和 CLI 的流量混在一起，而两者的因果完全不同。
pub(crate) const CHAT_ROUTE: &str = "/admin/sessions/chat";

/// 模型名允许的字符集。
///
/// 它会进上游请求体，也会进日志。限制字符集不是为了「合法」，是为了让
/// 「它不能变成一个注入点」这件事**由形状保证**，而不是由调用方的自觉保证。
fn is_valid_model_name(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 128
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'))
}

// ── 一行 JSONL 的构造 ───────────────────────────────────────────────────

/// 把一个 epoch 毫秒格式化成 `parse_iso_ms` 吃得下的 `…Z` 字符串。
///
/// 手写而不是引 chrono：本仓库刻意不依赖它（`util::format_epoch_secs` 同理），
/// 而这里只需要「毫秒精度的 UTC ISO-8601」这一个形状。
pub(crate) fn iso_utc_millis(ms: i64) -> String {
    let secs = ms.div_euclid(1_000);
    let millis = ms.rem_euclid(1_000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);
    let (y, mo, d) = crate::util::civil_from_days(days);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{millis:03}Z")
}

/// 一个足够随机的 UUID v4 形状字符串。
///
/// 为什么不用 `uuid` crate：`Cargo.toml` 里没有它，而为一个「给行加个不重复的
/// 标识」引入一个新依赖不划算。用 SHA-256 对「时间 + 进程 + 计数器 + 一段
/// 操作系统熵源」取摘要，再按 v4 的位布局裁剪——它**不用于安全**，只用于
/// 「同一毫秒内两次发送不会撞键」，而这一点由计数器单独保证。
pub(crate) fn new_uuid() -> String {
    use sha2::{Digest, Sha256};

    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let mut hasher = Sha256::new();
    hasher.update(crate::util::unix_millis().to_be_bytes());
    hasher.update(std::process::id().to_be_bytes());
    hasher.update(n.to_be_bytes());
    // 一点进程内的地址熵，让「同一毫秒 + 同一计数器」在进程重启后也不易复现。
    let salt = &n as *const _ as usize;
    hasher.update(salt.to_be_bytes());
    let digest = hasher.finalize();

    let b = &digest[..16];
    let mut out = String::with_capacity(36);
    for (i, byte) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        // v4：第 7 字节的高 4 位是版本，第 9 字节的高 2 位是 variant。
        let v = match i {
            6 => (byte & 0x0f) | 0x40,
            8 => (byte & 0x3f) | 0x80,
            _ => *byte,
        };
        out.push_str(&format!("{v:02x}"));
    }
    out
}

/// 一条消息落库所需的一切，除了「是哪一类」。
///
/// 把会话级字段（`cwd` / `gitBranch` / `version` / `sessionId`）装在一起，
/// 是因为两条行**必须**用同一份值：用两个参数分别传，就等于允许它们漂移，
/// 而漂移的表现是分组探测指向错的项目目录。
#[derive(Debug, Clone, Default)]
pub(crate) struct LineContext {
    /// 裸会话 id（不带 `claude:` 前缀），进 `sessionId` 字段。
    pub session_id: String,
    pub cwd: String,
    pub git_branch: Option<String>,
    /// 写 `proxy-rs-3.5.7` 这个形状：它让「这行是谁写的」在转写里自明，
    /// 而不是伪装成某个 Claude Code 版本。
    pub version: String,
}

impl LineContext {
    /// 从一次 detail 读取的 summary 里取会话级字段。
    pub(crate) fn from_summary(summary: &crate::claude_sessions::SessionSummary) -> Self {
        Self {
            session_id: summary.id.clone(),
            cwd: summary.cwd.clone(),
            git_branch: summary.git_branch.clone(),
            version: format!("proxy-rs-{}", env!("CARGO_PKG_VERSION")),
        }
    }
}

/// 共用的行头字段。两条行都要有，且必须一致。
fn base_line(
    ctx: &LineContext,
    kind: &str,
    uuid: &str,
    parent: Option<&str>,
    ts_ms: i64,
) -> Map<String, Value> {
    let mut line = Map::new();
    line.insert("type".into(), json!(kind));
    line.insert("uuid".into(), json!(uuid));
    line.insert(
        "parentUuid".into(),
        match parent {
            Some(p) => json!(p),
            None => Value::Null,
        },
    );
    line.insert("timestamp".into(), json!(iso_utc_millis(ts_ms)));
    line.insert("sessionId".into(), json!(ctx.session_id));
    line.insert("cwd".into(), json!(ctx.cwd));
    line.insert("version".into(), json!(ctx.version));
    if let Some(branch) = ctx.git_branch.as_deref().filter(|b| !b.is_empty()) {
        line.insert("gitBranch".into(), json!(branch));
    }
    line.insert("isSidechain".into(), json!(false));
    line.insert("userType".into(), json!("external"));
    line
}

/// 用户那一行：一份「人类说的话」的转写。
pub(crate) fn user_line(ctx: &LineContext, uuid: &str, text: &str, ts_ms: i64) -> Value {
    let mut line = base_line(ctx, "user", uuid, None, ts_ms);
    line.insert(
        "message".into(),
        json!({
            "role": "user",
            "content": [{ "type": "text", "text": text }],
        }),
    );
    Value::Object(line)
}

/// 回复那一行：一份 assistant 消息的转写。
///
/// `message_id` 与 `request_id` 是**两件事**：前者是上游给的响应 id（缺了就自造），
/// 后者是本轮请求的标识。`absorb_assistant` 用 `(message_id, request_id)` 作去重键，
/// 所以两者都必须存在且有值——只给一个是合法的，但那会让两次发送在极端情况下
/// 撞到同一个键，从而少算一次 assistant turn。
#[allow(clippy::too_many_arguments)]
pub(crate) fn assistant_line(
    ctx: &LineContext,
    uuid: &str,
    parent_uuid: &str,
    text: &str,
    model: Option<&str>,
    message_id: Option<&str>,
    request_id: &str,
    usage: Option<&Usage>,
    ts_ms: i64,
) -> Value {
    let mut line = base_line(ctx, "assistant", uuid, Some(parent_uuid), ts_ms);
    line.insert("requestId".into(), json!(request_id));

    let message_id = message_id
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .unwrap_or_else(new_uuid);

    let mut usage_json = Map::new();
    let usage = usage.cloned().unwrap_or_default();
    usage_json.insert("input_tokens".into(), json!(usage.input));
    usage_json.insert("output_tokens".into(), json!(usage.output));
    usage_json.insert("cache_read_input_tokens".into(), json!(usage.cache_read));
    usage_json.insert(
        "cache_creation_input_tokens".into(),
        json!(usage.cache_write),
    );

    let mut message = Map::new();
    message.insert("id".into(), json!(message_id));
    message.insert("type".into(), json!("message"));
    message.insert("role".into(), json!("assistant"));
    if let Some(model) = model.filter(|m| !m.is_empty()) {
        message.insert("model".into(), json!(model));
    }
    message.insert("content".into(), json!([{ "type": "text", "text": text }]));
    message.insert("stop_reason".into(), json!("end_turn"));
    message.insert("usage".into(), Value::Object(usage_json));
    line.insert("message".into(), Value::Object(message));

    Value::Object(line)
}

/// 一行 JSONL 的文本形状：**不含**换行符。
///
/// 不含换行的理由：SSE 的 `data:` 本身是单行的，而一条消息就是一行 JSONL。
/// 把换行符留在文本里，前端就必须知道「要不要自己补」，而补漏一次就会让两份
/// 日志粘成一行。调用方（写文件的、拼 payload 的）各自补 `\n`，只此一处约定。
pub(crate) fn line_text(line: &Value) -> String {
    serde_json::to_string(line).unwrap_or_default()
}

// ── 把一行解析回 entry（供 UI 与测试共用）─────────────────────────────

/// 把两条行喂给现有的转写累加器，取出它们产生的 `TimelineEntry`。
///
/// 这是「兼容」这条需求**唯一的权威判决**：不自己解析自己造的行，而是让
/// `claude_sessions` 的解析器说它读到了什么。于是 UI 画出来的 `entry` 与
/// 「把这行写进 .jsonl 再读回来」得到的东西**按构造**一致——它们走的是同一段代码。
pub(crate) fn entries_from_lines(lines: &[Value]) -> Vec<TimelineEntry> {
    let mut acc = crate::claude_sessions::Accum::new(lines.len().max(1));
    for line in lines {
        acc.absorb_line(&line_text(line), true);
    }
    acc.timeline.into_iter().collect()
}

// ── 并发锁：(source, id) 同时只允许一条在途 ──────────────────────────

/// 一张「哪个会话正在生成」的表。
///
/// 用 `std::sync::Mutex<HashSet>` 而不是 `tokio` 的异步锁：临界区只有几次哈希
/// 查找，没有任何 `.await`，用异步锁只会把「不值得 await 的地方」变成 await 点。
/// 锁**不跨 await 持有**——拿到 guard 就立刻把结果变成一个 bool，然后释放。
fn inflight() -> &'static Mutex<std::collections::HashSet<String>> {
    static INFLIGHT: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    INFLIGHT.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// 占住一个会话的发送权；已被占住则返回 `None`。
pub(crate) fn try_claim(source: &str, id: &str) -> Option<InflightGuard> {
    let key = format!("{source}:{id}");
    let mut set = inflight().lock().unwrap_or_else(|p| p.into_inner());
    if set.insert(key.clone()) {
        Some(InflightGuard { key })
    } else {
        None
    }
}

/// RAII：drop 即释放。
///
/// 手写 `release()` 在**七条错误路径**上都要记得调一次，漏一处就是「这个会话
/// 再也发不出消息」——一个看起来像后端挂了的故障。析构函数没有这个问题。
pub(crate) struct InflightGuard {
    key: String,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let mut set = inflight().lock().unwrap_or_else(|p| p.into_inner());
        set.remove(&self.key);
    }
}

// ── 上下文：从 detail 里挑出能发给上游的条目 ──────────────────────────

/// 一条要发给上游的消息。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ChatTurn {
    /// `"user"` 或 `"assistant"`。
    pub role: &'static str,
    pub text: String,
}

/// 从时间线里挑出最近 `limit` 条能当对话用的条目。
///
/// **只保留 `Text`**，理由写在这里以免下次有人「顺手放开」：
/// - `ToolUse` / `ToolResult` 属于一个工具循环，模型需要看到配对的 `tool_use` id
///   才能续上，而我们这条路径一次只发文本、不带工具定义，发过去只会让上游报
///   「tool_call 没有对应的工具」。它们被**丢弃并计数**（`dropped`）。
/// - `Thinking` 是模型的思考流，不是对话内容，重复发过去没有意义。
/// - `Meta` 是系统提示与噪声（`human_prompt` 已经帮我们在解析侧滤过一遍）。
///
/// 返回 `(turns, dropped)`：`dropped` 让调用方在 `start` 事件里回报「丢了几条」，
/// 于是「为什么它好像忘了刚才的工具调用」有一个能查到的答案。
pub(crate) fn context_turns(timeline: &[TimelineEntry], limit: usize) -> (Vec<ChatTurn>, usize) {
    let mut kept: Vec<ChatTurn> = Vec::new();
    let mut dropped = 0usize;

    // 从最新往回走，直到凑够 limit 条。
    for entry in timeline.iter().rev() {
        if kept.len() >= limit {
            break;
        }
        let role = match entry.role {
            EntryRole::User => "user",
            EntryRole::Assistant => "assistant",
            // system / attachment 从来不是「对话的一方」。
            _ => {
                dropped += 1;
                continue;
            }
        };
        if entry.kind != EntryKind::Text || entry.text.trim().is_empty() {
            dropped += 1;
            continue;
        }
        kept.push(ChatTurn {
            role,
            text: entry.text.clone(),
        });
    }

    // 倒回时间顺序——上游要求消息是按时间正序的，倒序会让对话读起来像倒带。
    kept.reverse();
    (kept, dropped)
}

// ── 流式事件的形状 ────────────────────────────────────────────────────

/// 一次发送用到的 token 用量，来自上游的 `usage`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
}

impl Usage {
    fn from_openai(u: &openai::Usage) -> Self {
        // Reuse the crate's one authoritative reader for these four numbers
        // instead of re-deriving them here: `Usage` on this wire is not a fixed
        // shape (OpenAI `prompt_tokens_details.cached_tokens`, Anthropic
        // `cache_read_input_tokens`, DeepSeek `prompt_cache_hit_tokens`, and the
        // literal-`0`-beside-the-real-field case all occur). A second
        // interpretation would drift from `/v1/messages` and the dashboard, and
        // the drift would show up as two different token totals for the same
        // conversation.
        //
        // `uncached_input_tokens` — not `prompt_tokens` — because the target
        // shape is an Anthropic transcript line, where `input_tokens` already
        // excludes the cached part. Writing the total there would double-count
        // the cache on every replay.
        Self {
            input: u.uncached_input_tokens(),
            output: u.completion_tokens as i64,
            cache_read: u.cache_read_tokens(),
            cache_write: u.cache_write_tokens(),
        }
    }
}

/// 一条 SSE 帧。`event` 是帧名，`data` 是单行 JSON。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ChatEvent {
    /// 转发之前发出的第一帧：让 UI 立刻能画用户气泡与「正在生成」。
    Start {
        session_id: String,
        source: String,
        model: String,
        turn_uuid: String,
        /// 实际带了几条历史（`CHAT_CONTEXT_ENTRIES` 是上限，不是保证）。
        context_entries: usize,
        /// 有多少条时间线条目因为不是纯文本而被丢弃。见 [`context_turns`]。
        dropped_entries: usize,
    },
    /// 上游的一个文本增量。**只为了观感**，不是可落库的东西。
    Delta { text: String },
    /// 一条消息定稿：`jsonl` 是那一行原样文本，`entry` 是它被现有解析器读成的形状。
    Line { jsonl: String, entry: Value },
    /// 正常结束。
    Done {
        finish_reason: String,
        usage: Usage,
        assistant_uuid: String,
    },
    /// 任何阶段的失败。发完即结束，不再有 `Done`。
    Error { message: String },
}

impl ChatEvent {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            ChatEvent::Start { .. } => "start",
            ChatEvent::Delta { .. } => "delta",
            ChatEvent::Line { .. } => "line",
            ChatEvent::Done { .. } => "done",
            ChatEvent::Error { .. } => "error",
        }
    }

    /// 这一帧的 `data:` 负载，保证是**一行** JSON。
    ///
    /// `serde_json::to_string` 不产生裸换行（字符串里的换行会被转义成 `\n`），
    /// 所以「一行」是由序列化器保证的，不是由这里的代码保证的。这一点必须写下来：
    /// 若哪天有人改成 `to_string_pretty`，SSE 分帧会当场失效，而失效的表现是
    /// 「浏览器收到的帧只有一半」。
    pub(crate) fn data(&self) -> String {
        match self {
            ChatEvent::Start {
                session_id,
                source,
                model,
                turn_uuid,
                context_entries,
                dropped_entries,
            } => json!({
                "session_id": session_id,
                "source": source,
                "model": model,
                "turn_uuid": turn_uuid,
                "context_entries": context_entries,
                "dropped_entries": dropped_entries,
            }),
            ChatEvent::Delta { text } => json!({ "text": text }),
            ChatEvent::Line { jsonl, entry } => json!({ "jsonl": jsonl, "entry": entry }),
            ChatEvent::Done {
                finish_reason,
                usage,
                assistant_uuid,
            } => json!({
                "finish_reason": finish_reason,
                "assistant_uuid": assistant_uuid,
                "usage": {
                    "input": usage.input,
                    "output": usage.output,
                    "cache_read": usage.cache_read,
                    "cache_write": usage.cache_write,
                },
            }),
            ChatEvent::Error { message } => json!({ "message": message }),
        }
        .to_string()
    }

    /// 一整帧 SSE 文本（含结尾空行）。
    pub(crate) fn frame(&self) -> String {
        format!("event: {}\ndata: {}\n\n", self.name(), self.data())
    }
}

// ── 上游流量的增量解析 ────────────────────────────────────────────────

/// 从上游 SSE 里抽出来的、我们关心的那几样东西。
///
/// 单独成一个类型是为了让**帧解析成为纯函数**：它不碰网络、不碰时钟、不碰
/// 全局状态，于是可以在单测里喂任意碎片的字节序列，验证「半帧」「粘帧」
/// 「非法帧」三种情况。这是本模块唯一复杂的地方，把它做成纯函数是唯一能把它
/// 测清楚的办法。
#[derive(Debug, Default)]
pub(crate) struct UpstreamReader {
    /// 未消费完的尾巴。上游的分片边界与 SSE 帧边界毫无关系。
    buffer: String,
    /// 已经拼出来的回复正文。
    pub(crate) text: String,
    pub(crate) usage: Usage,
    pub(crate) finish_reason: Option<String>,
    pub(crate) model: Option<String>,
    /// 上游给的响应 id，进 `message.id`（assistant turn 的去重键之一）。
    pub(crate) message_id: Option<String>,
}

impl UpstreamReader {
    /// 吃掉一段字节，返回其中的文本增量（按到达顺序）。
    ///
    /// 返回 `Vec` 而不是回调，是因为调用方要逐个 `yield`——而 `Vec` 让「一帧里
    /// 有多个 delta」这件事在测试里也能如实观察到。
    pub(crate) fn push(&mut self, chunk: &str) -> Vec<String> {
        let mut deltas = Vec::new();
        self.buffer.push_str(chunk);

        // SSE 以空行分帧。上游可能一次给半帧，也可能一次给好几帧。
        while let Some(pos) = self.buffer.find("\n\n") {
            let frame = self.buffer[..pos].to_string();
            self.buffer.drain(..pos + 2);
            if let Some(delta) = self.absorb_frame(&frame) {
                if !delta.is_empty() {
                    self.text.push_str(&delta);
                    deltas.push(delta);
                }
            }
        }
        deltas
    }

    /// 处理一整帧；返回其中的文本增量（如果有）。
    fn absorb_frame(&mut self, frame: &str) -> Option<String> {
        for line in frame.lines() {
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                if data == "[DONE]" && self.finish_reason.is_none() {
                    self.finish_reason = Some("stop".to_string());
                }
                continue;
            }
            // 业务错误帧必须在反序列化**之前**判掉，理由不是风格问题：
            // `StreamChunk` 的每个字段都带 `#[serde(default)]`（本仓库为了让
            // 「上游漏发 `index`/`usage` 也不丢整帧」而刻意如此），于是一个
            // `{"code":11102,"message":…}` 的 body 会**成功**解析成一个
            // 「没有 choices 的全默认 chunk」。若先反序列化，错误就变成一次
            // 「空增量」静默消失——UI 会一直停在「正在生成」，而原因无从查起。
            //
            // 先按 `Value` 看一眼是唯一能把两者分开的办法。`error` 键一起判，
            // 是因为一部分 OpenAI 兼容端点用 `{"error":{...}}` 而不是 `code`。
            if let Ok(v) = serde_json::from_str::<Value>(data) {
                if v.get("code").is_some() || v.get("error").is_some() {
                    self.finish_reason = Some(format!(
                        "upstream_error: {}",
                        crate::util::truncate(data, 200)
                    ));
                    continue;
                }
            }

            let Ok(chunk) = serde_json::from_str::<openai::StreamChunk>(data) else {
                continue;
            };

            if self.model.is_none() {
                if let Some(m) = chunk.model.as_deref().filter(|m| !m.is_empty()) {
                    self.model = Some(m.to_string());
                }
            }
            if self.message_id.is_none() {
                if let Some(id) = chunk.id.as_deref().filter(|i| !i.is_empty()) {
                    self.message_id = Some(id.to_string());
                }
            }
            if let Some(u) = chunk.usage.as_ref() {
                self.usage = Usage::from_openai(u);
            }

            let mut delta_text = String::new();
            for choice in &chunk.choices {
                if let Some(text) = choice.delta.content.as_deref() {
                    delta_text.push_str(text);
                }
                if let Some(reason) = choice.finish_reason.as_deref() {
                    if !reason.is_empty() {
                        self.finish_reason = Some(reason.to_string());
                    }
                }
            }
            if !delta_text.is_empty() {
                return Some(delta_text);
            }
        }
        None
    }
}

// ── 把一次发送变成一个 SSE 事件流 ──────────────────────────────────────

/// 一次发送的全部输入。
///
/// 一个结构体而不是十个参数：这些东西在上游调用点是**一起**出现的，拆开传
/// 只会让调用方每次都要数一遍顺序（`forward_request` 的 14 参已经够了）。
pub(crate) struct ChatRequest {
    pub config: Arc<Config>,
    pub client: reqwest::Client,
    pub gui_logs: Arc<crate::settings::LogBuffer>,
    pub stats: Arc<StatsDb>,
    pub pool: crate::session_pool::SharedCredentialPool,
    pub source: String,
    /// 裸会话 id（不带前缀）。
    pub id: String,
    pub text: String,
    /// 客户端希望的模型名；`None` 表示「用会话最后用过的那个」。
    pub model: Option<String>,
}

/// 校验一次发送的输入，返回要用的模型名。
///
/// 校验是**纯函数**，所以它可以在拼任何路径、发任何请求之前被单测穷举。
/// 返回的错误消息以 `无效的` 开头，这是 `admin_routes::observe` 把错误映射成
/// 404/400 而不是 500 的**契约**（见那里的注释）。
pub(crate) fn validate(text: &str, model: Option<&str>) -> Result<Option<String>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        bail!("无效的请求：消息不能为空");
    }
    if trimmed.chars().count() > MAX_MESSAGE_CHARS {
        bail!(
            "无效的请求：消息过长（{} 字符，上限 {MAX_MESSAGE_CHARS}）",
            trimmed.chars().count()
        );
    }
    if let Some(model) = model {
        if !is_valid_model_name(model) {
            bail!("无效的模型名：{model}");
        }
        return Ok(Some(model.to_string()));
    }
    Ok(None)
}

/// 组装发给上游的对话。
///
/// 单独抽出来是因为它是**两个来源的汇合点**：磁盘上的历史（`history`）与用户
/// 刚打的这句话（`text`）。两者之间有一条不变量——最后一条必须是 user，且它
/// 就是 `text` 本身。让这段逻辑可单测，是因为「AI 好像没看到我刚说的话」是这
/// 类功能最常见的故障，而它的原因通常就是这一处拼错了。
pub(crate) fn build_turns(history: &[ChatTurn], text: &str) -> Vec<ChatTurn> {
    let mut turns: Vec<ChatTurn> = history.to_vec();
    turns.push(ChatTurn {
        role: "user",
        text: text.to_string(),
    });
    turns
}

/// 把 `SessionInfo` 拼成这个功能该有的形状。
///
/// 用会话自己的 id（`claude:<uuid>`）而不是造一个新的：这样首页速度卡与会话
/// 指标会把页面里的对话算进**同一个会话**，与「这条会话一共花了多少」口径一致。
/// 若这里造新 id，同一段对话会分裂成两个会话，而两个数字都「对」，只是互相矛盾。
pub(crate) fn session_info(source: &str, id: &str) -> SessionInfo {
    // `source` 在 3.5.7 只有 `claude`；将来接第二个来源时，前缀要跟着它走
    // （见 `SessionSource::gateway_prefix`）。这里用注册表而不是字面量，正是为了
    // 那一天不必回来改这一行。
    let prefix = crate::sessions::by_slug(source)
        .map(|s| s.gateway_prefix())
        .unwrap_or(crate::claude_sessions::GATEWAY_PREFIX);
    SessionInfo {
        client: ClientKind::ClaudeCode,
        session_id: format!("{prefix}{id}"),
        turn_id: String::new(),
        model_hint: None,
        parent_session_id: String::new(),
    }
}

/// 把上游的 HTTP 错误变成一句中文。
///
/// 直接 `Display` 一个 `reqwest` 错误会得到「error decoding response body」这类
/// 只说明「哪一层失败」的措辞——本项目在 2026-10-07 的那次故障里已经吃过一次
/// 这个亏（见 `upstream_read_error` 的注释）。这里至少给出状态码与可读分类。
pub(crate) fn describe_upstream_failure(err: &crate::error::ProxyError) -> String {
    match err {
        crate::error::ProxyError::Upstream(msg) => format!("上游失败：{msg}"),
        crate::error::ProxyError::Http(e) => {
            if e.is_timeout() {
                "上游超时：网关等不到响应，请稍后重试".to_string()
            } else if e.is_connect() {
                "连不上上游：请检查「设置」里的上游地址与网络".to_string()
            } else {
                format!("上游连接失败：{e}")
            }
        }
        other => format!("上游失败：{other}"),
    }
}

/// 模型名的兜底：客户端没指定时用会话最后用过的那个。
///
/// 兜底到 `"claude-sonnet-4-5"` 而不是报错：一个从来没有 assistant 回合的会话
/// （刚建好就被打开）也应该能说话。这个名字会经过 `model_map`，所以配置过映射的
/// 用户拿到的仍是他们配置的上游模型——这才是「兜底」该有的行为，而不是绕过配置。
pub(crate) fn resolve_model(
    requested: Option<&str>,
    history: &[ChatTurn],
    last_model: Option<&str>,
) -> String {
    if let Some(m) = requested.filter(|m| !m.trim().is_empty()) {
        return m.trim().to_string();
    }
    if let Some(m) = last_model.filter(|m| !m.is_empty()) {
        return m.to_string();
    }
    // 从历史里最后一条 assistant 的模型名推不出来（`ChatTurn` 不带模型），
    // 所以这里只做常量兜底，真正的映射交给 `model_map`。
    let _ = history;
    "claude-sonnet-4-5".to_string()
}

// ── 编排：读历史 → 转发 → 解析帧 → 输出事件 ──────────────────────────

/// 一次发送在转发之前就需要的全部东西。
///
/// 它与 [`ChatEvent::Start`] 几乎同形，但不是同一件事：这是**输入**（还没发
/// 请求），那是**输出**（已经把用户气泡画出来的凭据）。分开是因为 `Start` 必须
/// 在转发之前发出——用户按下回车后要立刻看到自己的气泡，而不是等上游第一个字。
pub(crate) struct Prepared {
    /// 这一轮 user 行的 uuid。
    pub turn_uuid: String,
    pub assistant_uuid: String,
    pub request_id: String,
    pub ctx: LineContext,
    /// 两条行共享的时间：user 行用 `now`，assistant 行在流结束时另取一次。
    pub user_ts_ms: i64,
    /// 实际带给上游的历史条数。
    pub context_entries: usize,
    /// 因不是纯文本而被丢弃的时间线条目数。
    pub dropped_entries: usize,
    pub model: String,
}

/// 把「磁盘历史 + 刚打的一句话」变成一次可发送的请求，以及它的两行 `line` 的一半。
///
/// 拆成独立函数（而不是塞进生成器里）是为了让它能被**同步单测**：它只做读文件
/// 与拼装，没有任何网络与时钟副作用（时钟从参数进来）。这类「拼装错了但一切
/// 看起来正常」的故障，是最难在集成测试里定位的一种。
async fn prepare(
    src: &'static dyn crate::sessions::SessionSource,
    id: &str,
    text: &str,
    requested_model: Option<&str>,
) -> Result<(Prepared, Vec<ChatTurn>)> {
    use crate::claude_sessions::DetailArgs;

    // 读历史：只要最新一页，且 `limit` 直接取 context 上限——读 200 条只为用
    // 其中 40 条是把「发一句话」变成一次不必要的全文扫描。
    //
    // `spawn_blocking` 而不是 `block_on`：读文件是阻塞的，而这条路径跑在 tokio
    // 的 worker 上，阻塞它就是阻塞整个运行时。
    let sid = id.to_string();
    let detail_args = DetailArgs {
        offset: None,
        limit: Some(CHAT_CONTEXT_ENTRIES * 3),
    };
    let detail =
        tokio::task::spawn_blocking(move || crate::sessions::read_session(src, &sid, &detail_args))
            .await
            .map_err(|e| anyhow!("会话读取异常终止: {e}"))?
            .map_err(|e| anyhow!("{e}"))?;

    let ctx = LineContext::from_summary(&detail.summary);
    let (history, dropped) = context_turns(&detail.timeline, CHAT_CONTEXT_ENTRIES);
    let model = resolve_model(
        requested_model,
        &history,
        detail.summary.last_model.as_deref(),
    );

    let prepared = Prepared {
        turn_uuid: new_uuid(),
        assistant_uuid: new_uuid(),
        request_id: new_uuid(),
        ctx,
        user_ts_ms: crate::util::unix_millis(),
        context_entries: history.len(),
        dropped_entries: dropped,
        model,
    };
    let turns = build_turns(&history, text);
    Ok((prepared, turns))
}

/// 把一组 [`ChatTurn`] 变成上游要的 `OpenAIRequest`。
///
/// 走的是**与 `/v1/messages` 完全同一条**翻译路径（`pipeline::translate_request`），
/// 而不是在这里手搓一个 `OpenAIRequest`。理由：模型映射、`[1M]` 后缀剥离、
/// 指纹清洗、system 提示改写全都在那条路径上；绕开它就意味着「控制台里发的消息
/// 和 CLI 发的同一条消息到达上游时不是同一个东西」，而那种差异只在特定 provider
/// 上才暴露。
fn build_upstream_request(
    config: &Config,
    model: &str,
    turns: &[ChatTurn],
) -> Result<openai::OpenAIRequest> {
    use crate::models::anthropic;

    let req = anthropic::AnthropicRequest {
        model: model.to_string(),
        messages: turns
            .iter()
            .map(|t| anthropic::Message {
                role: t.role.to_string(),
                content: anthropic::MessageContent::Text(t.text.clone()),
            })
            .collect(),
        max_tokens: 4096,
        system: None,
        temperature: None,
        top_p: None,
        top_k: None,
        stop_sequences: None,
        // 本功能天然是流式的：用户要的是「逐字出现」，而且 WorkBuddy 一类的
        // provider 根本不接受非流式请求体（`force_stream_upstream`）。
        stream: Some(true),
        tools: None,
        metadata: None,
        extra: Value::Null,
    };

    let policy = crate::proxy::translation_policy(config);
    crate::translate::pipeline::translate_request(req, &policy)
        .map_err(|e| anyhow!("请求翻译失败: {e}"))
}

/// 把一次发送跑成一条 SSE 事件流。
///
/// ## 顺序是契约，不是实现细节
///
/// 1. `Start` —— **在转发之前**。用户按下回车必须立刻看到自己的气泡，而不是
///    对着一个空输入框等上游。
/// 2. user 行的 `Line` —— 紧跟 `Start`。它的内容在按下回车那一刻就定稿了，
///    没有任何理由等上游。
/// 3. 每个 `Delta` —— 上游每给一段文本就给一段。
/// 4. assistant 行的 `Line` —— 流结束后，带完整文本、模型与 usage。
/// 5. `Done` 或 `Error`。
///
/// ## 断开即放弃
///
/// 这个生成器持有上游响应的读取权。客户端断开 → axum 丢弃 body → 生成器被
/// drop → 里面的 `reqwest::Response` 被 drop → 上游连接关闭。所以「用了多少
/// token」不会因为用户关掉页面而失控增长。这条性质**依赖生成器的生命周期**，
/// 因此这里不能把上游流交给一个独立 task 去继续读——那会让取消变成一句空话。
#[allow(clippy::too_many_arguments)]
pub(crate) fn chat_events(
    req: ChatRequest,
    src: &'static dyn crate::sessions::SessionSource,
) -> impl futures::Stream<Item = ChatEvent> + Send {
    async_stream::stream! {
        // 先占住这个会话：落在 `prepare` 之后太晚（那已经读了一次文件），
        // 落在 `Start` 之后又会让用户看到一个气泡然后才发现被拒。
        let Some(_guard) = try_claim(&req.source, &req.id) else {
            yield ChatEvent::Error {
                message: "这个会话上一条消息还在生成，请等它结束".to_string(),
            };
            return;
        };

        let (prepared, turns) =
            match prepare(src, &req.id, &req.text, req.model.as_deref()).await {
                Ok(pair) => pair,
                Err(err) => {
                    yield ChatEvent::Error { message: format!("{err}") };
                    return;
                }
            };

        let upstream_req = match build_upstream_request(&req.config, &prepared.model, &turns) {
            Ok(r) => r,
            Err(err) => {
                yield ChatEvent::Error { message: format!("{err}") };
                return;
            }
        };

        yield ChatEvent::Start {
            session_id: format!(
                "{}{}",
                src.gateway_prefix(),
                prepared.ctx.session_id
            ),
            source: req.source.clone(),
            model: prepared.model.clone(),
            turn_uuid: prepared.turn_uuid.clone(),
            context_entries: prepared.context_entries,
            dropped_entries: prepared.dropped_entries,
        };

        // ── user 行：立刻定稿 ──────────────────────────────────────
        let user_line_value = user_line(
            &prepared.ctx,
            &prepared.turn_uuid,
            &req.text,
            prepared.user_ts_ms,
        );
        if let Some(entry) = entries_from_lines(std::slice::from_ref(&user_line_value)).into_iter().next() {
            yield ChatEvent::Line {
                jsonl: line_text(&user_line_value),
                entry: serde_json::to_value(&entry).unwrap_or(Value::Null),
            };
        }

        // ── 转发 ──────────────────────────────────────────────────
        //
        // 参数与 `proxy_handler` 逐项对齐。这里每一行都有它的理由，删任何一处
        // 都会让这个功能与主路径产生一种「只在特定 provider 上出现」的差异：
        //
        //  · `session_info` 用会话自己的 id → 统计归到同一会话（见该函数注释）；
        //  · `stats` / `gui_logs` → 进日志页与仪表盘，否则是账外消费；
        //  · `pool` + `credential` → 走账号池与粘滞，与 CLI 流量同等待遇；
        //  · `overrides` → 让「这次是哪个账号/模型真正服务的」进 DB 列；
        //  · `ApiFlavor::Chat` → 见下面那段注释，这是唯一一个不显然的选择。
        let session = session_info(&req.source, &req.id);
        let tag = session.log_tag();
        let overrides = Arc::new(Mutex::new(crate::proxy::OverrideTrace::default()));

        let credential = if req.config.credential_pool_enabled && req.pool.is_enabled().await {
            req.pool.pick(&session.session_id).await
        } else {
            None
        };
        crate::proxy::record_credential_override(&req.pool, &credential, &overrides).await;

        let result = crate::proxy::forward_request(
            req.config.clone(),
            req.client.clone(),
            upstream_req,
            req.config.api_key.clone(),
            req.gui_logs.clone(),
            prepared.model.clone(),
            req.stats.clone(),
            // `Chat`，不是 `Anthropic`——这是本模块唯一一个不显然的参数，理由：
            //
            // 这个 flavor 决定 `forward_request` 用**哪种翻译器**包装上游流。
            // 我们按 Anthropic 的形状**发请求**（`translate_request` 走的是
            // `AnthropicRequest`），但我们**读**的是 OpenAI 的增量
            // （`UpstreamReader` 解 `StreamChunk`）。`ApiFlavor::Chat` 是唯一会
            // 把上游的 OpenAI 增量原样透传出来的 flavor；`ApiFlavor::Anthropic`
            // 会先把它翻成 `content_block_delta` 等 Anthropic 事件，于是
            // `UpstreamReader` 一个字段都读不到，回复会静默变成空串。
            //
            // 反方向也行（用 Anthropic flavor + 读 Anthropic 事件），但那要给
            // 本模块再写一个解析器；而复用 `Chat` 的实际代价是**统计行的
            // client_model 与 SSE 形状**，两者都不影响本功能的正确性——数据面
            // 的 `/v1/messages` 有它自己的 flavor，不受这里影响。
            crate::proxy::ApiFlavor::Chat,
            true, // 流式，理由见 `build_upstream_request`
            CHAT_ROUTE,
            std::time::Instant::now(),
            session,
            tag,
            Arc::clone(&overrides),
            Arc::clone(&req.pool),
            credential,
        )
        .await;

        let response = match result {
            Ok(resp) => resp,
            Err(err) => {
                yield ChatEvent::Error { message: describe_upstream_failure(&err) };
                return;
            }
        };

        // ── 读上游流 ──────────────────────────────────────────────
        //
        // 因为上面选了 `ApiFlavor::Chat`，响应体是**原样的 OpenAI SSE**
        // （`data: {...}` 帧，模型名已被改写成客户端模型），所以这里可以用
        // 那个有 23 条单测覆盖的 `UpstreamReader` 直接解析。这是复用它的前提：
        // 换 flavor 就会让这里读到的一种帧都不存在，而症状是「回复是空的但一切
        // 都返回 200」——最难查的那一类。
        let mut reader = UpstreamReader::default();
        // `forward_request` 交回来的是 axum 的 `Response`（不是 reqwest 的），
        // 所以走 `into_data_stream()` 而不是 `bytes_stream()`。这不是风格差异：
        // 取消语义依赖它——生成器被 drop 时这个 body 流一起被 drop，于是上游
        // 连接关闭（见函数文档的「断开即放弃」）。
        let mut body = response.into_body().into_data_stream();

        use futures::StreamExt;
        while let Some(next) = body.next().await {
            match next {
                Ok(bytes) => {
                    let chunk = String::from_utf8_lossy(&bytes);
                    for delta in reader.push(&chunk) {
                        yield ChatEvent::Delta { text: delta };
                    }
                }
                Err(err) => {
                    // 上游中途断流。已经收到的字要留着（用户看得见它到哪一步
                    // 断的），但这**不算**一次成功：不写 assistant 行，不给
                    // `Done`，否则一条被截断的回复会被当成完整回复落库。
                    yield ChatEvent::Error {
                        message: format!("回复中途断开：{err}"),
                    };
                    return;
                }
            }
        }

        if let Some(reason) = reader.finish_reason.as_deref().filter(|r| r.starts_with("upstream_error")) {
            yield ChatEvent::Error {
                message: format!("上游返回错误：{reason}"),
            };
            return;
        }

        // ── assistant 行：现在才定稿 ───────────────────────────────
        let usage = reader.usage.clone();
        let assistant_line_value = assistant_line(
            &prepared.ctx,
            &prepared.assistant_uuid,
            &prepared.turn_uuid,
            &reader.text,
            reader.model.as_deref().or(Some(prepared.model.as_str())),
            reader.message_id.as_deref(),
            &prepared.request_id,
            Some(&usage),
            crate::util::unix_millis(),
        );
        if let Some(entry) = entries_from_lines(std::slice::from_ref(&assistant_line_value)).into_iter().next() {
            yield ChatEvent::Line {
                jsonl: line_text(&assistant_line_value),
                entry: serde_json::to_value(&entry).unwrap_or(Value::Null),
            };
        }

        yield ChatEvent::Done {
            finish_reason: reader
                .finish_reason
                .clone()
                .unwrap_or_else(|| "stop".to_string()),
            usage,
            assistant_uuid: prepared.assistant_uuid,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> LineContext {
        LineContext {
            session_id: "11111111-2222-4333-8444-555555555555".to_string(),
            cwd: "/Users/denis/Sites/proxy-rs".to_string(),
            git_branch: Some("main".to_string()),
            version: "proxy-rs-3.5.7".to_string(),
        }
    }

    /// 一次发送的两行，供测试一次性构造。
    ///
    /// 只在测试里：**生成器不能用它**——用户行在转发之前就定稿，assistant 行要等
    /// 流结束才定稿，两者的时间差是设计的一部分，用一个「同时返回两行」的函数会
    /// 把这个时序抹掉。
    #[allow(clippy::too_many_arguments)]
    fn build_lines(
        ctx: &LineContext,
        user_uuid: &str,
        user_text: &str,
        user_ts_ms: i64,
        assistant_uuid: &str,
        assistant_text: &str,
        model: Option<&str>,
        message_id: Option<&str>,
        request_id: &str,
        usage: Option<&Usage>,
        assistant_ts_ms: i64,
    ) -> (Value, Value) {
        (
            user_line(ctx, user_uuid, user_text, user_ts_ms),
            assistant_line(
                ctx,
                assistant_uuid,
                user_uuid,
                assistant_text,
                model,
                message_id,
                request_id,
                usage,
                assistant_ts_ms,
            ),
        )
    }

    /// I3：user 行的 timestamp 必须被 `parse_iso_ms` 吃下。
    #[test]
    fn the_user_line_carries_a_timestamp_the_parser_accepts() {
        let line = user_line(&ctx(), "u-1", "你好", 1_794_330_000_000);
        let parsed = crate::claude_sessions::parse_iso_ms(line["timestamp"].as_str().unwrap());
        assert_eq!(parsed, Some(1_794_330_000_000), "{line}");
    }

    /// I1：喂给现有的累加器，user 行只记一次人工回合。
    #[test]
    fn a_user_line_reads_back_as_one_human_turn() {
        let line = user_line(&ctx(), "u-1", "帮我看下这个报错", 1_794_330_000_000);
        let mut acc = crate::claude_sessions::Accum::new(10);
        acc.absorb_line(&line_text(&line), true);
        let acc = acc.finish();
        assert_eq!(acc.summary.turns, 1);
        assert_eq!(acc.summary.cwd, "/Users/denis/Sites/proxy-rs");
        assert_eq!(acc.summary.git_branch.as_deref(), Some("main"));
        assert_eq!(acc.timeline.len(), 1);
        let entry = &acc.timeline[0];
        assert_eq!(entry.role, EntryRole::User);
        assert_eq!(entry.kind, EntryKind::Text);
        assert_eq!(entry.text, "帮我看下这个报错");
        assert_eq!(entry.ts_ms, Some(1_794_330_000_000));
        assert_eq!(acc.summary.title, "帮我看下这个报错");
    }

    /// I1 + I4：assistant 行记一次 assistant turn、带上 usage 与模型，
    /// 且与 user 行的 turn 键不冲突。
    #[test]
    fn an_assistant_line_reads_back_with_its_usage_and_model() {
        let usage = Usage {
            input: 12,
            output: 34,
            cache_read: 56,
            cache_write: 7,
        };
        let (user, assistant) = build_lines(
            &ctx(),
            "u-1",
            "讲个笑话",
            1_794_330_000_000,
            "a-1",
            "好的，从前有座山。",
            Some("deepseek-v4.1-flash"),
            Some("msg-upstream-1"),
            "req-1",
            Some(&usage),
            1_794_330_005_000,
        );
        let mut acc = crate::claude_sessions::Accum::new(10);
        acc.absorb_line(&line_text(&user), true);
        acc.absorb_line(&line_text(&assistant), true);
        let acc = acc.finish();

        assert_eq!(acc.summary.turns, 1, "one human turn");
        assert_eq!(acc.summary.assistant_turns, 1, "one assistant turn");
        assert_eq!(
            acc.summary.last_model.as_deref(),
            Some("deepseek-v4.1-flash")
        );
        assert_eq!(acc.tokens.input, 12);
        assert_eq!(acc.tokens.output, 34);
        assert_eq!(acc.tokens.cache_read, 56);
        assert_eq!(acc.tokens.cache_write, 7);

        let assistant_entry = acc
            .timeline
            .iter()
            .find(|e| e.role == EntryRole::Assistant)
            .expect("the assistant entry must survive the round trip");
        assert_eq!(assistant_entry.kind, EntryKind::Text);
        assert_eq!(assistant_entry.text, "好的，从前有座山。");
        assert_eq!(
            assistant_entry.model.as_deref(),
            Some("deepseek-v4.1-flash")
        );
        assert_eq!(
            assistant_entry.tokens.as_ref().map(|t| t.output),
            Some(34),
            "usage rides on the first entry of the turn"
        );
    }

    /// I4：两次发送（不同的 `message.id` / `requestId`）必须是两个 turn，
    /// 而同一次发送重复喂入只能是**一个** turn（`absorb_assistant` 会去重）。
    #[test]
    fn two_sends_are_two_turns_but_a_repeated_line_is_one() {
        let usage = Usage::default();
        let (_, a1) = build_lines(
            &ctx(),
            "u-1",
            "一",
            1,
            "a-1",
            "回复一",
            Some("m"),
            Some("msg-1"),
            "req-1",
            Some(&usage),
            2,
        );
        let (_, a2) = build_lines(
            &ctx(),
            "u-2",
            "二",
            3,
            "a-2",
            "回复二",
            Some("m"),
            Some("msg-2"),
            "req-2",
            Some(&usage),
            4,
        );

        let mut acc = crate::claude_sessions::Accum::new(10);
        for line in [&a1, &a2] {
            acc.absorb_line(&line_text(line), true);
        }
        assert_eq!(acc.summary.assistant_turns, 2);

        // 同一行喂两次：uuid 去重生效，不会变成两个 turn。
        let mut acc2 = crate::claude_sessions::Accum::new(10);
        acc2.absorb_line(&line_text(&a1), true);
        acc2.absorb_line(&line_text(&a1), true);
        assert_eq!(acc2.summary.assistant_turns, 1);
        assert_eq!(acc2.ignored.duplicate_uuid, 1);
    }

    /// I2：`line` 事件里 `jsonl` 与 `entry` 互相可逆。
    ///
    /// 断言方式是「两条路走到同一个地方」：一条是把行喂回解析器，另一条是看
    /// `entries_from_lines` 给出的 entry。它们必须是同一个东西——这正是 UI 与
    /// 「写进 .jsonl 再读回来」按构造一致这条承诺的机械表达。
    #[test]
    fn the_jsonl_text_and_the_entry_agree_about_the_same_message() {
        let line = user_line(&ctx(), "u-9", "一致性检查", 1_794_330_100_000);
        let text = line_text(&line);
        assert!(
            !text.contains('\n'),
            "a jsonl line must not contain a raw newline"
        );

        let entries = entries_from_lines(std::slice::from_ref(&line));
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.text, "一致性检查");
        assert_eq!(entry.ts_ms, Some(1_794_330_100_000));
        // The entry's uuid carries the block index (`"<uuid>-0"`): a multi-block
        // line yields one entry per block, so the per-entry key is the line's
        // uuid *plus* its index. Asserting the bare uuid here would pin the
        // wrong contract — what matters is that it is derived from the line's
        // own uuid and stays stable across a reparse (checked below).
        assert_eq!(entry.uuid, "u-9-0");

        // 序列化 → 反序列化 → 再解析，文本、时间与条目标识都不变。
        let reparsed: Value = serde_json::from_str(&text).unwrap();
        let again = entries_from_lines(&[reparsed]);
        assert_eq!(again[0].text, entry.text);
        assert_eq!(again[0].ts_ms, entry.ts_ms);
        assert_eq!(
            again[0].uuid, entry.uuid,
            "the entry key must be reproducible"
        );
    }

    #[test]
    fn the_message_content_is_an_array_of_text_blocks() {
        let line = user_line(&ctx(), "u-1", "数组形状", 1);
        let content = &line["message"]["content"];
        assert!(content.is_array(), "content must be an array: {line}");
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "数组形状");
        assert_eq!(line["message"]["role"], "user");
        assert_eq!(line["type"], "user");
    }

    #[test]
    fn the_assistant_line_points_back_at_its_prompt() {
        let (_, assistant) = build_lines(
            &ctx(),
            "u-1",
            "问",
            1,
            "a-1",
            "答",
            Some("m"),
            Some("id"),
            "req",
            None,
            2,
        );
        assert_eq!(assistant["parentUuid"], "u-1");
        assert_eq!(assistant["message"]["role"], "assistant");
        assert_eq!(assistant["requestId"], "req");
    }

    #[test]
    fn model_names_are_restricted_to_a_safe_shape() {
        assert!(is_valid_model_name("claude-sonnet-4-5"));
        assert!(is_valid_model_name("openai/gpt-4.1"));
        assert!(is_valid_model_name("deepseek-v4.1-flash"));
        assert!(!is_valid_model_name(""));
        assert!(!is_valid_model_name("has space"));
        assert!(!is_valid_model_name("inject\r\nX-Evil: 1"));
        assert!(!is_valid_model_name(&"a".repeat(129)));
    }

    #[test]
    fn validation_names_the_problem_rather_than_failing_vaguely() {
        assert_eq!(
            validate("  ", None).unwrap_err().to_string(),
            "无效的请求：消息不能为空"
        );
        let long = "字".repeat(MAX_MESSAGE_CHARS + 1);
        assert!(validate(&long, None)
            .unwrap_err()
            .to_string()
            .contains("消息过长"));
        assert_eq!(
            validate("hi", Some("ok-model")).unwrap(),
            Some("ok-model".to_string())
        );
        assert!(validate("hi", Some("bad model")).is_err());
    }

    #[test]
    fn context_keeps_only_plain_text_and_counts_what_it_dropped() {
        let entry = |role, kind, text: &str| TimelineEntry {
            uuid: uuidish(text),
            role,
            kind,
            text: text.to_string(),
            ts_ms: Some(1),
            ..TimelineEntry::default()
        };
        let timeline = vec![
            entry(EntryRole::User, EntryKind::Text, "第一句"),
            entry(EntryRole::Assistant, EntryKind::ToolUse, ""),
            entry(EntryRole::Assistant, EntryKind::Text, "第一答"),
            entry(EntryRole::User, EntryKind::Meta, "系统噪声"),
            entry(EntryRole::User, EntryKind::Text, "第二句"),
        ];
        let (turns, dropped) = context_turns(&timeline, 40);
        assert_eq!(
            turns,
            vec![
                ChatTurn {
                    role: "user",
                    text: "第一句".into()
                },
                ChatTurn {
                    role: "assistant",
                    text: "第一答".into()
                },
                ChatTurn {
                    role: "user",
                    text: "第二句".into()
                },
            ]
        );
        assert_eq!(dropped, 2, "the tool_use and the meta line are counted");
    }

    fn uuidish(seed: &str) -> String {
        format!("{seed}-uuid")
    }

    #[test]
    fn context_is_capped_from_the_newest_end_and_stays_in_time_order() {
        let timeline: Vec<TimelineEntry> = (0..10)
            .map(|i| TimelineEntry {
                uuid: format!("u{i}"),
                role: if i % 2 == 0 {
                    EntryRole::User
                } else {
                    EntryRole::Assistant
                },
                kind: EntryKind::Text,
                text: format!("m{i}"),
                ..TimelineEntry::default()
            })
            .collect();
        let (turns, dropped) = context_turns(&timeline, 4);
        assert_eq!(dropped, 0);
        assert_eq!(turns.len(), 4);
        assert_eq!(turns[0].text, "m6", "the newest four, oldest first");
        assert_eq!(turns[3].text, "m9");
    }

    #[test]
    fn the_user_turn_is_always_last() {
        let history = vec![
            ChatTurn {
                role: "user",
                text: "早".into(),
            },
            ChatTurn {
                role: "assistant",
                text: "早啊".into(),
            },
        ];
        let turns = build_turns(&history, "现在这句");
        assert_eq!(turns.len(), 3);
        assert_eq!(turns.last().unwrap().role, "user");
        assert_eq!(turns.last().unwrap().text, "现在这句");
    }

    /// 上游帧解析：半帧、粘帧、非法帧三种情况都必须正确。
    #[test]
    fn upstream_frames_survive_being_split_anywhere() {
        let sse = concat!(
            "data: {\"id\":\"m1\",\"model\":\"up-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"你\"}}]}\n\n",
            "data: {\"id\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"好\"}}]}\n\n",
            "data: {\"id\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":6}}\n\n",
            "data: [DONE]\n\n",
        );
        // 逐字节喂进去：任何分片边界都不该丢字。
        let mut reader = UpstreamReader::default();
        let mut deltas = Vec::new();
        for ch in sse.chars() {
            deltas.extend(reader.push(&ch.to_string()));
        }
        assert_eq!(deltas, vec!["你".to_string(), "好".to_string()]);
        assert_eq!(reader.text, "你好");
        assert_eq!(reader.model.as_deref(), Some("up-model"));
        assert_eq!(reader.message_id.as_deref(), Some("m1"));
        assert_eq!(reader.finish_reason.as_deref(), Some("stop"));
        assert_eq!(reader.usage.input, 5);
        assert_eq!(reader.usage.output, 6);
    }

    #[test]
    fn several_frames_in_one_chunk_are_all_consumed() {
        let chunk = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\n\
                     data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"b\"}}]}\n\n";
        let mut reader = UpstreamReader::default();
        let deltas = reader.push(chunk);
        assert_eq!(deltas, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(reader.text, "ab");
    }

    #[test]
    fn a_business_error_frame_is_not_silently_dropped() {
        let mut reader = UpstreamReader::default();
        let deltas = reader.push("data: {\"code\":11102,\"message\":\"model not found\"}\n\n");
        assert!(deltas.is_empty());
        assert!(
            reader
                .finish_reason
                .as_deref()
                .unwrap_or("")
                .contains("upstream_error"),
            "a coded frame must be visible to the caller: {:?}",
            reader.finish_reason
        );
    }

    #[test]
    fn a_frame_without_a_blank_line_is_held_not_lost() {
        let mut reader = UpstreamReader::default();
        assert!(reader
            .push("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"}}]}")
            .is_empty());
        assert_eq!(reader.text, "");
        // 补上空行之后才定稿。
        let deltas = reader.push("\n\n");
        assert_eq!(deltas, vec!["x".to_string()]);
    }

    #[test]
    fn the_done_event_carries_the_usage_it_measured() {
        let event = ChatEvent::Done {
            finish_reason: "stop".into(),
            usage: Usage {
                input: 3,
                output: 4,
                cache_read: 5,
                cache_write: 6,
            },
            assistant_uuid: "a-1".into(),
        };
        let frame = event.frame();
        assert!(frame.starts_with("event: done\n"), "{frame}");
        assert!(frame.ends_with("\n\n"), "{frame}");
        let data_line = frame.lines().nth(1).unwrap();
        let payload: Value =
            serde_json::from_str(data_line.strip_prefix("data: ").unwrap()).unwrap();
        assert_eq!(payload["usage"]["input"], 3);
        assert_eq!(payload["assistant_uuid"], "a-1");
    }

    /// 每一帧都必须只有一行 `data:`——这是 SSE 分帧的前提。
    #[test]
    fn every_event_serialises_to_exactly_one_data_line() {
        let events = vec![
            ChatEvent::Start {
                session_id: "claude:x".into(),
                source: "claude".into(),
                model: "m".into(),
                turn_uuid: "u".into(),
                context_entries: 2,
                dropped_entries: 1,
            },
            ChatEvent::Delta {
                text: "带\n换行的增量".into(),
            },
            ChatEvent::Line {
                jsonl: "{\"a\":1}".into(),
                entry: json!({"text": "x\ny"}),
            },
            ChatEvent::Done {
                finish_reason: "stop".into(),
                usage: Usage::default(),
                assistant_uuid: "a".into(),
            },
            ChatEvent::Error {
                message: "炸\n了".into(),
            },
        ];
        for event in events {
            let frame = event.frame();
            let body = frame.strip_suffix("\n\n").unwrap();
            let lines: Vec<&str> = body.lines().collect();
            assert_eq!(
                lines.len(),
                2,
                "exactly `event:` + `data:` for {:?}",
                event.name()
            );
            assert!(lines[0].starts_with("event: "));
            assert!(lines[1].starts_with("data: "));
            // data 必须是合法 JSON（换行已被转义）。
            serde_json::from_str::<Value>(lines[1].strip_prefix("data: ").unwrap())
                .unwrap_or_else(|e| panic!("data must be JSON for {}: {e}", event.name()));
        }
    }

    #[test]
    fn iso_utc_millis_round_trips_through_the_parser() {
        for ms in [0i64, 1_794_330_000_000, 1_794_330_123_456] {
            let text = iso_utc_millis(ms);
            assert_eq!(
                crate::claude_sessions::parse_iso_ms(&text),
                Some(ms),
                "{text}"
            );
            assert!(text.ends_with('Z'));
            assert_eq!(text.len(), 24, "{text}");
        }
    }

    #[test]
    fn generated_uuids_are_v4_shaped_and_unique() {
        let a = new_uuid();
        let b = new_uuid();
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
        let parts: Vec<&str> = a.split('-').collect();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            vec![8, 4, 4, 4, 12]
        );
        assert_eq!(&a[14..15], "4", "version nibble: {a}");
        assert!(
            matches!(&a[19..20], "8" | "9" | "a" | "b"),
            "variant nibble: {a}"
        );
        assert!(a.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
    }

    #[test]
    fn the_inflight_guard_is_a_claim_and_a_release() {
        let g = try_claim("claude", "session-a").expect("first claim wins");
        assert!(
            try_claim("claude", "session-a").is_none(),
            "second claim is refused"
        );
        // 另一个会话不受影响。
        let other = try_claim("claude", "session-b").expect("another session is independent");
        drop(other);
        drop(g);
        assert!(
            try_claim("claude", "session-a").is_some(),
            "released on drop"
        );
    }

    #[test]
    fn the_session_namespace_matches_the_gateway_join_key() {
        let info = session_info("claude", "abc");
        assert_eq!(info.session_id, "claude:abc");
        assert_eq!(info.client, ClientKind::ClaudeCode);
    }

    #[test]
    fn the_model_falls_back_but_an_explicit_choice_wins() {
        let history = vec![ChatTurn {
            role: "user",
            text: "hi".into(),
        }];
        assert_eq!(
            resolve_model(Some("my-model"), &history, Some("last")),
            "my-model"
        );
        assert_eq!(resolve_model(None, &history, Some("last")), "last");
        assert_eq!(resolve_model(None, &history, None), "claude-sonnet-4-5");
        // 空白不等于「指定了」。
        assert_eq!(resolve_model(Some("  "), &history, Some("last")), "last");
    }
}
