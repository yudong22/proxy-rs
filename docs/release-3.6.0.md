# proxy-rs v3.6.0 发布说明：网关能出图了

> 版本：**3.6.0**（上一版 3.5.7）

## 这一版解决什么

在此之前，proxy-rs 只会说 token 的语言：聊天、推理、工具调用。用图要另开一个客户端，另配一套凭据，额度也是另一本账。这一版把**文生图**接进同一张路由表、同一个账号池、同一份统计，并顺手清掉了一个早已名不副实的虚拟模型。

## 新增：`POST /v1/images/generations`

OpenAI 兼容的文生图接口，上游是 WorkBuddy 的 `{origin}/v2/images/generations`。

**为什么是独立端点而不是又一个聊天模型**：图不是 token，塞不进 chat 的形状。这是唯一一条不走翻译管线、直接转发到厂商专用路由的能力。

**身份与账号池完全复用聊天路径**——不是复制一份，是调用同一个 `apply_upstream_auth`：

- 登录态凭据走 `Authorization: Bearer <accessToken>` + 会话指纹头组；静态密钥走 `Bearer` + `X-API-Key`。这两种身份在网线上不一样，搞错就是 `401 {"message":"not_found"}`。
- 走 `CredentialPool::pick`，并复用 429/配额冷却。图烧的是同一本账，图请求 429 了不能继续锤一个已耗尽的账号。

**模型并进现有路由**，这是让功能好用的关键决定：

- `/v1/models` 里图和聊天是同一份目录，`model_map` 对两者一视同仁。映射写一次，聊天和图都生效。
- 可用 `IMAGE_MODELS="pic;my-cover"` 声明自定义图模型名，`IMAGE_API_ENDPOINT` 指定别的上游。
- 想换模型时，客户端从同一份列表里挑，端点决定这次是对话还是出图。

**实测**（1024×1024，真实凭据）：

| 项目 | 数值 |
|---|---|
| 单张耗时 | 约 9–17 s |
| 单张成本 | 6.8 credits |
| 返回 | COS 图片 URL（非 base64），URL 会过期 |

**一个必须写下来的坑**：厂商目录里 `hunyuan-image-v3.0` 带着 `text-to-image` 标签，但上游没有为它注册路由，调用必得 `14401 route config not found`。真正能用的是 `hunyuan-image-alpha`。所以模型选择不是「取目录里第一个」，而是有一份 route-less 黑名单，并在广告模型时按解析后的真实目标过滤——**广告一个必然失败的模型，比不广告更糟**。

## 新增：图片请求进统计

出图会花钱，所以它必须出现在请求日志和用量统计里，和聊天同表。成功、上游失败、验证拒绝三种结果都落一行。

token 列刻意保持 0：厂商回的 `input_tokens`/`output_tokens` 是图像生成内部计数，混进聊天 token 汇总会污染所有 `SUM()` 口径。成本由响应体 `credits` 和日志行体现。

## 移除：虚拟 `free` 模型

`free` 曾经是个假模型名，网关按本地时钟把它在 `hy3`（日）/`hy4-preview`（夜）之间改写，还带一条夜间耗尽后降级到日间节点的重试分支。这套机制的价值已不成立，代价却一直在收：模型列表里多一个点不进去的名字、`model_map` 对它失效、失败请求还要按虚拟名归类计费。

已整体删除：`FREE_MODEL_NAME`、`resolve_free_model`、日/夜节点访问器、夜间窗口判定、`forward.rs` 的整段降级重试、`request.rs` 的虚拟名计费分支，以及向三处模型目录注入 `free` 的代码。相关测试一并移除并改写。

现在 `model: "free"` 就是一个普通模型名，原样透传给上游，由上游回答「当前模型不可用」。

## 修复：设置页「测试连接」显示 `undefined`

两个叠加的 bug：

1. 后端 `test_upstream` 返回 `{ok, status, url, latency_ms}`，前端却读 `res.detail`。成功时有 `||` 兜底看不出来；失败时 `res` 存在而 `detail` 为 `undefined`，于是界面只剩「测试异常: undefined」。现在后端补上 `detail`（失败时带上游响应体），前端也加了兜底，不再渲染字面量。
2. 更隐蔽的一个：上游**只支持流式**，非流式直接 `11101 Non-stream chat request is currently not supported`。而探针发的正是非流式请求——**对完全健康的上游也永远失败**。网关自己因为同一原因强制流式（`force_stream`），探针却没跟上。加上 `stream: true` 后实测返回 200。

## 修复：模块图重新无环

`tests/admin_api.rs` 的 `the_module_graph_has_no_new_cycles` 曾失败：新增的 `images` 依赖 `proxy`（共享鉴权头），`proxy` 又依赖 `images`（模型目录）。

解法是把纯过滤规则 `advertised_image_models` 下沉到 `config` —— 一个双方都可见的叶子层。现在只剩 `images → proxy` 单向依赖。

## 测试

- 全量 **725** 个库内单测 + 61 个 admin 集成测试 + 其余集成套件全部通过。
- 新增 `tests/images_api.rs`：路由注册、请求校验、身份缺失、**以及「图请求必须留下统计行」的回归测试**——它专门断言失败路径也有一行，因为「只记成功」正是让日志静默失真的写法。

## 升级注意

- 版本号 3.6.0，需重新构建并**重启桌面应用**，旧进程没有这条路由。
- 出图依赖 WorkBuddy 登录态或 `UPSTREAM_API_KEY`，二者都缺时报 `401` 并说明原因。
- 图返回的是临时 COS URL，要留就得下载。
