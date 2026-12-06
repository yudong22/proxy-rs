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
