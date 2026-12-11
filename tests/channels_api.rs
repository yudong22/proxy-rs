//! Multi-channel account manager: discovery → preview gate → import → manage.
//!
//! These drive the `admin::ops_channels` functions directly (they are the ones
//! the RPC arms call), because the failure modes worth pinning are about the
//! store and the preview gate, not the HTTP shaping:
//!
//! * import only accepts paths that a *recent* discovery produced,
//! * a scan of a directory with no credentials is an honest empty result,
//! * the picker only offers the channels the gateway actually serves.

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
fn import_is_gated_by_the_preview_token() {
    let iso = isolate("wb-gate");
    // No discovery has run: any import must be refused.
    let err = proxy_rs::admin::import("workbuddy", "forged-token", &["/nope".into()]);
    assert!(err.is_err(), "import without a real discovery must fail");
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
fn channel_list_names_workbuddy() {
    let ids: Vec<String> = channels::channel_info().into_iter().map(|c| c.id).collect();
    assert_eq!(ids, vec!["workbuddy".to_string()]);
}

/// An unknown channel id is rejected instead of silently falling back to a
/// channel the build no longer has.
#[test]
fn unknown_channel_is_rejected() {
    let err = proxy_rs::admin::discover("doubao", None);
    assert!(err.is_err(), "an unknown channel must not be discovered");

    let err = proxy_rs::admin::accounts("doubao");
    assert!(err.is_err(), "an unknown channel must not list accounts");
}

// Silence the unused-import warning when this file is compiled alone.
#[allow(dead_code)]
fn _touch() {
    let _ = settings::DEFAULT_PORT;
}
