# proxy-rs

高性能多协议 AI 代理与网关，以轻量级 Tauri 2 桌面应用及独立 Rust 核心库分发。为 Claude Code、Claude Desktop、Codex 以及各类 AI 客户端提供多协议互通、智能路由、故障转移与全链路可观测性。

> **为什么从 anthropic-proxy 改名为 proxy-rs？**  
> 本项目最初专为将 Anthropic Messages API 翻译到 OpenAI 格式而构建。随着功能迭代，项目已全面演进为支持 **Anthropic Messages API**、**OpenAI Responses API**（Codex CLI 专用协议）、**OpenAI Chat Completions 直通**、多上游容灾故障转移、模型动态映射与安全指纹清洗的**全功能 AI 协议网关**。“anthropic” 单一前缀已无法代表本项目的技术边界与应用场景，因此正式更名为 **`proxy-rs`**。
>
> - **Rust 根包名**：`proxy-rs`
> - **代理核心库**：`proxy_rs`
> - **桌面客户端**：`proxy-rs-gui`（应用名 `Proxy RS`）

---

## 核心能力

### 1. 多协议互通与桥接
- **Anthropic Messages 协议**（`/v1/messages`）完整转换到 OpenAI Chat Completions：支持多轮对话、系统提示词、base64 格式多模态图片、工具调用（Function/Tool Calls）及工具执行结果回传。
- **双向 SSE 流式组帧**：毫秒级增量事件转换，完整模拟 Anthropic `message_start`、`content_block_delta`、`message_delta`、`message_stop` 事件生命周期。
- **OpenAI Responses 协议**（`/v1/responses`、`/backend-api/codex/responses`）：深度适配新一代智能体协议，供 Codex CLI 等工具直接接入第三方模型。
- **OpenAI Chat Completions 直通**（`/v1/chat/completions`）：无缝透传原生 OpenAI 请求并享受全局路由与统计能力。
- **扩展思考（Extended Thinking）**：智能识别客户端请求中的 `thinking` 参数，自动分流路由至专用的推理模型（`REASONING_MODEL`）。
- **文生图**（`POST /v1/images/generations`）：OpenAI 兼容的出图接口，上游是 WorkBuddy 的 `{origin}/v2/images/generations`。图不是 token，塞不进 chat 的形状，所以这是唯一一条**不走翻译管线、直接转发到厂商专用路由**的能力。身份与账号池**复用聊天路径**（同一个 `apply_upstream_auth`：登录态走 Bearer + 指纹头组，静态密钥走 Bearer + `X-API-Key`，混用即 `401 {"message":"not_found"}`），429/配额冷却同样生效——图烧的是同一本账。**模型并进现有路由**：`/v1/models` 里图和聊天是同一份目录，同一张 `model_map` 对两者一视同仁，端点决定这次是对话还是出图；用 `IMAGE_MODELS="pic;my-cover"` 声明自定义图模型名，`IMAGE_API_ENDPOINT` 指定别的上游。**出图会花钱所以必须进统计**：成功、上游失败、验证拒绝三种结果都落 `request_logs` 一行，token 列刻意保持 0（厂商回的 token 是图像生成内部计数，混进聊天汇总会污染 `SUM()` 口径），成本由响应体 `credits` 体现。实测 1024×1024 单张约 9–17 s、6.8 credits，返回 COS URL（会过期）。 **`n>1` 同理并发扇出**（厂商忽略该字段）：`n:3` 实测 12.4 s 出 3 张不同图、20.58 credits，上限 4 张/请求并在外呼前拒绝超限。**一个必须写下来的坑**：厂商目录里 `hunyuan-image-v3.0` 带 `text-to-image` 标签却没有注册路由，调用必得 `14401 route config not found`，真正能用的是 `hunyuan-image-alpha` —— 所以选模型不是「取目录第一个」，而是有一份黑名单并在广告时按解析后的真实目标过滤，**广告一个必然失败的模型比不广告更糟**。
- **图片编辑**（`POST /v1/images/edits`）：同一套身份与统计，`image` 接受 data URL / 公网 URL / 裸 base64，也接受数组（最多 3 张）——OpenAI 一次传一张、厂商路由收多张，两边客户端都得能用；默认模型 `hunyuan-image-alpha-edit`（image-to-image 族，与生成用的 `-alpha` 不同），`input_fidelity` 控制与原图的贴合度。**缺源图在本地就拒**（400 并说明缺 `image`），不让它跑到上游换回一个含糊失败。实测约 15–19 s、6.8 credits。 **`n>1` 由网关并发扇出**：厂商静默忽略 `n`（实测 `n:2` 只回 1 张、照样扣费），所以 `n` 被拆成 n 个并发单图请求再合并，上限 4 张/请求、`credits` 为总和、部分成功返回部分结果；单图仍只发一个请求。
- **视频生成**（`POST /v1/videos/generations`、`/v1/videos/image-to-video`、`GET /v1/videos/generations/:id`）：**视频做成「任务」而不是「一次调用」**，这是本能力的核心判断。厂商协议本就是两步——先 `POST /v2/videos/generations` 拿 `{id,status:"queued"}`，再用 `task_id` 查 `/v2/videos/tasks`；实测一段 4 秒视频要**约 110 秒**，任何让 HTTP 挂到完成的实现都会拖住网关并让客户端超时，所以网关提交后立刻返回任务 id（约 1 秒），**轮询是调用方的循环**。网关**不缓存任务状态**：厂商查询接口是唯一权威，另存一份只会在任务完成那一刻开始过期。**参数在本地按模型能力校验**（时长 4–15 s、`768P`/`2K`、`always-on` 音频不可关、尾帧必须有首帧、参考素材上限），错误是「`seconds=3 is below the model minimum 4`」而不是等一次往返后的含糊失败；**能力块读不到时保持宽松**——未知能力不能反过来拒绝合法请求。实测文生视频 115 s / 68 credits、图生视频 110 s / 68 credits。**任务绑定在提交它的账号上**：厂商只允许所有者查询，别的账号得到 `403 {"code":10085,"msg":"Not authorized to access this task"}`；而轮询原本按「当前默认账号」发请求，**账号池一换号就再也查不到已经付过钱的视频**（本网关日志实抓）。现在提交时把 `任务 id → 账号` 记到 `~/.proxy-rs/video-tasks.json`，轮询钉回原账号、不参与换号；绑定表出现之前的老任务在首次成功轮询时自愈补记。仍然不缓存任务状态。

### 2. 智能路由与上游容灾
- **多上游故障转移**：`UPSTREAM_BASE_URL` 支持分号（`;`）配置多个端点。仅在遇到 `429`（限流）或 `5xx`（服务故障）时自动重试下一可用端点，业务错误快速失败。**上游在响应中途断流（body 被截断 / 连接重置）同样会自动换下一个端点重试**，而完整到达但无法解析的响应则直接报错（重试也只会在每个端点上同样失败）。
- **WorkBuddy 账号池（登录态）**：导入桌面端登录态即可按账号身份请求上游（完整指纹头组 + token 自动刷新），摆脱 `11128 未授权渠道` 拦截。**默认凭据优先**：默认凭据健康时所有请求都走它；仅当某个会话遇到 429/402/配额码/刷新失败时，才把**该会话**切换到备用凭据并保持粘滞（复用上游 prompt cache）；日志与请求记录可追溯每次切换（`override_key` / `override_model`）。
- **登录态自愈（401 重新绑定 / 自动续期）**：账号身份以 **`account.uid`（+ `enterpriseId`）** 为准，**不随 token 刷新漂移**，因此重新登录同一个账号是**更新原记录**而不是新增重复账号，默认身份与请求日志都保持不变。续期有两条路径：请求前的**主动续期**（已知 `expiresAt` 按 60 秒余量；导入的登录态常常没有 `expiresAt`，则按 6 小时保守兜底）+ 收到 401 时的**反应式刷新**并重试同一凭据。后台每 5 分钟巡检一次，到期就续**（无需手动触发）**。无法自愈的账号会在列表中标为**「需重新绑定」**：既包括没有 refreshToken 的账号，也包括**刷新被上游拒绝（401/403）**的账号——后者静态看不出来，只有真刷新一次才知道，因此该判定会**落盘并在重启后保留**，只有刷新成功或重新登录才会清除。点该行「重新绑定」粘贴新登录态或用扫码即可恢复，徽章 tooltip 会给出失败原因。
- **账号池导入 / 导出（跨机迁移）**：一键把**全部账号登录态 + 上游密钥 + 默认身份 / 定时打卡偏好**导出为一个可携带文件，在新机器上「导入账号池」即恢复，无需重新扫码登录。导出走系统原生**「另存为」面板**（文件名与位置都由你选），可选**口令加密**（Argon2id + AES-256-GCM，密文外层不含任何 token）；导入支持先**预览**（新增 / 覆盖 / 计数 / 警告）再落盘，可选择**合并**（按账号身份覆盖，并保留本机更新过的 refresh token）或**替换**（清空后导入），写入前自动备份三个状态文件并原子替换。**不包含**端口、模型映射等本机设置——那些跨机搬运往往有害。
- **模型重映射（Model Mapping）**：通过 `PROXY_MODEL_MAP` 自由定义请求模型到上游模型的重定向规则（例如 `claude-sonnet-4-5=deepseek-chat`）。
- **灵活鉴权**：既支持全局静态上游密钥，也支持密钥透传模式（从请求头的 `x-api-key` 或 `authorization` 提取，适合多租户共享）。**鉴权头按身份区分**：静态密钥发送 `Authorization` + `x-api-key` 双头；WorkBuddy 登录态凭据只发送 `Authorization: Bearer <accessToken>` + 指纹头组，绝不把登录 token 写入 `x-api-key`（网关在 `x-api-key` 存在时以其为准，会返回 `401 {"message":"not_found"}`）。
- **内容清洗与安全指纹消除**：内置系统提示词敏感项剔除与请求体指纹中和能力，规避第三方服务商的安全策略误拦截（如腾讯 Copilot / WorkBuddy `11128` 拦截）。
- **长会话大报文保护**：默认支持高达 32 MiB 请求体缓冲（`PROXY_MAX_BODY_BYTES`），彻底解决复杂长对话客户端中断与截断痛点。

### 3. 企业级可观测性
- **SQLite 每日统计**：内置本地 SQLite 存储，自动统计请求量、成功/失败率、Input / Output Token、缓存读写（Prompt Cache Read/Write）及命中率。
- **首 token 与输出速度（TTFT / TPS）**：逐请求记录上游首 token 耗时（TTFT）、模型生成跨度（发送 → 最后一个输出增量）与是否以工具调用收尾。首页「输出速度」卡片显示**当前会话按时间加权的聚合速度**（`Σ 输出 tokens / Σ 生成时长`），点击展开一张**四列转置表**：指标作行、最近 3 个会话作列（`会话 | dsh:xxx | codex:xxx | claude:xxx`），同一指标可横向对比，当前会话所在列高亮，行含**请求次数 / 缓存命中 / 模型用时（累计）/ 工具调用用时（累计，按分秒显示）/ 首 token 平均 / 输出 tokens（累计）/ TPS**。
  **子智能体的开销归父会话**：DSH 派出的 subagent 各有独立会话 id，不折叠的话每个子代理都会在对比表里独占一列，主会话看起来只花了一小部分。客户端带 `x-deepseek-harness-parent-session-id` 时，网关把子会话的轮次、token 与工具等待一并折进派出它那个会话，并在列头标注「含 N 个子智能体」。只折一层（孙会话逐层归并），工具等待**按会话分别算再相加**——父子的轮次是交错的两条时间线，拼起来排序会凭空造出不存在的等待。历史数据无法回填（当时没记录），所以「含 0 个」读作「没记录」而非「没跑过」。
  **窗口限定为「今天」（本地日期），当前会话与全部对比列同口径**（每会话最多取当日最近 3000 轮）：这个面板回答的是「今天跑得怎么样」，把昨天的轮次折进来会把两天的数据混成一个速率，也会让各列口径不一致——当前会话按今天算、相邻会话却按上周算。缓存命中率与首页「缓存命中率」卡片同公式（`cache_read / (input + cache_read)`），无提示词流量时显示 `—` 而非 `0%`（区分「没缓存」与「没测量」）。之所以聚合而非取最近一轮：单轮速度会因「短回复几乎全耗在首 token 等待」而剧烈抖动，按**速率**的正确做法是把 token 与时间分别求和后一次相除——直接平均每轮 `tok/s` 会让一个 3-token 回复和一个 3000-token 回复等权，是错的。速度按**模型生成跨度**计算，不含客户端读取尾部；未测量的请求（非流式直返 JSON、或升级前的历史数据）不计入求和，全部未测量时显示 `—` 而非编造数值。「工具调用用时」为同一会话内「上一轮以工具调用收尾」到「本轮开始」的间隔并**跨窗口累加**——工具由客户端执行，这是代理侧唯一能真实观测到的口径。
- **Prometheus 指标端点**：提供标准 `GET /metrics`，便于接入 Grafana 等现代可观测系统。
- **结构化错误解析**：将上游网关晦涩的错误码（如 11128）解析为中文友好排查提示。
- **终态错误原样透传**：上游返回 **400 / 413 / 422** 时，代理保留上游自带的状态码与错误体，不再一律折叠成 502。这一点对智能体客户端是决定性的：Codex 只有在收到 400 `context_length_exceeded` 时才会去压缩上下文；若看到 502，它会判定「网关临时故障」并对**同一条超长 prompt 反复重试**（实测连续重试 37 次）。502 只留给真正的网关故障（5xx、网络层失败），客户端据此重试才是正确的。
- **失败原因可诊断**：请求日志里的错误不再只有 `error decoding response body` 这类只说明「哪一层失败」的措辞，而是带上完整因果链与形状判定——**上游中途断流（body 被截断）**、**上游卡住不发了（超时）**、**响应完整但无法解析**三者在日志和请求详情里明确区分；流式请求中途失败时，客户端还会收到明确的终止错误帧，而不是一个「说到一半就停住」的 HTTP 200。
- **实时日志流**：桌面控制台高吞吐实时日志缓冲 + `~/.proxy-rs/logs/proxy.log` 持久化。
- **后台定时循环可观测**：三个 WorkBuddy 循环（每日打卡 / 登录态巡检 / 成长任务）此前只有内存日志环留痕，重启即不可考。现在每个循环维护**两个**记录槽——`last_run`（真干活：成功 / 空闲 / 失败）与 `last_skip`（被闸门挡下的原因）——落盘到 `scheduler-state.json` 并由 `GET /api/scheduler` 发布。两槽而不是一个，是因为这些循环 tick 得密但绝大多数 tick 在**拒绝**干活，单槽会让「上次真的跑了」被一个只证明定时器活着的跳过时间戳顶掉。外部 agent 因此能直接问「网关的定时现在什么状态」，也能 `POST /api/scheduler/run/{loop}` 手动补跑一次（forced 语义，**不占用**当天定时槽位；这是唯一需要 `PROXY_API_TOKEN` 的路由）。接口契约见 [`docs/scheduler-api.md`](docs/scheduler-api.md)。会话血缘的口径与取舍见 [`docs/session-lineage.md`](docs/session-lineage.md)。

### 4. 极致桌面与原生体验
- **系统托盘常驻**：原生托盘图标实时展示服务运行状态，支持一键启停，关闭主窗口后台静默运行。
- **三栏现代化控制台**：运行状态总览 / 实时交互日志 / 服务配置面板，支持快捷键呼出 `⌘K` 快捷命令。
- **会话浏览器（二级聚合）**：本地 Claude Code 会话按**项目目录**聚合成两级列表——组头显示该项目的会话数、最近活动时间与总体积（全部来自 `stat`，不打开会话文件），组内按时间倒序，超出 10 条折叠为「显示更多」。点开即读转写：用户提示 / 工具调用与结果 / 思考块按 Claude Code 自己的读法呈现，工具输出过长时**折叠而不滚动**。列表响应的 `groups[].key` 不透明，支持按组回查与组内分页。
  **会话地址可持久**：点击一个会话会把地址写成 `#sessions/<来源>/<id>`（`replaceState`，不产生历史条目），刷新、收藏、发给别人都能回到同一个会话；旧形态 `#sessions/<uuid>` 继续可用且恒等于默认来源。切到别的标签再回来时，会话也记得住（`localStorage` 里只有一条「上次打开」记录，URL 永远优先于它）。
  **来源可扩展**：`sources` 数组由注册表派生（`kind` / `slug` / `label` / `available` / `note`），DSH 现在作为「已知但暂不可读」登记并附原因；接入第二个来源是把一行从登记表挪进注册表，而不是改读取代码的中心。
  **会话可续写（3.5.7）**：详情页底部的输入框是真发送——回车把**该会话已有的上下文**（最近 40 条纯文本回合）加上你这句话发给**本网关自己的上游**（复用同一套模型映射、账号池、故障转移与统计，所以页内对话与 CLI 流量同口径、进同一份日志），回复经 SSE **逐字流出**。Shift+Enter 换行；中文输入法候选词确认那一下回车**不会**误发（`isComposing` 守卫）。原来绑定在回车上的「页内搜索」迁到 `Ctrl/⌘+F`，能力没有消失。
  **每条消息都写成一行可落库的 JSONL**：`start` / `delta` / `line` / `done` / `error` 五种帧里，`line` 是定稿——`jsonl` 字段是一整行与 **Claude Code 转写同构**的 JSON（`type` / `message.role` / `message.content` / `uuid` / `parentUuid` / `timestamp` / `cwd` / `version` / `usage`），`entry` 是它被**现有解析器**读出来的 `TimelineEntry`。于是「屏幕上看到的那段文字」与「落库的那一行」按构造是同一份（`line` 覆盖 `delta`），而那行 append 进任何 `.jsonl` 都能被同一个读取器读回。本版**只存在页面内存里**，不写你的 `~/.claude` 档案、也不落库——刷新即失，与「兼容格式」这条要求无关，是刻意的取舍。
- **生态一键联动**：一键将代理地址、模型映射与 **Claude Code 权限模式**写入 `~/.claude/settings.json`（选 `bypassPermissions` 即零判定请求地全放行工具，详见[排障文档第 7 节](docs/troubleshooting-claude-code.md)）；DSH 则写入活动 profile 的 `cordis.patch.yml`（并顺带开启会话头，使日志按**会话**而非客户端版本归类），即开即用。
- **macOS LaunchAgent**：原生支持开机自启无缝守护，优雅重启与单一实例防冲突。

---

## 系统架构

```mermaid
flowchart TB
    subgraph Clients["客户端生态"]
        CC["Claude Code / Claude Desktop"]
        CX["Codex CLI / AI Agents"]
        OC["Cursor / OpenAI 原生客户端"]
        BR["控制台 Web UI"]
    end

    subgraph App["Tauri 2 桌面客户端 · src-tauri (proxy-rs-gui)"]
        Tray["系统托盘<br/>状态与菜单"]
        Cmds["Tauri Commands<br/>状态 / 日志 / 设置 / 模型配置"]
        UI["ui/ 现代化控制台<br/>概览 · 日志 · 厂商设置"]
    end

    subgraph Core["代理核心库 · src (proxy_rs)"]
        direction TB
        Router["router.rs<br/>统一路由表"]

        subgraph L3["Layer 3 · I/O 与传输外壳"]
            Handlers["proxy.rs 协议处理器<br/>messages / responses / chat / models"]
            Forward["forward_request<br/>多上游故障转移 + 动态鉴权"]
            SSE["SSE 组帧引擎<br/>create_flavor_sse_stream"]
        end

        subgraph L2["Layer 2 · 纯函数翻译管道"]
            Pipe["pipeline.rs<br/>请求/响应/模型元数据转换"]
            Stream["stream.rs<br/>Anthropic SSE 状态机"]
            RStream["responses.rs<br/>Responses SSE 状态机"]
        end

        subgraph L1["Layer 1 · 原子协议映射"]
            Core1["core.rs<br/>消息 · 角色 · 工具 · 多模态图片"]
        end

        subgraph L0["Layer 0 · 数据模型契约"]
            MAn["models/anthropic.rs"]
            MOa["models/openai.rs"]
            MRe["models/responses.rs"]
        end

        subgraph Cross["横切支撑服务"]
            Svc["service.rs<br/>服务生命周期"]
            Cfg["config.rs + settings.rs<br/>配置解析与覆盖"]
            Stats["stats.rs<br/>SQLite 每日指标"]
            Met["metrics.rs<br/>Prometheus 指标"]
            Cred["credits.rs<br/>网关余额"]
            Prov["providers.rs<br/>预设与模型发现"]
        end
    end

    Up["上游 OpenAI 兼容服务商<br/>OpenRouter · OpenAI · Ollama · WorkBuddy · DeepSeek"]

    CC -->|"POST /v1/messages"| Handlers
    CX -->|"POST /v1/responses<br/>/backend-api/codex/responses"| Handlers
    OC -->|"POST /v1/chat/completions"| Handlers
    BR --> UI
    UI --> Cmds
    Tray --> Cmds
    Cmds --> Svc
    Cmds --> Cfg
    Cmds --> Prov
    Router --> Handlers
    Handlers --> Pipe
    Pipe --> Core1
    Pipe --> MAn
    Pipe --> MOa
    Handlers --> Forward
    Forward -->|"Bearer / x-api-key"| Up
    Forward --> SSE
    SSE --> Stream
    SSE --> RStream
    Stream --> MAn
    RStream --> MRe
    Handlers --> Stats
    Handlers --> Met
    Handlers --> Cred
    Cred --> Prov
```

### 请求时序图（以 `/v1/messages` 流式对话为例）

```mermaid
sequenceDiagram
    participant C as 客户端 (Claude Code)
    participant H as proxy_handler
    participant P as translate/pipeline
    participant F as forward_request
    participant U as 上游 (OpenAI 兼容端点)
    participant S as SSE 组帧引擎
    participant D as stats / metrics

    C->>H: POST /v1/messages (stream=true)
    H->>H: 检查服务运行状态 (未启动返回 503)
    H->>P: translate_request(req, policy)
    P-->>H: OpenAIRequest (完成模型重定向 + 提示词脱敏)
    H->>F: forward_request(...)
    F->>U: POST /v1/chat/completions
    U-->>F: SSE 数据分片流
    F->>S: create_flavor_sse_stream
    loop 逐帧处理 data: chunk
        S->>S: translate_chunk → 组装 Anthropic 事件
        S-->>C: event: ... / data: ...
    end
    S->>D: 异步记录请求与 Token 统计
    S-->>C: event: message_stop
```

---

## 快速开始

### 依赖环境
- **Rust**: 推荐使用最新稳定版（[rustup.rs](https://rustup.rs)）
- **Node.js**: 用于 Tauri CLI
- **Task**: 可选，推荐使用任务运行器（[taskfile.dev](https://taskfile.dev)）

### 常用命令

使用 Task（可选，`task` 需自行安装）：
```bash
task install     # 构建并安装到 /Applications (运行中自动热重启；会自动 setup → build)
task ui-dev      # 前端热更新循环，连真实网关（另开一个终端先跑 task dev-server）
task dev-server  # 本地起一个 headless 网关，供 ui-dev 使用
```

Taskfile 只保留这几个日常用的任务；`setup` / `build` 是 `install` 的依赖。
其余检查请直接运行命令（见下）或交给 CI。

不装 task 也能跑开发循环（`task` 缺失时的报错看起来像「后端挂了」，所以这两条 npm 脚本是等价的）：

```bash
npm run dev-server   # 终端一：headless 网关（$HOME/.proxy-rs-dev，token=dev）
npm run dev-hmr      # 终端二：Vite 热更新，端口 4300，自动登录测试后端
```

使用 npm / cargo：
```bash
npm ci
npm run dev
npm run build
npm run build:dmg
cargo test
```

### 无桌面的服务器部署（headless）

服务器（无图形界面、无 WebView2）用 `proxy-rs-server`：同一个 `build_app_router`，不含 Tauri，产物是单个可执行文件。

```bash
cargo build --release --bin proxy-rs-server
./target/release/proxy-rs-server      # 读 ~/.proxy-rs/ 的配置与凭据
```

它与桌面版共用全部配置来源（`gui-settings.json` + `.env` + `PROXY_DATA_DIR`）、凭据池、`stats.db` 与三个后台循环，因此从桌面端迁过来的安装不丢状态。差别只有三条：

- **没有热重载 / 托盘 / 启停控制** —— 配置改动靠编辑文件后重启，systemd 就是这个接口。
- **`PROXY_CLIENT_AUTH=true` 必须显式设置**：桌面版默认关闭是为了不让升级打断存量客户端，而服务器一旦可达就必须有入站鉴权。启动日志会打印实际开关状态，关闭时另有一条 WARN。
- **`/api/*`、`/metrics`、`/health` 应在反代层直接 404**：它们只对回环有意义，其中还含一条会改上游账号状态的 `POST`。

#### Web 管理台：就是桌面版那份 UI

服务器版带一个浏览器管理台，地址 **`https://<域名>/admin/`**。

**它不是另写的一套界面。** 网关直接提供 `ui/` 里的**同一个** `index.html`、同一批模块、同一批样式表——浏览器里跑的就是桌面版那个控制台，布局、文案、空态、快捷键、交互全部一致。唯一的差别在传输层：

```
桌面版：invoke('get_status')  →  Tauri IPC
服务器：invoke('get_status')  →  POST /admin/api/rpc/get_status
```

`ui/src/core/ipc.js` 本来就把所有调用收敛到一个 `invoke()`，所以服务器只需要在页面加载前用 [`ui/server/bridge.js`](../ui/server/bridge.js) 填上 `window.__TAURI__`。`ui/src/**` 一行没改。

这样做不只是省事：**两份前端就是两个要同步的产品**。第一版服务器控制台曾经是单独写的，一个版本内就和桌面版长得不一样了，而且修了一处不会自动带到另一处。

- **登录**：独立的登录页，用 `PROXY_API_TOKEN` 换 HttpOnly + SameSite=Strict 的会话 Cookie（12 小时，每次请求续期）。
- **做不了的三件事**：启停服务（归 systemd）、打开日志目录（没有文件管理器）、扫码登录（浏览器回调只能指向本机）。会明确告诉你原因，而不是给一个点了没反应的按钮。
- **同一个按钮，两种意思**：会话页的「在浏览器打开」在桌面版是调系统浏览器，在服务器版改成「复制链接」——因为这里**你已经在浏览器里**了。这是"不假装做到"这条规则的另一个例子：与其点一下弹个错，不如直接给出真正有用的那个动作。

桌面版仍然走 Tauri IPC，不暴露任何 HTTP 管理面——多一个浏览器可达的入口就多一处要鉴权的东西。接口契约见 [`docs/admin-api.md`](docs/admin-api.md)。

完整部署步骤、nginx 反代配置（含 SSE 必需的 `proxy_buffering off`）、证书、验收清单与踩坑记录见 [`deploy/linux/README.md`](deploy/linux/README.md)。

### 客户端接入配置

#### 1. Claude Code
直接在启动命令前指定代理环境变量：
```bash
ANTHROPIC_BASE_URL=http://localhost:3456 claude
```
或者在 `Proxy RS` 桌面端「服务设置」中点击 **“写入 Claude 配置”**，自动将 `~/.claude/settings.json` 指向本地代理。

同一个按钮也能顺带选定 Claude Code 的 **权限模式**（`permissions.defaultMode`）。想在网关后面完全不被逐条确认，选 `bypassPermissions` —— 它会同时写入 `skipDangerousModePermissionPrompt: true`；`bypassPermissions` 在 CLI 侧被一个同意记录门控，缺这个键时后台会话会被静默降级回 `default`，表现为「点了没生效、还是在问」。**不要选 `auto`**：`auto` 依赖上游返回 `safeguard_results`，而 OpenAI 兼容上游不认识它，Claude Code 只能自己补发判定请求，等于给每次工具调用多加一次往返。各模式的实测请求数与取舍见 [`docs/troubleshooting-claude-code.md`](docs/troubleshooting-claude-code.md) 第 7 节。

#### 2. Codex CLI
在 `~/.codex/config.toml` 中配置：
```toml
[model_providers.proxy_rs]
base_url = "http://127.0.0.1:3456/v1"
wire_api = "responses"
```

在设置页点「写入 Codex 模型目录」后，代理会生成 `proxy-rs-model-catalog.json` 并把
`model_catalog_json` 指向它。目录里每条模型除了真实上下文窗口外，还带一个
**`effective_context_window_percent: 85`**——这是 Codex 触发自动压缩的比例门限。

之所以不用 Codex 默认的 95%：目录里发布的是上游**声明**的窗口（如 DeepSeek 的
1,000,000），而上游实际执行的硬上限可能不同（实测为 1,048,576）。95% 只留 ~98k 余量，
而一次大的工具结果实测能让 prompt 一步涨 303,928 token —— 压缩来不及发生就已撞上硬上限。
85% 让 Codex 更早压缩，把余量变成真正的安全边界。

#### 3. 原生 Curl 测试
```bash
curl -X POST http://localhost:3456/v1/messages \
  -H "Content-Type: application/json" \
  -H "x-api-key: your-upstream-api-key" \
  -d '{
    "model": "claude-sonnet-4-5",
    "max_tokens": 1024,
    "messages": [{"role": "user", "content": "你好，请介绍一下你自己。"}]
  }'
```

---

## 配置与持久化

### 配置加载优先级
**环境变量 / `.env` 文件** 优先于 **`~/.proxy-rs/gui-settings.json`**（桌面端保存的图形化配置）。

`.env` 搜索顺序（命中第一个存在的即生效）：
1. `./.env`（当前工作目录）
2. `~/.proxy-rs/.env`
3. `~/.proxy-rs.env`
4. `~/.anthropic-proxy.env`（向后兼容）
5. `/etc/proxy-rs/.env`
6. `/etc/anthropic-proxy/.env`（向后兼容）

### 环境变量速查表

| 环境变量 | 必填 | 默认值 | 说明 |
|---|:---:|:---:|---|
| `UPSTREAM_BASE_URL` | **是** | - | 上游端点地址，支持使用 `;` 分隔配置多个以启用故障转移 |
| `UPSTREAM_API_KEY` | 否* | - | 上游 API 认证密钥 |
| `UPSTREAM_API_KEY_PASSTHROUGH` | 否 | `false` | 透传模式：直接从客户端请求头 `x-api-key` 提取密钥 |
| `PORT` | 否 | `3456` | 本地代理监听端口（冲突时支持自动回退） |
| `PROXY_BIND` | 否 | `127.0.0.1` | 监听绑定网卡 IP（兼容 `ANTHROPIC_PROXY_BIND`） |
| `PROXY_MODEL_MAP` | 否 | - | 模型映射规则，格式为 `src1=target1;src2=target2`（兼容 `ANTHROPIC_PROXY_MODEL_MAP`） |
| `PROXY_SYSTEM_PROMPT_IGNORE_TERMS` | 否 | - | 转发前剔除的系统提示词片段，分号或换行分隔（兼容旧变量） |
| `PROXY_MAX_BODY_BYTES` | 否 | `33554432` (32 MiB) | 请求体缓冲上限（字节），超出返回 413（兼容旧变量） |
| `REASONING_MODEL` | 否 | 客户端请求模型 | 请求包含思考参数时强制分流使用的模型 |
| `COMPLETION_MODEL` | 否 | 客户端请求模型 | 普通请求使用的缺省上游模型 |
| `CREDITS_API_ENDPOINT` | 否 | - | 查询额度余额的网关专有端点 |
| `DEBUG` / `VERBOSE` | 否 | `false` | 开启调试模式 / 打印完整请求与响应体报文 |
| `PROXY_CREDENTIAL_POOL` | 否 | 有启用凭据时自动开启 | WorkBuddy 登录态凭据池总开关（`false` 强制关闭） |
| `PROXY_SESSION_SWITCH` | 否 | `true` | 会话遇到 429/402/配额码/刷新失败时自动切换到备用凭据；关闭后错误原样透传 |
| `PROXY_SESSION_AFFINITY_TTL` | 否 | `86400000` (24h) | 切换后会话粘滞时长（毫秒），超时后回到默认凭据 |
| `PROXY_API_TOKEN` | 否 | - | `/api/*` **写路由**的 Bearer 令牌（`POST /api/scheduler/run/{loop}` 与全部 `/api/admin/*`）。不配则写路由一律 `403 mutation_disabled`；启动时读一次，改后需重启 |
| `PROXY_CLIENT_AUTH` | 否 | 跟随 GUI 开关 | **入站访问密钥**总开关，覆盖 `gui-settings.json`（`=0`/`false` 强制关闭）。开启后 `/v1/*` 必须带访问 key（`x-proxy-rs-key`，或标准头 `Authorization: Bearer` / `x-api-key`）。无 GUI 的服务器部署用它显式开启 |

\* 上游需要鉴权时必填。当启用 `UPSTREAM_API_KEY_PASSTHROUGH=true` 时，不得同时指定 `UPSTREAM_API_KEY`。

> **`intercept_safety_classifier` 刻意没有环境变量。** 它只存在于 `gui-settings.json` 与设置页开关里：
> 这个开关会替**所有**经过本网关的客户端关掉 Claude Code auto 模式的安全判定，所以必须留在一个
> 看得见、点得到的地方，而不是藏进某个 unit file 的 `Environment=` 行。详见
> [`docs/troubleshooting-claude-code.md`](docs/troubleshooting-claude-code.md) 第 7 节。

### 数据持久化目录

应用的所有状态数据均存储于用户主目录下的 `~/.proxy-rs/` 中，更新升级应用不丢失：

| 文件路径 | 说明 |
|---|---|
| `~/.proxy-rs/gui-settings.json` | 桌面客户端持久化的图形化设置（厂商、端口、模型等） |
| `~/.proxy-rs/.env` | 偏好的上游地址与密钥环境文件（可选） |
| `~/.proxy-rs/logs/proxy.log` | 全量请求日志、错误排查堆栈与系统事件 |
| `~/.proxy-rs/stats.db` | 本地 SQLite 每日请求与 Token 统计数据库 |
| `~/.proxy-rs/workbuddy-credentials.json` | WorkBuddy / CodeBuddy 登录态凭据池（0600，GUI「WorkBuddy 账号池」导入） |
| `~/.proxy-rs/api-keys.json` | 上游 API 密钥池（0600，与账号统一在「身份池」中管理） |
| `~/.proxy-rs/workbuddy-pool.json` | 身份池偏好：默认身份、每日定时打卡设置 |
| `~/.proxy-rs/scheduler-state.json` | 三个后台循环的「上次运行 / 上次跳过」记录（`/api/scheduler` 的数据源，纯观测，不参与调度决策） |
| `~/.proxy-rs/client-accounts.json` | **入站**访问账户。只存密钥的 SHA-256，不存明文；与上面的**出站**身份池方向相反、互不影响（0600） |

**跨机迁移**：GUI「身份池 → 📤 导出账号池」把上述**四个**文件的内容（含**入站**访问账户）打包成一个文件（系统保存面板里自选位置，可选口令加密），在另一台机器上「📥 导入账号池」即可恢复；导入前会对每个文件各生成一份 `<文件名>.proxy-rs-backup-<时间戳>` 备份，替换式导入后可手工回滚。访问账户导出的是**哈希**，因此客户端手里那把 key 在新机器上**照常可用**，无需重发。

---

## HTTP 接口全览

所有接口在 `src/router.rs` 中集中注册并由单一 Axum 路由器提供服务：

| 方法 | 请求路径 | 说明 |
|---|---|---|
| POST | `/v1/messages` | **Anthropic Messages API**（流式 / 非流式完整翻译） |
| POST | `/v1/responses`<br/>`/responses`<br/>`/backend-api/codex/responses` | **OpenAI Responses API**（Codex CLI 专用桥接） |
| POST | `/v1/chat/completions`<br/>`/chat/completions` | **OpenAI Chat Completions**（原生直通转发与容灾） |
| GET | `/v1/models`<br/>`/models` | **模型列表**（Anthropic 格式，支持聚合发现） |
| GET | `/v1/credits`<br/>`/credits` | **网关额度与钱包余额**查询 |
| GET | `/health` | **健康检查探针**，返回 `OK`（状态码 200） |
| GET | `/metrics` | **Prometheus 监控指标**导出 |
| GET | `/api/stats/today` | **今日用量统计**（请求数 / Token 分类 / 缓存命中率 / override 次数），桌面端首页数据源 |
| GET | `/api/request-logs` | **请求日志分页查询**（`model` / `client_model` / `client` / `session_id` / `status_group` / `streamed` / `search` / `limit` / `offset`），桌面端日志页数据源 |
| GET | `/api/scheduler` | **三个后台循环的状态快照**（开关 / 节奏 / 上次运行 / 上次跳过 / 下次到期），供外部 agent 读取。只读、无鉴权，见 [`docs/scheduler-api.md`](docs/scheduler-api.md) |
| GET | `/api/admin/client-accounts` | **访问账户列表**（脱敏，不含 `key_hash`）。需 `Authorization: Bearer $PROXY_API_TOKEN` |
| POST | `/api/admin/client-accounts` | **创建访问账户**，响应中的 `api_key` 是**唯一一次**明文返回。需令牌 |
| PATCH/DELETE | `/api/admin/client-accounts/{id}` | 改备注/启禁用、删除。均需令牌且拒绝带 `Origin` 的请求 |
| POST | `/api/scheduler/run/{loop}` | **手动补跑一个循环**（forced 语义，不占用当天定时槽位）。**唯一需要鉴权的路由**：必须 `Authorization: Bearer $PROXY_API_TOKEN`，且拒绝任何带 `Origin` 的请求 |

### 观测接口 `/api/*`

`/api/*` 是**本进程自身的只读观测接口**，与 `/v1/*` 的转发协议刻意分开命名：`/v1/*` 是客户端 CLI 指向的上游协议命名空间，把用量/日志塞进去会和将来的上游真实端点撞名。

- **两个传输共用一份数据形状**：`src/api.rs` 的 `stats_today_json` / `request_logs_json` 同时被 HTTP handler 与 Tauri 命令（`get_stats` / `get_request_logs`）调用，避免两条路径各写一份 mock 而导致字段漂移。
- **桌面端优先走 HTTP，服务停止时回退 IPC**：监听器只在服务运行时存在，而「今天用了多少」往往在启动前就要看，所以 `ui/src/core/api.js` 在 `fetch` 失败时降级到对应的 Tauri 命令（回环拒绝连接是毫秒级的，不会拖慢面板）。
- **不受 `is_running` 门禁**：这两个接口不参与转发数据面，停止服务时端口本身已关闭，再加一道 503 门禁只会在状态切换的窗口期误伤。
- **当前无鉴权**：路由器对 `/api/*` 沿用了 `CorsLayer::allow_origin(Any)`，即本机任意网页可读请求日志；`PROXY_BIND=0.0.0.0` 时局域网同样可读。仅适用于单机自用场景，共享主机部署前必须先加 token 或来源白名单。

---

## 模块分层与代码架构

项目遵循严格的**四层函数式分层架构**，确保翻译核心的高内聚与可测性：

```
src/                       # 代理核心库 crate: proxy_rs（纯 Rust，无 GUI 依赖）
  models/                  # Layer 0：纯契约数据模型（Anthropic / OpenAI / Responses）
  translate/               # Layer 1–2：纯函数转换管道（无任何 I/O、无 async、无 logging）
    core.rs                #   Layer 1：消息角色、多模态图片、工具定义原子转换
    pipeline.rs            #   Layer 2a：请求/响应体结构装配与策略执行
    stream.rs              #   Layer 2b：Anthropic SSE 状态机与事件组帧
    responses.rs           #   Layer 2b：OpenAI Responses SSE 事件转换器
  proxy.rs                 # Layer 3：HTTP Handler、多上游故障转移、SSE 组帧（模块根）
  proxy/                   #   同模块按领域拆分（仅文件布局变化，路径经 re-export 保持不变）
    auth_resolvers.rs      #     调用方身份：请求带了哪个 API Key
    auth_headers.rs        #     上游鉴权与 CLI 指纹头（登录态绝不复用 x-api-key）
    failover.rs            #     何时离开默认身份 + failover 短记忆
    upstream_errors.rs     #     上游错误的分类、描述与降级重试
    sse.rs                 #     SSE 组帧、请求日志台账与 TTFT / 速度统计
    tests.rs               #     上述内容与 handler 的单元测试
  api.rs                   # Layer 3：观测接口（/api/*，与 Tauri 命令共用数据形状）
  router.rs                # Layer 3：路由定义（系统所有路由的唯一注册点）
  service.rs               # Layer 3：后台服务控制器与启停生命周期
  config.rs                # Layer 3：配置合并与环境变数加载
  settings.rs              # Layer 3：持久化配置读写与环形日志缓冲
  stats.rs                 # Layer 3：SQLite 每日用量统计持久层
  credits.rs               # Layer 3：余额查询适配层
  claude_config.rs         # Layer 3：写入 ~/.claude/settings.json 的模型槽位
  codex_config.rs          # Layer 3：生成 Codex 模型目录并接入 ~/.codex/config.toml
  dsh_config.rs            # Layer 3：把本代理写入 DSH 活动 profile 的 cordis.patch.yml（文本级最小改动）
  workbuddy_auth.rs        # Layer 3：WorkBuddy 登录态凭据存储、指纹头、token 刷新
  session_pool.rs          # Layer 3：凭据池（默认优先 + 4xx 切换粘滞）
  providers.rs             # Layer 3：预置厂商模板与动态模型发现
  metrics.rs               # Prometheus 指标注册与埋点
  util.rs                  # 报文裁剪、日期计算、请求头脱敏工具类
  error.rs                 # 错误枚举及标准 HTTP 响应映射
src-tauri/                 # 桌面客户端 crate: proxy-rs-gui
  src/main.rs              # Tauri 2 原生集成、系统托盘、进程单例、LaunchAgent 管理
ui/                        # 桌面端前端（现代化原生 HTML/CSS/JS，无多余构建复杂度）
tests/                     # 集成测试集（报文长度限制测试、端点脱敏测试等）
```

### 开发约定与架构规范
1. **纯函数核心**：`models/` 与 `translate/` 层绝对禁止引入任何 I/O、异步操作（async）与日志输出，仅包含纯类型与算法映射，保证 100% 可单测。
2. **唯一路由注册点**：所有端点只能在 `router.rs::build_app_router` 中添加，确保任何前端、测试或无头模式能自动同步获得相同接口。
3. **单向上游收敛**：无论客户端走 Anthropic、Responses 还是 Chat Completions 协议，全部在 `proxy.rs::forward_request` 收敛，共享同一套重试、超时、密钥注入与统计逻辑。

---

## 许可证

本项目基于 **MIT License** 开源，详情请参阅 [LICENSE](LICENSE)。

本项目基于 [m0n0x41d/anthropic-proxy-rs](https://github.com/m0n0x41d/anthropic-proxy-rs) 进行深度重构与二次开发。根据 MIT 许可证条款，保留原始版权声明并附录本项目修改声明：

```text
Copyright (c) 2025 m0n0x41d (Ivan Zakutnii) — original work
Copyright (c) 2026 yudong22 (孙东) — modifications and this distribution
```
