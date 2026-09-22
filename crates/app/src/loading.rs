//! One asynchronous read per generation. Old replies cannot unlock new work.

use std::collections::{hash_map::Entry, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use feathermail_core::{AccountId, Core, NotificationCandidate};

#[derive(Default)]
pub(crate) struct NotificationReads(HashMap<AccountId, bool>);

impl NotificationReads {
    pub fn request(&mut self, account: &AccountId) -> bool {
        match self.0.entry(account.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(false);
                true
            }
            Entry::Occupied(mut entry) => {
                *entry.get_mut() = true;
                false
            }
        }
    }

    /// Whether another event arrived during this read. Call again only
    /// after the previous snapshot advanced the notification watermark.
    pub fn finish(&mut self, account: &AccountId) -> bool {
        self.0.remove(account).unwrap_or(false)
    }
}

#[derive(Clone)]
pub(crate) struct NotificationSnapshot {
    pub candidates: Vec<NotificationCandidate>,
    pub count: usize,
    pub watermark: i64,
}

impl std::fmt::Debug for NotificationSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NotificationSnapshot([redacted])")
    }
}

pub(crate) fn spawn_notification_read(
    reader: Arc<Mutex<Core>>,
    account: AccountId,
    after: Option<i64>,
    limit: usize,
    sink: impl FnOnce(Result<NotificationSnapshot, String>) + Send + 'static,
) {
    std::thread::spawn(move || {
        let result = (|| {
            let core = reader
                .lock()
                .map_err(|_| "Couldn’t read notifications".to_string())?;
            // A newly observed account establishes a baseline; it must
            // not announce the old inbox as mail that just arrived.
            let (candidates, count) = match after {
                Some(after) => (
                    core.notification_candidates(&account, after, limit)
                        .map_err(|e| e.message)?,
                    core.notification_candidate_count(&account, after)
                        .map_err(|e| e.message)?,
                ),
                None => (Vec::new(), 0),
            };
            let watermark = core
                .notification_watermark(&account)
                .map_err(|e| e.message)?;
            Ok(NotificationSnapshot {
                candidates,
                count,
                watermark,
            })
        })();
        sink(result);
    });
}

#[derive(Default)]
pub(crate) struct LoadGate {
    pending: Option<u64>,
    latest: Arc<AtomicU64>,
}

impl LoadGate {
    pub fn begin(&mut self, generation: u64) -> bool {
        if self.is_pending(generation) {
            return false;
        }
        self.pending = Some(generation);
        self.latest.store(generation, Ordering::Release);
        true
    }

    pub fn is_pending(&self, generation: u64) -> bool {
        self.pending == Some(generation)
    }

    pub fn finish(&mut self, generation: u64) -> bool {
        if !self.is_pending(generation) {
            return false;
        }
        self.pending = None;
        true
    }

    pub fn ticket(&self, generation: u64) -> ReadTicket {
        ReadTicket {
            generation,
            latest: Arc::clone(&self.latest),
        }
    }
}

pub(crate) struct ReadTicket {
    generation: u64,
    latest: Arc<AtomicU64>,
}

impl ReadTicket {
    pub fn is_current(&self) -> bool {
        self.latest.load(Ordering::Acquire) == self.generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_burst_starts_one_read_and_failure_allows_retry() {
        let mut gate = LoadGate::default();
        assert_eq!((0..100).filter(|_| gate.begin(7)).count(), 1);
        assert!(gate.finish(7));
        assert!(gate.begin(7));
    }

    #[test]
    fn folder_switch_starts_new_read_without_waiting_for_the_old_one() {
        let mut gate = LoadGate::default();
        assert!(gate.begin(1));
        let abandoned = gate.ticket(1);
        assert!(abandoned.is_current());
        assert!(gate.begin(2));
        assert!(
            !abandoned.is_current(),
            "queued work must skip its SQL after a switch"
        );
        assert!(!gate.finish(1));
        assert!(!gate.begin(2));
        assert!(gate.finish(2));
        assert!(gate.begin(2));
    }

    #[test]
    fn notification_bursts_coalesce_per_account_without_losing_a_followup() {
        let mut reads = NotificationReads::default();
        let a = AccountId("a".into());
        let b = AccountId("b".into());
        assert!(reads.request(&a));
        for _ in 0..100 {
            assert!(!reads.request(&a));
        }
        assert!(reads.request(&b));
        assert!(!reads.finish(&b));
        assert!(reads.finish(&a));
        assert!(reads.request(&a));
        assert!(!reads.finish(&a));
        assert!(reads.0.is_empty());
    }

    #[test]
    fn notification_read_never_blocks_the_caller_on_a_busy_core() {
        let reader = Arc::new(Mutex::new(Core::memory().unwrap()));
        let held = reader.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (returned_tx, returned_rx) = std::sync::mpsc::channel();
        let caller_reader = Arc::clone(&reader);
        let caller = std::thread::spawn(move || {
            spawn_notification_read(
                caller_reader,
                AccountId("missing".into()),
                Some(0),
                20,
                move |result| {
                    tx.send(result).unwrap();
                },
            );
            returned_tx.send(()).unwrap();
        });
        // Release the mutex even on a regression, so this fails in a
        // bounded time instead of hanging the entire test suite.
        let returned = returned_rx.recv_timeout(std::time::Duration::from_secs(3));
        let blocked = rx.try_recv().is_err();
        drop(held);
        caller.join().unwrap();
        assert!(returned.is_ok(), "notification read blocked the caller");
        assert!(blocked);
        assert!(rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap()
            .is_err());
    }

    #[test]
    fn notification_snapshots_redact_sender_and_subject() {
        let snapshot = NotificationSnapshot {
            candidates: vec![NotificationCandidate {
                thread_id: feathermail_core::ThreadId("t".into()),
                sender: "private@example.test".into(),
                subject: "PRIVATE_SUBJECT".into(),
                date: 1,
            }],
            count: 1,
            watermark: 1,
        };
        assert_eq!(format!("{snapshot:?}"), "NotificationSnapshot([redacted])");
    }
}
