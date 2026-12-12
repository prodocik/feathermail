//! T-184 -- one IMAP `IDLE` connection per account, beside the worker.
//!
//! [`crate::worker`] owns one live session and hands it round-robin from
//! account to account; each account got a 30-second `IDLE` slice
//! (`MULTI_ACCOUNT_IDLE_SECS`) and then waited out every other account's
//! turn. On the owner's four-account profile a letter reached the list
//! one to two and a half minutes after the server had it: a push on an
//! account that was not the one idling had nobody listening for it.
//!
//! A watcher here holds its own connection in `IDLE` on its account's
//! Inbox for the full RFC 2177 ceiling and does exactly one thing when
//! the server speaks: it queues the account in `pushed` and sends the
//! worker a `Wake`. The worker -- still the only writer of mail state --
//! then syncs that Inbox on its own session. No mail, header or body ever
//! crosses this module (D14); a watcher never writes to the profile.
//!
//! While a watcher is idling for an account its id sits in `live`, and the
//! worker stops spending its own session's time on `IDLE` slices for that
//! account: the watcher already hears the push, and the worker's session
//! is free for the next account immediately.
//!
//! A server without `IDLE` (D30's `NOOP` fallback) has nothing to watch:
//! the watcher leaves `live` and exits, and the worker's own schedule
//! keeps polling that account exactly as before.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use feathermail_core::{AccountId, Core};
use feathermail_providers::{IdleOutcome, IDLE_TIMEOUT_SECS};

use crate::provider_factory::{IdleRound, ProviderFactory};
use crate::worker::{resolve_inbox_watch, WorkerCommand};

/// How often the supervisor re-reads the account list, so an account added
/// or removed in Settings gains or loses its watcher without a restart.
const ACCOUNT_RESCAN_SECS: u64 = 60;

/// Pause before a watcher retries an account whose Inbox is not resolvable
/// yet (a brand-new account before the worker's first `LIST`).
const NO_INBOX_RETRY_SECS: u64 = 60;

/// Coalescing window after a push: a delivery usually arrives as a burst
/// (`EXISTS`, `RECENT`, a `FETCH` for flags), and one sync covers it all.
const PUSH_SETTLE: Duration = Duration::from_millis(500);

/// A quiet round shorter than this did not really wait; see its use.
const MIN_QUIET_ROUND: Duration = Duration::from_secs(5);
const QUIET_ROUND_PACE: Duration = Duration::from_secs(30);

/// Shared between the watchers and [`crate::worker`].
#[derive(Clone, Default)]
pub(crate) struct PushState {
    /// Accounts whose Inbox the server reported a change on, oldest first,
    /// not yet synced by the worker.
    pub(crate) pushed: Arc<Mutex<VecDeque<AccountId>>>,
    /// Accounts a watcher is holding in `IDLE` right now.
    pub(crate) live: Arc<Mutex<HashSet<String>>>,
}

impl PushState {
    #[cfg(test)]
    pub(crate) fn next_pushed(&self) -> Option<AccountId> {
        self.next_pushed_matching(|_| true)
    }

    pub(crate) fn next_pushed_matching(
        &self,
        eligible: impl Fn(&AccountId) -> bool,
    ) -> Option<AccountId> {
        self.pushed
            .lock()
            .ok()
            .and_then(|q| q.iter().find(|id| eligible(id)).cloned())
    }

    pub(crate) fn finish_pushed(&self, account_id: &AccountId) {
        if let Ok(mut q) = self.pushed.lock() {
            q.retain(|id| id != account_id);
        }
    }

    pub(crate) fn is_live(&self, account_id: &AccountId) -> bool {
        self.live
            .lock()
            .map(|live| live.contains(account_id.as_str()))
            .unwrap_or(false)
    }

    fn push(&self, account_id: &AccountId) {
        if let Ok(mut q) = self.pushed.lock() {
            if !q.contains(account_id) {
                q.push_back(account_id.clone());
            }
        }
    }

    fn set_live(&self, account_id: &AccountId, live: bool) {
        if let Ok(mut set) = self.live.lock() {
            if live {
                set.insert(account_id.0.clone());
            } else {
                set.remove(account_id.as_str());
            }
        }
    }
}

/// Starts the supervisor thread. It exits, and tells every watcher to exit,
/// once `stop` is set; nothing joins it -- a watcher can be inside a
/// socket read for one `IDLE_POLL_SLICE`, and shutdown must not wait on it
/// (same reasoning as `SyncHandle`'s `Drop`).
pub(crate) fn spawn_supervisor(
    db_path: PathBuf,
    factory: Box<dyn ProviderFactory>,
    state: PushState,
    worker_tx: Sender<WorkerCommand>,
    stop: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("feathermail-push".into())
        .spawn(move || supervise(db_path, factory, state, worker_tx, stop))
        .ok()
}

fn supervise(
    db_path: PathBuf,
    factory: Box<dyn ProviderFactory>,
    state: PushState,
    worker_tx: Sender<WorkerCommand>,
    stop: Arc<AtomicBool>,
) {
    let Ok(core) = Core::open(&db_path) else {
        return;
    };
    let mut watchers: HashMap<String, Arc<AtomicBool>> = HashMap::new();
    while !stop.load(Ordering::SeqCst) {
        let accounts = core.list_accounts().unwrap_or_default();
        watchers.retain(|id, flag| {
            let keep = accounts.iter().any(|a| a.id.as_str() == id);
            if !keep {
                flag.store(true, Ordering::SeqCst);
            }
            keep
        });
        for account in &accounts {
            if watchers.contains_key(account.id.as_str()) {
                continue;
            }
            let Some(own_factory) = factory.push_factory() else {
                continue;
            };
            let flag = Arc::new(AtomicBool::new(false));
            let spawned = spawn_watcher(
                db_path.clone(),
                own_factory,
                account.id.clone(),
                state.clone(),
                worker_tx.clone(),
                Arc::clone(&stop),
                Arc::clone(&flag),
            );
            if spawned {
                watchers.insert(account.id.0.clone(), flag);
            }
        }
        sleep_unless(&stop, None, Duration::from_secs(ACCOUNT_RESCAN_SECS));
    }
    for flag in watchers.values() {
        flag.store(true, Ordering::SeqCst);
    }
}

fn spawn_watcher(
    db_path: PathBuf,
    factory: Box<dyn ProviderFactory>,
    account_id: AccountId,
    state: PushState,
    worker_tx: Sender<WorkerCommand>,
    stop_all: Arc<AtomicBool>,
    stop_one: Arc<AtomicBool>,
) -> bool {
    std::thread::Builder::new()
        .name("feathermail-idle".into())
        .spawn(move || {
            watch(
                db_path,
                factory,
                &account_id,
                &state,
                &worker_tx,
                &stop_all,
                &stop_one,
            );
            state.set_live(&account_id, false);
        })
        .is_ok()
}

fn watch(
    db_path: PathBuf,
    mut factory: Box<dyn ProviderFactory>,
    account_id: &AccountId,
    state: &PushState,
    worker_tx: &Sender<WorkerCommand>,
    stop_all: &AtomicBool,
    stop_one: &AtomicBool,
) {
    let stopped = || stop_all.load(Ordering::SeqCst) || stop_one.load(Ordering::SeqCst);
    let Ok(core) = Core::open(&db_path) else {
        return;
    };
    let mut failures: u32 = 0;
    while !stopped() {
        let Some(inbox) = resolve_inbox_watch(&core, account_id) else {
            sleep_unless(
                stop_all,
                Some(stop_one),
                Duration::from_secs(NO_INBOX_RETRY_SECS),
            );
            continue;
        };
        let mut session = match factory.connect(account_id) {
            Ok(session) => session,
            Err(_) => {
                // The worker reports connect failures (`ConnectFailed`); a
                // watcher only backs off by the same D32 table and retries.
                failures += 1;
                state.set_live(account_id, false);
                let delay = feathermail_sync::backoff::backoff_delay_secs(failures);
                sleep_unless(stop_all, Some(stop_one), Duration::from_secs(delay as u64));
                continue;
            }
        };
        state.set_live(account_id, true);
        loop {
            let mut should_stop = || stopped();
            let started = Instant::now();
            let round = session.idle_once(
                &inbox,
                Duration::from_secs(IDLE_TIMEOUT_SECS),
                &mut should_stop,
            );
            match round {
                Ok(IdleRound {
                    outcome: IdleOutcome::Events(_),
                    ..
                }) => {
                    failures = 0;
                    sleep_unless(stop_all, Some(stop_one), PUSH_SETTLE);
                    state.push(account_id);
                    let _ = worker_tx.send(WorkerCommand::Wake);
                }
                Ok(IdleRound {
                    outcome: IdleOutcome::TimedOut,
                    idle_capable: true,
                }) => {
                    failures = 0;
                    // A round is the wait: it returns `TimedOut` only once
                    // the ceiling has passed. A server that ends `IDLE` the
                    // moment it starts would otherwise be hammered with
                    // `SELECT`/`IDLE`/`DONE` as fast as the thread runs
                    // (same hazard as the worker's T-114 guard).
                    if started.elapsed() < MIN_QUIET_ROUND {
                        sleep_unless(stop_all, Some(stop_one), QUIET_ROUND_PACE);
                    }
                }
                Ok(IdleRound {
                    outcome: IdleOutcome::TimedOut,
                    idle_capable: false,
                }) => {
                    // No `IDLE` on this server: the worker's own poll is
                    // the only honest cadence (D30).
                    return;
                }
                Ok(IdleRound {
                    outcome: IdleOutcome::Stopped,
                    ..
                }) => return,
                Err(_) => {
                    // RFC 2177: an idling connection can simply drop.
                    // Reconnect with backoff; the worker covers the gap.
                    failures += 1;
                    state.set_live(account_id, false);
                    let delay = feathermail_sync::backoff::backoff_delay_secs(failures);
                    sleep_unless(stop_all, Some(stop_one), Duration::from_secs(delay as u64));
                    break;
                }
            }
            if stopped() {
                return;
            }
        }
    }
}

/// Sleeps up to `total`, waking every quarter second to check the flags.
fn sleep_unless(stop_all: &AtomicBool, stop_one: Option<&AtomicBool>, total: Duration) {
    let deadline = Instant::now() + total;
    let slice = Duration::from_millis(250);
    loop {
        if stop_all.load(Ordering::SeqCst) || stop_one.is_some_and(|s| s.load(Ordering::SeqCst)) {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        std::thread::sleep(slice.min(deadline - now));
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    use feathermail_core::{
        ApplyError, ConnectError, CoreError, CoreSyncStore, MailProvider, MessageId, Operation,
    };
    use feathermail_sync::{SyncError, SyncOutcome};

    use super::*;
    use crate::provider_factory::MailSession;

    /// Plays back `rounds`, then blocks until told to stop.
    struct ScriptSession {
        rounds: Arc<Mutex<VecDeque<IdleRound>>>,
        idles: Arc<AtomicUsize>,
    }

    impl MailProvider for ScriptSession {
        fn apply(&mut self, _op: &Operation) -> Result<(), ApplyError> {
            Ok(())
        }
    }

    impl MailSession for ScriptSession {
        fn sync_one_folder(
            &mut self,
            _store: &mut CoreSyncStore<'_>,
            _folder: &str,
            _now: i64,
            _is_cancelled: &dyn Fn() -> bool,
        ) -> Result<SyncOutcome, SyncError> {
            panic!("a watcher must never sync");
        }

        fn open_one_body(
            &mut self,
            _core: &mut Core,
            _id: &MessageId,
            _bodies_dir: &Path,
        ) -> Result<Vec<u8>, CoreError> {
            panic!("a watcher must never fetch bodies");
        }

        fn idle_once(
            &mut self,
            folder: &str,
            _idle_timeout: Duration,
            should_stop: &mut dyn FnMut() -> bool,
        ) -> Result<IdleRound, ConnectError> {
            assert_eq!(folder, "INBOX");
            self.idles.fetch_add(1, Ordering::SeqCst);
            if let Some(round) = self.rounds.lock().unwrap().pop_front() {
                return Ok(round);
            }
            while !should_stop() {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(IdleRound {
                idle_capable: true,
                outcome: IdleOutcome::Stopped,
            })
        }
    }

    #[derive(Clone)]
    struct ScriptFactory {
        rounds: Arc<Mutex<VecDeque<IdleRound>>>,
        idles: Arc<AtomicUsize>,
    }

    impl ProviderFactory for ScriptFactory {
        fn connect(&mut self, _account: &AccountId) -> Result<Box<dyn MailSession>, ConnectError> {
            Ok(Box::new(ScriptSession {
                rounds: Arc::clone(&self.rounds),
                idles: Arc::clone(&self.idles),
            }))
        }

        fn push_factory(&self) -> Option<Box<dyn ProviderFactory>> {
            Some(Box::new(self.clone()))
        }
    }

    fn profile_with_inbox(dir: &Path) -> PathBuf {
        let path = dir.join("mail.db");
        Core::open(&path).unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, name, email, provider, status, download_policy, created_at, updated_at)
             VALUES ('acc1', 'acc1', 'a@example.com', 'generic', 'synced', 'recent', 0, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, kind, remote_id)
             VALUES ('acc1:inbox', 'acc1', 'Inbox', 'inbox', 'INBOX')",
            [],
        )
        .unwrap();
        path
    }

    fn wait_for(mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        done()
    }

    #[test]
    fn a_push_queues_the_account_and_wakes_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let path = profile_with_inbox(dir.path());
        let rounds = Arc::new(Mutex::new(VecDeque::from([IdleRound {
            idle_capable: true,
            outcome: IdleOutcome::Events(Vec::new()),
        }])));
        let factory = ScriptFactory {
            rounds,
            idles: Arc::new(AtomicUsize::new(0)),
        };
        let state = PushState::default();
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        spawn_supervisor(
            path,
            Box::new(factory),
            state.clone(),
            tx,
            Arc::clone(&stop),
        );

        let woke = rx.recv_timeout(Duration::from_secs(3));
        assert!(
            matches!(woke, Ok(WorkerCommand::Wake)),
            "a push must wake the worker"
        );
        assert_eq!(state.next_pushed(), Some(AccountId("acc1".into())));
        assert!(
            wait_for(|| state.is_live(&AccountId("acc1".into()))),
            "the watcher must report the account as covered while idling"
        );

        stop.store(true, Ordering::SeqCst);
        assert!(
            wait_for(|| !state.is_live(&AccountId("acc1".into()))),
            "a stopped watcher must stop covering the account"
        );
    }

    #[test]
    fn a_round_that_times_out_at_once_is_paced_not_hammered() {
        let dir = tempfile::tempdir().unwrap();
        let path = profile_with_inbox(dir.path());
        let quick = || IdleRound {
            idle_capable: true,
            outcome: IdleOutcome::TimedOut,
        };
        let rounds = Arc::new(Mutex::new((0..1000).map(|_| quick()).collect()));
        let idles = Arc::new(AtomicUsize::new(0));
        let factory = ScriptFactory {
            rounds,
            idles: Arc::clone(&idles),
        };
        let (tx, _rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        spawn_supervisor(
            path,
            Box::new(factory),
            PushState::default(),
            tx,
            Arc::clone(&stop),
        );

        assert!(wait_for(|| idles.load(Ordering::SeqCst) >= 1));
        std::thread::sleep(Duration::from_millis(300));
        stop.store(true, Ordering::SeqCst);
        assert_eq!(
            idles.load(Ordering::SeqCst),
            1,
            "an instant TimedOut must wait before the next IDLE"
        );
    }

    #[test]
    fn a_server_without_idle_releases_the_account_to_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let path = profile_with_inbox(dir.path());
        let rounds = Arc::new(Mutex::new(VecDeque::from([IdleRound {
            idle_capable: false,
            outcome: IdleOutcome::TimedOut,
        }])));
        let idles = Arc::new(AtomicUsize::new(0));
        let factory = ScriptFactory {
            rounds,
            idles: Arc::clone(&idles),
        };
        let state = PushState::default();
        let (tx, _rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        spawn_supervisor(
            path,
            Box::new(factory),
            state.clone(),
            tx,
            Arc::clone(&stop),
        );

        assert!(wait_for(|| idles.load(Ordering::SeqCst) >= 1));
        assert!(
            wait_for(|| !state.is_live(&AccountId("acc1".into()))),
            "no IDLE: the worker's own poll must own this account again"
        );
        std::thread::sleep(Duration::from_millis(100));
        stop.store(true, Ordering::SeqCst);
        assert_eq!(idles.load(Ordering::SeqCst), 1, "and the watcher is gone");
    }
}
