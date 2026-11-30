# proxy-rs 3.5.7 规划：会话详情页可对话（输入框真发送 + 流式展出 + 兼容落库的 JSONL）

> 基线：`main` @ `e38cc49`（v3.5.6）。目标版本：**3.5.7**。
>
> 一句话：**把会话详情页底部的输入框从「页内搜索框」变成真的对话框——回车把当前会话的上下文发给本网关自己的上游，回复以 SSE 逐字流出，每条收发的消息都写成一行与 Claude Code 转写同构的 JSONL，于是同一套解析器能把它读回来。**

---

## 0. 决策记录

### 0.1 用户拍板（2026-11-11）

| # | 问题 | 决定 |
|---|---|---|
| D1 | 回复由谁生成 | **走本网关自己的上游**（复用 `Config` / 凭据池 / 故障转移 / 模型映射），真实计费、真实进统计 |
| D2 | 落库位置 | **不落持久库，只在本页内存里**：JSONL 行在**响应流里**逐条下发并留在浏览器内存，刷新即失 |
| D3 | 第 1 条「可以输入」的含义 | 输入框本来就能输入（实测已证），真正要改的是**回车语义**：从「页内搜索」变成「发送」 |

### 0.2 由此推出的技术决策

| # | 决策 | 理由（代价写括号里） |
|---|---|---|
| T1 | 传输用 **SSE**（`text/event-stream`）而不是轮询 | 逐字流出必须是一条长连接；轮询会把「流式」退化成「分段」。（代价：多一条长连接的生命周期要管） |
| T2 | 路由是 `POST /admin/api/sessions/chat`，**走 admin 会话 cookie 门禁**，不是 `/v1/*` | `/v1/*` 是「客户端 CLI 指向的数据面」，它有自己的入站 key 门禁（`client_auth::guard`）。控制台页面用手打不了那个 key，也不该为了一个 UI 按钮去伪造一个客户端身份。（代价：这个端点要在 admin 侧再实现一次「翻译 + 转发」的调用，见 T4） |
| T3 | 「兼容落库的 json」= **一行一条消息，字段与 Claude Code 转写同构**（`type` / `message.role` / `message.content` / `uuid` / `parentUuid` / `timestamp` / `cwd` / `version`） | 这样 `Accum::absorb_line`（`claude_sessions/summarize.rs:62`）能原样吃下去，`TimelineEntry` 能原样吐出来。若自造一个格式，就等于再造一个解析器，且「兼容」两字无法验收。（代价：要精确复刻几个可选字段的形状） |
| T4 | 后端在 admin 侧**直接调用 `proxy::forward_request`**，而不是自己 `reqwest` 一遍 | 上游 URL 选择、凭据选择与粘滞、429/5xx 故障转移、`force_stream_upstream`、401 令牌刷新、逐请求统计行——这 6 件事 `forward_request` 已经全做了。自己写一份就是在网关里再养一个「有时会和主路径不一致」的转发器。（代价：要给它传一个 `SessionInfo` 与统计行，见 §3.3） |
| T5 | 发给上游的**上下文**用当前会话最近 `CHAT_CONTEXT_ENTRIES` 条时间线，从**已解析的 detail** 里取，**不重读文件** | detail 已经在屏幕上，前端手上就有；重读一次文件会把「发一条消息」变成一次 10 MB 解析。（代价：上下文上限受时间线分页限制，见 §4.2） |
| T6 | 前端**只发 `{source, id, text}`**，历史由后端从磁盘读 | 让前端发历史 = 让客户端决定「AI 看到什么」，且一次刷新后前端手上的历史就没了。（代价：后端每次发送要读一次会话文件，用 head+tail 窗口读取，见 §3.2） |

---

## 1. 现状为什么不够（只列本次碰到的）

| # | 事实 | 证据 |
|---|---|---|
| P1 | 输入框的 Enter 被定义为**页内搜索**：`handleInputSubmit()` 在 `#session-timeline .sess-turn` 里 `textContent.includes()` 然后滚动+高亮 | `ui/src/views/sessions/index.js:375-386` |
| P2 | 后端**没有任何发送类命令**：`admin_rpc::dispatch` 的 60+ 个 match arm 里没有 send/prompt/chat | `src/admin_rpc.rs`（通读 dispatch 表） |
| P3 | 输入框**能输入**：可聚焦、`elementFromPoint` 三点命中、祖先链无覆盖层、`-webkit-app-region: drag` 只在 `.header` | 实测（CDP，1280×800），见 §7 |
| P4 | 但 IME 组字时按 Enter 会误触搜索：`keydown` 守卫只判 `key === 'Enter' && !shiftKey`，**没判 `isComposing`** | `index.js:477-482`；实测 `isComposing:true` 时仍弹「未找到 nihao」 |
| P5 | 底部占 132px 且**下方还有 31px 死白**（`.tab-content` 的 `padding-bottom:16px` + `.logs-panel` 的 14px + 1px 边框） | 实测 1600×900：footer=132，timeline=531，pane 底部到视口底 = 31 |
| P6 | 时间线与 footer 是 1:1 flex 余量：footer 每减 1px，timeline 加 1px | 实测（`reclaim` 表） |
| P7 | 转写解析器**已经能把「user 一行」和「assistant 一行」变成 `TimelineEntry`**，含 `message.id` 去重、`uuid` 去重、`usage` 容错（字符串形式也吃） | `summarize.rs:150-300`、`parse.rs:132-146` |

**P7 是本次能做到「兼容」的全部基础**：我们不是发明格式，是生成一种**现成解析器已经吃过的**格式。

---

## 2. 契约 A：通信协议（SSE）

### 2.1 请求

```
POST /admin/api/sessions/chat
Content-Type: application/json
Cookie: <admin session>
```

```jsonc
{
  "source": "claude",            // 缺省 = 默认来源（与 sessions_detail 同规则）
  "id": "<session uuid>",        // 必填；由该来源自己的校验器判定
  "text": "用户输入的原文",       // 必填、trim 后非空、长度 ≤ 32000 字符
  "model": "claude-sonnet-5"     // 可选：客户端想用的模型名；缺省用会话最后用过的模型
}
```

**校验顺序（都在拼任何路径之前）**：`source` 查注册表 → `id` 过该来源的 `is_valid_id` → `text` 非空且不超长 → `model` 只允许 `[A-Za-z0-9._:/-]`（防止它变成一个 header 注入点）。

错误码：
- `400` 参数问题（`无效的会话来源` / `会话 id 无效` / `消息不能为空` / `消息过长`）
- `404` 会话不存在（沿用 `observe.rs` 的 `not_found_or_internal`：`不存在`/`无效的` → 404）
- `401` 无会话 cookie（`admin_auth::require_session` 的既有行为）
- `409` 该会话已有一条发送在途（见 §2.4）
- `502` 上游失败（body 是 SSE 一帧 `event: error`，见 §2.3）

### 2.2 响应：六种事件，顺序即语义

SSE 帧一律是 `event: <name>\ndata: <json>\n\n`。**`data` 永远是一行完整 JSON，不含裸换行**（JSON 编码负责转义）——这是「每条消息就是一行 JSONL」这条契约在传输层的直接体现。

| # | event | data | 何时 |
|---|---|---|---|
| 1 | `start` | `{ "session_id": "claude:<uuid>", "source": "claude", "model": "<上游实际模型>", "turn_uuid": "<本次 user 行的 uuid>" }` | 转发给上游**之前**（让 UI 立刻画出一个用户气泡与「正在生成」） |
| 2 | `delta` | `{ "text": "<增量>" }` | 上游每出一个文本增量 |
| 3 | `line` | `{ "jsonl": "<一整行 JSON 的字符串>", "entry": <TimelineEntry> }` | 一条消息**定稿**时：user 行在 `start` 之后立刻发；assistant 行在流结束时发 |
| 4 | `done` | `{ "finish_reason": "stop" \| "length" \| "upstream_error", "usage": {input,output,cache_read,cache_write}, "assistant_uuid": "<uuid>" }` | 流正常结束 |
| 5 | `error` | `{ "message": "<中文原因>" }` | 任何阶段失败；**发完即结束**，不再有 `done` |

`line` 事件是「兼容落库」的**可验收载体**：`jsonl` 字段就是那一行原样文本（含换行符结尾），把它 `append` 到一个 `.jsonl` 文件，那份文件就能被 `claude_sessions` 读回来。

### 2.3 为什么 `line` 与 `delta` 同时存在

- `delta` 只为了让 UI **立刻**有字可显示，它**不是**可落库的；
- `line` 是**定稿**：assistant 的完整文本、`message.id`、`usage` 是在流结束时才齐的。若只发 `delta`，前端就得自己拼出落库用的 JSON，那样「兼容」就变成了前端的一厢情愿。

所以：**`delta` 是观感，`line` 是事实。** UI 用 `delta` 画字，收到 `line` 时用 `entry` 覆盖那个气泡（保证屏幕上看到的就是落库的那一份，两者不可能不一致）。

### 2.4 并发与生命周期

- 同一个 `(source, id)` 同时只允许一条在途流：第二次请求 `409`。**不排队**——排队会让用户第二条消息看到的是第一条的回复。
- 客户端断开（关页面/切走）时服务端必须能感知并**放弃**上游流，否则一个被丢弃的会话会一直烧 token。实现用 axum 的 body stream 生命周期：UI 断开 → `Body` 被丢弃 → 生成器 drop → 上游 `reqwest::Response` drop。
- 流一旦结束，`start` 里那个锁要释放（用 RAII guard，不手写 drop）。

---

## 3. 契约 B：落库 JSON（与 Claude Code 转写同构）

### 3.1 两种行，字段逐个钉死

**user 行**（用户在输入框里说的）：

```json
{"type":"user","uuid":"<uuid>","parentUuid":null,"timestamp":"2026-11-11T12:34:56.789Z","sessionId":"<uuid>","cwd":"/Users/denis/Sites/proxy-rs","version":"proxy-rs-3.5.7","gitBranch":"main","isSidechain":false,"userType":"external","message":{"role":"user","content":[{"type":"text","text":"用户原文"}]}}
```

**assistant 行**（上游回来的）：

```json
{"type":"assistant","uuid":"<uuid>","parentUuid":"<user uuid>","timestamp":"...","sessionId":"<uuid>","cwd":"...","version":"proxy-rs-3.5.7","gitBranch":"main","isSidechain":false,"requestId":"<uuid>","message":{"id":"<上游 id 或自造 uuid>","type":"message","role":"assistant","model":"<上游模型>","content":[{"type":"text","text":"完整回复"}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":20,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}
```

> **相对 `Accum` 的硬约束**（读 `summarize.rs` 得出，逐条都要满足）：
> 1. `type` 必须是 `"user"` / `"assistant"`，否则落进 `_ =>` 分支只算 `ignored.other`（`summarize.rs:87-95`）。
> 2. user 行的 `message.content` 用**数组**形式（`[{"type":"text"}]`）。用字符串也能被吃（`summarize.rs:169`），但数组形式与真实转写一致，且能让 `human_prompt` 判断走同一条路。
> 3. `timestamp` 必须是 `parse_iso_ms` 吃得下的 ISO-8601（`YYYY-MM-DDTHH:MM:SS.mmmZ`）；**写成 epoch 数字会得到 `ts_ms: null`**，于是 `note_times` 全部失效、`first_seen_ms` 为 None。
> 4. assistant 行的 turn 去重键是 `(message.id, requestId)`（`summarize.rs:290-296`）——`message.id` 缺失时会退回 `uuid`。**两行必须有可区分的键**，否则同一次回复被记成两个 assistant turn。
> 5. `usage` 要么是对象、要么是 JSON 字符串；`usage_of` 两种都吃（`parse.rs:132-146`）。数字字段名是 `input_tokens` / `output_tokens` / `cache_read_input_tokens` / `cache_creation_input_tokens`。
> 6. `cwd` / `gitBranch` / `version` 会被 `absorb_context` 收进 summary（`summarize.rs:105-127`）——**用会话自己的值**，别写死，否则 group 的 `cwd` 探测会指向错的地方。

### 3.2 后端怎么拿到「已有历史」

`resolve_session` → 读该会话文件（复用 `claude_sessions::read_session`，head+tail 窗口）→ 取最近 `CHAT_CONTEXT_ENTRIES = 40` 条时间线 → 只保留 `role ∈ {user, assistant}` 且 `kind ∈ {Text, Meta}` 的文本条目 → 拼成上游的 `messages`。

**不做的事**：不把 `tool_use` / `tool_result` 发给上游（它们属于另一轮工具循环，本版不做），不把 `thinking` 发出去。每一条被丢弃的条目都在 `metadata` 里计数（`dropped_tool_entries`），所以「为什么 AI 好像忘了刚才的 tool 调用」有据可查，而不是一个谜。

### 3.3 它怎么进统计

复用 `forward_request`，因此**自动**写一条 `request_logs` 行，`route` 取 `"/admin/sessions/chat"`。这让「在页面里聊天花了我多少 token」在日志页看得见——若不进统计，这个功能就是账外消费，而这正是本项目一贯拒绝的。

`SessionInfo` 用**会话自己的 id**（`claude:<uuid>`），所以首页速度卡与会话指标会把页面里的对话算进同一个会话，与「这条会话一共花了多少」口径一致。

---

## 4. 契约 C：前端

### 4.1 输入框的三态

| 态 | 触发 | 表现 |
|---|---|---|
| 空闲 | 默认 | 占位符「给这个会话发条消息…」，发送键可用，Enter 发送、Shift+Enter 换行 |
| 发送中 | `start` 到达至 `done`/`error` | 输入框保留用户可继续键入（不 disabled），发送键变「停止」，一个「正在生成…」气泡在时间线尾部 |
| 结束 | `done` / `error` | 回到空闲；失败时气泡变成错误说明（不弹 toast，错误就在对话里，因为它属于这一条消息） |

**Enter 规则**：`key === 'Enter' && !shiftKey && !e.isComposing` 才发送。`isComposing` 是**必须**的（P4：中文输入法候选词确认会按 Enter）。

### 4.2 上下文与「流式」的边界（写下来防止误解）

- 后端只把**最近 40 条**文本条目当上下文，不是整份转写（理由见 T5 与 §3.2）。
- 流式只覆盖**这一次回复**：`delta` 逐字追加到那个气泡。历史消息不重画。
- 收到的 `line` 事件会替换掉 `delta` 拼出来的气泡（§2.3），所以屏幕上最终看到的文本 == 落库的文本。

### 4.3 内存里的「已发送」怎么存

按 `(source, id)` 一个数组，元素是 `line` 事件里那个 `entry`。它的唯一用途是：**UI 刷新前**，把这一次对话追加到时间线尾部（并让「已显示 N 条」跟着变）。**不写 localStorage、不写文件**（D2）。切走 tab 再回来，这些消息仍在内存里（模块级 Map），刷新即失——这是明确接受的行为。

### 4.4 界面高度（第二条需求）

实测基线（1600×900）：footer **132px**，timeline **531px**，pane 底部到视口底还有 **31px 死白**。

| 动作 | 收益 | 风险 |
|---|---|---|
| `.sess-footer` padding `10/12` → `8/8` | -6px | 无 |
| `.sess-input-card` padding `10/8` → `8/6` | -4px | 无 |
| `.sess-footer` gap `8` → `6` | -2px | 无 |
| `.sess-status-bar` padding `2px` → `0` | -4px | 视觉上贴边，需目视 |
| `#tab-sessions` 的 `padding-bottom:16px` → 0（**id 窄选择器**，不动 `.tab-content` 基类） | +16px | 无（日志页不受影响） |

合计 footer **-16px**、白捡 **+16px**，1600×900 下时间线 531 → **≈563**。

**明确不做**：不压 `.sess-input-field` 的 `min-height:28px`（19.5px 行高 + 8px padding = 27.5，再压就裁切）；不给 textarea 加 autosize（现在多行是内部滚动，改为长高会重新引入「输入框吃掉对话区」这个矛盾）。

---

## 5. 可验收不变量

| # | 不变量 | 怎么验 |
|---|---|---|
| I1 | 落库行能被现有解析器读回：`absorb_line(user行)` → `turns == 1`；再 `assistant行` → `assistant_turns == 1`、`tokens.input/output` 等于行里的 usage | Rust 单测（`sessions/chat.rs`）：把两行喂给 `Accum`，断言 summary 与 timeline |
| I2 | 生成的 `line` 事件里 `jsonl` 与该条 `entry` **互相可逆**：`jsonl` 再解析后重新 `absorb_line`，得到与直接解析 `entry` 相同的 `TimelineEntry` 关键字段（uuid/role/kind/text/ts_ms） | Rust 单测（往返） |
| I3 | user 行的 `timestamp` 是 `parse_iso_ms` 吃得下的格式（毫秒 3 位 + `Z`） | Rust 单测，直接断言 `ts_of(&v).is_some()` |
| I4 | 两条行的 turn 键不同：`(message.id, requestId)` 不相等，于是 `assistant_turns` 只 +1 | Rust 单测 |
| I5 | 未认证请求 `POST /admin/api/sessions/chat` → 401；带 cookie 但 `text` 为空 → 400 `消息不能为空` | 集成测试（沿用 `tests/admin_api.rs` 的 router+session 模式） |
| I6 | 非法 `source` / 非法 `id` → 400/404，且**在拼路径之前**（回归：没有 `..` 能穿出去） | 集成测试，带 `source: "../x"`、`id: "../../etc/passwd"` |
| I7 | 同一 `(source,id)` 并发第二条 → 409 | 集成测试（第一条用一个不返回的 mock upstream 卡住） |
| I8 | Enter 发送、Shift+Enter 换行、`isComposing` 时两者都不触发 | smoke（CDP 键盘事件） |
| I9 | 流式渲染：收到 `delta` 后气泡文本增长；收到 `line` 后气泡文本 == `line.entry.text` | smoke（mock SSE） |
| I10 | 高度：footer 与 timeline 的实测值锁死在 smoke 里 | smoke |

---

## 6. 必须保持不变（回归网）

| # | 必须保持 | 守卫 |
|---|---|---|
| K1 | 会话列表/详情的既有 wire 形状与行为字节级不变 | `tests/admin_api.rs` 现有会话测试、`npm run smoke` 全绿 |
| K2 | `#sessions/<uuid>` 旧地址仍恒等于默认来源 | `scenarios-session-groups.mjs`、`tests/session_open_url.rs` |
| K3 | 时间线不出现内层滚动条 | `scenarios-views.mjs:110` `innerScrollers == 0` |
| K4 | 每行恰 1 个 `.sess-row-open`，点它不触发选中 | `scenarios-views.mjs:128-132` |
| K5 | 既有的「页内搜索」能力不消失 | 它移到 `Ctrl/Cmd+F`（见 §7 风险 R4），smoke 断言它仍能定位命中项 |
| K6 | `.sess-input-field` 的 `min-height` 仍是 `28px` | 新 smoke 断言（防止有人用压高度来换空间） |
| K7 | 数据面 `/v1/*` 的入站门禁规则一个字不变 | 本版**没有**碰 `client_auth` |

---

## 7. 风险与缓解

| # | 风险 | 缓解 |
|---|---|---|
| R1 | **在 admin 侧调 `forward_request` 时漏传统计/凭据**，导致页面里的对话是非流式的、或不过凭据池、或不进日志 | 参照 `proxy_handler` 的调用点逐参对齐；加一条测试断言「发送一次后 `request_logs` 多一行，`route == "/admin/sessions/chat"`」 |
| R2 | 上游是 WorkBuddy 时只接受流式（`force_stream_upstream`），非流式会被拒 | 一律请求流式（`stream: true`），本功能天然就是流式，不需要聚合回非流式 |
| R3 | 客户端断开后上游仍在烧 token | §2.4：靠 body stream 的 drop 传播；加一条测试「丢弃 body 后上游连接被关闭」 |
| R4 | 把 Enter 从「搜索」改成「发送」会**让既有能力消失**（K5） | 搜索移到 `Ctrl/Cmd+F`（在时间线里打开一个小搜索条，复用现有高亮逻辑），并在占位符与 title 里写明。**这是一次有意的能力迁移，不是删除** |
| R5 | 落库行与真实转写的字段漂移，导致「兼容」只在第一版成立 | §3.1 的 6 条硬约束各配一条单测（I1–I4）；字段名用常量而不是散落字面量 |
| R6 | 40 条上下文对「刚发了 10 轮」的会话不够，AI 显得失忆 | 上下文上限做成常量并在 `start` 事件里回报实际条数（`"context_entries": 40`），UI 在详情浮层里显示，于是「为什么它不记得」可查 |
| R7 | 并发发送把同一条会话的回复交错 | §2.4 的 409 锁（每 `(source,id)` 一把） |
| R8 | 输入框变矮后 status bar 贴边难看 | 先目视 1600×900 与 920×660 两个尺寸；若不接受，回退 status bar 那 4px（其余 -12 仍成立） |

---

## 8. 明确不做

1. **不做工具调用/多轮 agent 循环**。发一条文本、收一条文本、落两行——这是本版全部。
2. **不落持久库、不写用户的 `~/.claude/projects/*.jsonl`**（D2）。理由：改写用户真实档案风险远大于收益，而「兼容」这条要求验证的是**格式**，不是**位置**。
3. **不做流式中的「停止生成」按钮真取消上游**：本版停止 = 关闭本地连接，靠 §2.4 的 drop 传播间接结束上游。
4. **不给 textarea 加 autosize**，不改 `max-height:80px`（§4.4）。
5. **不做多标签页同步**、不做 `localStorage`（这些消息只活在当前页内存里）。

---

## 9. 阶段与文件

| 阶段 | 内容 | 关键文件 |
|---|---|---|
| **A. 落库格式** | `chat.rs`：uuid 生成、ISO 时间、user/assistant 两行的构造与序列化；`Accum` 往返测试 | `src/sessions/chat.rs`（新） |
| **B. 转发 + SSE** | `forward_request` 调用的逐参对齐、`ChatEvent` 六种帧、`(source,id)` 互斥锁、body stream 生命周期 | `src/sessions/chat.rs`、`src/admin_routes/observe.rs`、`src/admin_routes/mod.rs` |
| **C. 前端流式** | `chat.js`：SSE 客户端（fetch + ReadableStream 解析，不用 EventSource——它不能发 POST）、三态、`delta` 追加、`line` 定稿覆盖 | `ui/src/views/sessions/chat.js`（新）、`index.js` |
| **D. 输入框语义 + 高度** | Enter 发送 + `isComposing`；搜索迁到 Cmd/Ctrl+F；CSS 高度（§4.4） | `index.js`、`view-sessions-composer.css`、`view-sessions.css` |
| **E. 测试与文档** | Rust 单测/集成、smoke 场景、README、`ui/README.md`、`admin-api.md`、release-3.5.7、版本号 8 处 | 见 §10 |

---

## 10. 一句话验收

**「打开一个会话 → 在底部输入框打字 → 回车 → 回复逐字流出 → 屏幕上看到的那段文字，与 `line` 事件里那行 JSONL 的 `message.content[0].text` 逐字节相同 → 把这行 append 到任意 `.jsonl`，用 `claude_sessions` 能读出同一个 `TimelineEntry` → 输入框比改之前矮 16px、上方对话区高 32px（含回收的 16px 死白）→ 中文输入法按 Enter 不会误发。」**
