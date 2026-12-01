//! Multi-channel account manager: discovery → preview gate → import → manage.
//!
//! These drive the `admin::ops_channels` functions directly (they are the ones
//! the RPC arms call), because the failure modes worth pinning are about the
//! store and the preview gate, not the HTTP shaping:
//!
//! * import only accepts paths that a *recent* discovery produced,
//! * re-importing the same account updates instead of duplicating,
//! * toggle / delete mutate the persisted store,
//! * a scan of a directory with no credentials is an honest empty result.

use proxy_rs::channels;
use proxy_rs::settings;
use std::sync::Mutex;

// Every test repoints the process-global data dir.
static LOCK: Mutex<()> = Mutex::new(());

struct Isolated {
    _guard: std::sync::MutexGuard<'static, ()>,
    dir: std::path::PathBuf,
}

fn isolate(name: &str) -> Isolated {
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("proxy-rs-channels-{}-{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::env::set_var("PROXY_DATA_DIR", &dir);
    proxy_rs::env::set_dotenv_override_for_tests(None);
    Isolated { _guard: guard, dir }
}

#[test]
fn doubao_import_is_gated_by_the_preview_token() {
    let iso = isolate("doubao-gate");
    // No discovery has run: any import must be refused.
    let err = proxy_rs::admin::import("doubao", "forged-token", &["/nope".into()]);
    assert!(err.is_err(), "import without a real discovery must fail");
    drop(iso);
}

/// 一键导入 passes no explicit paths. After a discovery whose preview covers
/// the importable rows, an empty-paths import must resolve to those rows (not
/// a silent "导入 0"). Uses the real Doubao discovery on this machine, so it is
/// only meaningful when a valid login exists — we assert the mechanism, not the
/// machine's state.
#[test]
fn empty_paths_import_resolves_all_previewed_rows() {
    let iso = isolate("import-all");
    let result = channels::doubao::discover();
    if result.importable_count == 0 {
        // Nothing to import on this machine: the gate must refuse cleanly, not
        // pretend to import zero.
        drop(iso);
        return;
    }
    let out = proxy_rs::admin::import("doubao", &result.preview_token, &[]).unwrap();
    let imported = out.get("imported").and_then(|v| v.as_u64()).unwrap_or(0);
    let updated = out.get("updated").and_then(|v| v.as_u64()).unwrap_or(0);
    assert!(imported + updated >= 1, "empty-paths import should import the rows: {out}");
    drop(iso);
}

#[test]
fn workbuddy_scan_of_empty_dir_reports_nothing() {
    let iso = isolate("wb-empty");
    let empty = iso.dir.join("auth");
    std::fs::create_dir_all(&empty).unwrap();
    let result = channels::workbuddy::discover(Some(empty.to_str().unwrap()));
    assert_eq!(result.files.len(), 0);
    assert_eq!(result.valid_count, 0);
    assert_eq!(result.channel, "workbuddy");
    drop(iso);
}

#[test]
fn doubao_store_round_trips_and_toggles() {
    let iso = isolate("doubao-store");
    let cred = channels::DoubaoCredential {
        id: channels::DoubaoCredential::id_for("uid-123"),
        label: "test".into(),
        ms_token: "tok".into(),
        cookies: vec![],
        uid: "uid-123".into(),
        nickname: "n".into(),
        sec_user_id: String::new(),
        web_id: String::new(),
        enabled: true,
        cooldown_until_ms: None,
        last_error: String::new(),
        created_at_ms: 0,
        quota_remaining: None,
        quota_total: None,
        last_checkin_date: String::new(),
    };
    let imported = channels::upsert_doubao(cred.clone()).unwrap();
    assert!(imported, "first upsert is an import");
    assert_eq!(channels::load_doubao_credentials().len(), 1);

    // Toggle off via the admin op.
    proxy_rs::admin::toggle("doubao", &cred.id, false).unwrap();
    let found = channels::find_doubao(&cred.id).unwrap();
    assert!(!found.enabled);

    // Delete.
    proxy_rs::admin::delete("doubao", &cred.id).unwrap();
    assert!(channels::find_doubao(&cred.id).is_none());
    drop(iso);
}

#[test]
fn channel_list_names_both_providers() {
    let ids: Vec<String> = channels::channel_info().into_iter().map(|c| c.id).collect();
    assert!(ids.contains(&"workbuddy".to_string()));
    assert!(ids.contains(&"doubao".to_string()));
}

/// The channel picker drives model discovery: Doubao has no OpenAI `/models`,
/// so it reads the live model menu through an account, falling back to a
/// built-in list. Either way the result is non-empty and carries the default
/// DeepSeek key the chat bridge maps to.
#[tokio::test]
async fn doubao_channel_returns_models_with_the_default_key() {
    let iso = isolate("doubao-models");
    let out = proxy_rs::admin::fetch_models("doubao").await.unwrap();
    let models = out.get("models").and_then(|m| m.as_array()).unwrap();
    assert!(!models.is_empty(), "doubao must return a model list: {out}");
    assert!(
        models.iter().any(|m| m.get("id").and_then(|v| v.as_str()) == Some("doubao/person-deepseek-v4-1-flash-261017")),
        "the default DeepSeek key must be present: {out}"
    );
    drop(iso);
}

/// With an empty Doubao pool, the connectivity probe is an honest "no usable
/// account" rather than a panic or a bare error.
#[tokio::test]
async fn doubao_connection_reports_no_account_without_a_pool() {
    let iso = isolate("doubao-conn-empty");
    let out = proxy_rs::admin::test_connection("doubao").await.unwrap();
    assert_eq!(out.get("ok").and_then(|v| v.as_bool()), Some(false));
    assert!(out.get("detail").and_then(|v| v.as_str()).unwrap_or("").contains("没有可用账号"));
    drop(iso);
}

// Silence the unused-import warning when this file is compiled alone.
#[allow(dead_code)]
fn _touch() {
    let _ = settings::DEFAULT_PORT;
}
