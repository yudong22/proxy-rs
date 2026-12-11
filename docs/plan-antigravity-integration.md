# Feasibility: Antigravity Gateway → proxy-rs 本地端点

> 目标：把 Google Antigravity 的内部 Unified Gateway 包装成本地 OpenAI 兼容端点，
> 复用 proxy-rs 现有的多账号轮换 / Token 自动刷新 / 故障转移 / 观测体系。
>
> 状态：**方案设计（未实施）**。本文只做可行性论证与落地清单，不含代码改动。
>
> ⚠️ 合规提示：Antigravity 是 Google 的内部客户端网关，社区代理普遍违反其服务条款，
> 存在限流、降级、账号封禁（可能影响同 Google 账号下的 Gmail/GCP）风险。建议仅小号研究，勿商用。

---

## 1. 协议事实（来自实测 spec，已验证）

来源：[ANTIGRAVITY_API_SPEC.md](https://github.com/NoeFabris/opencode-antigravity-auth/blob/v1.6.0-beta.0/docs/ANTIGRAVITY_API_SPEC.md)（2025-12-13，Direct API Testing 验证）

- **网关**：`https://cloudcode-pa.googleapis.com`（生产）；本机客户端实际用
  `https://daily-cloudcode-pa.googleapis.com`（daily，见 §12；旧文档写的 `daily-cloudcode-pa.sandbox.googleapis.com` 是笔误）。
- **动作（非 OpenAI 路径）**：
  - 非流式：`POST /v1internal:generateContent`
  - 流式：`POST /v1internal:streamGenerateContent?alt=sse`
  - 项目发现：`POST /v1internal:loadCodeAssist`
  - 用户 onboarding：`POST /v1internal:onboardUser`
- **认证**：OAuth2 Bearer，token 端点 `https://oauth2.googleapis.com/token`；scope 含
  `cloud-platform / userinfo.email / userinfo.profile / cclog / experimentsandconfigs`。
- **必需头**：`Authorization: Bearer <access_token>`、`Content-Type: application/json`、
  `User-Agent: antigravity/1.15.8 windows/amd64`、`X-Goog-Api-Client: google-cloud-sdk vscode_cloudshelleditor/0.1`、
  `Client-Metadata: {"ideType":"ANTIGRAVITY","platform":"MACOS","pluginType":"GEMINI"}`；
  流式另加 `Accept: text/event-stream`。
- **请求体是 Gemini 风格**（不是 OpenAI）：
  ```json
  {
    "project": "<project_id>",
    "model": "claude-sonnet-4-6",
    "request": {
      "contents": [{"role":"user","parts":[{"text":"hi"}]}],
      "systemInstruction": {"parts":[{"text":"You are helpful"}]},
      "generationConfig": {"maxOutputTokens":1000,"thinkingConfig":{"thinkingBudget":8000,"includeThoughts":true}},
      "tools": [{"functionDeclarations":[{"name":"get_weather","parameters":{...}}]}]
    },
    "userAgent": "antigravity",
    "requestId": "<uuid>"
  }
  ```
  - `contents[].role` 只能是 `user` / `model`（**没有 assistant**）。
  - `systemInstruction` 必须是 `{parts:[{text}]}`，纯字符串 400。
  - 不支持 `messages` / `anthropic_version` / `max_tokens`；JSON Schema 不支持
    `const/$ref/$defs/$schema/default/examples`，工具名不能含 `/`、不能以数字开头。
- **响应**：统一 `candidates[]`：
  ```json
  {"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"..."}]},"finishReason":"STOP"}],
  "usageMetadata":{"promptTokenCount":16,"candidatesTokenCount":4},"modelVersion":"claude-sonnet-4-6"}}
  ```
  SSE 流每帧同形状，工具调用以 `parts[].functionCall{name,args,id}` 返回；thinking 以
  `thought:true` / `thoughtSignature` 的 part 返回。
- **错误**：`{error:{code,message,status,details:[{retryDelay}]}}`；429 带 `RESOURCE_EXHAUSTED`。
- **模型 ID**：`claude-sonnet-4-6`、`claude-opus-4-6-thinking`、`gemini-3-pro-high/low`、`gpt-oss-120b-medium`。

OAuth client id/secret 与 token refresh 细节见社区实现（[liuw1535/antigravity2api-nodejs](https://github.com/liuw1535/antigravity2api-nodejs)、
[stravia-ai 调研](https://github.com/stravia-ai/straviaplatform/blob/40238e8281ce39165412a0aa8e3e2db9e6429c5a/docs/research/antigravity-oauth.md)），
OAuth client 凭据由逆向确认（三方一致），但**不写入仓库**：GitHub 的 secret
scanning 会把它们判为泄露并直接拒绝 push。运行时通过环境变量提供：
- `PROXY_ANTIGRAVITY_CLIENT_ID`
- `PROXY_ANTIGRAVITY_CLIENT_SECRET`

未配置时，授权链接生成与 token 刷新会返回明确的配置错误，而不是静默失败。

授权：`https://accounts.google.com/o/oauth2/v2/auth` + PKCE S256 + `access_type=offline` +
`prompt=consent`，社区用 `http://localhost:51121/oauth-callback`，官方 CLI 用
`https://antigravity.google/oauth-callback`（用户手动复制 code）。
Token/refresh：`POST https://oauth2.googleapis.com/token`。
`access_token` 约 1 小时有效（`expires_in`），refresh_token 长期有效；**刷新响应若省略
refresh_token 不要清空**。详见文末深度调研附录。

---

## 2. 与 proxy-rs 现状的契合度

proxy-rs 已有的机制（源码位置）：

| 需求 | 现成机制 | 位置 |
|---|---|---|
| 对外端点 | `/v1/messages`、`/v1/responses`、`/v1/chat/completions`、`/v1/models` 单一路由表 | `src/router.rs` |
| 协议转换 | Layer0 类型 + Layer1 原子 + Layer2 管道 + SSE 状态机（纯函数） | `src/models/*`、`src/translate/*` |
| 上游转发收敛 | `forward_request`，含重试 / 超时 / 鉴权 / 统计 / 流式透传 | `src/proxy/forward.rs` |
| 非 OpenAI 协议分支 | **Doubao 专用分支**：`doubao/` 模型前缀 + 浏览器会话转 OpenAI StreamChunk | `src/proxy/forward.rs:37-104` |
| 多账号池 | `SharedCredentialPool`，默认优先 + 4xx 粘滞切换 + 冷却 | `src/session_pool.rs` |
| Token 刷新 | 主动（过期前）+ 被动（401）+ 每账号异步锁 + 轮换 token 防并发 | `src/workbuddy_auth/refresh.rs`、`src/proxy/forward.rs:293-309,451-480` |
| 故障转移 | 401/429/5xx 分类、换账号、短记忆 | `src/proxy/failover.rs`、`src/proxy/upstream_errors.rs` |
| 厂商预设 | `ProviderPreset`（URL / 模型发现 / force_stream） | `src/providers.rs:14-97` |
| 管理后台 | Tauri 命令 + admin HTTP 路由 + `ui/` 前端 | `src/admin_routes/*`、`ui/` |

**结论：高度契合。** 关键在于 Antigravity 不是 OpenAI 兼容协议，必须像 Doubao 一样在
`forward_request` 顶部走专用分支：先把 OpenAI 请求翻译成 Gemini 风格体，再把 `candidates[]`
响应翻译回 OpenAI `ChatCompletion` / `StreamChunk`，之后复用现有 SSE 组帧与统计。

架构约束（务必遵守，见 `specs/architecture.md`）：
- `translate/` 层禁止 I/O/async/logging —— 协议转换写成纯函数放这里。
- 所有路由只在 `router.rs::build_app_router` 注册。
- 转发统一收敛在 `forward_request`。

注意：当前工作区有未提交的 Doubao 流式改动（`src/proxy/forward.rs`、`src/channels/doubao_chat.rs`），
Antigravity 分支应与它并列，不要覆盖在途改动。

---

## 3. 推荐架构

凭据/账号体系**仿 `workbuddy_auth` 分层**（不要仿 `channels/*`）：`channels` 只做
“扫本机登录态 + 独立 store + 管理入口”，没有 token 刷新、没有真正的轮换；而
`workbuddy_auth` 具备 refresh 调度器、粘滞池、稳定 id/失败分类、统一排序，以及全套
admin/RPC/pool_transfer 打通。协议转换（Gemini ↔ OpenAI）则放 `translate/` 纯函数层。

```
src/antigravity_auth/            # 凭据栈，仿 workbuddy_auth
  mod.rs          # re-export + 常量（BASE_URL、HEADERS profile、SCOPES、CLIENT_ID/SECRET）
  types.rs        # AntigravityCredential（id=ag-，email/sub、access/refresh、expires_at_ms、
                  #   project_id、enabled、cooldown_until_ms、last_error、last_refresh_at_ms）
                  #   needs_refresh / is_usable / masked_token 复用同款算法
  store.rs        # antigravity-credentials.json（0600），按 email/sub 派生稳定 id
  oauth.rs        # Google 授权 URL（PKCE S256）+ code→token 交换 + userinfo
  refresh.rs      # POST oauth2.googleapis.com/token；复制 refresh_locks /
                  #   refresh_failure_needs_relogin / RefreshReport 模型
  project.rs      # loadCodeAssist / onboardUser → project_id（缓存进 credential）

src/translate/antigravity.rs     # 纯函数：OpenAIRequest <-> Gemini 请求/响应（Layer 1）
src/channels/antigravity/        # 仅协议发送 + SSE 帧解析（I/O，Layer 3）
  mod.rs / api.rs                # generateContent / streamGenerateContent?alt=sse
```

> 轮换池的决策点见 §4.3：建议先按豆包先例做 provider 隔离的第二池，验证后再考虑泛型化统一。

数据面链路：

```
/v1/chat/completions ─┐
/v1/messages ──────────┼─> translate(policy) -> openai::Request
/v1/responses ─────────┘            │
                                    ▼
                    forward_request 顶部 Antigravity 分支
                    （检测 provider=antigravity 或 `antigravity/` 模型前缀）
                                    │
       ┌────────────────────────────┴────────────────────────────┐
       ▼                                                         ▼
  credential 选择/刷新（复用池 + 主动/被动 refresh）        project_id（缓存）
       │                                                         │
       ▼                                                         ▼
  antigravity::translate::to_gemini(openai_req)  ──>  /v1internal:generateContent
                                                  或  /v1internal:streamGenerateContent?alt=sse
       │
       ▼
  candidates[] ──> antigravity::translate::to_openai(...) ──> 既有 SSE/响应管线 + 统计
```

控制面（管理/登录/刷新）：
- Tauri 命令 / admin 路由：`antigravity_begin_login`（返回授权 URL + PKCE state + 本地回调）、
  `antigravity_complete_login`（code→token→project_id→入库）、`antigravity_list_accounts`、
  `antigravity_delete_account`、`antigravity_refresh_account`。
- 复用 `channels/types.rs` 的 `ChannelId` 加 `Antigravity` 变体、`channels/mod.rs channel_info()`
  加一项，即可挂到现有“渠道账号管理”页壳；登录表单仿 `channels/doubao_login.rs` 的
  `QrSessions` start/poll/cancel 或 `ui/.../oauth-qr.js`。
- 后台定时刷新见 §4.4 的 scheduler loop。
- 持久化/迁移：`src/pool_transfer/bundle.rs` 的 `BundlePayload`/`BundleFile` 加
  `antigravity_credentials` 字段（`#[serde(default)]` 兼容旧包），BUNDLE_VERSION 升到 3，
  `export.rs collect_payload/export_text`、`import.rs decode/plan/commit` 同步。
- admin：`src/admin/ops_antigravity.rs`（或扩展 ops_identities.rs）、`src/admin_rpc.rs` 加 `ag_*`
  命令（仿 `wb_*` 分发）、`src/admin_routes/identities.rs`+`mod.rs` 加 HTTP 路由。
- 前端：`ui/src/views/settings/form.js` 身份池 section 加“添加 Antigravity 账号”按钮，
  新增 `antigravity-qr.js`（仿 `oauth-qr.js`），`index.js` 里 init；
  `credential-pool/pool-table.js` 加行渲染（可仿豆包 display-only）。

---

## 4. 核心实现要点

### 4.1 请求转换（OpenAI → Gemini，`translate/` 纯函数）
- 外层 envelope 六个字段：`project / model / request / userAgent:"antigravity" /
  requestType:"agent"（生图="image_gen"） / requestId:"agent/<ts>/<uuid>/4"`。
- `messages[]` → `contents[]`：role `assistant`→`model`、`tool`→以 `user` 角色携带
  `functionResponse{id,name,response:{output}}`；`system` 消息合并为单个
  `systemInstruction.parts`（官方实现还带 `role:"user"`）。
- `tools[].function` → `tools[].functionDeclarations[]`，严格 schema 投影白名单：
  只保留 `type/description/enum/properties/required/items/min-max/minLength`，
  剥离 `const/$ref/$defs/$schema/$id/default/examples/anyOf/allOf/oneOf`（**这些会 400**），
  并把 type 转大写；工具名 `/`→`_`、数字开头加前缀、≤64 字符。
- `max_tokens` → `generationConfig.maxOutputTokens`；`temperature/top_p` → 同名 camelCase。
- 思考：优先 `thinkingLevel` enum（LOW/MEDIUM/HIGH/…），社区常用 `thinkingBudget`
  （`reasoning_effort` low/medium/high → 1024/16000/32000）；`includeThoughts:true`，
  保证 `maxOutputTokens > thinkingBudget`。**thoughtSignature 必须原样保留并在后续轮次回放**，
  否则 400。
- 图片：`image_url` → `inlineData{mimeType,data}`（base64）；生图走
  `requestType:"image_gen"` + `imageConfig.aspectRatio`。
- `googleSearch:{}/urlContext` 不能与 `functionDeclarations` 共存，需拆成独立请求。

### 4.2 响应转换（Gemini → OpenAI，`translate/` 纯函数）
- `candidates[0].content.parts[].text` → `choices[0].message.content`；
  `thought:true`（或带 `thoughtSignature`）的 part → `delta.reasoning_content`（DeepSeek 风格）；
  注意 Gemini 有时只回签名不回可读 thought 文本。
- `functionCall{name,args,id}` → OpenAI `tool_calls[]`（累积后统一发），`finishReason:"OTHER"` → `tool_calls`。
- `usageMetadata` → `usage{prompt_tokens,completion_tokens,total_tokens}`。
- SSE 外层是 `{"response":<Gemini response>,"traceId":"..."}` —— **先解包 `response`**。
  解析要处理 CRLF / 多 data 行 / 分片 UTF-8 / EOF 尾帧；`[DONE]` 不能单独制造成功，
  无 finishReason 的截断不算成功；流内也可能出现 429 error 帧。
  社区实现加 `: heartbeat\n\n`（15s）防 Cloudflare 断连。
- 非流式社区常用“假非流式”：仍走 SSE 再累积成单个 `chat.completion`（上游 generateContent 更稳）。

### 4.3 多账号轮换
- 新增 `AntigravityCredential`，字段见 §3；id 用 `ag-` 前缀 + email/sub 稳定派生（防 refresh 后重复）。
- **推荐先做 provider 隔离的第二池**（仿豆包）：新建 `CredentialPool<AntigravityCredential>`，
  按 `antigravity/` 模型前缀路由。泛型化现有 `SharedCredentialPool` 统一身份池虽体验一致，
  但涉及 `proxy/request.rs`、`forward.rs`、`images/rotate.rs`、`videos/handler.rs` 多处
  `mark_limited` 调用，改动面大、风险高，留到验证之后。
- 轮换策略：社区常用 round_robin / quota_exhausted / request_count；proxy-rs 现成的是
  “默认优先 + 4xx 粘滞切换 + 冷却”，直接复用即可（对 quota 型 429 冷却到次日本地零点）。
- session 绑定：同一 `session_id` 连续命中同一账号以保住缓存；401/403 invalid_grant、429 触发切换。

### 4.4 Token 自动刷新（复用既有成熟逻辑）
- 主动刷新：请求前若 `needs_refresh(now)`（过期前 5 分钟 margin）先刷新 —— 对应 `forward.rs:293-309`。
- 被动刷新：上游 401/403 invalid_grant 时刷新并重试同一账号一次 —— 对应 `forward.rs:451-480`。
- **并发锁是必须的**：照搬 `workbuddy_auth/refresh.rs:22-39` 的 per-account `tokio::Mutex`；
  锁内重读磁盘、发现已刷新则直接采用。Google 刷新响应省略 refresh_token 时**保留原值**。
- 刷新请求：`POST https://oauth2.googleapis.com/token`，`application/x-www-form-urlencoded`，
  表单 `grant_type=refresh_token` + `client_id` + `client_secret` + `refresh_token`；
  UA 用 `Go-http-client/2.0`（OAuth 与推理用不同 UA profile）。
- 调度器：复用 `scheduler/login_scan.rs` 的 loop 机制，新增第 4 个 loop id（`antigravity_scan`），
  在 `loops.rs`（`LOOP_IDS`/`loop_specs` 从 3 改 4）、`engine.rs perform()`/snapshot、
  `src-tauri/src/main.rs`、`src/bin/proxy-rs-server.rs` 各加一处 `spawn_supervised`。
  这样过期 token 有后台定时续期，不必等请求触发。
- 启动批量刷新：并发刷新所有过期且启用账号（用 per-account 锁去重）。

### 4.5 project_id 发现与缓存
- 每个账号首次使用时：`POST /v1internal:loadCodeAssist`（body `{"metadata":{"ideType":"ANTIGRAVITY"}}`）
  取 `cloudaicompanionProject`（字符串或 `{id:...}` 对象都要兼容）；若无，从 `allowedTiers[]`
  取 default tier 调 `/v1internal:onboardUser`（长时操作，轮询 `operations/...`），
  结果写入 credential 的 `project_id` 并持久化。
- `paidTier.usesGcpTos==true` 时官方切到 `cloudcode-pa.googleapis.com`（host 选择做成配置）。
- 无资格账号：社区用随机 projectId（如 `useful-fuze-a1b2c`）兜底，但官方 CLI 明确**不猜**，
  且据称免费账号随机 project 已失效 —— 建议做成可选开关，默认明确报错。
- 模型清单**不要硬编码**：`POST /v1internal:fetchAvailableModels {"project":"..."}` 动态获取，
  处理 `agentModelSorts` 引用与 `deprecatedModelIds` 重定向。

### 4.6 故障分类（贴上游错误语义）
- 401/403 invalid_grant → 刷新重试一次 → 仍失败则禁用账号并换号。
- 429 `RESOURCE_EXHAUSTED`：只有提取到 `retryDelay`/`quotaResetDelay` 等提示才按提示冷却重试；
  无提示按不可重试。≥1h 且含 quota/exhaust 关键词 → 按模型组持久化长冷却；
  第二次重试起注入 `enabledCreditTypes:["GOOGLE_ONE_AI"]` 用积分绕过。
- 503 → 固定间隔重试；5xx/网络错误可 production→daily→sandbox 切 host，
  429/403/400 不切 host。已发出流数据后禁止 fallback（防脏数据）。
- 400 INVALID_ARGUMENT → 不重试，检查请求转换/schema 清洗。

---

## 5. 分阶段落地计划

| 阶段 | 范围 | 验收标准 |
|---|---|---|
| P0 协议验证 | 用 curl/脚本手跑 OAuth → loadCodeAssist → generateContent（非流式+流式），确认 token/头/体 | 拿到合法 `candidates[]` 响应 |
| P1 单账号打通 | 新增 `channels/antigravity` types/translate/oauth/project/api；在 `forward_request` 加专用分支（以 `antigravity/` 前缀触发），非流式+流式各跑通 | `/v1/chat/completions` 与 `/v1/messages` 可用 |
| P2 账号池 + 刷新 | 凭据持久化、主动/被动刷新、并发锁、401/429 换号、冷却 | 双账号轮换、过期 token 自动续期 |
| P3 管理台 | Tauri 命令 + admin 路由 + `ui/` 登录/账号列表入口；模型发现（静态清单或 `/v1/models` 映射） | 可在桌面端导入账号、选模型 |
| P4 加固 | thinking/tool_calls/图片、schema 清洗边界、限流退避、观测指标、文档 | 集成测试 + 手册 |

最小可用（MVP）= P0 + P1 + P2 的刷新与 401 换号；P3/P4 可迭代。

---

## 6. 风险与未决项

1. **请求头白名单（分歧点）**：官方 CLI 1.5.x 抓包只发 `Authorization` + `Content-Type` +
   `User-Agent: antigravity/cli/... (auth_method=consumer)` + `Accept-Encoding: gzip`，
   **不发** `X-Goog-Api-Client` / `Client-Metadata`；NoeFabris SPEC 却把这俩列为 required。
   后端似乎接受多种组合，但 `/cli/` 片段缺失会让新模型从清单消失。做成可配置 profile，默认最小化。
2. **字段清洗**：非法字段（messages/anthropic_version/max_tokens/纯字符串 systemInstruction/
   JSON Schema 组合键）直接 400 —— 必须严格白名单投影，不能透传 OpenAI 请求。
3. **project_id / 资格**：无资格账号随机 project 是社区 hack，官方 CLI 明确不猜，且据称免费号已失效；
   默认明确报错，随机 project 作可选开关。
4. **合规/封号（高风险）**：Google 条款禁止第三方应用使用 Antigravity OAuth，官方 CLI 逆向
   证据显示存在暂停/终止账号风险；私有 v1internal 接口与客户端识别随时可变。仅限研究用小号，
   不要暴露公网或商用。
5. **与在途改动共存**：当前工作区有未提交的 Doubao 流式改动，实施时先确认其落库状态，避免冲突。
6. **时间/版本漂移**：client secret、UA 的 `cl=` 构建号、模型档位都在变；UA/模型表做成配置，
   定期用 `fetchAvailableModels` 校准。
7. **遥测副作用**：社区代理会打 recordCodeAssistMetrics 等遥测接口，是否必需未证实，
   最小代理可省略，但可能影响新模型放行/风控。

---

## 7. 精确接入 checklist（精确到文件/行号）

基于对请求链路的逐行研读。MVP 最小改动：

1. **`src/flavor.rs:10`** — `ModelsFlavor` 增 `Antigravity` 变体（紧邻 `Doubao`）。
2. **`src/channels/mod.rs:15-22`** 增 `pub mod antigravity;`；
   **`src/channels/types.rs:12`** `ChannelId` 增 `Antigravity` 并补 `as_str`(:20) / `parse`(:28)，
   否则 admin channel API 会拒绝该 id。
3. **新建 `src/antigravity_auth/`**（见 §3，六文件凭据栈）+ **`src/translate/antigravity.rs`**（纯函数）+
   **`src/channels/antigravity/api.rs`**（I/O：两个 POST + SSE 解析）。
4. **`src/proxy/forward.rs:37-104`** — **与 Doubao 分支并列**加 Antigravity 分支：
   - 触发：`config.models_flavor == ModelsFlavor::Antigravity || openai_req.model.strip_prefix("antigravity/")`
   - 剥前缀 → 选凭据 + 主动刷新 → 流式调 `chat_stream` 得 `Stream<Result<Bytes,_>>` 交
     `create_flavor_sse_stream`（`src/proxy/sse.rs:243`，写法照 Doubao 流式分支）；
     非流式调 `chat()` 得 `OpenAIResponse` 交 `non_streaming_response`（`src/proxy/response.rs:189`）。
   - 这样三种 flavor 的统计 / TTFT / 日志 / 故障转移全部免费复用。
   - ⚠️ 必须保留当前未提交的 Doubao 流式改动（`forward.rs` 新增 35 行）。
5. **`src/config.rs:142-148`** — `from_settings` 里把 `preset.id == "antigravity"` 映射到
   `ModelsFlavor::Antigravity`（放在 doubao 判断之后）；新开关加到 `Config` 字段(:35-99)、
   `Default`(:101-127)、`apply_env_overrides`(:235)。
6. **`src/providers.rs:49-97`** — `builtin_presets()` 增一条 `ProviderPreset`。
   ⚠️ **`Config::resolve_chat_completions_url`(`config.rs:349`) 会给 URL 追加 `/v1/chat/completions`**，
   所以不能指望 preset URL 被通用路径直接使用，必须靠第 4 步的专用分支。
7. **请求头**：Antigravity 专属头推荐在 `channels/antigravity/api.rs` 构造请求时设置
   （与 Doubao 在 `prepare_request` 自带头一致），不要污染 `auth_headers.rs` 的 WorkBuddy 静态 key 语义。
8. **`src/router.rs`** — 通常**无需新增端点**（复用现有三个 `/v1/*`）；
   只有需要 OAuth 回调路由（如 `GET /oauth/callback`）或专用管理接口时才在 :73-159 加。
9. **控制面（P3）**：`src/admin/ops_channels.rs`（`fetch_models` :277 的 match 分支）、
   `src/admin_rpc.rs`（`get_providers` :140、`fetch_models` :771）、
   `src/admin_routes/settings.rs:38-55`、`ui/src/views/settings/channels/*`；
   Tauri 登录命令仿 `doubao_qr`。
10. **测试**：`tests/doubao_routing.rs:38,89` 是端到端模板（mock 上游 + `build_app_router` +
    `ModelsFlavor` 注入 + 前缀路由）。新增 `tests/antigravity_routing.rs` 覆盖两种触发、
    流式/非流式、401 刷新换号；纯转换函数在 `translate/` 层单测（**勿把 I/O 放进 translate**）。
11. **观测**：`src/proxy/sse.rs` 的 `StreamLedger`/`TimingTracker` 与 `response.rs:189` 已统一统计，无需改。

---

## 8. 深度调研附录（含官方 CLI 抓包证据）

证据分层：**[A]** 官方 CLI 1.2.16/1.5.x 二进制反汇编 + 隔离环境抓包（stravia-ai，
质量最高）；**[B]** 自称直接 API 实测的第三方规范（NoeFabris SPEC）；
**[C]** 社区代理源码（liuw1535、link0518、CLIProxyAPI）；**[D]** 社区推测。
Google **没有**公开 v1internal 契约，全部为逆向。

### 8.1 OAuth 确切参数
- client_id / client_secret：见 §1（installed-app 公开值，[A][B][C] 三方一致）。
- scope：社区 5 个；官方 CLI consumer 多 `aicode` + `openid` 共 7 个。
- PKCE：`code_challenge = base64url(SHA256(code_verifier))`，`code_challenge_method=S256`；
  `response_type=code`、`access_type=offline`、`prompt=consent`。
- 换 token / refresh 均为表单 POST，`Content-Type: application/x-www-form-urlencoded`，
  UA 用 `Go-http-client/2.0`，无 Authorization。

```bash
# 换 token
curl -X POST 'https://oauth2.googleapis.com/token' \
 -H 'Content-Type: application/x-www-form-urlencoded;charset=UTF-8' \
 -H 'User-Agent: Go-http-client/2.0' \
 -d "client_id=$PROXY_ANTIGRAVITY_CLIENT_ID\
&client_secret=$PROXY_ANTIGRAVITY_CLIENT_SECRET\
&code=<AUTH_CODE>&grant_type=authorization_code\
&redirect_uri=http://localhost:51121/oauth-callback&code_verifier=<VERIFIER>'

# 刷新（refresh_token 为空响应时保留原值）
curl -X POST 'https://oauth2.googleapis.com/token' \
 -H 'Content-Type: application/x-www-form-urlencoded' -H 'User-Agent: Go-http-client/2.0' \
 -d "client_id=$PROXY_ANTIGRAVITY_CLIENT_ID\
&client_secret=$PROXY_ANTIGRAVITY_CLIENT_SECRET\
&grant_type=refresh_token&refresh_token=1//<REFRESH_TOKEN>"
```

### 8.2 推理请求头：两条流派
- **CLI 流派 [A]（证据最强）**：`Authorization: Bearer` + `Content-Type: application/json` +
  `User-Agent: antigravity/cli/1.5.13 (aidev_client; os_type=linux; arch=amd64; cl=1025641825; auth_method=consumer)` +
  `Accept-Encoding: gzip`。不注入 X-Goog/Client-Metadata；缺 `/cli/` 新模型从 14 档掉到 8 档。
  1.5.18+ 用显式 Content-Length，头序 Host, UA, Content-Length, Authorization, Content-Type, Accept-Encoding。
- **IDE 流派 [B][C]**：`User-Agent: antigravity/1.15.8 windows/amd64` + `X-Goog-Api-Client` +
  `Client-Metadata:{"ideType":"ANTIGRAVITY","platform":"MACOS","pluginType":"GEMINI"}` + 流式 `Accept: text/event-stream`。

### 8.3 完整 curl（流式）
```bash
curl -X POST 'https://cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse' \
 -H 'Authorization: Bearer ya29.<ACCESS_TOKEN>' -H 'Content-Type: application/json' \
 -H 'User-Agent: antigravity/1.15.8 windows/amd64' -H 'Accept: text/event-stream' \
 -d '{"project":"<project_id>","model":"gemini-3-pro-high",
"request":{"contents":[{"role":"user","parts":[{"text":"Hello"}]}],
"systemInstruction":{"parts":[{"text":"You are helpful."}]},
"generationConfig":{"maxOutputTokens":1000,"temperature":0.7,"thinkingConfig":{"thinkingBudget":8000,"includeThoughts":true}}},
"userAgent":"antigravity","requestType":"agent","requestId":"agent/1734000000000/<uuid>/4"}'
```

### 8.4 模型 ID（[A] 官方 CLI 1.2.16，14 档）
`gemini-3.8-flash-high/medium/low`、`gemini-3.7-flash-*`、`gemini-3.6-flash-*`、
`gemini-3.1-pro-high/low`、`claude-sonnet-4-6`、`claude-opus-4-6-thinking`、`gpt-oss-120b-medium`。
新版（1.5.x）出现 `gemini-4-hydrogen-*`、`gemini-3.5-flash-lite`、`claude-sonnet-5-5-low`。
**不要硬编码**，用 `/v1internal:fetchAvailableModels` 动态取。

### 8.5 社区账号池工程实践（[C]，无官方契约）
- 存储 `data/accounts.json`，元素含 access/refresh token、expires_in、timestamp、enable、
  projectId、sub、credits、hasQuota、email、sessionId、deviceId。
- 轮询：round_robin / quota_exhausted / request_count（默认 50 次一换）。
- 过期：`timestamp + expires_in*1000 - 5min <= now` 提前刷新（与 proxy-rs 同款 margin）。
- 403/400 刷新失败 → 禁用账号；429 按 retryDelay 冷却，≥1h 长冷却按模型组持久化；
  第二次重试注入 `enabledCreditTypes:["GOOGLE_ONE_AI"]`。
- 模拟 IDE 身份字段：`sessionId`（负随机整数）、`instanceId`、`deviceId`（UUID）需可配置。

---

## 9. 参考实现与资料

- 协议 spec（已验证）：[opencode-antigravity-auth / ANTIGRAVITY_API_SPEC.md](https://github.com/NoeFabris/opencode-antigravity-auth/blob/v1.6.0-beta.0/docs/ANTIGRAVITY_API_SPEC.md)
- Node.js 完整代理（OAuth/协议转换/账号池/刷新）：[liuw1535/antigravity2api-nodejs](https://github.com/liuw1535/antigravity2api-nodejs)
- 带管理后台的二开：[link0518/Antigravity2api](https://github.com/link0518/Antigravity2api)
- 三协议兼容代理：[su-kaka/agy2api](https://github.com/su-kaka/agy2api/blob/28145a7ab60435503547fc7347c501424ffa5604/README.md)
- CLI OAuth 逆向研究：[stravia-ai / antigravity-oauth.md](https://github.com/stravia-ai/straviaplatform/blob/40238e8281ce39165412a0aa8e3e2db9e6429c5a/docs/research/antigravity-oauth.md)
- CDP 桥接桌面端（另一思路，不走内部 API）：[ythx-101/antigravity-bridge](https://github.com/ythx-101/antigravity-bridge#1)

---

## 10. 实账号验证记录（2026-12）

用真实 Google 小号（free-tier / Google AI Pro Trial，project `aicode-consumers`）跑通并修正：

| 结论 | 细节 |
|---|---|
| OAuth 可行 | refresh_token→access_token、`loadCodeAssist`、`fetchAvailableModels` 均成功。 |
| **UA 版本必须 ≥2.x** | 本机客户端是 **2.38.0**。`antigravity/1.15.8` 会被网关用 **200 + 文本** "This version of Antigravity is no longer supported" 拒绝；`antigravity/2.38.0 darwin/arm64` 通过版本门。默认 UA 已改为 2.38.0，可用 `PROXY_ANTIGRAVITY_UA` 覆盖。 |
| 版本门检测 | 流式路径里该"拒绝"是一条普通帧；已在主帧与 EOF 尾帧两处识别并转为明确错误（提示改 UA），不再当作助手回答输出。 |
| 真实模型清单 | `fetchAvailableModels` 实测可用（free-tier）：`gemini-3-flash`、`gemini-3.8-flash-tiered`、`gemini-3.1-flash-lite`、`gemini-3.5-flash-lite`、`gemini-2.5-flash(-thinking/-lite)`、`gemini-4-hydrogen-sonar`。`claude-*`、`gemini-3-pro*` 为 paid-only（`disabled:true`）。静态清单已按此更新。 |
| 429 语义 | 免费试用额度耗尽时，所有生成类 RPC 返回 429 `RESOURCE_EXHAUSTED`（无 retryDelay）。代理**原样中继 429**（不再包成 502）；这是账号额度状态，非代码问题。 |
| 三条下游链路 | `/v1/chat/completions`、`/v1/messages`（流+非流）、`/v1/responses` 均已用 mock Gemini 上游验证通过（`tests/antigravity_routing.rs` 5 个用例）。 |

**本地登录工具**：`cargo run --bin ag-login`（交互式：打印授权链接→粘贴回调→换 token→写库），
`ag-login --print-pair` 输出链接+verifier，`ag-login --code <url> --verifier <v>` 非交互换 token。

---

## 11. 遗留问题与根因分析（2026-12，未解决）

### 11.1 现象
真实小号（free-tier / Google AI Pro Trial，project `aicode-consumers`）：
- 鉴权、`loadCodeAssist`、`fetchAvailableModels` **全部成功**；
- 但**任何模型**的 `generateContent` / `streamGenerateContent` 都返回 **429 `RESOURCE_EXHAUSTED`**（无 `retryDelay`）。逐个实测 9 个模型（含 `gemini-3-flash`、`gemini-4-hydrogen-sonar`、`gemini-4-hydrogen`）全部 429。
- 与此同时，**Antigravity 官方客户端里同样账号正常好用**。

### 11.2 根因（结论：非模型、非我方代码，属"通道 + 配额分摊"）

1. **客户端走新通道，我们走旧通道**
   反汇编客户端 `language_server` 发现：`USE_AICODE`、`aicode_403`、`PredictionService/FetchQuotaStatus`、`CCPA routed this account to AICode`。新客户端会**动态路由到 AICode / PredictionService** 并在 429 时自动降级/换 credit；我们硬编码的 `v1internal:generateContent` 是旧通道，该通道额度耗尽即只会 429，不降级。

2. **配额按"账号+客户端身份+会话"分摊，不是纯账号级**
   客户端是**持续会话**递进请求；脚本每次"冷启动+裸请求"被归到最紧一档。同一钱包可能已被客户端先花光，脚本侧立刻 429。

3. **指纹只做到"过版本门"**
   已对齐 UA=`antigravity/2.38.0`（版本门放行），但客户端还带完整 `X-Goog-Api-Client`、`Client-Metadata`（真实 pluginType）、会话级 headers 与遥测；我们的"半伪装"更容易被额度策略卡严。

4. **模型名不是原因**
   `gemini-4-hydrogen` 不在 `fetchAvailableModels` 清单（清单里是 `gemini-4-hydrogen-sonar`），但两者实测**同样 429**，与模型无关。

### 11.3 待办（后续版本）

- [ ] **确认客户端当前是否真能出字**（用户在 Antigravity 客户端发一句）：能出→账号有额度、只是通道问题；不能出→额度真耗尽。
- [ ] **复刻客户端通道**（若客户端能用）：探测 AICode / `PredictionService` 端点，补全 `X-Goog-Api-Client` / `Client-Metadata`（真实 pluginType）/ 会话头 / 遥测；429 时按 `enabledCreditTypes` 或换通道降级重试。
- [ ] **抓包对齐**（最准）：给本地抓包方案，抓客户端一次真实请求头+body，1:1 复刻。
- [ ] per-模型组冷却：当前 429 冷却整账号（60s），粒度粗；后续按模型族冷却。
- [ ] 动态 `fetchAvailableModels` 替换静态清单；bundle 打包 Antigravity 凭据；图片/生图。

> 注：三条下游链路（OpenAI Chat / Anthropic Messages / Responses）已用 mock Gemini 上游端到端验证通过（`tests/antigravity_routing.rs` 5 用例），全套 22 个测试二进制全绿。剩余阻塞仅为**上游额度/通道**问题。

---

## 12. 已解决：429 的真正原因是网关 host，不是 AICode 通道

2026-12-05 在本机做了控制变量实验（同一账号 / 同一 token / 同一 model / 同一 headers，
只改 host），结论明确，**§11 的推断需要修正**。

### 12.1 证据

本机正在运行的官方客户端命令行（`ps aux | grep language_server`）：

```
--override_ide_version 2.38.0 \
--api_server_url https://generativelanguage.googleapis.com \
--cloud_code_endpoint https://daily-cloudcode-pa.googleapis.com   <-- 关键
```

即 **客户端实际走 `daily-cloudcode-pa.googleapis.com`（daily/sandbox），
我们代码硬编码的是 `cloudcode-pa.googleapis.com`（production）**。

受控实验（`fetchAvailableModels` / `generateContent` / `streamGenerateContent`，
同一 token、同一 project `aicode-consumers`、UA `antigravity/2.38.0`）：

| host | `fetchAvailableModels` / `retrieveUserQuota` | `generateContent`（gemini-3-flash / -hydrogen-sonar / 2.5-flash / tab_*） |
|---|---|---|
| `cloudcode-pa.googleapis.com`（旧默认） | 200 | **429 `RESOURCE_EXHAUSTED`**（所有模型） |
| `daily-cloudcode-pa.googleapis.com`（客户端实际用的） | 200 | **200**，返回真实 `candidates[]`（含 thought/签名），流式 SSE 也 200 |

- 两边 `fetchAvailableModels` 的模型清单**完全相同**（13 个 id，含 9 个可用档），
  不是模型/清单差异。`retrieveUserQuota` 显示生产端额度仍有 ~99%，
  所以 429 也不是"账号钱包被客户端花光"。
- Header 最小化实验：daily host 上仅 `Authorization + Content-Type + User-Agent`
  即可 200；缺 User-Agent 则 403 "no valid license"。`X-Goog-Api-Client` /
  `Client-Metadata` **不是必需**，补不补都能出字 —— 所以 §11.2 的"指纹卡额度"不成立。
- 二进制里确实有 `USE_AICODE` / `CCPA routed this account to AICode` /
  `PredictionService/FetchQuotaStatus` / `ClaimBankedQuotaReset`，
  那是客户端的**影子评估与配额管理路径**（`runAICodeFetchLicensesShadowEval`、
  `shadowModeAICodeFetchQuotaStatus`、`[AICode Parity Eval]`），
  并非生成请求走的通道；生成请求仍走 `v1internal:generateContent`。

### 12.2 修复

- `src/antigravity/mod.rs`: `DEFAULT_UPSTREAM` 改为
  `https://daily-cloudcode-pa.googleapis.com`，保留 `PROXY_ANTIGRAVITY_UPSTREAM` 覆盖口。
- `src/providers.rs`: antigravity provider preset URL 同步。
- 验证：
  - `tests/antigravity_routing.rs` 5 用例全绿（mock 上游，确认转换/路由未回归）；
  - 新增 `tests/live_antigravity_smoke.rs`（`#[ignore]`，需显式 `--ignored` 运行），
    用真实凭据走代理自身的 `channels::antigravity::generate()`：
    `using sunboke22@gmail.com upstream=https://daily-cloudcode-pa.googleapis.com` → `OK response: PONG`。
  - 全套 `cargo test` 全绿。

### 12.3 复跑命令

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo test --test antigravity_routing           # 回归
cargo test --test live_antigravity_smoke -- --ignored --nocapture   # 真实账号冒烟（会消耗少量额度）
cd /Users/denis/Sites/proxy-rs && cargo run      # 启动代理后用 antigravity/<model> 前缀请求
```

> 经验：遇到"客户端能用、脚本 429"时，**先比对客户端 argv 里的 endpoint 与代码里的 host**，
> 再谈通道/指纹/额度分摊。这次根因就在最基础的 host 选择上。

---

## 13. 账号池一致性：获取模型 + 刷新额度（2026-12-06）

Antigravity 已并入账号池的统一操作，跟 WorkBuddy / 豆包一致：

- **获取模型**：`ag_fetch_models` RPC 用池里第一个可用账号的 OAuth token + project
  调 `v1internal:fetchAvailableModels`，把可用模型以 `antigravity/<id>` 前缀返回（点击即复制），
  无可用账号时回退到静态清单。与豆包的 `channels_fetch_models` 同一模式。
- **刷新额度（积分）**：Antigravity 没有货币积分，用 `retrieveUserQuota` 的
  `remainingFraction` 作为等价物。每条 Antigravity 账号新增「刷新积分」按钮
  （`ag_refresh_quota`，单账号）与「刷新全部额度」按钮（`ag_refresh_quotas_all`）；
  同时 `wb_refresh_points`（刷新全部积分）也会带上 Antigravity 一轮。
  结果写回凭据的 `quotaRemaining` / `quotaFetchedAtMs` 并在列表显示百分比 chip。
- **池内 points**：`AntigravityCredential` 实现 `PoolCredential::points()` 返回缓存的
  `quota_remaining`，与 WorkBuddy 的 points / 豆包的 quota 同语义。

实现：`src/antigravity/catalog.rs`（纯 I/O + 解析）、`src/admin/ops_antigravity.rs`、
`src/admin_rpc.rs`、`src/admin/ops_points.rs`、`ui/src/views/settings/antigravity.js`。

验证：`tests/antigravity_catalog.rs`（mock 上游，断言 token / 端点 / 落库）全绿；
live 检查 `cargo test --test live_antigravity_pool -- --ignored --nocapture` →
`source="live" models=11`、`quota=97.6%`、`all: 1/1 ok`；全套 `cargo test` 全绿。
