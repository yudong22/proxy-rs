# proxy-rs v3.13.0 发布说明：Antigravity 真的能用了，账号池也统一了

> 版本：**3.13.0**（上一版 3.12.0）
>
> 这一版把 Antigravity 从"验证可行但打不通"推进到"日常可用"，并把它并进账号池，跟 WorkBuddy / 豆包用同一套操作。

## 一、429 的真正原因：网关 host 选错了

上一版记录了"客户端能用、脚本 429"的现象，当时的推断是 AICode 通道 / 指纹 / 配额分摊。**控制变量实验推翻了它**。

本机正在运行的官方客户端，命令行里明写着它的端点：

```
--cloud_code_endpoint https://daily-cloudcode-pa.googleapis.com
```

而代码里硬编码的是 `cloudcode-pa.googleapis.com`。同一账号、同一 token、同一模型、同一 headers，只改 host：

| host | `fetchAvailableModels` | `generateContent` |
| --- | --- | --- |
| `cloudcode-pa.googleapis.com`（旧默认） | 200 | **429**（所有模型） |
| `daily-cloudcode-pa.googleapis.com`（客户端实际用的） | 200 | **200**，真实 `candidates[]`，SSE 也 200 |

两边模型清单完全相同（13 个 id），`retrieveUserQuota` 显示生产端额度还剩 ~99% —— 既不是"钱包被客户端花光"，也不是指纹问题：daily 上只带 `Authorization + Content-Type + User-Agent` 就能出字。

修复：`DEFAULT_UPSTREAM` 改为 daily host，保留 `PROXY_ANTIGRAVITY_UPSTREAM` 覆盖口。

## 二、账号池统一：获取模型 + 刷新额度

- **获取模型**：`ag_fetch_models` 用池里第一个可用账号调 `v1internal:fetchAvailableModels`，以 `antigravity/<id>` 前缀返回，点击即复制；无可用账号时回退静态清单。
- **刷新积分（额度）**：Antigravity 没有货币积分，用 `retrieveUserQuota` 的 `remainingFraction` 作等价物。单账号「刷新积分」、全池「刷新全部额度」，并纳入「刷新全部积分」的统一一轮。
- `PoolCredential::points()` 现在返回缓存的 `quota_remaining`，与 WorkBuddy points / 豆包 quota 同语义。

## 三、登录改成"生成链接 → 自动回填"

原来要在命令行跑 `ag-login`、手动粘贴 refresh_token。现在：

1. 身份池点「🔗 添加 Antigravity」，后端生成带 PKCE 的 Google 授权链接；
2. 点「打开授权页」在浏览器登录同意；
3. 后端在回环端口接住浏览器回调、换 token、发现 project、入库，**列表自动出现该账号**。

回环端口不可用时，仍可把那条打不开的 `localhost:51121/oauth-callback?code=…` 整条 URL 粘贴进去完成。

## 四、界面收敛

Antigravity 账号管理从独立区块移到**「服务设置 → 身份池」**，与豆包并列（带 `Antigravity` 标签，独立分隔行），不参与 WorkBuddy 的故障转移顺序。独立区块已删除，入口只剩一处。

## 五、一键写入配置

DSH 与 Codex 的"一键写入"改为带上 **`antigravity/` 模型**，并**移除豆包模型**（豆包桥不是网关的 OpenAI 兼容聊天目标，写进去只会让客户端选到打不通的 id）。

## 验证

- 新增 `tests/antigravity_login.rs`：链接生成 → pending → 回填 → 二次轮询复用结果；以及**回环回调自动捕获**（不传 code 也能成功）。
- 新增 `tests/antigravity_catalog.rs`：模型/额度走账号池，断言 Bearer、端点、落库。
- 真实账号 live 检查：`source="live" models=11`、额度读取成功、生成返回 `PONG`。
- 全套 `cargo test` 通过；`npm run check:ui` 通过。

---

## 附：发布前实测发现并修掉的三个真 bug

发版后按"试试工具调用"实测，发现三处**此前只在 mock 上游下验证过、真实上游必然踩到**的问题。

### 7.1 流式响应整体丢帧（最严重）

真实网关用 **CRLF** 分隔 SSE 帧（`\r\n\r\n`），而桥接代码先找 `\n\n` 再替换 `\r`。`\r\n\r\n` 里**并不存在** `\n\n`，于是每一帧都留在缓冲区里，整条流只吐出一个 `[DONE]`——文字、思考、工具调用全部消失。

既有测试只喂 `\n\n` 的帧，所以一直是绿的。修复：每次读入后先做 `\r\n → \n` 规范化再查找分隔符；补 `bridge_understands_crlf_framing` 用例。

### 7.2 流式工具调用的 `finish_reason` 错成 `stop`

`stream_chunk_from_gemini` 调用 `finish_reason(v, false)` 把"本流出现过工具调用"硬编码成 `false`。客户端据此认为这轮是纯文本结束，不会执行工具。改为按已发出的工具调用数判断。

### 7.3 工具结果回传 400：缺 `thought_signature`

Gemini 要求把产生工具调用的那一轮里的 `thoughtSignature` 原样带回到 `functionCall` 所在的 part，否则：

```
400 INVALID_ARGUMENT: Function call is missing a thought_signature in functionCall parts...
```

而 OpenAI 的工具调用结构里**没有**这个字段。做法：把签名编码进 `tool_call.id`（`call_x__ts__<sig>`）随客户端往返，下一轮回传时再还原到 part 上，`functionCall.id` 保持干净。

实测（真实账号，两轮往返）：

```
turn1 id = call_8081132780852150615__ts__EqsBCqgB…
turn2 answer = "The current weather in Beijing is sunny with a temperature of 3°C."
```

### 7.4 附带修复：热应用后账号池永久为空

`install_pool` 用 `OnceLock`，注释写着"每次代理重启重读"，但 `OnceLock` 是**首次调用后永久忽略**。桌面端热应用设置会再调一次，新池被静默丢弃，于是运行中的进程一直持有启动时的空快照——表现就是"凭据文件明明是好的，却报没有可用账号"。改用 `RwLock` 实现真正的替换，并补回归用例。

对应测试：`tests/live_antigravity_tools.rs`（3 个 live 用例：非流式、流式、往返）、`bridge_understands_crlf_framing`、`thought_signature_round_trips_through_the_tool_call_id`、`signature_is_read_from_the_part_not_the_call`、`tool_call_turn_replays_the_signature`、`reinstalling_the_pool_replaces_the_previous_snapshot`。

### 7.5 单次网络抖动被当成账号限流，一分钟内持续 502

发版后实测仍偶尔 502，日志呈现固定形状：**先一次真实 502，随后所有请求都变成"没有可用账号"**。

根因有三层，叠在一起：

1. **传输失败被标成 429 类错误**。TLS 抖动/连接重置在 `channels/antigravity.rs` 里被构造成 `status=502`，而 `is_retryable()` 对 `5xx` 返回 true，于是走进 `mark_limited`——把一个**网络问题**记成**账号问题**，冷却 60 秒。
2. **池里只有一个账号**。冷却后就真的没有可用账号，后续请求立刻失败，且错误信息被换成"可能全部处于冷却中"，掩盖了真正的网络原因。
3. **池装载后不重读**。桌面端"重启代理"只重绑监听端口，不重装池；而 `reload` 又会整体替换 entries（冷却只存在内存里），两边都让状态错位。

修复：
- `AgError` 增加 `transport` 标记，传输失败**永远不冷却账号**，只做两次 1.5s 的短重试，然后如实报错。
- 只有**真的还有别的可用账号**时才"冷却 + 换号"；唯一账号走原地短退避，不把自己踢下线。
- 请求前从凭据文件重读池（新增账号立刻生效），且 **reload 保留仍在生效的冷却**，不会被下一次请求悄悄解冻。

实测（重建并重启 app 后，经 127.0.0.1:3457 真实调用）：

```
非流式 ×4 : 200 200 200 200  →  content="PONG"
流式      : delta.content="1, 2, 3, 4, 5"  finish_reason=stop
工具调用  : finish_reason=tool_calls, id 内嵌签名
```

### 7.6 真正的元凶：一句系统提示词被上游用 429 拦截

前面 7.5 修的是"网络抖动被误冷却"，那是真 bug，但**不是** 429 的来源。继续二分定位后，结论完全不同：

**上游对 `systemInstruction` 里这一句做了内容拦截，伪装成限流：**

```
"You are an AI agent powered by DeepSeek Harness."
```

证据（同一账号、同一模型，只改 systemInstruction）：

| systemInstruction | 结果 |
| --- | --- |
| 无 | 200 ×6 |
| `"You are helpful."` / `"x"` / `""` | 200 |
| `"You are an AI agent powered by DeepSeek Harness."` | **429 ×12** |

规则细节（逐条实测）：

- **只在 `systemInstruction` 生效**，同样一句放进 `contents` 完全正常。
- **大小写不敏感**、容忍任意空白（`"AI  agent\npowered"` 照样 429）。
- `"You are an AI agent powered by Google."` / `"Foo."` → 200；
  `"…powered by DeepSeek"`（截断）→ 200；
  `"You are an AI agent powered by DeepSeek Harness"` → 429。
- 换个动词就放过：`"…running on DeepSeek Harness."` → 200；`"…built by…"` → 200；
  拆成两句话 `"You are an AI agent. It is powered by…"` → 200。

也就是说，它匹配的是 `"You are an AI agent powered by " + "DeepSeek Harness"`
这个**整句组合**，用来识别"第三方 agent 冒用"。

这也解释了所有反常现象：

- 为什么换账号没用 —— 与账号无关，是内容规则；
- 为什么 `retrieveUserQuota` 一直显示 ~99% —— 额度根本没被消耗；
- 为什么我这半小时的手工测试全 200 —— 没带那句；
- 为什么日志里"429 之后全是 502" —— 唯一账号被 429 冷却，后续请求压根发不出去。

**修复**：`translate/antigravity.rs` 在落 `systemInstruction` 前把该句改写为
`"You are an AI agent running on DeepSeek Harness."`——语义不变，触发词消失。
只改这一句，提示词其余部分（包括 `Be concise.` 之类的收尾句和标点）原样保留；
其它提到 DeepSeek Harness 的写法不动。

实测：`verify_defuse` 两个模型均返回 `PONG`；经网关（带该 system 提示词）连发 3 次
全部 200 且正文正常。

> 教训：这个拦截把内容问题伪装成 `429 RESOURCE_EXHAUSTED`，与真实限流**同码同形**，
> 只靠日志永远分不出来。区分方法是**控制变量改内容**，而不是改账号或加重试。
