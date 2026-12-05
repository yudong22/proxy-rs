//! Antigravity account management over REST (`/admin/api/antigravity/*`).
//!
//! The console reaches these through the RPC bridge (`ag_*`); the REST form is
//! for scripts. Both share [`crate::admin::ops_antigravity`].

use super::*;

pub(crate) async fn antigravity_accounts(
    Extension(_state): Extension<Arc<AdminState>>,
) -> Json<Value> {
    Json(admin::antigravity_accounts_json())
}

#[derive(Deserialize)]
pub(crate) struct AddBody {
    /// `{kind:"refresh_token"|"auth_code", ...}`.
    input: Value,
    #[serde(default)]
    label: String,
}

pub(crate) async fn antigravity_account_add(
    Extension(state): Extension<Arc<AdminState>>,
    Json(body): Json<AddBody>,
) -> Result<Json<Value>, ApiError> {
    let out = admin::add_antigravity_account(&state.client, &body.input, &body.label).await?;
    if let Some(pool) = crate::antigravity::pool() {
        pool.reload_from_store().await;
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
pub(crate) struct ToggleBody {
    enabled: bool,
}

pub(crate) async fn antigravity_account_patch(
    Extension(_state): Extension<Arc<AdminState>>,
    Path(id): Path<String>,
    Json(body): Json<ToggleBody>,
) -> Result<Json<Value>, ApiError> {
    let out = admin::set_antigravity_enabled(&id, body.enabled)?;
    if let Some(pool) = crate::antigravity::pool() {
        pool.reload_from_store().await;
    }
    Ok(Json(out))
}

pub(crate) async fn antigravity_account_delete(
    Extension(_state): Extension<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let out = admin::delete_antigravity_account(&id)?;
    if let Some(pool) = crate::antigravity::pool() {
        pool.reload_from_store().await;
    }
    Ok(Json(out))
}

pub(crate) async fn antigravity_account_refresh(
    Extension(state): Extension<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let out = admin::refresh_antigravity_account(&state.client, &id).await?;
    if let Some(pool) = crate::antigravity::pool() {
        pool.reload_from_store().await;
    }
    Ok(Json(out))
}
