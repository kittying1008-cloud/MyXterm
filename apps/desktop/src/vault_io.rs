//! Every call into the OS secret store (macOS Keychain, Windows Credential Manager, Linux Secret Service) made on
//! behalf of the UI runs here, on its own thread, never on the UI thread (BUG-019).
//!
//! The OS store can block for as long as it likes: macOS shows a keychain dialog (locked keychain, an item created
//! by another build) and `SecItemAdd` / `SecItemCopyMatching` wait for the answer; a Secret Service provider may be
//! slow to start over D-Bus. RC1 called `SecItemAdd` from the Credentials window's Save on the main thread and the
//! whole window froze until the process was killed.
//!
//! - [`spawn`] runs one job on a fresh `myxterm-vault` thread and hands back a receiver; the UI shows a "Saving…" /
//!   "Reading…" state, waits with [`first_or_late`] for [`STORE_TIMEOUT`], then says that the store hasn't answered
//!   (and what to look for) while it keeps waiting. A job is never cancelled half-way and never retried by itself.
//! - Writes are serialized by [`write_lock`]: each one loads the index, changes one row and saves it.
//! - [`cached`] holds the non-secret part of each keychain record (login name, host list, source) once a job has
//!   read it, so the code that builds a connection plan on the UI thread never touches the keychain. The vault still
//!   reads the authoritative record again when it releases a secret (off the UI thread), so a stale entry here can
//!   never widen a credential's scope.
//! - Nothing here falls back to another store (ADR-0008): an error from the OS store is shown as it is.

use futures::channel::oneshot;
use myxterm_vault::credentials::Credential;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

/// How long the UI waits for the OS store before saying it hasn't answered. The job keeps running after that.
pub(crate) const STORE_TIMEOUT: Duration = Duration::from_secs(15);

/// What the UI says while the OS store hasn't answered after [`STORE_TIMEOUT`].
pub(crate) fn slow_text(store: &str) -> String {
    let hint = if cfg!(target_os = "macos") {
        " If macOS is showing a keychain dialog (it can open behind other windows), answer it."
    } else if cfg!(target_os = "linux") {
        " If your keyring is asking to be unlocked, answer it."
    } else {
        ""
    };
    format!(
        "The {store} hasn't answered after {} seconds.{hint} MyXterm keeps waiting and shows the result here; nothing is saved anywhere else.",
        STORE_TIMEOUT.as_secs()
    )
}

/// Writes to the credential index and the OS store, one at a time.
pub(crate) fn write_lock() -> MutexGuard<'static, ()> {
    static L: Mutex<()> = Mutex::new(());
    L.lock().unwrap_or_else(|p| p.into_inner())
}

/// Runs `job` on its own thread. The receiver yields the result, or `Canceled` if the job panicked or the thread
/// couldn't start (shown as an error, never retried).
pub(crate) fn spawn<T: Send + 'static>(
    job: impl FnOnce() -> T + Send + 'static,
) -> oneshot::Receiver<T> {
    let (tx, rx) = oneshot::channel();
    // If the thread can't be created the closure (and `tx`) is dropped: the receiver reports `Canceled`.
    let _ = std::thread::Builder::new()
        .name("myxterm-vault".into())
        .spawn(move || {
            let _ = tx.send(job());
        });
    rx
}

/// The first of `rx` and `timer`.
pub(crate) enum Waited<T> {
    /// The job finished (`None`: it panicked or never started).
    Done(Option<T>),
    /// The timer fired first; the job is still running and still delivers to this receiver.
    Late(oneshot::Receiver<T>),
}

pub(crate) async fn first_or_late<T>(
    rx: oneshot::Receiver<T>,
    timer: impl std::future::Future<Output = ()>,
) -> Waited<T> {
    let timer = std::pin::pin!(timer);
    match futures::future::select(rx, timer).await {
        futures::future::Either::Left((r, _)) => Waited::Done(r.ok()),
        futures::future::Either::Right(((), rx)) => Waited::Late(rx),
    }
}

/// The message for a job that panicked or couldn't start.
pub(crate) const LOST: &str =
    "the secret-store task stopped unexpectedly; nothing was saved anywhere else";

fn cache() -> &'static Mutex<HashMap<String, Credential>> {
    static C: OnceLock<Mutex<HashMap<String, Credential>>> = OnceLock::new();
    C.get_or_init(Mutex::default)
}

/// The non-secret part of credential `id`'s keychain record, if a job has read it in this run. Never touches the
/// OS store.
pub(crate) fn cached(id: &str) -> Option<Credential> {
    cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(id)
        .cloned()
}

pub(crate) fn is_cached(id: &str) -> bool {
    cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains_key(id)
}

/// Records what a job read or wrote (the secret is not part of [`Credential`]).
pub(crate) fn remember_details(c: &Credential) {
    cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(c.id.clone(), c.clone());
}

fn usage() -> &'static Mutex<HashMap<String, usize>> {
    static U: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    U.get_or_init(Mutex::default)
}

/// How many saved sessions use each credential, as the workspace last counted them (when a session is opened or
/// saved, and when credentials change). Only for "used by N sessions" on a sign-in card; no secret, no OS store.
pub(crate) fn set_usage(counts: HashMap<String, usize>) {
    *usage().lock().unwrap_or_else(|p| p.into_inner()) = counts;
}

/// Saved sessions that use credential `id` (see [`set_usage`]).
pub(crate) fn sessions_using(id: &str) -> usize {
    usage()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(id)
        .copied()
        .unwrap_or(0)
}

/// Credential `id` was deleted.
pub(crate) fn forget_details(id: &str) {
    cache().lock().unwrap_or_else(|p| p.into_inner()).remove(id);
}

/// Reads the records of `ids` from the OS store into the cache. Blocking: call it inside [`spawn`]. The first
/// error is returned (with the credential's label); a credential that no longer exists is skipped.
pub(crate) fn read_details_blocking(ids: &[String]) -> Result<(), String> {
    let store = crate::credentials_view::open_store()?;
    let mut first = None;
    for id in ids {
        if store.get(id).is_none() {
            continue;
        }
        match store.details(id) {
            Ok(c) => remember_details(&c),
            Err(e) => {
                let label = store.get(id).map_or(id.as_str(), |r| r.label.as_str());
                first.get_or_insert_with(|| {
                    format!("the credential \u{201c}{label}\u{201d} couldn't be read: {e}")
                });
            }
        }
    }
    first.map_or(Ok(()), Err)
}

/// The credentials a saved session's connection plan reads (its own, its proxy's and its jump hosts' sessions'),
/// those not cached yet.
pub(crate) fn uncached_for(
    entry: &myxterm_sessions::Entry,
    jumps: &[myxterm_sessions::Entry],
) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut add = |id: Option<&String>| {
        if let Some(id) = id
            && !id.is_empty()
            && !ids.contains(id)
            && !is_cached(id)
        {
            ids.push(id.clone());
        }
    };
    add(entry.credential.as_ref());
    add(entry.ssh.proxy.as_ref().and_then(|p| p.credential.as_ref()));
    for j in jumps {
        add(j.credential.as_ref());
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Instant;

    /// BUG-019: a store call that never answers (a keychain dialog nobody sees) must not hold the caller. `spawn`
    /// returns at once, the waiter reports "late" when its timer fires, and the result still arrives afterwards.
    #[test]
    fn a_blocked_store_call_never_holds_the_caller_and_still_reports_late() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let started = Instant::now();
        let rx = spawn(move || {
            // Stands in for SecItemAdd waiting on a dialog.
            release_rx.recv().ok();
            "saved"
        });
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "spawn must not wait for the job"
        );
        let waited = futures::executor::block_on(first_or_late(rx, async {}));
        let Waited::Late(rx) = waited else {
            panic!("the job can't have finished: it is still blocked");
        };
        release_tx.send(()).unwrap();
        assert_eq!(futures::executor::block_on(rx).ok(), Some("saved"));
    }

    #[test]
    fn a_finished_job_wins_over_a_timer_that_never_fires() {
        let rx = spawn(|| 7);
        let never = futures::future::pending::<()>();
        match futures::executor::block_on(first_or_late(rx, never)) {
            Waited::Done(v) => assert_eq!(v, Some(7)),
            Waited::Late(_) => panic!("the timer never fires"),
        }
    }

    #[test]
    fn a_panicking_job_is_reported_not_hung() {
        let rx = spawn(|| -> u8 { panic!("store crashed") });
        let never = futures::future::pending::<()>();
        match futures::executor::block_on(first_or_late(rx, never)) {
            Waited::Done(v) => assert_eq!(v, None),
            Waited::Late(_) => panic!("a dead job must not look like a slow one"),
        }
    }

    #[test]
    fn the_slow_message_names_the_store_and_says_nothing_went_elsewhere() {
        let t = slow_text("macOS 钥匙串");
        assert!(t.contains("macOS 钥匙串") && t.contains("15 seconds"));
        assert!(t.contains("nothing is saved anywhere else"));
    }

    /// BUG-019: the UI modules never call a CredentialStore method that touches the OS store on the UI thread. Each
    /// such call must sit, inside its function, after a `vault_io::spawn(` or `self.store_job(` (that is, in the
    /// closure that runs on the vault thread), or in `AppVault::remember` (blocking pool by contract). Index-only
    /// calls (`get`, `list`, `labels`) are fine.
    #[test]
    fn ui_modules_never_call_the_os_store_directly() {
        let touching = [
            ".add(cred",
            ".add_external(",
            ".rotate(",
            ".details(",
            ".provider_status(",
            ".confirm_provider(",
            ".forget_provider(",
            // Credential deletes and updates (the sessions store has its own `update`, which is fine).
            ".delete(&id)",
            "store.delete(id",
            ".update(&id,",
            "store.update(id",
        ];
        for (name, code) in [
            ("credentials_view.rs", include_str!("credentials_view.rs")),
            ("workspace.rs", include_str!("workspace.rs")),
            ("ssh_tab.rs", include_str!("ssh_tab.rs")),
            ("run_on.rs", include_str!("run_on.rs")),
            ("session_editor.rs", include_str!("session_editor.rs")),
        ] {
            let code = code.split("#[cfg(test)]\nmod tests").next().unwrap_or(code);
            for t in touching {
                for (at, _) in code.match_indices(t) {
                    let line_start = code[..at].rfind('\n').map_or(0, |i| i + 1);
                    if code[line_start..at].trim_start().starts_with("//") {
                        continue;
                    }
                    let fn_start = code[..at].rfind("fn ").unwrap_or(0);
                    let body = &code[fn_start..at];
                    let ok = body.contains("vault_io::spawn(")
                        || body.contains("self.store_job(")
                        || body.contains("self.run_password_job(")
                        || body.starts_with("fn remember(");
                    let line = code[..at].matches('\n').count() + 1;
                    assert!(
                        ok,
                        "{name}:{line}: `{t}` on the UI thread: run it in vault_io::spawn / store_job"
                    );
                }
            }
        }
    }
}
