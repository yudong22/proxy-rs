//! Cross-provider pool automation for Doubao accounts.
//!
//! Everything Doubao-specific that touches the *pool* lives here — quota read,
//! login probe, daily 「从容开工」 check-in — plus [`batch_checkin_all`], the one
//! entry point the manual button and the scheduled loop both call. It sits under
//! `channels` (not `admin`) so the scheduler can use it without forming an
//! `admin`→`api`→`scheduler`→`admin` cycle.

use crate::channels::DoubaoCredential;
use serde_json::{json, Value};

/// Result of refreshing every Doubao account.
pub struct DoubaoRefresh {
    pub total: usize,
    pub ok: usize,
}

/// One short live chat through a specific Doubao credential; returns its reply
/// text on success. Used as Doubao's "refresh/test" probe.
pub async fn probe_doubao_cred(cred: &DoubaoCredential) -> anyhow::Result<String> {
    let req = crate::models::openai::OpenAIRequest {
        model: String::new(),
        messages: vec![crate::models::openai::Message {
            role: "user".into(),
            content: Some(crate::models::openai::MessageContent::Text("ping".into())),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }],
        max_tokens: Some(8),
        max_completion_tokens: None,
        temperature: None,
        top_p: None,
        stop: None,
        stream: None,
        stream_options: None,
        tools: None,
        tool_choice: None,
        extra: Default::default(),
    };
    let resp = crate::channels::doubao_chat::chat(&reqwest::Client::new(), cred, &req, None)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    Ok(resp
        .choices
        .first()
        .and_then(|c| c.message.content.clone())
        .unwrap_or_default())
}

/// Read this account's Doubao "额度" (quota): remaining and total in the
/// current window, from `commerce/sale/subscription/quota/summary/`.
pub async fn doubao_quota(cred: &DoubaoCredential) -> anyhow::Result<(f64, f64)> {
    let v = crate::channels::doubao_chat::alice_post(
        cred,
        "/alice/commerce/sale/subscription/quota/summary/",
        json!({}),
    )
    .await
    .map_err(|e| anyhow::anyhow!(e))?;
    let data = v.get("data").cloned().unwrap_or(Value::Null);
    // Amounts come back as strings and may carry thousands separators
    // (`"2,342"`) — strip commas/spaces before parsing, or every account whose
    // balance reaches four digits would silently fail to refresh.
    let num = |x: &Value| -> Option<f64> {
        if let Some(n) = x.as_f64() {
            return Some(n);
        }
        x.as_str().and_then(|s| {
            let cleaned: String = s.chars().filter(|c| c.is_ascii_digit() || *c == '.' || *c == '-').collect();
            cleaned.parse().ok()
        })
    };
    let remaining = data.get("quota_remaining_amount").and_then(&num);
    // Total = sum of every balance-usage window's total_amount (granted quota).
    let total = data
        .get("quota_blance_usage")
        .and_then(|a| a.as_array())
        .map(|rows| rows.iter().filter_map(|r| r.get("total_amount").and_then(&num)).sum::<f64>())
        .filter(|t| *t > 0.0);
    match (remaining, total) {
        (Some(r), t) => Ok((r, t.unwrap_or(r))),
        _ => anyhow::bail!("未读取到额度"),
    }
}

/// Probe every enabled Doubao account: refresh its 额度 and validate the login
/// (a live chat probe updates last_error). Doubao's "刷新积分/额度".
pub async fn refresh_doubao_accounts() -> DoubaoRefresh {
    let mut items = crate::channels::load_doubao_credentials();
    let mut total = 0usize;
    let mut ok = 0usize;
    let mut changed = false;
    for cred in items.iter_mut() {
        if !cred.enabled {
            continue;
        }
        total += 1;
        match probe_doubao_cred(cred).await {
            Ok(_) => {
                ok += 1;
                if !cred.last_error.is_empty() {
                    cred.last_error.clear();
                    changed = true;
                }
            }
            Err(e) => {
                let msg = e.to_string();
                if cred.last_error != msg {
                    cred.last_error = msg;
                    changed = true;
                }
            }
        }
        // Quota is independent of the chat probe: read it even if chat failed.
        if let Ok((remaining, total_q)) = doubao_quota(cred).await {
            cred.quota_remaining = Some(remaining);
            cred.quota_total = Some(total_q);
            changed = true;
        }
    }
    if changed {
        let _ = crate::channels::save_doubao_credentials(&items);
    }
    DoubaoRefresh { total, ok }
}

/// Pick the daily sign-in task out of a campaign `detail` payload. Matches on
/// `task_kind` (newer shape) or `campaign_code` (older), both `"daily_signin"`.
pub fn daily_signin_task(detail: &Value) -> Option<&Value> {
    detail
        .pointer("/data/tasks")
        .and_then(|t| t.as_array())
        .and_then(|a| {
            a.iter().find(|t| {
                t.get("task_kind").and_then(|v| v.as_str()) == Some("daily_signin")
                    || t.get("campaign_code").and_then(|v| v.as_str()) == Some("daily_signin")
            })
        })
}

/// Run one account's daily 「从容开工」 sign-in.
///
/// Reads the campaign detail to find the `daily_signin` task; if today is
/// already checked in returns `already`; otherwise POSTs the landing check-in.
pub async fn doubao_checkin(id: &str) -> anyhow::Result<Value> {
    let Some(mut cred) = crate::channels::find_doubao(id) else {
        anyhow::bail!("豆包账号不存在: {id}");
    };
    let launch = crate::channels::doubao_chat::alice_post(&cred, "/alice/user/launch", json!({}))
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    let group = launch
        .pointer("/data/ug_campaign_info/campaign_group_code")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if group.is_empty() {
        return Ok(json!({ "status": "inactive", "message": "此账号当前没有每日签到活动" }));
    }
    let detail = crate::channels::doubao_chat::alice_post(
        &cred,
        "/alice/ug/campaign/v3/detail/",
        json!({ "campaign_group_code": group }),
    )
    .await
    .map_err(|e| anyhow::anyhow!(e))?;
    let Some(task) = daily_signin_task(&detail) else {
        return Ok(json!({ "status": "inactive", "message": "未找到每日签到任务" }));
    };
    let checked = task
        .pointer("/daily_checkin/checked_in_today")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if checked {
        let date = task
            .pointer("/daily_checkin/last_checkin_date")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !date.is_empty() {
            cred.last_checkin_date = date.to_string();
            let mut all = crate::channels::load_doubao_credentials();
            if let Some(slot) = all.iter_mut().find(|c| c.id == id) {
                slot.last_checkin_date = date.to_string();
                let _ = crate::channels::save_doubao_credentials(&all);
            }
        }
        return Ok(json!({ "status": "already", "message": "今日已签到" }));
    }
    let resp = crate::channels::doubao_chat::alice_post(
        &cred,
        "/alice/ug/campaign/landing/checkin",
        json!({ "scene": group, "biz_params": {} }),
    )
    .await;
    let resp = match resp {
        Ok(v) => v,
        // 710010702 = the landing check-in requires the official client's
        // activity-page SDK parameters; it cannot be submitted over plain HTTP.
        // This is not our error — surface it as a clear manual step, not a
        // "元数据错误", so the pool summary does not count it as a hard failure.
        Err(e) if e.contains("710010702") => {
            return Ok(json!({
                "status": "manual_required",
                "message": "需在豆包客户端活动页完成签到（服务端要求官方 SDK 参数）",
            }));
        }
        Err(e) => return Err(anyhow::anyhow!(e)),
    };
    let got = resp
        .pointer("/data/checked_in")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if let Ok((remaining, total_q)) = doubao_quota(&cred).await {
        let mut all = crate::channels::load_doubao_credentials();
        if let Some(slot) = all.iter_mut().find(|c| c.id == id) {
            slot.quota_remaining = Some(remaining);
            slot.quota_total = Some(total_q);
            let _ = crate::channels::save_doubao_credentials(&all);
        }
    }
    Ok(json!({
        "status": if got { "success" } else { "unconfirmed" },
        "message": if got { "签到成功" } else { "已提交，结果待确认" },
    }))
}

/// One Doubao account's check-in outcome.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DoubaoCheckinRow {
    pub id: String,
    pub label: String,
    /// `success` / `already_checked_in` / `skipped` (no campaign) / `failed`.
    pub status: String,
    pub message: String,
}

/// A combined check-in summary across every provider.
#[derive(Debug, Default, serde::Serialize)]
pub struct BatchSummary {
    pub total: usize,
    pub success: usize,
    pub already: usize,
    pub failed: usize,
    /// Per-Doubao-account rows, so a caller renders them without re-running.
    pub doubao_details: Vec<DoubaoCheckinRow>,
    /// WorkBuddy detail rows, carried through so the report modal lists them.
    #[serde(skip)]
    pub wb_details: Vec<crate::workbuddy_auth::CheckinResult>,
    /// Human one-liner for logs / the scheduler snapshot.
    pub summary: String,
}

/// Run the daily check-in for **every** enabled auto-login account, by provider.
pub async fn batch_checkin_all(client: &reqwest::Client) -> BatchSummary {
    let mut out = BatchSummary::default();

    // WorkBuddy: the existing batch claimer already provides per-account detail.
    let wb = crate::workbuddy_auth::batch_claim_daily_checkin_forced(client).await;
    out.total += wb.total;
    out.success += wb.success;
    out.already += wb.already_checked_in;
    out.failed += wb.failed;
    out.wb_details = wb.details;

    // Doubao: one daily sign-in per enabled account.
    let doubao: Vec<DoubaoCredential> = crate::channels::load_doubao_credentials()
        .into_iter()
        .filter(|c| c.enabled)
        .collect();
    for cred in &doubao {
        out.total += 1;
        let (status, message) = match doubao_checkin(&cred.id).await {
            Ok(v) => {
                let s = v.get("status").and_then(|x| x.as_str()).unwrap_or("unknown");
                let m = v.get("message").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let mapped = match s {
                    "success" => {
                        out.success += 1;
                        "success"
                    }
                    "already" => {
                        out.already += 1;
                        "already_checked_in"
                    }
                    // "inactive" = no campaign on this account: not a failure.
                    _ => "skipped",
                };
                (mapped.to_string(), if m.is_empty() { s.to_string() } else { m })
            }
            Err(e) => {
                out.failed += 1;
                ("failed".to_string(), e.to_string())
            }
        };
        out.doubao_details.push(DoubaoCheckinRow {
            id: cred.id.clone(),
            label: cred.nickname.clone(),
            status,
            message,
        });
    }

    out.summary = format!(
        "定时打卡完成: 共 {} 个账号，成功 {} 个，已打卡 {} 个，失败 {} 个（含豆包 {} 个）",
        out.total,
        out.success,
        out.already,
        out.failed,
        doubao.len()
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_daily_signin_task() {
        let detail = json!({
            "data": { "tasks": [
                { "campaign_code": "other_task", "task_kind": "watch" },
                { "campaign_code": "daily_signin", "task_kind": "daily_signin",
                  "daily_checkin": { "checked_in_today": true, "last_checkin_date": "2026-12-01",
                                     "reward": { "reward_amount": 200, "reward_type": "quota_grant" } } }
            ]}
        });
        let t = daily_signin_task(&detail).expect("daily_signin task");
        assert_eq!(t.pointer("/daily_checkin/checked_in_today").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(t.pointer("/daily_checkin/reward/reward_amount").and_then(|v| v.as_i64()), Some(200));
    }

    #[test]
    fn no_daily_signin_task_is_none() {
        let detail = json!({ "data": { "tasks": [{ "task_kind": "watch" }] } });
        assert!(daily_signin_task(&detail).is_none());
    }

    #[test]
    fn quota_amounts_parse_with_thousands_separators() {
        let num = |x: &Value| -> Option<f64> {
            if let Some(n) = x.as_f64() { return Some(n); }
            x.as_str().and_then(|s| {
                let cleaned: String = s.chars().filter(|c| c.is_ascii_digit() || *c == '.' || *c == '-').collect();
                cleaned.parse().ok()
            })
        };
        assert_eq!(num(&json!("150")), Some(150.0));
        assert_eq!(num(&json!("2,342")), Some(2342.0));
        assert_eq!(num(&json!(200)), Some(200.0));
        assert_eq!(num(&json!("")), None);
    }
}
