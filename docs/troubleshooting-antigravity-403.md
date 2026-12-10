# Antigravity 403 "Verify your account to continue" 排查

## 现象

客户端（DSH / Claude Code 等）报 **"密钥无效 / invalid API key"**，但网关日志里是：

```
[WARN] Antigravity 上游限流，1500ms 后重试同一账号 id=ag-…
       (Antigravity 上游 403 PERMISSION_DENIED: Verify your account to continue.)
```

## 这不是密钥问题

三层都不是：

| 层 | 状态 |
| --- | --- |
| 客户端 → 网关 的 API Key | 正常（`prs_…` 已通过鉴权，请求到达了上游） |
| 网关 → Google 的 OAuth token | 正常（能刷新、能被接受） |
| Google **账号** | **需要人工验证** |

之所以看起来像密钥失效，是因为上游回的是 **403**，而 403 在多数客户端里被判读成
"认证失败"，不看 message。

## 判定：账号级，不是模型级

同一个 token：

```
POST /v1internal:fetchAvailableModels  -> 200   （模型清单照常返回）
POST /v1internal:retrieveUserQuota     -> 403   VALIDATION_REQUIRED
POST /v1internal:generateContent       -> 403   VALIDATION_REQUIRED
```

只读的模型目录放行、生成与额度拒绝，是账号验证的典型形状。

## 解决

上游 403 的 `details[]` 里带有一条 `validation_url`，就是验证入口
（v3.13.2 起网关会把它原样透出）：

```json
{"error":{"status":"ACCOUNT_VERIFICATION_REQUIRED",
          "message":"Antigravity 账号需要人工验证：请在浏览器打开 <URL> …",
          "validation_url":"https://accounts.google.com/v3/signin/continue?plt=…"}}
```

1. 在**已登录该 Google 账号的浏览器**里打开这条 URL，按提示完成验证；
2. 回到客户端重试，无需重新登录网关、无需换 Key、无需重启。

若浏览器里也提示需要验证，通常是账号触发了 Google 的风控（新设备、异常地区、
批量请求等）。这类验证只能人工完成——网关、客户端都绕不过去，也不该尝试绕过。

## 修复前的行为（已改）

- 403 被归到 `is_auth()`，于是网关**先刷新 token 再重试**：刷新必然成功，
  重试必然同样 403，白跑两轮。
- `validation_url` 在解析时被丢弃，客户端只看到 "Verify your account"，
  不知道去哪里验证。
- 错误信息里没有区分"密钥无效"和"账号待验证"，导致误判。

v3.13.2 起：

- `AgError` 新增 `validation_url`，从 `details[].metadata.validation_url` 提取；
- `needs_account_verification()` 单独识别 `VALIDATION_REQUIRED`，
  **不再触发 token 刷新，也不再重试**（终态，重试无意义）；
- 返回 `ACCOUNT_VERIFICATION_REQUIRED` + 可点击 URL + 中文说明，
  明确写出"不是 API Key 失效，也无需重新登录本网关"。

---

# 附：为什么网关只该给 2 个模型

`fetchAvailableModels` 返回 **14 个**模型，但那不是"候选聊天模型"，而是**整个 IDE 的器材清单**。
响应里的分类字段说明了每个模型的真实用途：

| 分类字段 | 模型 | 用途 |
| --- | --- | --- |
| `agentModelSorts` | `claude-opus/sonnet-5-5-disabled` | 客户端 agent 面板；`disabled: true`，免费号不可用 |
| `commandModelIds` | `gemini-3-flash` | 命令补全 |
| `imageGenerationModelIds` | `gemini-3.1-flash-image`、`gemini-nano-banana-3` | **生图**，不是聊天 |
| `mqueryModelIds` / `webSearchModelIds` / `commitMessageModelIds` | `gemini-3.5-flash-lite` | IDE 内部助手 |
| `tieredModelIds` | `gemini-3.8-flash-tiered` | 档位自动路由，客户端从不按名字显示 |
| 不在任何列表 | `tab_flash_lite_preview`、`tab_jump_flash_lite_preview` | 编辑器 Tab 补全，16K |

另外 `gemini-2.5-flash*` 三个的 `displayName` 全都是 `"Gemini 3.5 Flash Lite"`——
它们是同一档的旧 id 别名，和 `gemini-3.5-flash-lite` 重复。

## 官方客户端为什么只显示一个 Gemini 4

客户端的模型选择器由 `agentModelSorts` 驱动，而这一档里只列了两个（不可用的）付费 Claude 模型，
所以界面上它就是"只有 Gemini 4 一档"。客户端**不会**把 Tab 补全模型或生图模型列进聊天选择器。

## 网关的处理

`is_chat_model()` 把这些用途较窄的 id 全部排除，`STATIC_MODELS` 也同步收缩到 2 个：

```
上游 14 个  ->  网关对外 2 个: ["gemini-3-flash", "gemini-4-hydrogen-sonar"]
```

`gemini-4-hydrogen-sonar` 对应客户端那一个 Gemini 4（客户端内部档位名是
`gemini-4-hydrogen-low/medium/high`，`sonar` 是网关清单里的同一模型变体）；
`gemini-3-flash` 作为轻量备用保留。

> 若将来上游新增模型，`is_chat_model` 的白/黑名单需要同步——它的文档里逐 id 写了
> 判定依据，新增一个"不是聊天"的模型时照表加一行即可。
