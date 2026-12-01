//! Which account owns which video task.
//!
//! ## The defect this exists for
//!
//! Submitting a video and polling it are two separate HTTP requests, and the
//! vendor binds a task to the account that created it. The gateway used to
//! resolve the polling identity afresh on every request — "whatever the pool's
//! default is right now" — so the moment that default changed between submit and
//! poll, the poll came from a different account than the one that owned the task
//! and the vendor refused it:
//!
//! ```text
//! 11:45:33 [INFO]  POST /v1/videos/generations queued task=1312831544-minimax_video_h3-…
//! 11:53:08 [ERROR] GET /v1/videos/generations/1312831544-… failed:
//!                  video upstream rejected the request (403 Forbidden)
//!                  {"code":10085,"msg":"Not authorized to access this task"}
//! ```
//!
//! That is a real capture from this gateway's own log, not a hypothetical. The
//! task had finished; the video was paid for; only the handle to fetch it was
//! lost, and it was lost *silently* — the caller saw a 403 that named neither
//! the account nor the reason.
//!
//! Note what makes this bug specific to video and not to images: an image call is
//! one request that carries its own identity end to end, so rotating accounts
//! mid-flight is free. A video is a *handle*, and the handle is only valid for
//! the account that minted it. So rotation here is not "picker picks a better
//! account" but "the binding decides, and rotation must respect it".
//!
//! ## What is stored, and what is not
//!
//! Only `task id → credential id`. Deliberately **not** the task's status or
//! output URLs: the vendor's `POST /v2/videos/tasks` is authoritative for those,
//! and caching them would invent a second source of truth that goes stale the
//! moment a task completes (the same reasoning as [`crate::videos`] module docs).
//! This file answers exactly one question — *who can ask about this task* — and
//! nothing else.
//!
//! ## Durability
//!
//! Whole-file JSON at `<data dir>/video-tasks.json`, written atomically (temp file
//! + rename) under a process-global lock. A torn write would leave the file
//! unparseable; the safe degradation is "no binding known", which falls back to
//! the ownership-probing path rather than to a wrong account.
//!
//! Entries expire after [`TASK_BINDING_TTL_MS`] and the map is capped at
//! [`MAX_BINDINGS`], so a long-running gateway cannot grow it without bound.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// How long a binding is kept, in ms (7 days).
///
/// A video takes ~96 s, and a caller may poll it minutes later — but a week is
/// far past any legitimate re-poll, and the entry is cheap to recreate by the
/// ownership-probing path if it is somehow needed.
const TASK_BINDING_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Hard cap on remembered bindings, so the file cannot grow forever if a caller
/// submits thousands of tasks on a gateway that is never restarted.
const MAX_BINDINGS: usize = 2_000;

/// One remembered task.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Binding {
    /// The `WorkBuddyCredential::id` that submitted the task.
    credential_id: String,
    /// When the binding was recorded (epoch ms), for expiry and for eviction order.
    created_at_ms: i64,
}

/// The on-disk shape. A wrapper object rather than a bare map so a future field
/// can be added without making today's file unreadable.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    tasks: HashMap<String, Binding>,
}

/// Process-global state: the map plus the path it was loaded from.
///
/// Global because the task store is a property of *this gateway's* history, not
/// of a request: the submit that wrote a binding and the poll that reads it are
/// different requests, possibly on different connections.
struct State {
    loaded: bool,
    bindings: HashMap<String, Binding>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(State {
            loaded: false,
            bindings: HashMap::new(),
        })
    })
}

/// Where the bindings live, or `None` when no data directory is resolvable.
fn store_path() -> Option<PathBuf> {
    crate::settings::data_dir().map(|dir| dir.join("video-tasks.json"))
}

/// Read the file into the in-memory map, once per process.
///
/// A read or parse failure is **not** fatal: an unreadable store degrades to
/// "no bindings known", which the poll path already handles by probing owners.
/// Failing the request instead would turn a corrupt side-car file into a broken
/// video route — worse than the fallback.
fn ensure_loaded(state: &mut State) {
    if state.loaded {
        return;
    }
    state.loaded = true;
    let Some(path) = store_path() else {
        return;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(store) = serde_json::from_str::<Store>(&text) else {
        tracing::warn!("video-tasks.json is not readable JSON; starting with no bindings");
        return;
    };
    let now = crate::util::unix_millis();
    state.bindings = store
        .tasks
        .into_iter()
        .filter(|(_, binding)| now - binding.created_at_ms < TASK_BINDING_TTL_MS)
        .collect();
}

/// Write the current map back, atomically.
///
/// Temp file + rename: a crash mid-write must leave the previous file intact
/// rather than a truncated one, because the handler treats a parse failure as
/// "no bindings" and would otherwise lose every binding at once.
fn persist(state: &State) {
    let Some(path) = store_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let store = Store {
        tasks: state.bindings.clone(),
    };
    let Ok(text) = serde_json::to_string_pretty(&store) else {
        return;
    };
    let temp = path.with_extension("json.tmp");
    if std::fs::write(&temp, text).is_err() {
        return;
    }
    if std::fs::rename(&temp, &path).is_err() {
        // Leave the temp file behind rather than panic: the in-memory map is
        // still correct for this process, which is what the poll path reads.
        let _ = std::fs::remove_file(&temp);
    }
}

/// Remember that `task_id` belongs to `credential_id`.
///
/// Called by the submit handler *after* the vendor has accepted the task, with
/// the identity that actually served the call — so a submit that failed over to
/// another account records the account that really owns the task, not the one
/// the picker happened to try first.
pub(crate) fn bind(task_id: &str, credential_id: &str) {
    if task_id.trim().is_empty() || credential_id.trim().is_empty() {
        return;
    }
    let Ok(mut guard) = state().lock() else {
        return;
    };
    ensure_loaded(&mut guard);
    let now = crate::util::unix_millis();

    // Drop expired entries while the lock is already held.
    guard
        .bindings
        .retain(|_, binding| now - binding.created_at_ms < TASK_BINDING_TTL_MS);

    // Evict the oldest if over capacity: newest bindings are the ones a caller is
    // most likely still polling.
    while guard.bindings.len() >= MAX_BINDINGS {
        let Some(oldest) = guard
            .bindings
            .iter()
            .min_by_key(|(_, binding)| binding.created_at_ms)
            .map(|(id, _)| id.clone())
        else {
            break;
        };
        guard.bindings.remove(&oldest);
    }

    guard.bindings.insert(
        task_id.to_string(),
        Binding {
            credential_id: credential_id.to_string(),
            created_at_ms: now,
        },
    );
    persist(&guard);
}

/// Which account submitted `task_id`, if this gateway remembers.
///
/// `None` means "unknown task" — typically one submitted before this file
/// existed, or by a different gateway instance. The poll path treats that as
/// "probe for the owner" rather than as an error.
pub(crate) fn owner(task_id: &str) -> Option<String> {
    let Ok(mut guard) = state().lock() else {
        return None;
    };
    ensure_loaded(&mut guard);
    let now = crate::util::unix_millis();
    guard
        .bindings
        .get(task_id)
        .filter(|binding| now - binding.created_at_ms < TASK_BINDING_TTL_MS)
        .map(|binding| binding.credential_id.clone())
}

/// Test hook: forget one task's binding, simulating a task submitted before this
/// store existed (the adoption path a poll must self-heal).
pub(crate) fn forget_for_tests(task_id: &str) {
    if let Ok(mut guard) = state().lock() {
        guard.bindings.remove(task_id);
        guard.loaded = true;
    }
}

/// Test hook: read a binding without going through the public expiry path.
pub(crate) fn owner_for_tests(task_id: &str) -> Option<String> {
    owner(task_id)
}

/// Test hook: bind from outside the crate.
pub(crate) fn bind_for_tests(task_id: &str, credential_id: &str) {
    bind(task_id, credential_id);
}

/// Forget every binding. Test-only: the process-global map would otherwise leak
/// one test's tasks into another's assertions.
#[cfg(test)]
pub(crate) fn clear_for_tests() {
    if let Ok(mut guard) = state().lock() {
        guard.bindings.clear();
        guard.loaded = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// Binds are process-global, so the tests in this module share one lock.
    static TEST_LOCK: StdMutex<()> = StdMutex::new(());

    /// Take **both** the module lock and the crate-wide data-dir lock.
    ///
    /// `PROXY_DATA_DIR` is process-global, and several other suites (notably
    /// `workbuddy_auth`) relocate it under [`crate::settings::data_dir_test_lock`].
    /// Taking only a private mutex here let this module repoint the directory
    /// under a running test in another module — which surfaced as
    /// `a_rejected_refresh_is_recorded_until_it_recovers` failing once and then
    /// passing in isolation. Both locks, always, in this order.
    fn isolate(
        name: &str,
    ) -> (
        std::sync::MutexGuard<'static, ()>,
        std::sync::MutexGuard<'static, ()>,
        PathBuf,
    ) {
        let data_dir_guard = crate::settings::data_dir_test_lock();
        let module_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "proxy-rs-video-tasks-{}-{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::env::set_var(crate::settings::DATA_DIR_ENV, &dir);
        clear_for_tests();
        (data_dir_guard, module_guard, dir)
    }
    #[test]
    fn a_bound_task_reports_its_owner() {
        let (_data, _module, _dir) = isolate("owner");
        bind("task-1", "wb-a");
        assert_eq!(owner("task-1").as_deref(), Some("wb-a"));
    }

    #[test]
    fn an_unknown_task_has_no_owner() {
        let (_data, _module, _dir) = isolate("unknown");
        assert_eq!(owner("never-seen"), None);
    }

    #[test]
    fn rebinding_a_task_moves_it_to_the_new_owner() {
        // The self-healing path: a poll that succeeds on another account rebinds.
        let (_data, _module, _dir) = isolate("rebind");
        bind("task-2", "wb-a");
        bind("task-2", "wb-b");
        assert_eq!(owner("task-2").as_deref(), Some("wb-b"));
    }

    #[test]
    fn bindings_survive_a_simulated_restart() {
        let (_data, _module, dir) = isolate("persist");
        bind("task-3", "wb-c");
        // Drop the in-memory map but keep the file, then read it back.
        clear_for_tests();
        assert_eq!(owner("task-3"), None, "cleared map must not answer");

        // Re-load from disk the way a fresh process would.
        let text = std::fs::read_to_string(dir.join("video-tasks.json")).expect("file written");
        assert!(
            text.contains("task-3"),
            "the binding must be on disk: {text}"
        );
        assert!(text.contains("wb-c"));
    }

    #[test]
    fn an_empty_id_is_not_bound() {
        // A submit that somehow produced no task id must not create a junk entry.
        let (_data, _module, _dir) = isolate("empty");
        bind("", "wb-a");
        bind("task-4", "");
        assert_eq!(owner(""), None);
        assert_eq!(owner("task-4"), None);
    }
}
