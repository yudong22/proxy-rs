# proxy-rs v3.13.3 发布说明：移除豆包 provider

> 版本：**3.13.3**（上一版 3.13.2）
>
> 这一版把豆包（Doubao Work）整条 provider 链路从网关里摘掉。网关现在的上游身份只有
> WorkBuddy / CodeBuddy 与 Antigravity 两类。

## 为什么删

豆包桥不是 OpenAI 兼容协议：它把浏览器会话（`msToken` + cookies）当作登录态，用自家
SSE 协议对话，模型 id 还要挂一个 `doubao/` 前缀让网关分流。这让「身份池」这一层多出
一个语义完全不同的第三种身份，而它带来的实际收益一直有限——v3.13.0 起 DSH / Codex 的
一键写入就已经不再下发豆包模型（写进去的 id 客户端也打不通）。与其继续为它维护一条并行的
转发分支，不如收敛回两类身份。

## 移除范围

**后端**

- 删除整条模块：`channels/doubao.rs`（Chromium LevelDB 登录态扫描）、`doubao_chat.rs`
  （SSE 聊天桥）、`doubao_credential.rs`、`doubao_login.rs`（扫码登录）。
- 删除 `ModelsFlavor::Doubao`、`doubao-work` 内置 preset、`forward.rs` 的豆包转发分支
  （含 `doubao/` 模型前缀路由）、`auth_headers.rs` 的 `doubao_auth_headers`。
- `ChannelId` 只剩 `workbuddy`；`channels::store` 只剩导入预览门，`channel-credentials.json`
  这个存储不再读写。
- RPC 下线：`channels_qr_start` / `channels_qr_poll` / `channels_qr_cancel` /
  `channels_account_checkin`；`AdminState.doubao_qr` 字段删除。
- 账号池导出/导入（`pool_transfer`）不再携带 `doubao_credentials`；旧导出文件仍可导入，
  未知字段被忽略，不会报错。
- 打卡逻辑收敛回 WorkBuddy 单一路径：`scheduler/daily_checkin.rs` 与 `wb_checkin_all`
  直接调用 `batch_claim_daily_checkin_forced`，跨 provider 的 `channels/batch.rs` 删除。

**前端**

- 删除「📱 豆包扫码登录」按钮与扫码弹窗 `channels/qr-login.js`。
- 身份池里的豆包账号行、豆包渠道提示、`--identity-doubao*` 配色与 `.wb-type-doubao`
  样式一并移除。

**依赖**

- 移除 `snap`（LevelDB 的 Snappy 解码）与 `pbkdf2` / `hmac` / `sha1` / `aes` / `cbc`
  （只服务豆包的 Chromium cookie 解密）。
- `reqwest` 去掉 `cookies` feature。

## 升级须知

- 已有的 `channel-credentials.json` 不会被自动删除，但也**不再被读取**。想彻底清理可以直接
  删掉该文件（含其中的登录态）。
- 旧版导出的账号池文件可以正常导入：其中的 `doubao_credentials` 字段会被忽略。
- 已配置豆包模型的客户端会失去这些模型 id，需要改用 WorkBuddy 或 `antigravity/` 前缀的模型。

## 验证

- `cargo build --all-targets` 通过（`src-tauri` 一并 `cargo check` 通过）。
- `cargo test` 全绿：817 单测 + 各集成测试，0 失败。
- `npm run build:ui` / `check:ui`（62 模块、22 样式表全链接）/ `smoke` 全部通过。
- `src/`、`tests/`、`ui/`、`src-tauri/` 内已无豆包相关符号残留。
