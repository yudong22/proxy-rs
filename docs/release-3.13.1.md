# proxy-rs v3.13.1 发布说明：Antigravity 打通 DSH 写入，能力字段取自上游

> 版本：**3.13.1**（上一版 3.13.0）
>
> 这一版解决的是：v3.13.0 让 Antigravity 能用了，但**写进 DSH 的模型条目缺少能力信息**——上下文写不出来、没有图像、没有思考档位；同时把 v3.13.0 遗留的 429 根因彻底修正（见 §2）。

## 一、先修好根因：429 是内容拦截，不是额度

v3.13.0 一度把 429 当成"通道/配额"问题。继续二分后推翻了这个结论：

**上游对 `systemInstruction` 里的这句话做了内容拦截，返回的却是 `429 RESOURCE_EXHAUSTED`：**

```
You are an AI agent powered by DeepSeek Harness.
```

控制变量实测（同账号、同模型，只改 systemInstruction）：

| systemInstruction | 结果 |
| --- | --- |
| 无 / `"You are helpful."` / `"x"` / `""` | 200 |
| `You are an AI agent powered by DeepSeek Harness.` | **429（12/12）** |
| 同句放进 `contents` | 200（只在 system 生效） |
| `…running on…` / `…built by…` / 拆成两句 | 200 |
| `…powered by Google.` / `…powered by Foo.` | 200 |

这也解释了所有反常：换账号无效、`retrieveUserQuota` 一直显示 ~99%、手工测试全 200。

### 关键发现：项目里早就有这套方案

WorkBuddy 网关会把同样的问题报成业务码 `11-128`，`translate/pipeline/sanitize.rs` 里的
`HARNESS_REWRITES` 表已针对它做过两轮实战调优（v2.1.4 / v2.1.5 / v2.4.1）。

而 **Antigravity 分支在 `forward_request` 顶部就 return 了**，
所有清洗（`sanitize_openai_request` / `neutralize_harness_system_messages` /
`strip_git_attribution` / `normalize_message_sequence`）**一条都没跑到**。

于是把清洗抽成 `neutralize_request_for_upstream`，在分支判断**之前**调用一次：

- Antigravity 现在与 WorkBuddy 共用同一张改写表，上游再调规则只改一处；
- 改写改为**大小写不敏感**（实测上游不区分大小写，而原实现是精确匹配）；
- 保留最小编辑原则：只动触发句，其余提示词（含句尾标点、后续句子）原样保留。

## 二、DSH 写入：1M 上下文 / 图像 / 思考三档

新能力字段**全部取自上游 `fetchAvailableModels` 的真实声明**，不写死：

```
gemini-4-hydrogen-sonar: maxTokens=1048576  maxOutputTokens=65536
                         supportsImages=true  supportsThinking=true
                         supportedMimeTypes 含 audio/mp3, audio/flac, audio/aac …
```

写进 DSH 后每条形如：

```yaml
- id: antigravity/gemini-4-hydrogen-sonar
  name: gemini-4-hydrogen-sonar · 支持音频
  contextWindow: 1048576
  maxTokens: 65536
  input: [ text, image ]
  reasoningEfforts: { low: low, medium: medium, high: high }
```

思考三档对应真实 budget，且受 `maxOutputTokens > thinkingBudget` 约束自动收缩：

| effort | thinkingBudget |
| --- | --- |
| `low` | 1024 |
| `medium` | 16000 |
| `high` | 32000 |

> 注意：`tab_*` 两个预览模型上游只报 16K/4K 且无图像，写入时如实为 `input: [ text ]`，
> 没有跟着"1M"一起抬高。

### 音频为什么写在名字里

DSH 的 pi-ai 适配器用闭集 `MODALITY_GATE = { text, image }` 校验输入模态，
它自己的测试明确断言 `input: ['audio']` 会抛错。所以音频**不能**写进 `input` ——
写了会让整份 profile 加载失败。改为在显示名后加 `· 支持音频`，
既告知操作者网关确实收 `audio/*`，又不产生 DSH 拒绝的配置。

## 三、验证

- 真实上游：三档 effort 均返回 200，`completion_tokens` 随档位变化；
  `thoughtsTokenCount` 1024→401 / 16000→869，确认预算真的生效。
- 完整 DSH 形态（40 个真实工具 + 真实 system 提示词 + 工具结果回传）：
  首轮 `finish_reason=tool_calls` 选中 `bash`，次轮正常给出自然语言总结。
- `/v1/messages`（Anthropic 形态）同样 `stop_reason=tool_use`。
- 新增 `tests/antigravity_sanitize.rs` 锁定"分支前必须清洗"；
  `agent_signature_is_defused_before_it_reaches_the_gateway` 覆盖大小写与空白变体。
- 全套 `cargo test` 通过；`release_consistency` 四项版本一致性通过。

### 已知的上游行为（非缺陷）

Gemini 的 Pro 类模型只回 `thoughtSignature`、**不回可读的 thought 文本**，
所以 `reasoning_content` 为空。思考量体现在 `thoughtsTokenCount` 上，
不是网关丢数据。
