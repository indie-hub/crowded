//! Durable native-delivery state. The legacy PTY mailroom is independent.
//! A stale-generation completion becomes uncertain and its receipt is discarded.
//! If directory sync fails after rename, memory tracks disk and the error names
//! the message; callers must reconcile it because durability is uncertain.
#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

/// Verbatim-moved session and hold rules, owned by [`crate::native_session`].
use crate::native_session::{
    CLAUDE_HOLD, DISCARDED, MOD_HOLD_PREFIX, PENDING_HOLD, STALE_HOLD, TOO_LARGE_HOLD,
    UNCONFIRMED_FAILED, UNCONFIRMED_HOLD, is_correctable_unconfirmed, is_final_hold,
    is_retryable_hold, is_stale_hold, is_unconfirmed_failed, same_launch_placeholder,
    uncertain_expired,
};
#[cfg(test)]
use crate::native_session::{
    DISCONNECTED_HOLD, UNCERTAIN_HOLD, is_unreported_placeholder, unreported_session,
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Binding {
    pub room: String,
    pub session: String,
    pub endpoint: String,
    pub generation: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    struct Fake {
        calls: Arc<AtomicUsize>,
        result: fn() -> AdapterResult,
    }
    impl Adapter for Fake {
        fn send(&self, _: Message) -> AdapterResult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            (self.result)()
        }
    }
    fn binding(room: &str, generation: u64) -> Binding {
        Binding {
            room: room.into(),
            session: "session".into(),
            endpoint: "endpoint".into(),
            generation,
        }
    }
    fn fake(calls: &Arc<AtomicUsize>, result: fn() -> AdapterResult) -> Arc<dyn Adapter> {
        Arc::new(Fake {
            calls: calls.clone(),
            result,
        })
    }

    struct Recording {
        ids: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Adapter for Recording {
        fn send(&self, message: Message) -> AdapterResult {
            self.ids.lock().unwrap().push(message.id);
            accepted()
        }
    }
    fn accepted() -> AdapterResult {
        AdapterResult::Accepted(Some("receipt".into()))
    }

    fn pending_binding(room: &str, generation: u64) -> Binding {
        Binding {
            room: room.into(),
            session: format!("session-{generation}"),
            endpoint: "endpoint".into(),
            generation,
        }
    }

    fn hold_of(outbox: &mut Outbox, id: &str) -> Option<String> {
        outbox
            .state
            .messages
            .iter()
            .find(|m| m.id == id)
            .and_then(|m| match &m.status {
                Status::Queued { hold } => hold.clone(),
                _ => None,
            })
    }

    fn stale_is_failed(outbox: &Outbox, id: &str) -> bool {
        outbox.state.messages.iter().any(|m| {
            m.id == id
                && m.status
                    == Status::Failed {
                        reason: STALE_HOLD.to_owned(),
                    }
        })
    }

    fn status_of(outbox: &Outbox, id: &str) -> Status {
        outbox
            .state
            .messages
            .iter()
            .find(|m| m.id == id)
            .unwrap_or_else(|| panic!("message {id} is missing"))
            .status
            .clone()
    }

    #[test]
    fn mail_saved_while_its_room_is_pending_is_held_and_never_sent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let bindings = HashMap::from([("a".to_owned(), binding("a", 1))]);
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        // The pending report lands before the mail: the mail is saved after.
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &["a".to_owned()],
                fake(&Arc::new(AtomicUsize::new(0)), accepted),
            )
            .unwrap();
        // Command order decides, not wall-clock time: no sleep needed.
        let id = outbox
            .enqueue("source".into(), binding("a", 1), "held mail".into())
            .unwrap()
            .id;
        let calls = Arc::new(AtomicUsize::new(0));
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &["a".to_owned()],
                fake(&calls, accepted),
            )
            .unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "nothing may be sent while pending"
        );
        assert_eq!(hold_of(&mut outbox, &id), Some(PENDING_HOLD.to_owned()));
        // Clearing the pending mark does not release the hold on its own;
        // only adopting the mail onto a binding does.
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(hold_of(&mut outbox, &id), Some(PENDING_HOLD.to_owned()));
    }

    #[test]
    fn pending_held_mail_is_adopted_onto_the_reported_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let bindings = HashMap::from([("a".to_owned(), binding("a", 1))]);
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &["a".to_owned()],
                fake(&Arc::new(AtomicUsize::new(0)), accepted),
            )
            .unwrap();
        // Command order decides, not wall-clock time: no sleep needed.
        let id = outbox
            .enqueue("source".into(), binding("a", 1), "held mail".into())
            .unwrap()
            .id;
        let calls = Arc::new(AtomicUsize::new(0));
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &["a".to_owned()],
                fake(&calls, accepted),
            )
            .unwrap();
        assert_eq!(hold_of(&mut outbox, &id), Some(PENDING_HOLD.to_owned()));
        let next = pending_binding("a", 2);
        outbox.release_pending("a", &next).unwrap();
        let bindings = HashMap::from([("a".to_owned(), next.clone())]);
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let message = outbox.state.messages.iter().find(|m| m.id == id).unwrap();
        assert_eq!(message.binding, next);
        assert_eq!(message.status, Status::Accepted);
    }

    #[test]
    fn mail_saved_before_the_pending_report_stays_stale_and_is_never_retargeted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let bindings = HashMap::from([("a".to_owned(), binding("a", 1))]);
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        let id = outbox
            .enqueue("source".into(), binding("a", 1), "old mail".into())
            .unwrap()
            .id;
        // Saved before the pending mark lands, even in the same millisecond:
        // command order decides, so the later retarget must leave it alone.
        let calls = Arc::new(AtomicUsize::new(0));
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &["a".to_owned()],
                fake(&calls, accepted),
            )
            .unwrap();
        // Saved before the report, so it belongs to the ended session.
        assert_eq!(hold_of(&mut outbox, &id), Some(STALE_HOLD.to_owned()));
        let next = pending_binding("a", 2);
        outbox.release_pending("a", &next).unwrap();
        let bindings = HashMap::from([("a".to_owned(), next)]);
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0, "old mail is never adopted");
        assert!(stale_is_failed(&outbox, &id));
    }

    /// The pending command itself holds the mail that is already queued: with
    /// no scheduling pass in between, a later report for the same session has
    /// nothing left to release, so mail saved before the mark never reaches
    /// the adapter.
    #[test]
    fn the_pending_command_holds_already_queued_mail_with_no_schedule_between() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let bindings = HashMap::from([("a".to_owned(), binding("a", 1))]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        let id = outbox
            .enqueue("source".into(), binding("a", 1), "old mail".into())
            .unwrap()
            .id;
        // The pending command lands on its own: the boundary classification
        // is what holds this mail, not a later schedule.
        outbox.set_pending(&["a".to_owned()]).unwrap();
        assert_eq!(hold_of(&mut outbox, &id), Some(STALE_HOLD.to_owned()));
        // The same session reports back. Its retarget only adopts mail held
        // for the pending signal, so this mail stays where it is.
        outbox.release_pending("a", &binding("a", 1)).unwrap();
        outbox.set_pending(&[]).unwrap();
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0, "old mail is never sent");
        assert!(stale_is_failed(&outbox, &id));
    }

    /// A hold that cannot reach disk still blocks the mail in memory: the
    /// pending command reports the failure, and the same-session clear that
    /// follows finds nothing it may release.
    #[test]
    fn a_failed_pending_save_keeps_old_mail_held_and_unsent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let bindings = HashMap::from([("a".to_owned(), binding("a", 1))]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        let id = outbox
            .enqueue("source".into(), binding("a", 1), "old mail".into())
            .unwrap()
            .id;
        // Point the state at a missing parent, so the next save fails.
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, b"not a directory").unwrap();
        outbox.path = blocked.join("outbox.json");
        assert!(
            outbox.set_pending(&["a".to_owned()]).is_err(),
            "the pending command reports the failure"
        );
        assert_eq!(
            hold_of(&mut outbox, &id),
            Some(STALE_HOLD.to_owned()),
            "the hold lands in memory even though it could not be written"
        );
        // The disk comes back; the same session reports and the mark clears.
        outbox.path = path;
        outbox.release_pending("a", &binding("a", 1)).unwrap();
        outbox.set_pending(&[]).unwrap();
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0, "old mail is never sent");
        let message = outbox.state.messages.iter().find(|m| m.id == id).unwrap();
        assert_ne!(
            message.status,
            Status::Accepted,
            "old mail is never marked accepted"
        );
        assert!(stale_is_failed(&outbox, &id));
    }

    #[test]
    fn retargeting_refuses_a_binding_for_another_room() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let bindings = HashMap::from([("a".to_owned(), binding("a", 1))]);
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &["a".to_owned()],
                fake(&Arc::new(AtomicUsize::new(0)), accepted),
            )
            .unwrap();
        // Command order decides, not wall-clock time: no sleep needed.
        let id = outbox
            .enqueue("source".into(), binding("a", 1), "held mail".into())
            .unwrap()
            .id;
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &["a".to_owned()],
                fake(&Arc::new(AtomicUsize::new(0)), accepted),
            )
            .unwrap();
        assert!(
            outbox
                .release_pending("a", &pending_binding("b", 2))
                .is_err()
        );
        let message = outbox.state.messages.iter().find(|m| m.id == id).unwrap();
        assert_eq!(message.binding, binding("a", 1));
        assert_eq!(hold_of(&mut outbox, &id), Some(PENDING_HOLD.to_owned()));
    }

    #[test]
    fn retargeting_onto_the_same_binding_releases_pending_held_mail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let bindings = HashMap::from([("a".to_owned(), binding("a", 1))]);
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &["a".to_owned()],
                fake(&Arc::new(AtomicUsize::new(0)), accepted),
            )
            .unwrap();
        // Command order decides, not wall-clock time: no sleep needed.
        outbox
            .enqueue("source".into(), binding("a", 1), "held mail".into())
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &["a".to_owned()],
                fake(&calls, accepted),
            )
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        outbox.release_pending("a", &binding("a", 1)).unwrap();
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    static RELEASE_SAVE_COUNT: AtomicUsize = AtomicUsize::new(0);

    fn count_release_saves(_: &Path) -> io::Result<()> {
        RELEASE_SAVE_COUNT.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// The release is ONE durable write: adopted rows and the dropped pending
    /// mark land together, and a reopen sees them.
    #[test]
    fn release_pending_adopts_and_drops_the_mark_in_one_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let bindings = HashMap::from([("a".to_owned(), binding("a", 1))]);
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &["a".to_owned()],
                fake(&Arc::new(AtomicUsize::new(0)), accepted),
            )
            .unwrap();
        let id = outbox
            .enqueue("source".into(), binding("a", 1), "held mail".into())
            .unwrap()
            .id;
        assert_eq!(hold_of(&mut outbox, &id), Some(PENDING_HOLD.to_owned()));
        assert!(outbox.pending.contains("a"));
        RELEASE_SAVE_COUNT.store(0, Ordering::SeqCst);
        outbox.sync_parent = count_release_saves;
        let next = binding("a", 2);
        assert_eq!(outbox.release_pending("a", &next).unwrap(), None);
        assert_eq!(RELEASE_SAVE_COUNT.load(Ordering::SeqCst), 1, "one write");
        assert!(!outbox.pending.contains("a"), "the pending mark is dropped");
        let row = outbox.state.messages.iter().find(|m| m.id == id).unwrap();
        assert_eq!(row.status, Status::Queued { hold: None });
        assert_eq!(row.binding, next);
        let saved = Outbox::startup_messages(&path);
        let row = saved.iter().find(|m| m.id == id).unwrap();
        assert_eq!(row.status, Status::Queued { hold: None });
        assert_eq!(row.binding, next);
    }

    /// A save error before the rename leaves both memory and the pending mark
    /// untouched: rows stay PENDING_HOLD and the caller can restore the room.
    #[test]
    fn release_pending_save_failure_keeps_rows_and_mark() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let bindings = HashMap::from([("a".to_owned(), binding("a", 1))]);
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &["a".to_owned()],
                fake(&Arc::new(AtomicUsize::new(0)), accepted),
            )
            .unwrap();
        let id = outbox
            .enqueue("source".into(), binding("a", 1), "held mail".into())
            .unwrap()
            .id;
        assert_eq!(hold_of(&mut outbox, &id), Some(PENDING_HOLD.to_owned()));
        fail_release_pending_at(&path);
        assert!(outbox.release_pending("a", &binding("a", 2)).is_err());
        assert_eq!(hold_of(&mut outbox, &id), Some(PENDING_HOLD.to_owned()));
        assert!(outbox.pending.contains("a"), "the room stays pending");
        let saved = Outbox::startup_messages(&path);
        let row = saved.iter().find(|m| m.id == id).unwrap();
        assert_eq!(
            row.status,
            Status::Queued {
                hold: Some(PENDING_HOLD.to_owned())
            }
        );
    }

    /// A directory-sync failure after the rename is a SUCCESS with a warning:
    /// the rows are adopted, the mark is dropped, and a later schedule does
    /// not stale-hold the mail.
    #[test]
    fn durability_uncertain_release_is_success_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let bindings = HashMap::from([("a".to_owned(), binding("a", 1))]);
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &["a".to_owned()],
                fake(&Arc::new(AtomicUsize::new(0)), accepted),
            )
            .unwrap();
        let id = outbox
            .enqueue("source".into(), binding("a", 1), "held mail".into())
            .unwrap()
            .id;
        outbox.sync_parent = |_| Err(io::Error::other("injected directory sync failure"));
        let warning = outbox.release_pending("a", &binding("a", 2)).unwrap();
        assert!(warning.is_some(), "a durability warning is reported");
        assert_eq!(hold_of(&mut outbox, &id), None, "the mail is adopted");
        assert!(
            !outbox.pending.contains("a"),
            "the mark is dropped, not restored"
        );
        outbox.sync_parent = sync_parent;
        let next = binding("a", 2);
        let bindings = HashMap::from([("a".to_owned(), next)]);
        let calls = Arc::new(AtomicUsize::new(0));
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the adopted mail is not stale-held"
        );
    }

    /// An adapter whose room can receive only after its mod registered.
    struct ModFake {
        ready: Arc<std::sync::atomic::AtomicBool>,
        calls: Arc<AtomicUsize>,
    }
    impl Adapter for ModFake {
        fn send(&self, _: Message) -> AdapterResult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.ready.load(Ordering::SeqCst) {
                return AdapterResult::Dropped(CLAUDE_HOLD.to_owned());
            }
            accepted()
        }
        fn ready(&self, _: &str) -> bool {
            self.ready.load(Ordering::SeqCst)
        }
    }

    /// Mail saved before a Claude mod connects is held, not lost: once the mod
    /// registers it is offered exactly once, while the room still has the
    /// launch's own unreported placeholder binding.
    #[test]
    fn startup_mail_held_for_a_missing_mod_is_delivered_once_it_registers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
        let startup = Binding {
            room: "a".to_owned(),
            session: unreported_session("a", 1),
            endpoint: "claude".to_owned(),
            generation: 1,
        };
        let startup_bindings = HashMap::from([("a".to_owned(), startup.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let adapter: Arc<dyn Adapter> = Arc::new(ModFake {
            ready: Arc::clone(&ready),
            calls: Arc::clone(&calls),
        });

        let id = outbox
            .enqueue("source".into(), startup, "house rules".into())
            .unwrap()
            .id;
        outbox
            .schedule(&startup_bindings, false, false, &[], Arc::clone(&adapter))
            .unwrap();
        assert_eq!(hold_of(&mut outbox, &id), Some(CLAUDE_HOLD.to_owned()));

        // While no mod is registered the held mail is not retried, and the
        // first attempt is not spent on a room that cannot receive it.
        outbox
            .schedule(&startup_bindings, false, false, &[], Arc::clone(&adapter))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // The mod registers in the same launch: the intro is offered once.
        ready.store(true, Ordering::SeqCst);
        outbox
            .schedule(&startup_bindings, false, false, &[], Arc::clone(&adapter))
            .unwrap();
        wait(&mut outbox, &startup_bindings);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let delivered = outbox
            .state
            .messages
            .iter()
            .find(|message| message.id == id)
            .expect("the intro is kept as history");
        assert_eq!(delivered.status, Status::Accepted);
        assert_eq!(delivered.binding, startup_bindings["a"]);

        // Accepted mail is never offered again.
        outbox
            .schedule(&startup_bindings, false, false, &[], adapter)
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// Mail held for one session or launch is never delivered to another: a
    /// relaunch on session B must not receive session A's held mail.
    #[test]
    fn held_mail_for_an_older_session_is_never_delivered_to_a_new_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
        let old = binding("a", 1);
        let old_bindings = HashMap::from([("a".to_owned(), old.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let id = outbox
            .enqueue("source".into(), old.clone(), "old mail".into())
            .unwrap()
            .id;
        outbox
            .schedule(&old_bindings, false, false, &[], fake(&calls, held))
            .unwrap();
        wait(&mut outbox, &old_bindings);
        assert_eq!(hold_of(&mut outbox, &id), Some(CLAUDE_HOLD.to_owned()));

        // The room relaunches on another session; its mod is live.
        let next = pending_binding("a", 2);
        let next_bindings = HashMap::from([("a".to_owned(), next)]);
        let delivered = Arc::new(AtomicUsize::new(0));
        outbox
            .schedule(
                &next_bindings,
                false,
                false,
                &[],
                fake(&delivered, accepted),
            )
            .unwrap();
        assert_eq!(
            delivered.load(Ordering::SeqCst),
            0,
            "old mail reached the new session"
        );
        assert_eq!(hold_of(&mut outbox, &id), Some(STALE_HOLD.to_owned()));
        assert_eq!(
            outbox
                .state
                .messages
                .iter()
                .find(|message| message.id == id)
                .unwrap()
                .binding,
            old
        );
    }

    /// An adapter that records the order it was asked to send in, and can be
    /// unreachable for exactly the first readiness check.
    struct OrderedFake {
        checks: AtomicUsize,
        order: std::sync::Mutex<Vec<String>>,
    }
    impl Adapter for OrderedFake {
        fn send(&self, message: Message) -> AdapterResult {
            self.order.lock().unwrap().push(message.text);
            accepted()
        }
        fn ready(&self, _: &str) -> bool {
            self.checks.fetch_add(1, Ordering::SeqCst) > 0
        }
    }

    /// While an older message is held the room is blocked: a newer message is
    /// never sent before it, even across a readiness change inside one pass.
    #[test]
    fn an_older_held_message_is_never_overtaken_by_newer_mail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
        let b = binding("a", 1);
        let bindings = HashMap::from([("a".to_owned(), b.clone())]);
        let held_calls = Arc::new(AtomicUsize::new(0));
        outbox
            .enqueue("source".into(), b.clone(), "older".into())
            .unwrap();
        outbox
            .schedule(&bindings, false, false, &[], fake(&held_calls, held))
            .unwrap();
        wait(&mut outbox, &bindings);
        outbox
            .enqueue("source".into(), b.clone(), "newer".into())
            .unwrap();
        let adapter = Arc::new(OrderedFake {
            checks: AtomicUsize::new(0),
            order: std::sync::Mutex::new(Vec::new()),
        });
        let as_adapter: Arc<dyn Adapter> = Arc::clone(&adapter) as Arc<dyn Adapter>;

        // The room cannot receive on the first look: nothing may go out, and
        // in particular the newer message must not overtake the older hold.
        outbox
            .schedule(&bindings, false, false, &[], Arc::clone(&as_adapter))
            .unwrap();
        assert!(
            outbox
                .state
                .messages
                .iter()
                .all(|message| message.status != Status::Sending),
            "newer mail was sent while the older message was held"
        );

        // The room can receive: the older message goes first, then the newer.
        outbox
            .schedule(&bindings, false, false, &[], Arc::clone(&as_adapter))
            .unwrap();
        wait(&mut outbox, &bindings);
        outbox
            .schedule(&bindings, false, false, &[], as_adapter)
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(
            *adapter.order.lock().unwrap(),
            vec!["older".to_owned(), "newer".to_owned()]
        );
    }

    fn held() -> AdapterResult {
        AdapterResult::Dropped(CLAUDE_HOLD.to_owned())
    }

    /// End to end through a real Claude inbox: an oversize message is refused
    /// before the mod sees it, ends Failed through the outbox, and the room's
    /// next message is delivered.
    #[cfg(unix)]
    #[test]
    fn an_oversize_claude_message_ends_failed_and_later_mail_delivers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let (inbox, mod_) = prepared_claude_inbox(dir.path());
        let b = binding("1", 1);
        let bindings = HashMap::from([("1".to_owned(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let adapter: Arc<dyn Adapter> = Arc::new(InboxAdapter {
            inbox: Arc::clone(&inbox),
            calls: Arc::clone(&calls),
        });
        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();

        let huge = "\"".repeat(40_000);
        let oversized = outbox.enqueue("s".into(), b.clone(), huge).unwrap().id;
        poll_mod(&mod_);
        outbox
            .schedule(&bindings, false, false, &[], Arc::clone(&adapter))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(
            status_of(&outbox, &oversized),
            Status::Failed {
                reason: TOO_LARGE_HOLD.to_owned()
            }
        );
        assert!(
            mod_.next_claim().is_none(),
            "an oversize message was offered to the mod"
        );

        let small = outbox.enqueue("s".into(), b, "small".into()).unwrap().id;
        poll_mod(&mod_);
        outbox
            .schedule(&bindings, false, false, &[], Arc::clone(&adapter))
            .unwrap();
        let claim = mod_.claim();
        assert_eq!(claim.text, "small");
        assert_eq!(mod_.receipt(&claim, "started", ""), 200);
        wait(&mut outbox, &bindings);
        assert_eq!(status_of(&outbox, &small), Status::Accepted);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// A message that may already have arrived is never resent, and it must
    /// not hold the room's later mail: nothing can settle it within a launch.
    #[test]
    fn newer_mail_behind_an_uncertain_message_is_still_sent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let mut outbox = Outbox::open(&path, 4, 4, 2).unwrap();
        let b = binding("a", 1);
        let bindings = HashMap::from([("a".to_owned(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let first = outbox
            .enqueue("s".into(), b.clone(), "first".into())
            .unwrap()
            .id;
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &[],
                fake(&calls, || AdapterResult::Uncertain),
            )
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(outbox.state.messages[0].status, Status::Uncertain);

        outbox.enqueue("s".into(), b, "second".into()).unwrap();
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(outbox.state.messages[1].status, Status::Sending);
        wait(&mut outbox, &bindings);
        assert_eq!(outbox.state.messages[1].status, Status::Accepted);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // The uncertain row survives a restart with its one attempt and is
        // never sent again.
        drop(outbox);
        let mut outbox = Outbox::open(&path, 4, 4, 2).unwrap();
        let first_row = outbox
            .state
            .messages
            .iter()
            .find(|m| m.id == first)
            .unwrap();
        assert_eq!(first_row.status, Status::Uncertain);
        assert_eq!(first_row.attempts.len(), 1);
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        outbox.collect(&bindings).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    fn dropped() -> AdapterResult {
        AdapterResult::Dropped("stopped".into())
    }
    fn wait(outbox: &mut Outbox, bindings: &HashMap<String, Binding>) {
        let completion = outbox.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        outbox.tx.send(completion).unwrap();
        outbox.collect(bindings).unwrap();
    }

    #[test]
    fn crash_before_send_and_after_acceptance_before_receipt_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([(b.room.clone(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        outbox
            .enqueue("source".into(), b.clone(), "hello".into())
            .unwrap();
        drop(outbox);
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        assert!(matches!(
            outbox.state.messages[0].status,
            Status::Queued { .. }
        ));
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        let _accepted_but_not_saved = outbox.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(outbox);
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        assert_eq!(outbox.state.messages[0].status, Status::Uncertain);
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn full_save_failure_and_corruption_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let mut outbox = Outbox::open(&path, 1, 1, 1).unwrap();
        outbox
            .enqueue("source".into(), b.clone(), "hello".into())
            .unwrap();
        assert!(
            outbox
                .enqueue("source".into(), b.clone(), "other".into())
                .is_err()
        );
        fs::remove_dir_all(dir.path()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        assert!(
            outbox
                .schedule(
                    &HashMap::from([(b.room.clone(), b)]),
                    false,
                    false,
                    &[],
                    fake(&calls, accepted)
                )
                .is_err()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        drop(outbox);
        fs::create_dir_all(dir.path()).unwrap();
        fs::write(&path, b"broken").unwrap();
        assert!(Outbox::open(&path, 1, 1, 1).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"broken");
    }

    #[test]
    fn pause_fuse_drop_hold_and_stale_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([(b.room.clone(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 3, 2, 2).unwrap();
        outbox
            .enqueue("source".into(), b.clone(), "one".into())
            .unwrap();
        outbox
            .schedule(&bindings, true, false, &[], fake(&calls, dropped))
            .unwrap();
        assert_eq!(
            outbox.state.messages[0].status,
            Status::Queued { hold: None }
        );
        outbox
            .schedule(&bindings, false, true, &[], fake(&calls, dropped))
            .unwrap();
        assert_eq!(
            outbox.state.messages[0].status,
            Status::Queued { hold: None }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, dropped))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert!(matches!(
            outbox.state.messages[0].status,
            Status::Queued { hold: Some(_) }
        ));
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, dropped))
            .unwrap();
        assert!(matches!(
            outbox.state.messages[0].status,
            Status::Queued { hold: Some(_) }
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let c = binding("b", 1);
        let mut bindings = bindings;
        bindings.insert(c.room.clone(), c.clone());
        outbox
            .enqueue("source".into(), c.clone(), "two".into())
            .unwrap();
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        bindings.insert(c.room.clone(), binding("b", 2));
        wait(&mut outbox, &bindings);
        assert_eq!(outbox.state.messages[1].status, Status::Accepted);
    }

    #[test]
    fn lanes_remain_ordered_and_independent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let a = binding("a", 1);
        let b = binding("b", 1);
        let bindings = HashMap::from([(a.room.clone(), a.clone()), (b.room.clone(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 4, 2, 2).unwrap();
        assert!(Outbox::open(&path, 4, 2, 2).is_err());
        outbox
            .enqueue("s".into(), a.clone(), "first".into())
            .unwrap();
        outbox.enqueue("s".into(), a, "second".into()).unwrap();
        outbox.enqueue("s".into(), b, "other".into()).unwrap();
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, dropped))
            .unwrap();
        while !outbox.active.is_empty() {
            wait(&mut outbox, &bindings);
        }
        assert!(matches!(
            outbox.state.messages[0].status,
            Status::Queued { hold: Some(_) }
        ));
        assert!(matches!(
            outbox.state.messages[1].status,
            Status::Queued { hold: None }
        ));
        assert!(matches!(
            outbox.state.messages[2].status,
            Status::Queued { hold: Some(_) }
        ));
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(
            outbox.state.messages[1].status,
            Status::Queued { hold: None }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn mail_for_an_earlier_launch_is_held_with_a_reason_and_does_not_block_or_fill_the_outbox() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let old = binding("a", 1);
        let new = binding("a", 2);
        let current = HashMap::from([(new.room.clone(), new.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 2, 4, 2).unwrap();
        let stale_one = outbox
            .enqueue("s".into(), old.clone(), "stale one".into())
            .unwrap()
            .id;
        let stale_two = outbox
            .enqueue("s".into(), old.clone(), "stale two".into())
            .unwrap()
            .id;
        // The outbox is full of live work until the launch changes.
        assert!(
            outbox
                .enqueue("s".into(), new.clone(), "fresh".into())
                .is_err()
        );

        outbox
            .schedule(&current, false, false, &[], fake(&calls, accepted))
            .unwrap();
        let held = Status::Queued {
            hold: Some(STALE_HOLD.to_owned()),
        };
        assert_eq!(status_of(&outbox, &stale_one), held);
        assert_eq!(status_of(&outbox, &stale_two), held);

        // Two stale messages and a capacity of two: fresh mail is still taken.
        let fresh = outbox
            .enqueue("s".into(), new.clone(), "fresh".into())
            .unwrap()
            .id;
        outbox
            .enqueue("s".into(), new.clone(), "fresh two".into())
            .unwrap();
        assert!(
            outbox
                .enqueue("s".into(), new.clone(), "too many".into())
                .is_err()
        );
        outbox
            .schedule(&current, false, false, &[], fake(&calls, accepted))
            .unwrap();
        // The stale mail does not stand in front of it, and is never sent.
        assert_eq!(outbox.state.messages[2].id, fresh);
        assert_eq!(outbox.state.messages[2].status, Status::Sending);
        wait(&mut outbox, &current);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let retired = Status::Failed {
            reason: STALE_HOLD.to_owned(),
        };
        assert_eq!(status_of(&outbox, &stale_one), retired);
        assert_eq!(status_of(&outbox, &stale_two), retired);

        // Both rows keep their terminal state across a restart and a schedule;
        // neither is offered again, even though live mail still can be.
        drop(outbox);
        let mut outbox = Outbox::open(&path, 4, 4, 2).unwrap();
        assert_eq!(status_of(&outbox, &stale_one), retired);
        assert_eq!(status_of(&outbox, &stale_two), retired);
        let after_restart = Arc::new(Recording {
            ids: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        outbox
            .schedule(&current, false, false, &[], after_restart.clone())
            .unwrap();
        assert_eq!(status_of(&outbox, &stale_one), retired);
        assert_eq!(status_of(&outbox, &stale_two), retired);
        let sent_ids = after_restart.ids.lock().unwrap();
        assert!(!sent_ids.contains(&stale_one), "stale row one was sent");
        assert!(!sent_ids.contains(&stale_two), "stale row two was sent");
    }

    #[test]
    fn mail_held_for_earlier_launches_has_its_own_bound_and_is_never_evicted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let old = binding("a", 1);
        let new = binding("a", 2);
        let current = HashMap::from([(new.room.clone(), new.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 4, 1, 2).unwrap();
        outbox.stale_held_limit = 2;
        outbox
            .enqueue("s".into(), old.clone(), "one".into())
            .unwrap();
        outbox
            .enqueue("s".into(), old.clone(), "two".into())
            .unwrap();
        outbox
            .schedule(&current, false, false, &[], fake(&calls, accepted))
            .unwrap();
        let error = outbox.enqueue("s".into(), new, "fresh".into()).unwrap_err();
        assert!(error.to_string().contains("earlier launches"), "{error}");
        // Refusing is the only effect: both held messages are still there.
        assert_eq!(outbox.state.messages.len(), 2);
        assert!(outbox.state.messages.iter().all(is_stale_hold));
    }

    #[cfg(unix)]
    #[test]
    fn the_lock_file_is_as_private_as_the_state_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        drop(Outbox::open(&path, 2, 2, 1).unwrap());
        assert_eq!(mode(&path.with_extension("lock")), 0o600);
        // A lock file left by an older build with looser permissions is tightened.
        fs::set_permissions(
            path.with_extension("lock"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        drop(Outbox::open(&path, 2, 2, 1).unwrap());
        assert_eq!(mode(&path.with_extension("lock")), 0o600);
    }

    #[test]
    fn accepted_mail_is_history_so_the_outbox_never_fills_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([(b.room.clone(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 2, 3, 1).unwrap();
        for n in 0..10 {
            outbox
                .enqueue("s".into(), b.clone(), format!("m{n}"))
                .unwrap();
            outbox
                .schedule(&bindings, false, false, &[], fake(&calls, accepted))
                .unwrap();
            wait(&mut outbox, &bindings);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 10);
        // Only the newest three finished messages are kept.
        assert_eq!(outbox.state.messages.len(), 3);
        assert_eq!(outbox.state.messages[2].text, "m9");

        // Restarting keeps that: more than the capacity still goes through.
        drop(outbox);
        let mut outbox = Outbox::open(&path, 2, 3, 1).unwrap();
        for n in 10..16 {
            outbox
                .enqueue("s".into(), b.clone(), format!("m{n}"))
                .unwrap();
            outbox
                .schedule(&bindings, false, false, &[], fake(&calls, accepted))
                .unwrap();
            wait(&mut outbox, &bindings);
        }
        assert_eq!(outbox.state.messages.len(), 3);

        // Work that is not finished is never evicted to make room.
        outbox
            .enqueue("s".into(), b.clone(), "live one".into())
            .unwrap();
        outbox
            .enqueue("s".into(), b.clone(), "live two".into())
            .unwrap();
        assert!(
            outbox
                .enqueue("s".into(), b.clone(), "no room".into())
                .is_err()
        );
        assert!(outbox.state.messages.iter().any(|m| m.text == "live one"));
        assert!(outbox.state.messages.iter().any(|m| m.text == "live two"));
    }

    /// A room that stops receiving can reach its own bound while other rooms
    /// keep sending; refusing changes nothing already saved.
    #[test]
    fn one_rooms_live_backlog_is_refused_without_touching_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let a = binding("a", 1);
        let b = binding("b", 1);
        let mut outbox = Outbox::open(&path, PER_ROOM_LIVE_LIMIT * 2, 100, 1).unwrap();
        let mut ids = Vec::new();
        for n in 0..PER_ROOM_LIVE_LIMIT {
            ids.push(
                outbox
                    .enqueue("s".into(), a.clone(), format!("m{n}"))
                    .unwrap()
                    .id,
            );
        }

        // The refusal must not touch what is already saved, so compare the
        // whole file immediately around it, then parse it for the fields the
        // bound depends on.
        let before = fs::read(&path).unwrap();
        let error = outbox
            .enqueue("s".into(), a.clone(), "one too many".into())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("room a already has 32 unsent messages"),
            "{error}"
        );
        let after = fs::read(&path).unwrap();
        assert_eq!(after, before, "a refusal rewrote the outbox");

        let saved: State = serde_json::from_slice(&after).unwrap();
        assert_eq!(saved.messages.len(), PER_ROOM_LIVE_LIMIT);
        assert_eq!(
            saved.sequences.get("a"),
            Some(&(PER_ROOM_LIVE_LIMIT as u64)),
            "a refusal took a sequence number"
        );
        for id in &ids {
            assert!(
                saved.messages.iter().any(|m| m.id == *id),
                "{id} was dropped"
            );
        }
        assert!(
            saved
                .messages
                .iter()
                .all(|m| matches!(m.status, Status::Queued { hold: None }))
        );

        outbox
            .enqueue("s".into(), b.clone(), "still welcome".into())
            .unwrap();
    }

    /// Resolving one row frees the room's slot: the bound counts live rows on
    /// disk, not a tally remembered in memory.
    #[test]
    fn a_room_regains_its_bound_when_one_row_is_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let a = binding("a", 1);
        let mut outbox = Outbox::open(&path, PER_ROOM_LIVE_LIMIT + 1, 100, 1).unwrap();
        outbox.set_pending(&["a".to_owned()]).unwrap();
        let mut ids = Vec::new();
        for n in 0..PER_ROOM_LIVE_LIMIT {
            ids.push(
                outbox
                    .enqueue("s".into(), a.clone(), format!("m{n}"))
                    .unwrap()
                    .id,
            );
        }
        assert!(
            outbox
                .enqueue("s".into(), a.clone(), "blocked".into())
                .is_err()
        );

        let first = ids[0].clone();
        let (hash, hold) = held_row(&outbox, &first);
        outbox.discard("a", &first, &hash, &hold).unwrap();
        outbox
            .enqueue("s".into(), a.clone(), "later".into())
            .unwrap();
        assert_eq!(outbox.state.messages.len(), PER_ROOM_LIVE_LIMIT + 1);
        assert_eq!(
            status_of(&outbox, &first),
            Status::Failed {
                reason: DISCARDED.to_owned()
            }
        );
    }

    /// An acknowledged row is history and frees the room's slot through the
    /// receipt path the router uses; every id it held is still there.
    #[test]
    fn a_room_regains_its_bound_when_one_row_is_acknowledged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let a = binding("a", 1);
        let bindings = HashMap::from([(a.room.clone(), a.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, PER_ROOM_LIVE_LIMIT * 2, 100, 1).unwrap();
        let mut ids = Vec::new();
        for n in 0..PER_ROOM_LIVE_LIMIT {
            ids.push(
                outbox
                    .enqueue("s".into(), a.clone(), format!("m{n}"))
                    .unwrap()
                    .id,
            );
        }
        assert!(
            outbox
                .enqueue("s".into(), a.clone(), "blocked".into())
                .is_err()
        );

        // One row goes out and its receipt arrives.
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let accepted = ids
            .iter()
            .find(|id| status_of(&outbox, id) == Status::Accepted)
            .expect("one row was accepted")
            .clone();
        outbox
            .acknowledge(&accepted, &a, &row_hash(&outbox, &accepted))
            .unwrap();
        assert_eq!(status_of(&outbox, &accepted), Status::Acknowledged);

        outbox
            .enqueue("s".into(), a.clone(), "later".into())
            .unwrap();
        for id in &ids {
            assert!(
                outbox.state.messages.iter().any(|m| &m.id == id),
                "{id} was dropped"
            );
        }
        // The room is full again with the replacement row.
        assert!(
            outbox
                .enqueue("s".into(), a.clone(), "again".into())
                .is_err()
        );
    }

    /// The bound is derived from saved rows, so a reopen cannot forget that a
    /// room is full.
    #[test]
    fn a_full_room_is_still_full_after_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let a = binding("a", 1);
        let b = binding("b", 1);
        {
            let mut outbox = Outbox::open(&path, PER_ROOM_LIVE_LIMIT * 2, 100, 1).unwrap();
            for n in 0..PER_ROOM_LIVE_LIMIT {
                outbox
                    .enqueue("s".into(), a.clone(), format!("m{n}"))
                    .unwrap();
            }
        }

        let mut reopened = Outbox::open(&path, PER_ROOM_LIVE_LIMIT * 2, 100, 1).unwrap();
        let error = reopened
            .enqueue("s".into(), a.clone(), "one too many".into())
            .unwrap_err();
        assert!(
            error.to_string().contains("already has 32 unsent messages"),
            "{error}"
        );
        reopened
            .enqueue("s".into(), b.clone(), "still welcome".into())
            .unwrap();
    }

    /// Mail from an earlier launch never holds its room: it is not live work.
    #[test]
    fn stale_mail_for_a_room_does_not_count_toward_its_bound() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let old = binding("a", 1);
        let new = binding("a", 2);
        let current = HashMap::from([(new.room.clone(), new.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, PER_ROOM_LIVE_LIMIT * 2, 100, 1).unwrap();
        for n in 0..PER_ROOM_LIVE_LIMIT {
            outbox
                .enqueue("s".into(), old.clone(), format!("m{n}"))
                .unwrap();
        }
        outbox
            .schedule(&current, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert!(outbox.state.messages.iter().all(is_stale_hold));

        outbox.enqueue("s".into(), new, "fresh".into()).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn accepted_history_is_trimmed_when_a_reopened_outbox_takes_new_mail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([(b.room.clone(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        {
            let mut outbox = Outbox::open(&path, 50, 50, 1).unwrap();
            for n in 0..8 {
                outbox
                    .enqueue("s".into(), b.clone(), format!("m{n}"))
                    .unwrap();
                outbox
                    .schedule(&bindings, false, false, &[], fake(&calls, accepted))
                    .unwrap();
                wait(&mut outbox, &bindings);
            }
            assert_eq!(outbox.state.messages.len(), 8);
        }
        // An older run with a larger history left more than this run allows.
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        outbox.enqueue("s".into(), b, "new".into()).unwrap();
        assert_eq!(outbox.state.messages.len(), 3);
    }

    #[test]
    fn a_message_whose_save_was_not_confirmed_is_never_sent_and_fails_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([(b.room.clone(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
        outbox.sync_parent = |_| Err(io::Error::other("injected directory sync failure"));
        let error = outbox
            .enqueue("s".into(), b.clone(), "maybe saved".into())
            .unwrap_err();
        // The error names the message, so a caller can reconcile instead of retrying.
        let detail = error
            .get_ref()
            .unwrap()
            .downcast_ref::<DurabilityUncertain>()
            .unwrap();
        let id = detail.id.clone();
        let held = Status::Queued {
            hold: Some(UNCONFIRMED_HOLD.to_owned()),
        };
        assert_eq!(outbox.state.messages[0].id, id);
        assert_eq!(outbox.state.messages[0].status, held);

        // Later passes send nothing.
        outbox.sync_parent = sync_parent;
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(outbox.state.messages[0].status, held);

        // The next open makes the never-sent hold terminal, once, and it is
        // still never sent.
        drop(outbox);
        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
        assert_eq!(outbox.state.messages[0].id, id);
        assert_eq!(
            outbox.state.messages[0].status,
            Status::Failed {
                reason: UNCONFIRMED_HOLD.to_owned()
            }
        );
        assert_eq!(outbox.state.counters.failed, 1);
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        drop(outbox);
        let reopened = Outbox::open(&path, 4, 4, 1).unwrap();
        assert_eq!(reopened.state.counters.failed, 1, "re-counted");
    }

    #[test]
    fn a_save_that_only_fails_the_last_directory_sync_is_reported_as_success_and_sent_once() {
        use std::sync::atomic::AtomicBool;
        static FAIL_NEXT: AtomicBool = AtomicBool::new(false);
        static SECOND_SAVE: AtomicUsize = AtomicUsize::new(0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([(b.room.clone(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
        FAIL_NEXT.store(true, Ordering::SeqCst);
        SECOND_SAVE.store(0, Ordering::SeqCst);
        // Succeeds on the first save of the enqueue, fails on the release.
        outbox.sync_parent = |_| {
            if FAIL_NEXT.load(Ordering::SeqCst) && SECOND_SAVE.fetch_add(1, Ordering::SeqCst) == 1 {
                return Err(io::Error::other("injected"));
            }
            Ok(())
        };
        let id = outbox
            .enqueue("s".into(), b.clone(), "once".into())
            .unwrap()
            .id;
        assert_eq!(outbox.state.messages[0].id, id);
        assert_eq!(
            outbox.state.messages[0].status,
            Status::Queued { hold: None }
        );
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_release_that_fails_before_the_file_is_replaced_leaves_the_message_held_and_reports_it() {
        use std::sync::Mutex as StdMutex;
        static VANISH: StdMutex<Option<PathBuf>> = StdMutex::new(None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([(b.room.clone(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
        *VANISH.lock().unwrap() = Some(dir.path().join("state"));
        // After the first save the directory disappears, so the release cannot be written.
        outbox.sync_parent = |_| {
            if let Some(gone) = VANISH.lock().unwrap().take() {
                fs::remove_dir_all(gone).unwrap();
            }
            Ok(())
        };
        let error = outbox
            .enqueue("s".into(), b.clone(), "stuck".into())
            .unwrap_err();
        assert!(
            error
                .get_ref()
                .is_none_or(|inner| !inner.is::<DurabilityUncertain>())
        );
        // It is held in memory and never sent.
        assert_eq!(
            outbox.state.messages[0].status,
            Status::Queued {
                hold: Some(UNCONFIRMED_HOLD.to_owned())
            }
        );
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap_or_default();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn only_a_matching_uncertain_message_can_be_settled_and_settling_frees_its_lane() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([(b.room.clone(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 4, 4, 2).unwrap();
        let first = outbox
            .enqueue("s".into(), b.clone(), "first".into())
            .unwrap()
            .id;
        outbox
            .enqueue("s".into(), b.clone(), "second".into())
            .unwrap();
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &[],
                fake(&calls, || AdapterResult::Uncertain),
            )
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(outbox.state.messages[0].status, Status::Uncertain);
        let hash = outbox.state.messages[0].hash.clone();

        // The second message is not held behind the uncertain one.
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(outbox.state.messages[1].status, Status::Sending);
        wait(&mut outbox, &bindings);
        assert_eq!(outbox.state.messages[1].status, Status::Accepted);

        // Wrong evidence settles nothing.
        let accepted_outcome = || Resolution::Accepted(Some("receipt".into()));
        assert!(
            outbox
                .resolve("missing", &b, &hash, accepted_outcome())
                .is_err()
        );
        assert!(
            outbox
                .resolve(&first, &binding("a", 2), &hash, accepted_outcome())
                .is_err()
        );
        assert!(
            outbox
                .resolve(&first, &b, "wrong hash", accepted_outcome())
                .is_err()
        );
        assert_eq!(outbox.state.messages[0].status, Status::Uncertain);

        outbox
            .resolve(&first, &b, &hash, accepted_outcome())
            .unwrap();
        assert_eq!(outbox.state.messages[0].status, Status::Accepted);
        assert_eq!(outbox.state.messages[0].receipt.as_deref(), Some("receipt"));
        // A replay with the same outcome re-saves the row so a partial save can
        // land; a different outcome is still refused.
        outbox
            .resolve(&first, &b, &hash, accepted_outcome())
            .expect("the same settle must replay");
        assert!(
            outbox
                .resolve(
                    &first,
                    &b,
                    &hash,
                    Resolution::Accepted(Some("other".into()))
                )
                .is_err(),
            "a different outcome must not overwrite a settled row"
        );

        // Settling resent nothing: one attempt for the first, one for the second.
        assert_eq!(outbox.state.messages[0].attempts.len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// A late 'started' receipt settles an Uncertain row Accepted exactly once
    /// with a single adapter call, and the settlement survives a reopen; a
    /// late 'held' receipt settles Failed with the mod's reason.
    #[test]
    fn a_late_receipt_settles_an_uncertain_row_once_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([(b.room.clone(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 4, 4, 2).unwrap();
        let id = outbox
            .enqueue("s".into(), b.clone(), "late".into())
            .unwrap()
            .id;
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &[],
                fake(&calls, || AdapterResult::Uncertain),
            )
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(outbox.state.messages[0].status, Status::Uncertain);
        let hash = outbox.state.messages[0].hash.clone();

        outbox
            .resolve(
                &id,
                &b,
                &hash,
                Resolution::Accepted(Some("submitted".into())),
            )
            .unwrap();
        assert_eq!(outbox.state.messages[0].status, Status::Accepted);
        assert_eq!(outbox.state.messages[0].attempts.len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        drop(outbox);
        let mut outbox = Outbox::open(&path, 4, 4, 2).unwrap();
        assert_eq!(outbox.state.messages[0].status, Status::Accepted);
        assert_eq!(outbox.state.messages[0].attempts.len(), 1);

        let held = outbox
            .enqueue("s".into(), b.clone(), "slow hold".into())
            .unwrap()
            .id;
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &[],
                fake(&calls, || AdapterResult::Uncertain),
            )
            .unwrap();
        wait(&mut outbox, &bindings);
        let held_hash = outbox
            .state
            .messages
            .iter()
            .find(|m| m.id == held)
            .unwrap()
            .hash
            .clone();
        outbox
            .resolve(
                &held,
                &b,
                &held_hash,
                Resolution::Failed("prompt is open".into()),
            )
            .unwrap();
        assert!(matches!(
            outbox
                .state
                .messages
                .iter()
                .find(|m| m.id == held)
                .unwrap()
                .status,
            Status::Failed { .. }
        ));
    }

    /// A resolve whose directory sync fails after the file was replaced leaves
    /// the row Accepted in memory. The same settle replays, re-saves and reports
    /// Ok, so the router drops the evidence only after it durably landed.
    #[test]
    fn resolve_replays_after_a_partial_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([(b.room.clone(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
        let id = outbox
            .enqueue("s".into(), b.clone(), "late".into())
            .unwrap()
            .id;
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &[],
                fake(&calls, || AdapterResult::Uncertain),
            )
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(outbox.state.messages[0].status, Status::Uncertain);
        let hash = outbox.state.messages[0].hash.clone();
        let resolution = || Resolution::Accepted(Some("submitted".into()));

        outbox.sync_parent = |_| Err(io::Error::other("injected directory sync failure"));
        let error = outbox.resolve(&id, &b, &hash, resolution()).unwrap_err();
        assert!(
            error
                .get_ref()
                .unwrap()
                .downcast_ref::<DurabilityUncertain>()
                .is_some()
        );
        assert_eq!(
            outbox.state.messages[0].status,
            Status::Accepted,
            "memory tracks the renamed file"
        );

        outbox.sync_parent = sync_parent;
        outbox
            .resolve(&id, &b, &hash, resolution())
            .expect("resolve must replay after a partial save");
        assert_eq!(outbox.state.messages[0].status, Status::Accepted);
        drop(outbox);
        let reopened = Outbox::open(&path, 4, 4, 1).unwrap();
        assert_eq!(reopened.state.messages[0].status, Status::Accepted);
        assert_eq!(
            reopened.state.messages[0].receipt.as_deref(),
            Some("submitted")
        );
        assert_eq!(reopened.state.messages[0].attempts.len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "settling never resends");
    }

    /// Mail the mod never collected is held, not uncertain: it never reached
    /// the room. A later schedule offers it once when the room can receive.
    #[test]
    fn an_uncollected_mod_hold_is_retried_once_when_the_room_returns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([(b.room.clone(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
        let mut message = message_with_hold("a", 1, Some(crate::native_session::UNCOLLECTED_HOLD));
        message.binding = b.clone();
        message.hash = format!("{:x}", Sha256::digest(message.text.as_bytes()));
        let id = message.id.clone();
        let mut state = outbox.state.clone();
        state.messages.push(message);
        outbox.update(state, &id).unwrap();
        drop(outbox);

        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the uncollected mail is offered again once"
        );
        assert_eq!(outbox.state.messages[0].status, Status::Accepted);
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "and never sent twice");
    }

    #[test]
    fn uncertain_mail_of_an_earlier_launch_does_not_hold_this_launchs_mail() {
        let dir = tempfile::tempdir().unwrap();
        let mut outbox = Outbox::open(&dir.path().join("outbox.json"), 3, 2, 1).unwrap();
        let old_launch = Binding {
            session: "gone".into(),
            ..binding("a", 1)
        };
        let current = Binding {
            session: "live".into(),
            ..binding("a", 2)
        };
        let bindings = HashMap::from([("a".to_owned(), current.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        // A persisted message of an earlier launch that may already have arrived.
        let old = outbox
            .enqueue("s".into(), old_launch, "old".into())
            .unwrap()
            .id;
        let mut state = outbox.state.clone();
        state.messages[0].status = Status::Uncertain;
        outbox.update(state, &old).unwrap();
        // This launch's startup intro, then F4.
        outbox
            .enqueue("s".into(), current.clone(), "intro".into())
            .unwrap();
        outbox
            .enqueue("s".into(), current.clone(), "f4".into())
            .unwrap();
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(outbox.state.messages[0].status, Status::Uncertain);
        assert_eq!(outbox.state.messages[1].status, Status::Accepted);
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(outbox.state.messages[2].status, Status::Accepted);
        // The old message stays uncertain and is never resent.
        assert_eq!(outbox.state.messages[0].status, Status::Uncertain);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn uncertain_mail_of_this_launch_does_not_hold_newer_mail() {
        let dir = tempfile::tempdir().unwrap();
        let mut outbox = Outbox::open(&dir.path().join("outbox.json"), 3, 2, 1).unwrap();
        let current = Binding {
            session: "live".into(),
            ..binding("a", 2)
        };
        let bindings = HashMap::from([("a".to_owned(), current.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        outbox
            .enqueue("s".into(), current.clone(), "uncertain".into())
            .unwrap();
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &[],
                fake(&calls, || AdapterResult::Uncertain),
            )
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(outbox.state.messages[0].status, Status::Uncertain);
        outbox.enqueue("s".into(), current, "later".into()).unwrap();
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(outbox.state.messages[0].status, Status::Uncertain);
        assert_eq!(outbox.state.messages[1].status, Status::Accepted);
        assert_eq!(outbox.state.messages[0].attempts.len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// Mail an older build held behind an uncertain message was never sent, so
    /// it is released and sent instead of staying held forever.
    #[test]
    fn mail_held_behind_an_uncertain_message_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let mut outbox = Outbox::open(&dir.path().join("outbox.json"), 3, 2, 1).unwrap();
        let b = binding("a", 1);
        let bindings = HashMap::from([("a".to_owned(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let id = outbox
            .enqueue("s".into(), b.clone(), "held".into())
            .unwrap()
            .id;
        let mut state = outbox.state.clone();
        state.messages[0].status = Status::Queued {
            hold: Some(UNCERTAIN_HOLD.to_owned()),
        };
        outbox.update(state, &id).unwrap();
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(outbox.state.messages[0].status, Status::Sending);
        wait(&mut outbox, &bindings);
        assert_eq!(outbox.state.messages[0].status, Status::Accepted);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn uncertain_mail_does_not_hold_another_rooms_mail() {
        let dir = tempfile::tempdir().unwrap();
        let mut outbox = Outbox::open(&dir.path().join("outbox.json"), 4, 4, 2).unwrap();
        let a = binding("a", 1);
        let b = binding("b", 1);
        let bindings = HashMap::from([("a".to_owned(), a.clone()), ("b".to_owned(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        outbox.enqueue("s".into(), a, "lost".into()).unwrap();
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &[],
                fake(&calls, || AdapterResult::Uncertain),
            )
            .unwrap();
        wait(&mut outbox, &bindings);
        outbox.enqueue("s".into(), b, "other".into()).unwrap();
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(outbox.state.messages[0].status, Status::Uncertain);
        assert_eq!(outbox.state.messages[1].status, Status::Accepted);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn acknowledged_history_is_bounded_and_receipts_are_bound() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([(b.room.clone(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 1, 1, 1).unwrap();
        for text in ["first", "second"] {
            let id = outbox
                .enqueue("s".into(), b.clone(), text.into())
                .unwrap()
                .id;
            outbox
                .schedule(&bindings, false, false, &[], fake(&calls, accepted))
                .unwrap();
            wait(&mut outbox, &bindings);
            let hash = outbox
                .state
                .messages
                .iter()
                .find(|m| m.id == id)
                .unwrap()
                .hash
                .clone();
            assert!(outbox.acknowledge(&id, &binding("a", 2), &hash).is_err());
            assert!(outbox.acknowledge(&id, &b, "wrong hash").is_err());
            outbox.acknowledge(&id, &b, &hash).unwrap();
        }
        assert_eq!(outbox.state.messages.len(), 1);
        assert_eq!(outbox.state.messages[0].text, "second");
    }

    #[test]
    fn history_never_evicts_undelivered_messages() {
        let dir = tempfile::tempdir().unwrap();
        let mut outbox = Outbox::open(&dir.path().join("outbox.json"), 8, 1, 2).unwrap();
        for (room, text) in [("u", "uncertain"), ("s", "sending"), ("q", "queued")] {
            outbox
                .enqueue("source".into(), binding(room, 1), text.into())
                .unwrap();
        }
        let mut state = outbox.state.clone();
        state.messages[0].status = Status::Uncertain;
        state.messages[1].status = Status::Sending;
        outbox.update(state, "setup").unwrap();
        for text in ["first history", "second history"] {
            let b = binding("history", 1);
            let id = outbox
                .enqueue("source".into(), b.clone(), text.into())
                .unwrap()
                .id;
            let mut state = outbox.state.clone();
            let item = state.messages.iter_mut().find(|m| m.id == id).unwrap();
            item.status = Status::Accepted;
            let hash = item.hash.clone();
            outbox.update(state, &id).unwrap();
            outbox.acknowledge(&id, &b, &hash).unwrap();
        }
        for (text, status) in [
            ("uncertain", Status::Uncertain),
            ("sending", Status::Sending),
            ("queued", Status::Queued { hold: None }),
        ] {
            assert!(
                outbox
                    .state
                    .messages
                    .iter()
                    .any(|m| m.text == text && m.status == status)
            );
        }
    }

    #[test]
    fn binding_panic_and_uncertain_lane_guards() {
        let dir = tempfile::tempdir().unwrap();
        let mut outbox = Outbox::open(&dir.path().join("outbox.json"), 8, 1, 2).unwrap();
        let stale = binding("a", 1);
        let current = binding("a", 2);
        let bindings = HashMap::from([(current.room.clone(), current.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        outbox
            .enqueue("s".into(), stale.clone(), "first".into())
            .unwrap();
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        // A message for another launch is held with a reason, not sent.
        assert_eq!(
            outbox.state.messages[0].status,
            Status::Queued {
                hold: Some(STALE_HOLD.to_owned())
            }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // An adapter that panics leaves the message uncertain, and the mail
        // behind it still goes out.
        let second = outbox
            .enqueue("s".into(), current.clone(), "second".into())
            .unwrap()
            .id;
        let third = outbox
            .enqueue("s".into(), current, "third".into())
            .unwrap()
            .id;
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &[],
                fake(&calls, || panic!("adapter")),
            )
            .unwrap();
        wait(&mut outbox, &bindings);
        let status_of = |outbox: &Outbox, id: &str| {
            outbox
                .state
                .messages
                .iter()
                .find(|m| m.id == id)
                .unwrap()
                .status
                .clone()
        };
        assert_eq!(status_of(&outbox, &second), Status::Uncertain);
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(status_of(&outbox, &third), Status::Sending);
        wait(&mut outbox, &bindings);
        assert_eq!(status_of(&outbox, &third), Status::Accepted);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn directory_sync_failure_keeps_persisted_state_and_prevents_send() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([(b.room.clone(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 2, 1, 1).unwrap();
        let id = outbox.enqueue("s".into(), b, "keep me".into()).unwrap().id;
        outbox.sync_parent = |_| Err(io::Error::other("injected directory sync failure"));
        let error = outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap_err();
        let detail = error
            .get_ref()
            .unwrap()
            .downcast_ref::<DurabilityUncertain>()
            .unwrap();
        assert_eq!(detail.id, id);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(outbox.state.messages[0].status, Status::Sending);
        let disk: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(&outbox.state).unwrap(), disk);
        drop(outbox);
        let reopened = Outbox::open(&path, 2, 1, 1).unwrap();
        assert_eq!(reopened.state.messages[0].id, id);
        assert_eq!(reopened.state.messages[0].text, "keep me");
        assert_eq!(reopened.state.messages[0].status, Status::Uncertain);
    }

    /// Decision table for the native session and hold rules: one row per hold
    /// reason and one row per 0.46.x bug, over the current predicates. Step C
    /// moves these predicates verbatim into native_session.rs; this table
    /// stays green through every move.
    fn message_with_hold(room: &str, generation: u64, hold: Option<&str>) -> Message {
        Message {
            id: format!("row-{room}-{generation}"),
            source: "table".into(),
            destination: room.into(),
            binding: Binding {
                room: room.into(),
                session: "session".into(),
                endpoint: "endpoint".into(),
                generation,
            },
            text: "row".into(),
            hash: "row".into(),
            created_ms: 0,
            sequence: 1,
            attempts: Vec::new(),
            receipt: None,
            status: Status::Queued {
                hold: hold.map(str::to_owned),
            },
        }
    }

    #[test]
    fn hold_reasons_classify_stale_and_retryable() {
        struct Row {
            hold: Option<&'static str>,
            retryable: bool,
            stale: bool,
        }
        let rows = [
            Row {
                hold: None,
                retryable: false,
                stale: false,
            },
            Row {
                hold: Some(STALE_HOLD),
                retryable: false,
                stale: true,
            },
            Row {
                hold: Some(PENDING_HOLD),
                retryable: false,
                stale: false,
            },
            Row {
                hold: Some(CLAUDE_HOLD),
                retryable: true,
                stale: false,
            },
            Row {
                hold: Some(UNCERTAIN_HOLD),
                retryable: true,
                stale: false,
            },
            Row {
                hold: Some(UNCONFIRMED_HOLD),
                retryable: false,
                stale: false,
            },
            Row {
                hold: Some(crate::native_session::UNCOLLECTED_HOLD),
                retryable: true,
                stale: false,
            },
            Row {
                hold: Some(DISCONNECTED_HOLD),
                retryable: true,
                stale: false,
            },
            // A reason the mod supplied is namespaced, so it is never retried
            // even when it spells an internal hold.
            Row {
                hold: Some("Claude mod: no Claude mod connected"),
                retryable: false,
                stale: false,
            },
        ];
        for row in rows {
            let message = message_with_hold("a", 1, row.hold);
            assert_eq!(
                is_stale_hold(&message),
                row.stale,
                "stale for {:?}",
                row.hold
            );
            assert_eq!(
                is_retryable_hold(row.hold.unwrap_or("")),
                row.retryable,
                "retryable for {:?}",
                row.hold
            );
        }
    }

    #[test]
    fn ab39d84_first_report_keeps_its_launch_generation() {
        // The launch placeholder names one launch, never a session; the real
        // session that replaces it on the first report keeps the launch
        // generation, so mail saved against the placeholder still belongs to
        // this launch and a later session switch takes a new generation.
        assert_eq!(unreported_session("1", 5), "unreported-1-5");
        let placeholder = Binding {
            room: "1".into(),
            session: unreported_session("1", 5),
            endpoint: "claude".into(),
            generation: 5,
        };
        assert!(is_unreported_placeholder(&placeholder));
        let reported = Binding {
            room: "1".into(),
            session: "8c3f4b96-3b74-4021-9f83-2c3d4e5f6071".into(),
            endpoint: "claude".into(),
            generation: 5,
        };
        assert!(!is_unreported_placeholder(&reported));
        struct Row {
            held: Binding,
            current: Binding,
            same_launch: bool,
        }
        let rows = [
            // First report keeps the generation: the placeholder's mail moves.
            Row {
                held: placeholder.clone(),
                current: reported.clone(),
                same_launch: true,
            },
            // Older generation: mail belongs to a launch that is gone.
            Row {
                held: placeholder.clone(),
                current: Binding {
                    generation: 6,
                    ..reported.clone()
                },
                same_launch: false,
            },
            // A real session is never a launch placeholder.
            Row {
                held: reported.clone(),
                current: reported.clone(),
                same_launch: false,
            },
            // Another room is another launch even with the same generation.
            Row {
                held: placeholder.clone(),
                current: Binding {
                    room: "2".into(),
                    ..reported.clone()
                },
                same_launch: false,
            },
        ];
        for row in rows {
            assert_eq!(
                same_launch_placeholder(&row.held, &row.current),
                row.same_launch,
                "held {:?} current {:?}",
                row.held,
                row.current
            );
        }
    }

    #[test]
    fn retarget_never_moves_mail_for_another_launch_83c281b() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let current = binding("a", 1);
        let bindings = HashMap::from([("a".to_owned(), current.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
        // Mail saved before the pending mark: the mark holds it as stale.
        let old = outbox
            .enqueue("source".into(), current.clone(), "old".into())
            .unwrap()
            .id;
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &["a".to_owned()],
                fake(&calls, accepted),
            )
            .unwrap();
        assert_eq!(hold_of(&mut outbox, &old), Some(STALE_HOLD.to_owned()));
        // Mail saved while the mark is set: held for the next session.
        let new = outbox
            .enqueue("source".into(), current.clone(), "new".into())
            .unwrap()
            .id;
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &["a".to_owned()],
                fake(&calls, accepted),
            )
            .unwrap();
        assert_eq!(hold_of(&mut outbox, &new), Some(PENDING_HOLD.to_owned()));
        // A new generation adopts only the pending-held mail.
        let next = pending_binding("a", 2);
        outbox.release_pending("a", &next).unwrap();
        for (id, expected, want) in [
            (
                &old,
                Status::Failed {
                    reason: STALE_HOLD.to_owned(),
                },
                &current,
            ),
            (&new, Status::Queued { hold: None }, &next),
        ] {
            let message = outbox
                .state
                .messages
                .iter()
                .find(|message| &message.id == id)
                .unwrap();
            assert_eq!(message.status, expected, "status for {id}");
            assert_eq!(&message.binding, want, "binding for {id}");
        }
        // ...and the stale mail is never sent: only the adopted mail goes out.
        let live = HashMap::from([("a".to_owned(), next)]);
        outbox
            .schedule(&live, false, false, &[], fake(&calls, accepted))
            .unwrap();
        wait(&mut outbox, &live);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// A gate adapter: not ready until its mod registers, then accepts.
    struct Gate {
        ready: Arc<std::sync::atomic::AtomicBool>,
        calls: Arc<AtomicUsize>,
    }

    impl Adapter for Gate {
        fn send(&self, _: Message) -> AdapterResult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.ready.load(Ordering::SeqCst) {
                return accepted();
            }
            AdapterResult::Dropped(CLAUDE_HOLD.to_owned())
        }

        fn ready(&self, _: &str) -> bool {
            self.ready.load(Ordering::SeqCst)
        }
    }

    #[test]
    fn retryable_hold_reoffered_once_mod_ready_e069509() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let startup = Binding {
            room: "a".to_owned(),
            session: unreported_session("a", 1),
            endpoint: "claude".to_owned(),
            generation: 1,
        };
        let bindings = HashMap::from([("a".to_owned(), startup.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let adapter: Arc<dyn Adapter> = Arc::new(Gate {
            ready: Arc::clone(&ready),
            calls: Arc::clone(&calls),
        });
        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
        let id = outbox
            .enqueue("source".into(), startup, "house rules".into())
            .unwrap()
            .id;
        // No mod: the first attempt is not spent, the mail is held, and it is
        // never retried while the mod is missing.
        outbox
            .schedule(&bindings, false, false, &[], Arc::clone(&adapter))
            .unwrap();
        assert_eq!(hold_of(&mut outbox, &id), Some(CLAUDE_HOLD.to_owned()));
        outbox
            .schedule(&bindings, false, false, &[], Arc::clone(&adapter))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        // The mod registers: offered exactly once more, then accepted.
        ready.store(true, Ordering::SeqCst);
        outbox
            .schedule(&bindings, false, false, &[], Arc::clone(&adapter))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // ...and never re-sent afterwards.
        outbox
            .schedule(&bindings, false, false, &[], Arc::clone(&adapter))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// An adapter that drops its first attempt as disconnected and then
    /// accepts, recording what it was asked to send.
    struct WedgeFake {
        attempted: AtomicUsize,
        order: std::sync::Mutex<Vec<String>>,
    }

    impl Adapter for WedgeFake {
        fn send(&self, message: Message) -> AdapterResult {
            self.order.lock().unwrap().push(message.text);
            if self.attempted.fetch_add(1, Ordering::SeqCst) == 0 {
                return AdapterResult::Dropped(DISCONNECTED_HOLD.to_owned());
            }
            accepted()
        }
    }

    /// A row wedged as disconnected is offered again once the room can take
    /// mail, and the mail behind it follows in order.
    #[test]
    fn a_disconnected_head_is_reoffered_and_later_mail_follows_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let mut outbox = Outbox::open(&path, 4, 4, 4).unwrap();
        let b = binding("a", 1);
        let bindings = HashMap::from([("a".to_owned(), b.clone())]);
        let adapter = Arc::new(WedgeFake {
            attempted: AtomicUsize::new(0),
            order: std::sync::Mutex::new(Vec::new()),
        });
        let as_adapter: Arc<dyn Adapter> = Arc::clone(&adapter) as Arc<dyn Adapter>;

        let head = outbox
            .enqueue("s".into(), b.clone(), "head".into())
            .unwrap()
            .id;
        outbox
            .schedule(&bindings, false, false, &[], Arc::clone(&as_adapter))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(
            hold_of(&mut outbox, &head),
            Some(DISCONNECTED_HOLD.to_owned())
        );

        let later = outbox.enqueue("s".into(), b, "later".into()).unwrap().id;
        outbox
            .schedule(&bindings, false, false, &[], Arc::clone(&as_adapter))
            .unwrap();
        wait(&mut outbox, &bindings);
        outbox
            .schedule(&bindings, false, false, &[], as_adapter)
            .unwrap();
        wait(&mut outbox, &bindings);

        assert_eq!(
            *adapter.order.lock().unwrap(),
            vec!["head", "head", "later"]
        );
        assert_eq!(
            outbox
                .state
                .messages
                .iter()
                .find(|message| message.id == head)
                .unwrap()
                .status,
            Status::Accepted
        );
        assert_eq!(
            outbox
                .state
                .messages
                .iter()
                .find(|message| message.id == later)
                .unwrap()
                .status,
            Status::Accepted
        );
    }

    /// An adapter for a room that has not registered its mod: nothing may be
    /// attempted until it can receive.
    struct NotReadyFake {
        calls: Arc<AtomicUsize>,
    }

    impl Adapter for NotReadyFake {
        fn send(&self, _: Message) -> AdapterResult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            accepted()
        }

        fn ready(&self, _: &str) -> bool {
            false
        }
    }

    /// The first attempt is never spent on a room that cannot take it.
    #[test]
    fn a_first_attempt_to_a_not_ready_room_is_not_made() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let mut outbox = Outbox::open(&path, 4, 4, 4).unwrap();
        let b = binding("a", 1);
        let bindings = HashMap::from([("a".to_owned(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let adapter: Arc<dyn Adapter> = Arc::new(NotReadyFake {
            calls: Arc::clone(&calls),
        });
        let id = outbox.enqueue("s".into(), b, "hello".into()).unwrap().id;

        outbox
            .schedule(&bindings, false, false, &[], Arc::clone(&adapter))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(hold_of(&mut outbox, &id), Some(CLAUDE_HOLD.to_owned()));

        // The visible hold is retried once the room is ready, not while it is
        // not: no attempt is spent either way.
        outbox
            .schedule(&bindings, false, false, &[], adapter)
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    /// Mail behind a room that cannot receive is never left queued with no
    /// visible reason.
    #[test]
    fn later_mail_behind_a_not_ready_room_carries_a_visible_hold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let mut outbox = Outbox::open(&path, 4, 4, 4).unwrap();
        let b = binding("a", 1);
        let bindings = HashMap::from([("a".to_owned(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let adapter: Arc<dyn Adapter> = Arc::new(NotReadyFake {
            calls: Arc::clone(&calls),
        });
        let first = outbox
            .enqueue("s".into(), b.clone(), "one".into())
            .unwrap()
            .id;
        let second = outbox.enqueue("s".into(), b, "two".into()).unwrap().id;
        // Mail saved against this launch's own unreported placeholder is this
        // room's mail too: it must not wait without a visible reason either.
        let startup = Binding {
            room: "a".to_owned(),
            session: unreported_session("a", 1),
            endpoint: "endpoint".to_owned(),
            generation: 1,
        };
        let third = outbox
            .enqueue("s".into(), startup, "three".into())
            .unwrap()
            .id;

        outbox
            .schedule(&bindings, false, false, &[], Arc::clone(&adapter))
            .unwrap();
        for id in [&first, &second, &third] {
            assert!(
                hold_of(&mut outbox, id).is_some(),
                "row {id} was left queued with no visible reason"
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    /// A non-final non-OpenCode hold keeps blocking its lane exactly as before:
    /// Codex's own "inspect before retry" reason, routing failures and unknown
    /// older reasons are not final-hold decisions, so later mail must not pass
    /// a head that is known not to have been sent.
    #[test]
    fn a_non_final_held_head_still_blocks_later_mail() {
        for reason in [
            "Codex room binding changed; inspect before retry",
            "the Codex room process is no longer running; mail was not sent",
            "native routing is unavailable",
            "an older build stored this reason",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("outbox.json");
            let mut outbox = Outbox::open(&path, 4, 4, 2).unwrap();
            let b = binding("a", 1);
            let bindings = HashMap::from([("a".to_owned(), b.clone())]);
            let calls = Arc::new(AtomicUsize::new(0));
            let head = outbox
                .enqueue("s".into(), b.clone(), "head".into())
                .unwrap()
                .id;
            outbox
                .schedule(
                    &bindings,
                    false,
                    false,
                    &[],
                    Arc::new(DroppingFake {
                        calls: Arc::clone(&calls),
                        reason: reason.to_owned(),
                    }),
                )
                .unwrap();
            wait(&mut outbox, &bindings);
            assert_eq!(
                hold_of(&mut outbox, &head),
                Some(reason.to_owned()),
                "hold {reason}"
            );

            let later = outbox.enqueue("s".into(), b, "later".into()).unwrap().id;
            outbox
                .schedule(&bindings, false, false, &[], fake(&calls, accepted))
                .unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 1, "hold {reason}");
            assert_eq!(
                outbox
                    .state
                    .messages
                    .iter()
                    .find(|message| message.id == later)
                    .unwrap()
                    .status,
                Status::Queued { hold: None },
                "hold {reason}"
            );
        }
    }

    /// An adapter that drops every message with one fixed reason.
    struct DroppingFake {
        calls: Arc<AtomicUsize>,
        reason: String,
    }

    impl Adapter for DroppingFake {
        fn send(&self, _: Message) -> AdapterResult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            AdapterResult::Dropped(self.reason.clone())
        }
    }

    /// A hold nothing can clear - the mod refused the prompt, the message was
    /// too large, its save was unconfirmed - stays visible and is never tried
    /// again, but it must not strand the mail behind it.
    #[test]
    fn a_final_held_head_does_not_block_later_mail() {
        for reason in [
            format!("{MOD_HOLD_PREFIX}prompt is open"),
            format!("{MOD_HOLD_PREFIX}held the prompt"),
            TOO_LARGE_HOLD.to_owned(),
            UNCONFIRMED_HOLD.to_owned(),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("outbox.json");
            let mut outbox = Outbox::open(&path, 4, 4, 2).unwrap();
            let b = binding("a", 1);
            let bindings = HashMap::from([("a".to_owned(), b.clone())]);
            let calls = Arc::new(AtomicUsize::new(0));
            let head = outbox
                .enqueue("s".into(), b.clone(), "head".into())
                .unwrap()
                .id;
            outbox
                .schedule(
                    &bindings,
                    false,
                    false,
                    &[],
                    Arc::new(DroppingFake {
                        calls: Arc::clone(&calls),
                        reason: reason.clone(),
                    }),
                )
                .unwrap();
            wait(&mut outbox, &bindings);
            assert_eq!(hold_of(&mut outbox, &head), Some(reason.clone()));

            let later = outbox.enqueue("s".into(), b, "later".into()).unwrap().id;
            outbox
                .schedule(&bindings, false, false, &[], fake(&calls, accepted))
                .unwrap();
            wait(&mut outbox, &bindings);

            assert_eq!(calls.load(Ordering::SeqCst), 2, "hold {reason}");
            let head_row = outbox
                .state
                .messages
                .iter()
                .find(|message| message.id == head)
                .unwrap();
            assert_eq!(head_row.attempts.len(), 1, "hold {reason}");
            assert_eq!(
                head_row.status,
                Status::Queued {
                    hold: Some(reason.clone())
                },
                "hold {reason}"
            );
            assert_eq!(
                outbox
                    .state
                    .messages
                    .iter()
                    .find(|message| message.id == later)
                    .unwrap()
                    .status,
                Status::Accepted,
                "hold {reason}"
            );
        }
    }

    /// An adapter that hands mail to a room's real Claude inbox.
    #[cfg(unix)]
    struct InboxAdapter {
        inbox: Arc<crate::claude_inbox::ClaudeInbox>,
        calls: Arc<AtomicUsize>,
    }

    #[cfg(unix)]
    impl Adapter for InboxAdapter {
        fn send(&self, message: Message) -> AdapterResult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inbox.deliver(&message)
        }

        fn ready(&self, _: &str) -> bool {
            self.inbox.open_for_delivery()
        }
    }

    /// A Claude inbox prepared for room 1 with a registered fake mod, so a
    /// test can drive the real adapter instead of a stub.
    #[cfg(unix)]
    fn prepared_claude_inbox(
        dir: &Path,
    ) -> (
        Arc<crate::claude_inbox::ClaudeInbox>,
        crate::claude_inbox::FakeMod,
    ) {
        use crate::claude_inbox::{ClaudeInbox, FakeMod, bootstrap_file};

        let inbox = Arc::new(ClaudeInbox::start().unwrap());
        inbox.prepare(dir, 1, 1).unwrap();
        let raw = std::fs::read(bootstrap_file(dir, 1).unwrap()).unwrap();
        let connection: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        let mod_ = FakeMod::register(
            connection["url"].as_str().unwrap(),
            connection["token"].as_str().unwrap(),
        );
        (inbox, mod_)
    }

    /// Refreshes the fake mod's liveness right before a schedule, so a loaded
    /// test runner cannot make the room look disconnected.
    #[cfg(unix)]
    fn poll_mod(mod_: &crate::claude_inbox::FakeMod) {
        let _ = mod_.next_status();
    }

    /// End to end through a real Claude inbox: a message the mod claimed and
    /// held with a reason that spells an internal hold is stored namespaced, is
    /// never offered again across passes and a reopen, and later mail to the
    /// same room is delivered.
    #[cfg(unix)]
    #[test]
    fn a_claimed_mod_held_row_is_never_reoffered_end_to_end() {
        use crate::claude_inbox::{ClaudeInbox, FakeMod, bootstrap_file};

        for held_reason in [CLAUDE_HOLD, DISCONNECTED_HOLD] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("outbox.json");
            let inbox = Arc::new(ClaudeInbox::start().unwrap());
            inbox.prepare(dir.path(), 1, 1).unwrap();
            let raw = std::fs::read(bootstrap_file(dir.path(), 1).unwrap()).unwrap();
            let connection: serde_json::Value = serde_json::from_slice(&raw).unwrap();
            let mod_ = FakeMod::register(
                connection["url"].as_str().unwrap(),
                connection["token"].as_str().unwrap(),
            );
            let b = binding("1", 1);
            let bindings = HashMap::from([("1".to_owned(), b.clone())]);
            let calls = Arc::new(AtomicUsize::new(0));
            let adapter: Arc<dyn Adapter> = Arc::new(InboxAdapter {
                inbox: Arc::clone(&inbox),
                calls: Arc::clone(&calls),
            });
            let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();

            let head = outbox
                .enqueue("s".into(), b.clone(), "head".into())
                .unwrap()
                .id;
            outbox
                .schedule(&bindings, false, false, &[], Arc::clone(&adapter))
                .unwrap();
            let claim = mod_.claim();
            assert_eq!(claim.text, "head");
            assert_eq!(mod_.receipt(&claim, "held", held_reason), 200);
            wait(&mut outbox, &bindings);
            assert_eq!(
                outbox
                    .state
                    .messages
                    .iter()
                    .find(|message| message.id == head)
                    .unwrap()
                    .status,
                Status::Failed {
                    reason: format!("{MOD_HOLD_PREFIX}{held_reason}")
                },
                "held reason {held_reason}"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1);

            // Later passes never offer the claimed message again.
            for _ in 0..2 {
                assert!(mod_.next_claim().is_none());
                outbox
                    .schedule(&bindings, false, false, &[], Arc::clone(&adapter))
                    .unwrap();
                assert_eq!(calls.load(Ordering::SeqCst), 1);
                assert!(
                    mod_.next_claim().is_none(),
                    "the claimed head was offered again: {held_reason}"
                );
            }

            // A later message to the same room is delivered.
            let later = outbox
                .enqueue("s".into(), b.clone(), "later".into())
                .unwrap()
                .id;
            assert!(mod_.next_claim().is_none());
            outbox
                .schedule(&bindings, false, false, &[], Arc::clone(&adapter))
                .unwrap();
            let claim = mod_.claim();
            assert_eq!(claim.text, "later");
            assert_eq!(mod_.receipt(&claim, "started", ""), 200);
            wait(&mut outbox, &bindings);
            assert_eq!(
                outbox
                    .state
                    .messages
                    .iter()
                    .find(|message| message.id == later)
                    .unwrap()
                    .status,
                Status::Accepted
            );
            assert_eq!(calls.load(Ordering::SeqCst), 2);

            // Neither does a reopen.
            drop(outbox);
            let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
            for _ in 0..2 {
                assert!(mod_.next_claim().is_none());
                outbox
                    .schedule(&bindings, false, false, &[], Arc::clone(&adapter))
                    .unwrap();
                assert_eq!(calls.load(Ordering::SeqCst), 2);
                assert!(
                    mod_.next_claim().is_none(),
                    "a reopen offered the claimed head again: {held_reason}"
                );
            }
        }
    }

    /// Pending mail is still sent by a retarget, so it keeps its place: later
    /// mail must not overtake it.
    #[test]
    fn a_pending_held_head_still_blocks_later_mail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let mut outbox = Outbox::open(&path, 4, 4, 2).unwrap();
        let b = binding("a", 1);
        let bindings = HashMap::from([("a".to_owned(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let head = outbox
            .enqueue("s".into(), b.clone(), "head".into())
            .unwrap()
            .id;
        let later = outbox.enqueue("s".into(), b, "later".into()).unwrap().id;
        outbox.set_hold(&head, PENDING_HOLD).unwrap();

        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(hold_of(&mut outbox, &head), Some(PENDING_HOLD.to_owned()));
        assert_eq!(
            outbox
                .state
                .messages
                .iter()
                .find(|message| message.id == later)
                .unwrap()
                .status,
            Status::Queued { hold: None }
        );
    }

    /// Rows saved by an older build can hold an internal-looking reason
    /// verbatim. They are never re-offered: their generation is older than the
    /// launch that loads them, so they become stale instead.
    #[test]
    fn a_legacy_internal_looking_hold_at_an_older_generation_is_never_sent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let old = binding("a", 1);
        let current = binding("a", 2);
        let bindings = HashMap::from([("a".to_owned(), current)]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 4, 4, 4).unwrap();
        let wedge = outbox
            .enqueue("s".into(), old.clone(), "wedge".into())
            .unwrap()
            .id;
        let intro = outbox.enqueue("s".into(), old, "intro".into()).unwrap().id;
        outbox.set_hold(&wedge, DISCONNECTED_HOLD).unwrap();
        outbox.set_hold(&intro, CLAUDE_HOLD).unwrap();
        drop(outbox);

        // The rows are persisted; a new launch loads them at a newer
        // generation of the same session.
        let mut outbox = Outbox::open(&path, 4, 4, 4).unwrap();
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        for id in [&wedge, &intro] {
            assert_eq!(hold_of(&mut outbox, id), Some(STALE_HOLD.to_owned()));
        }
    }

    #[test]
    fn room_number_reaches_mod_through_files_7245fc1() {
        // The Claude mod sandbox has no process global, so the mod resolves
        // its room number from its per-room connection file, which carries the
        // numeric room. (The mod side is pinned by the node deliver tests;
        // this row pins the Rust side of the contract.)
        let cwd = tempfile::tempdir().unwrap();
        // Bound past the reads: dropping an inbox removes its files.
        let one = crate::claude_inbox::ClaudeInbox::start().unwrap();
        let two = crate::claude_inbox::ClaudeInbox::start().unwrap();
        one.prepare(cwd.path(), 1, 7).unwrap();
        two.prepare(cwd.path(), 2, 7).unwrap();
        for room in [1_usize, 2] {
            let raw = std::fs::read(crate::claude_inbox::bootstrap_file(cwd.path(), room).unwrap())
                .unwrap();
            let connection: serde_json::Value = serde_json::from_slice(&raw).unwrap();
            assert_eq!(connection["room"], room);
            assert_ne!(connection["url"].as_str().unwrap_or(""), "");
            assert_ne!(connection["token"].as_str().unwrap_or(""), "");
        }
        let first =
            std::fs::read(crate::claude_inbox::bootstrap_file(cwd.path(), 1).unwrap()).unwrap();
        let second =
            std::fs::read(crate::claude_inbox::bootstrap_file(cwd.path(), 2).unwrap()).unwrap();
        assert_ne!(first, second, "each room gets its own connection");
    }

    /// Counters are additive state: an outbox written before they existed must
    /// still open, with every row intact and zero counts.
    #[test]
    fn an_old_outbox_file_loads_with_zero_counters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let bound = serde_json::to_value(binding("a", 1)).unwrap();
        let hash = format!("{:x}", Sha256::digest(b"old"));
        let row = |id: &str, status: serde_json::Value| {
            serde_json::json!({
                "id": id,
                "source": "sender",
                "destination": "a",
                "binding": bound,
                "text": "old",
                "hash": hash,
                "created_ms": 1u128,
                "sequence": 1u64,
                "attempts": [],
                "receipt": null,
                "status": status,
            })
        };
        let old = serde_json::json!({
            "messages": [
                row("queued", serde_json::json!({"Queued": {"hold": null}})),
                row("sending", serde_json::Value::String("Sending".into())),
                row("accepted", serde_json::Value::String("Accepted".into())),
                row("acknowledged", serde_json::Value::String("Acknowledged".into())),
                row("uncertain", serde_json::Value::String("Uncertain".into())),
                row("failed", serde_json::json!({"Failed": {"reason": "old failure"}})),
            ],
            "sequences": {"a": 1},
        });
        fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();

        let outbox = Outbox::open(&path, 10, 10, 4).unwrap();
        assert_eq!(outbox.state.counters, Counters::default());
        let statuses = outbox
            .state
            .messages
            .iter()
            .map(|m| m.status.clone())
            .collect::<Vec<_>>();
        assert_eq!(statuses.len(), 6);
        assert_eq!(statuses[1], Status::Uncertain, "Sending recovers on open");
        assert!(statuses.contains(&Status::Accepted));
        assert!(statuses.contains(&Status::Acknowledged));
        assert!(statuses.contains(&Status::Failed {
            reason: "old failure".into()
        }));
    }

    /// Legacy never-sent holds are released exactly once on load: the verbatim
    /// reasons become Failed and are saved, a non-legacy hold on another room is
    /// untouched, and the room's next mail still goes out.
    #[test]
    fn legacy_never_sent_holds_fail_on_open_and_later_mail_still_delivers() {
        fn status_of(outbox: &Outbox, id: &str) -> Status {
            outbox
                .state
                .messages
                .iter()
                .find(|message| message.id == id)
                .unwrap()
                .status
                .clone()
        }
        const LEGACY: [&str; 8] = [
            "OpenCode request was not sent; inspect the binding before retry",
            "native room is not bound",
            "native room binding changed; inspect before retry",
            "Codex room is not bound",
            "Codex room binding changed; inspect before retry",
            "the Codex room process is no longer running; mail was not sent",
            "the codex queue command was not started; inspect the room before retry",
            "native routing is unavailable",
        ];

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let a = binding("a", 1);
        let b = binding("b", 1);
        let row = |id: &str, bound: &Binding, hold: &str| {
            serde_json::json!({
                "id": id,
                "source": "s",
                "destination": bound.room,
                "binding": bound,
                "text": "old",
                "hash": format!("{:x}", Sha256::digest(b"old")),
                "created_ms": 0u128,
                "sequence": 1u64,
                "attempts": [],
                "receipt": null,
                "status": {"Queued": {"hold": hold}},
            })
        };
        let mut messages: Vec<serde_json::Value> = LEGACY
            .iter()
            .enumerate()
            .map(|(index, reason)| row(&format!("r{index}"), &a, reason))
            .collect();
        messages.push(row("other", &b, "an older build stored this reason"));
        let old = serde_json::json!({
            "messages": messages,
            "sequences": {"a": 9, "b": 1},
        });
        fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();

        let mut outbox = Outbox::open(&path, 16, 16, 1).unwrap();
        for index in 0..LEGACY.len() {
            let id = format!("r{index}");
            assert!(
                matches!(status_of(&outbox, &id), Status::Failed { .. }),
                "{id}"
            );
        }
        assert_eq!(
            status_of(&outbox, "other"),
            Status::Queued {
                hold: Some("an older build stored this reason".into())
            }
        );
        assert_eq!(outbox.state.counters.failed, 8);

        let bindings = HashMap::from([("a".to_owned(), a.clone()), ("b".to_owned(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let next = outbox.enqueue("s".into(), a, "new".into()).unwrap().id;
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(status_of(&outbox, &next), Status::Accepted);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            status_of(&outbox, "other"),
            Status::Queued {
                hold: Some("an older build stored this reason".into())
            }
        );

        drop(outbox);
        let reopened = Outbox::open(&path, 16, 16, 1).unwrap();
        assert_eq!(reopened.state.counters.failed, 8);
        assert!(reopened.state.messages.iter().any(|m| m.id == "r0"
            && m.status
                == Status::Failed {
                    reason: LEGACY[0].into()
                }));
    }

    /// Never-sent holds of every current kind end Failed on open, saved once;
    /// retryable, pending and stale holds are left alone.
    #[test]
    fn never_sent_holds_of_every_kind_fail_on_open_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let bound = binding("a", 1);
        let row = |id: &str, hold: Option<&str>| {
            serde_json::json!({
                "id": id,
                "source": "s",
                "destination": "a",
                "binding": bound,
                "text": "old",
                "hash": format!("{:x}", Sha256::digest(b"old")),
                "created_ms": 0u128,
                "sequence": 1u64,
                "attempts": [],
                "receipt": null,
                "status": {"Queued": {"hold": hold}},
            })
        };
        let legacy = "native routing is unavailable";
        let mod_refusal = format!("{MOD_HOLD_PREFIX}prompt is open");
        let mod_empty = format!("{MOD_HOLD_PREFIX}held the prompt");
        let old = serde_json::json!({
            "messages": [
                row("too-large", Some(TOO_LARGE_HOLD)),
                row("mod", Some(&mod_refusal)),
                row("mod-empty", Some(&mod_empty)),
                row("unconfirmed", Some(UNCONFIRMED_HOLD)),
                row("legacy", Some(legacy)),
                row("retryable", Some(CLAUDE_HOLD)),
                row("pending", Some(PENDING_HOLD)),
                row("stale", Some(STALE_HOLD)),
                row("unheld", None),
            ],
            "sequences": {"a": 9},
        });
        fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();

        // Two in-flight slots: the retryable row and the new room's message
        // must both be offered in the same pass.
        let mut outbox = Outbox::open(&path, 16, 16, 2).unwrap();
        for (id, reason) in [
            ("too-large", TOO_LARGE_HOLD),
            ("mod", mod_refusal.as_str()),
            ("mod-empty", mod_empty.as_str()),
            ("unconfirmed", UNCONFIRMED_HOLD),
            ("legacy", legacy),
        ] {
            assert_eq!(
                status_of(&outbox, id),
                Status::Failed {
                    reason: reason.to_owned()
                },
                "{id}"
            );
        }
        for (id, hold) in [
            ("retryable", CLAUDE_HOLD),
            ("pending", PENDING_HOLD),
            ("stale", STALE_HOLD),
        ] {
            assert_eq!(
                status_of(&outbox, id),
                Status::Queued {
                    hold: Some(hold.to_owned())
                },
                "{id}"
            );
        }
        assert_eq!(status_of(&outbox, "unheld"), Status::Queued { hold: None });
        assert_eq!(outbox.state.counters.failed, 5);

        // A pass that really sends never offers a migrated row: only the
        // retryable hold and a new message on another room reach the adapter.
        let other = binding("b", 1);
        let bindings = HashMap::from([
            ("a".to_owned(), bound.clone()),
            ("b".to_owned(), other.clone()),
        ]);
        let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let adapter: Arc<dyn Adapter> = Arc::new(Recording {
            ids: Arc::clone(&recorded),
        });
        let fresh = outbox.enqueue("s".into(), other, "new".into()).unwrap().id;
        outbox
            .schedule(&bindings, false, false, &[], Arc::clone(&adapter))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !outbox.active.is_empty() {
            outbox.collect(&bindings).unwrap();
            assert!(Instant::now() < deadline, "sends did not settle");
            thread::sleep(Duration::from_millis(5));
        }
        let sent = recorded.lock().unwrap().clone();
        assert!(
            sent.contains(&fresh),
            "the new message was not sent: {sent:?}"
        );
        for migrated in ["too-large", "mod", "mod-empty", "unconfirmed", "legacy"] {
            assert!(
                !sent.iter().any(|id| id == migrated),
                "{migrated} was sent: {sent:?}"
            );
        }

        // The sending pass also retired the stale row and delivered the
        // retryable one; compare with the counter after it, so only a second
        // migration could change it.
        let settled = outbox.state.counters.failed;
        drop(outbox);
        let reopened = Outbox::open(&path, 16, 16, 1).unwrap();
        assert_eq!(reopened.state.counters.failed, settled, "re-counted");
        assert_eq!(
            status_of(&reopened, "mod"),
            Status::Failed {
                reason: mod_refusal
            }
        );
        assert_eq!(status_of(&reopened, "retryable"), Status::Accepted);
    }

    /// A legacy final hold and a new oversize send through the real Claude
    /// inbox both end Failed, and stay so after a reopen.
    #[cfg(unix)]
    #[test]
    fn a_legacy_final_hold_and_a_new_oversize_send_both_end_failed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("1", 1);
        let row = |id: &str| {
            serde_json::json!({
                "id": id,
                "source": "s",
                "destination": "1",
                "binding": b,
                "text": "old",
                "hash": format!("{:x}", Sha256::digest(b"old")),
                "created_ms": 0u128,
                "sequence": 1u64,
                "attempts": [],
                "receipt": null,
                "status": {"Queued": {"hold": TOO_LARGE_HOLD}},
            })
        };
        let old = serde_json::json!({
            "messages": [row("legacy")],
            "sequences": {"1": 1},
        });
        fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        let (inbox, mod_) = prepared_claude_inbox(dir.path());

        let mut outbox = Outbox::open(&path, 16, 16, 1).unwrap();
        let bindings = HashMap::from([("1".to_owned(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let adapter: Arc<dyn Adapter> = Arc::new(InboxAdapter {
            inbox: Arc::clone(&inbox),
            calls: Arc::clone(&calls),
        });
        let huge = "\"".repeat(40_000);
        let fresh = outbox.enqueue("s".into(), b, huge).unwrap().id;
        poll_mod(&mod_);
        outbox
            .schedule(&bindings, false, false, &[], Arc::clone(&adapter))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert!(
            mod_.next_claim().is_none(),
            "the oversize message was claimed"
        );
        for id in ["legacy", fresh.as_str()] {
            assert_eq!(
                status_of(&outbox, id),
                Status::Failed {
                    reason: TOO_LARGE_HOLD.to_owned()
                },
                "{id}"
            );
        }
        assert_eq!(outbox.state.counters.failed, 2);

        drop(outbox);
        let reopened = Outbox::open(&path, 16, 16, 1).unwrap();
        assert_eq!(reopened.state.counters.failed, 2);
        for id in ["legacy", fresh.as_str()] {
            assert_eq!(
                status_of(&reopened, id),
                Status::Failed {
                    reason: TOO_LARGE_HOLD.to_owned()
                },
                "{id}"
            );
        }
    }

    /// A relaunch makes old mail dead; it becomes a visible terminal row once,
    /// while a newer message to the new launch still goes out.
    #[test]
    fn stale_rows_are_retired_once_and_newer_mail_still_delivers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let old = binding("a", 1);
        let next = pending_binding("a", 2);
        let next_bindings = HashMap::from([("a".to_owned(), next.clone())]);
        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
        let old_id = outbox
            .enqueue("s".into(), old, "old mail".into())
            .unwrap()
            .id;
        let unused = Arc::new(AtomicUsize::new(0));
        outbox
            .schedule(&next_bindings, false, false, &[], fake(&unused, accepted))
            .unwrap();
        assert_eq!(hold_of(&mut outbox, &old_id), Some(STALE_HOLD.to_owned()));
        assert_eq!(unused.load(Ordering::SeqCst), 0);

        let new_id = outbox
            .enqueue("s".into(), next.clone(), "new mail".into())
            .unwrap()
            .id;
        let delivered = Arc::new(AtomicUsize::new(0));
        outbox
            .schedule(
                &next_bindings,
                false,
                false,
                &[],
                fake(&delivered, accepted),
            )
            .unwrap();
        wait(&mut outbox, &next_bindings);
        let row = |id: &str| {
            outbox
                .state
                .messages
                .iter()
                .find(|m| m.id == id)
                .unwrap()
                .status
                .clone()
        };
        assert_eq!(
            row(&old_id),
            Status::Failed {
                reason: STALE_HOLD.to_owned()
            }
        );
        assert_eq!(row(&new_id), Status::Accepted);
        assert_eq!(delivered.load(Ordering::SeqCst), 1);
        assert_eq!(outbox.state.counters.stale_retired, 1);
        assert_eq!(outbox.state.counters.failed, 1);
        assert_eq!(outbox.retire_stale(&next_bindings).unwrap(), 0);

        drop(outbox);
        let reopened = Outbox::open(&path, 4, 4, 1).unwrap();
        assert_eq!(reopened.state.counters.stale_retired, 1);
        assert!(reopened.state.messages.iter().any(|m| m.id == old_id
            && m.status
                == Status::Failed {
                    reason: STALE_HOLD.to_owned()
                }));
    }

    /// The persisted attempt clock settles an old row, the reason stays
    /// truthful, and an authenticated late receipt can still correct it.
    #[test]
    fn unconfirmed_rows_fail_after_the_bound_and_a_late_receipt_corrects_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([(b.room.clone(), b.clone())]);
        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
        let sent = Arc::new(AtomicUsize::new(0));
        let id = outbox
            .enqueue("s".into(), b.clone(), "old".into())
            .unwrap()
            .id;
        let hash = format!("{:x}", Sha256::digest(b"old"));
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &[],
                fake(&sent, || AdapterResult::Uncertain),
            )
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(outbox.state.messages[0].status, Status::Uncertain);
        assert!(!crate::native_session::uncertain_expired(
            &outbox.state.messages[0],
            0
        ));
        outbox.state.messages[0].attempts[0].started_ms = 1;
        assert_eq!(outbox.expire_uncertain(now().unwrap()).unwrap(), 1);
        assert_eq!(sent.load(Ordering::SeqCst), 1, "never resent");
        let status = |outbox: &Outbox, id: &str| {
            outbox
                .state
                .messages
                .iter()
                .find(|m| m.id == id)
                .unwrap()
                .status
                .clone()
        };
        assert_eq!(
            status(&outbox, &id),
            Status::Failed {
                reason: UNCONFIRMED_FAILED.to_owned()
            }
        );
        assert_eq!(outbox.state.counters.unconfirmed_failed, 1);
        assert_eq!(outbox.state.counters.failed, 1);

        let new_id = outbox
            .enqueue("s".into(), b.clone(), "new".into())
            .unwrap()
            .id;
        let delivered = Arc::new(AtomicUsize::new(0));
        outbox
            .schedule(&bindings, false, false, &[], fake(&delivered, accepted))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(status(&outbox, &new_id), Status::Accepted);

        outbox
            .resolve(&id, &b, &hash, Resolution::Accepted(Some("receipt".into())))
            .unwrap();
        assert_eq!(status(&outbox, &id), Status::Accepted);
        assert_eq!(outbox.state.counters.late_corrected, 1);
        assert_eq!(outbox.state.counters.accepted, 2);
        outbox
            .resolve(&id, &b, &hash, Resolution::Accepted(Some("receipt".into())))
            .unwrap();
        assert_eq!(
            outbox.state.counters.late_corrected, 1,
            "replay is idempotent"
        );

        drop(outbox);
        let reopened = Outbox::open(&path, 4, 4, 1).unwrap();
        assert_eq!(reopened.state.counters.late_corrected, 1);
        assert_eq!(status(&reopened, &id), Status::Accepted);
    }

    #[test]
    fn cross_launch_completion_keeps_a_definite_result() {
        struct SlowAdapter {
            started: Arc<(std::sync::Mutex<usize>, std::sync::Condvar)>,
            release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        }

        impl Adapter for SlowAdapter {
            fn send(&self, message: Message) -> AdapterResult {
                {
                    let (lock, cv) = &*self.started;
                    let mut count = lock.lock().unwrap();
                    *count += 1;
                    cv.notify_all();
                }
                {
                    let (lock, cv) = &*self.release;
                    let mut gate = lock.lock().unwrap();
                    while !*gate {
                        gate = cv.wait(gate).unwrap();
                    }
                }
                match message.text.as_str() {
                    "accepted" => AdapterResult::Accepted(Some("receipt".into())),
                    "failed" => AdapterResult::Failed("definitely not sent".into()),
                    "dropped" => AdapterResult::Dropped("stopped".into()),
                    _ => AdapterResult::Uncertain,
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let rooms = ["a", "b", "c", "d"];
        let texts = ["accepted", "failed", "dropped", "uncertain"];
        let old_bindings: HashMap<String, Binding> = rooms
            .iter()
            .map(|room| (room.to_string(), binding(room, 1)))
            .collect();
        let current_bindings: HashMap<String, Binding> = rooms
            .iter()
            .map(|room| {
                (
                    room.to_string(),
                    Binding {
                        session: "session-2".into(),
                        ..binding(room, 2)
                    },
                )
            })
            .collect();
        let started = Arc::new((std::sync::Mutex::new(0usize), std::sync::Condvar::new()));
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let adapter: Arc<dyn Adapter> = Arc::new(SlowAdapter {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        });
        let mut outbox = Outbox::open(&path, 8, 8, 4).unwrap();
        for (room, text) in rooms.iter().zip(texts) {
            outbox
                .enqueue(
                    "source".into(),
                    old_bindings.get(*room).unwrap().clone(),
                    text.into(),
                )
                .unwrap();
        }
        outbox
            .schedule(&old_bindings, false, false, &[], Arc::clone(&adapter))
            .unwrap();

        // All four workers block in send before the launch changes.
        {
            let (lock, cv) = &*started;
            let mut count = lock.lock().unwrap();
            while *count < 4 {
                let (next, timeout) = cv.wait_timeout(count, Duration::from_secs(10)).unwrap();
                count = next;
                assert!(!timeout.timed_out(), "adapter workers did not all start");
            }
            assert_eq!(*count, 4, "four distinct workers started");
        }
        {
            let (lock, cv) = &*release;
            let mut gate = lock.lock().unwrap();
            *gate = true;
            cv.notify_all();
        }

        // Hold the completions locally: collection must happen only after all
        // four distinct completions are in the channel under the new binding.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut completions = Vec::new();
        while completions.len() < 4 {
            match outbox.rx.try_recv() {
                Ok(completion) => {
                    assert!(
                        completions
                            .iter()
                            .all(|seen: &Completion| seen.id != completion.id),
                        "completions must be distinct"
                    );
                    completions.push(completion);
                }
                Err(mpsc::TryRecvError::Empty) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "completions did not arrive"
                    );
                    thread::yield_now();
                }
                Err(error) => panic!("completion channel closed: {error}"),
            }
        }
        assert!(
            completions
                .iter()
                .all(|c| old_bindings.get(&c.binding.room) == Some(&c.binding)),
            "completions carry the old launch binding"
        );
        for completion in completions {
            outbox.tx.send(completion).unwrap();
        }
        outbox.collect(&current_bindings).unwrap();

        let by_text = |text: &str| {
            outbox
                .state
                .messages
                .iter()
                .find(|message| message.text == text)
                .unwrap()
        };
        assert_eq!(by_text("accepted").status, Status::Accepted);
        assert_eq!(by_text("accepted").receipt.as_deref(), Some("receipt"));
        assert_eq!(
            by_text("failed").status,
            Status::Failed {
                reason: "definitely not sent".into()
            }
        );
        assert_eq!(by_text("dropped").status, Status::Uncertain);
        assert_eq!(by_text("uncertain").status, Status::Uncertain);
        assert!(
            outbox
                .state
                .messages
                .iter()
                .all(|m| old_bindings.get(&m.destination) == Some(&m.binding))
        );
        assert_eq!(outbox.state.counters.accepted, 1);
        assert_eq!(outbox.state.counters.failed, 1);
        assert_eq!(*started.0.lock().unwrap(), 4, "no adapter was called twice");
    }

    #[test]
    fn same_launch_dropped_stays_retryable_hold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let binding = binding("a", 1);
        let bindings = HashMap::from([(binding.room.clone(), binding.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        let id = outbox
            .enqueue("source".into(), binding, "held".into())
            .unwrap()
            .id;
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, held))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(hold_of(&mut outbox, &id), Some(CLAUDE_HOLD.to_owned()));

        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(outbox.state.messages[0].status, Status::Accepted);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    fn sha_of(text: &str) -> String {
        format!("{:x}", Sha256::digest(text.as_bytes()))
    }

    fn row_hash(outbox: &Outbox, id: &str) -> String {
        outbox
            .state
            .messages
            .iter()
            .find(|message| message.id == id)
            .unwrap()
            .hash
            .clone()
    }

    fn held_row(outbox: &Outbox, id: &str) -> (String, String) {
        let row = outbox
            .state
            .messages
            .iter()
            .find(|message| message.id == id)
            .unwrap();
        let hold = match &row.status {
            Status::Queued { hold: Some(hold) } => hold.clone(),
            other => panic!("{id} is not held: {other:?}"),
        };
        (row.hash.clone(), sha_of(&hold))
    }

    /// A discard frees the capacity slot and the room's later mail is sent;
    /// the discarded id is never offered to the adapter.
    #[test]
    fn discard_frees_capacity_and_later_mail_delivers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([("a".to_owned(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 1, 10, 2).unwrap();
        outbox.set_pending(&["a".to_owned()]).unwrap();
        let id = outbox
            .enqueue("s".into(), b.clone(), "held".into())
            .unwrap()
            .id;
        let (hash, hold) = held_row(&outbox, &id);
        assert!(
            outbox
                .enqueue("s".into(), b.clone(), "blocked".into())
                .is_err()
        );

        let warning = outbox.discard("a", &id, &hash, &hold).unwrap();
        assert!(warning.is_none());
        assert_eq!(
            status_of(&outbox, &id),
            Status::Failed {
                reason: DISCARDED.to_owned()
            }
        );
        assert_eq!(outbox.state.counters.failed, 1);

        outbox.set_pending(&[]).unwrap();
        let later = outbox.enqueue("s".into(), b, "later".into()).unwrap().id;
        outbox
            .schedule(&bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(status_of(&outbox, &later), Status::Accepted);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the discarded row was offered"
        );
    }

    /// Every guard refuses without touching memory or the state file.
    #[test]
    fn discard_guard_table_leaves_the_row_and_file_unchanged() {
        fn fresh(
            dir: &Path,
        ) -> (
            PathBuf,
            Outbox,
            crate::native_outbox::Binding,
            String,
            String,
            String,
        ) {
            let path = dir.join("outbox.json");
            let b = binding("a", 1);
            let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
            let id = outbox
                .enqueue("s".into(), b.clone(), "held".into())
                .unwrap()
                .id;
            outbox.set_hold(&id, CLAUDE_HOLD).unwrap();
            let (hash, hold) = held_row(&outbox, &id);
            (path, outbox, b, id, hash, hold)
        }

        let dir = tempfile::tempdir().unwrap();
        // Wrong id.
        let (path, mut outbox, _, _, hash, hold) = fresh(dir.path());
        let before = fs::read(&path).unwrap();
        let error = outbox.discard("a", "missing", &hash, &hold).unwrap_err();
        assert!(error.to_string().contains("no message"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
        drop(outbox);

        // Wrong room.
        let (path, mut outbox, _, id, hash, hold) = fresh(dir.path());
        let before = fs::read(&path).unwrap();
        let error = outbox.discard("b", &id, &hash, &hold).unwrap_err();
        assert!(error.to_string().contains("another room"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(hold_of(&mut outbox, &id), Some(CLAUDE_HOLD.to_owned()));
        drop(outbox);

        // Wrong message hash.
        let (path, mut outbox, _, id, _, hold) = fresh(dir.path());
        let before = fs::read(&path).unwrap();
        let error = outbox
            .discard("a", &id, &"0".repeat(64), &hold)
            .unwrap_err();
        assert!(error.to_string().contains("hash does not match"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(hold_of(&mut outbox, &id), Some(CLAUDE_HOLD.to_owned()));
        drop(outbox);

        // Released row (Queued{None}).
        let path = dir.path().join("released.json");
        let b = binding("a", 1);
        let mut outbox = Outbox::open(&path, 4, 4, 1).unwrap();
        outbox.set_pending(&["a".to_owned()]).unwrap();
        let id = outbox
            .enqueue("s".into(), b.clone(), "pending".into())
            .unwrap()
            .id;
        let (hash, _) = held_row(&outbox, &id);
        outbox.release_pending("a", &b).unwrap();
        let before = fs::read(&path).unwrap();
        let error = outbox
            .discard("a", &id, &hash, &"0".repeat(64))
            .unwrap_err();
        assert!(error.to_string().contains("no longer held"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(status_of(&outbox, &id), Status::Queued { hold: None });
        drop(outbox);

        // Terminal row: a second discard is refused.
        let (path, mut outbox, _, id, hash, hold) = fresh(dir.path());
        outbox.discard("a", &id, &hash, &hold).unwrap();
        let before = fs::read(&path).unwrap();
        let error = outbox.discard("a", &id, &hash, &hold).unwrap_err();
        assert!(error.to_string().contains("already settled"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(
            status_of(&outbox, &id),
            Status::Failed {
                reason: DISCARDED.to_owned()
            }
        );
    }

    /// A retryable hold re-held as STALE keeps id/room/hash but changes the
    /// reason; the old digest is refused and the row stays held.
    #[test]
    fn discard_refuses_a_reheld_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let next = binding("a", 2);
        let next_bindings = HashMap::from([("a".to_owned(), next)]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        let id = outbox.enqueue("s".into(), b, "held".into()).unwrap().id;
        outbox.set_hold(&id, CLAUDE_HOLD).unwrap();
        let (hash, _) = held_row(&outbox, &id);
        outbox
            .schedule(&next_bindings, false, false, &[], fake(&calls, accepted))
            .unwrap();
        assert_eq!(hold_of(&mut outbox, &id), Some(STALE_HOLD.to_owned()));

        let error = outbox
            .discard("a", &id, &hash, &sha_of(CLAUDE_HOLD))
            .unwrap_err();
        assert!(error.to_string().contains("the hold changed"), "{error}");
        assert_eq!(hold_of(&mut outbox, &id), Some(STALE_HOLD.to_owned()));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    /// An uncertain row may have arrived; discard refuses it and never resends.
    #[test]
    fn discard_refuses_an_uncertain_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([("a".to_owned(), b.clone())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        let id = outbox.enqueue("s".into(), b, "held".into()).unwrap().id;
        let hash = row_hash(&outbox, &id);
        outbox
            .schedule(
                &bindings,
                false,
                false,
                &[],
                fake(&calls, || AdapterResult::Uncertain),
            )
            .unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(status_of(&outbox, &id), Status::Uncertain);

        let error = outbox
            .discard("a", &id, &hash, &sha_of("any reason"))
            .unwrap_err();
        assert!(error.to_string().contains("uncertain"), "{error}");
        assert_eq!(status_of(&outbox, &id), Status::Uncertain);
    }

    /// A save error refuses and leaves the row intact; a rename-landed /
    /// dir-sync failure is success with a warning and survives a reopen.
    #[test]
    fn discard_reports_save_failures_and_durability() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        let id = outbox.enqueue("s".into(), b, "held".into()).unwrap().id;
        outbox.set_hold(&id, CLAUDE_HOLD).unwrap();
        let (hash, hold) = held_row(&outbox, &id);

        fail_discard_at(&path);
        let error = outbox.discard("a", &id, &hash, &hold).unwrap_err();
        assert!(
            error.to_string().contains("could not be written"),
            "{error}"
        );
        assert_eq!(hold_of(&mut outbox, &id), Some(CLAUDE_HOLD.to_owned()));

        outbox.sync_parent = |_| Err(io::Error::other("injected directory sync failure"));
        let warning = outbox.discard("a", &id, &hash, &hold).unwrap();
        assert!(warning.is_some(), "a dir-sync failure is a warning");
        assert!(matches!(status_of(&outbox, &id), Status::Failed { .. }));

        drop(outbox);
        let reopened = Outbox::open(&path, 2, 2, 1).unwrap();
        assert_eq!(
            status_of(&reopened, &id),
            Status::Failed {
                reason: DISCARDED.to_owned()
            }
        );
        assert_eq!(reopened.state.counters.failed, 1);
    }

    /// A send already in flight cannot be discarded; it completes once.
    #[test]
    fn discard_refuses_a_row_being_sent() {
        struct Gate {
            entered: mpsc::SyncSender<()>,
            release: std::sync::Mutex<mpsc::Receiver<()>>,
        }
        impl Adapter for Gate {
            fn send(&self, _: Message) -> AdapterResult {
                let _ = self.entered.send(());
                let _ = self.release.lock().unwrap().recv();
                accepted()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.json");
        let b = binding("a", 1);
        let bindings = HashMap::from([("a".to_owned(), b.clone())]);
        let mut outbox = Outbox::open(&path, 2, 2, 1).unwrap();
        let id = outbox.enqueue("s".into(), b, "held".into()).unwrap().id;
        let hash = row_hash(&outbox, &id);
        let (entered_tx, entered) = mpsc::sync_channel(1);
        let (release, release_rx) = mpsc::sync_channel(1);
        let gate = Arc::new(Gate {
            entered: entered_tx,
            release: std::sync::Mutex::new(release_rx),
        });
        outbox.schedule(&bindings, false, false, &[], gate).unwrap();
        entered.recv_timeout(Duration::from_secs(5)).unwrap();

        let error = outbox
            .discard("a", &id, &hash, &sha_of("any reason"))
            .unwrap_err();
        assert!(error.to_string().contains("being sent"), "{error}");
        release.send(()).unwrap();
        wait(&mut outbox, &bindings);
        assert_eq!(status_of(&outbox, &id), Status::Accepted);
    }
}

/// Mail held for an earlier launch never counts toward the live capacity, so
/// this separate bound keeps it from growing without limit. Nothing is evicted;
/// reaching it refuses new mail with a clear error.
const STALE_HELD_LIMIT: usize = 1000;

/// One room may take at most this share of the global capacity, so a room that
/// stops receiving cannot starve the others. Provisional: no backlog has been
/// observed here, so the value is sized for a healthy room rather than a
/// measured peak. Nothing is evicted; reaching it refuses that room's mail.
const PER_ROOM_LIVE_LIMIT: usize = 32;

/// Whether a held row proves its message was never sent, so loading it may
/// make it terminal. H1's legacy reasons are exact history; TOO_LARGE and an
/// unconfirmed save are exact current reasons; a mod-prefixed reason is a
/// refusal, never a delivery, so it matches by prefix.
fn is_never_sent_hold(reason: &str) -> bool {
    LEGACY_NEVER_SENT_HOLDS.contains(&reason)
        || reason == TOO_LARGE_HOLD
        || reason == UNCONFIRMED_HOLD
        || reason.starts_with(MOD_HOLD_PREFIX)
}

/// Never-sent holds written by older builds. No later build produces them and
/// nothing can release them within a launch, so they terminate on load. The
/// strings stay byte-exact even when the current reason is reworded.
const LEGACY_NEVER_SENT_HOLDS: [&str; 8] = [
    "OpenCode request was not sent; inspect the binding before retry",
    "native room is not bound",
    "native room binding changed; inspect before retry",
    "Codex room is not bound",
    "Codex room binding changed; inspect before retry",
    "the Codex room process is no longer running; mail was not sent",
    "the codex queue command was not started; inspect the room before retry",
    "native routing is unavailable",
];

/// Finished work kept only as history: it never counts as live work.
fn is_history(status: &Status) -> bool {
    matches!(
        status,
        Status::Accepted | Status::Acknowledged | Status::Failed { .. }
    )
}

/// Whether a row occupies live capacity. History is bounded on its own and
/// mail held for an earlier launch is not work this launch can do, so neither
/// takes a slot. Both capacity checks share this predicate so they cannot
/// disagree about what counts.
fn is_live(message: &Message) -> bool {
    !is_history(&message.status) && !is_stale_hold(message)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum Status {
    Queued { hold: Option<String> },
    Sending,
    Accepted,
    Acknowledged,
    Uncertain,
    Failed { reason: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Attempt {
    pub number: u64,
    pub started_ms: u128,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Message {
    pub id: String,
    pub source: String,
    pub destination: String,
    pub binding: Binding,
    pub text: String,
    pub hash: String,
    pub created_ms: u128,
    pub sequence: u64,
    pub attempts: Vec<Attempt>,
    pub receipt: Option<String>,
    pub status: Status,
}

/// Lifetime outcome counts. They stay after history trimming, so a rate can be
/// computed without keeping every finished row. Categories are separate from
/// `failed`: they say why a row failed, not whether it did.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Counters {
    accepted: u64,
    failed: u64,
    stale_retired: u64,
    unconfirmed_failed: u64,
    late_corrected: u64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct State {
    messages: Vec<Message>,
    sequences: HashMap<String, u64>,
    #[serde(default)]
    counters: Counters,
}

fn now() -> io::Result<u128> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis())
}

pub(crate) enum AdapterResult {
    Accepted(Option<String>),
    Dropped(String),
    Uncertain,
    Failed(String),
}

pub(crate) trait Adapter: Send + Sync + 'static {
    fn send(&self, message: Message) -> AdapterResult;

    /// Whether the room can take mail now. A room that cannot keeps its mail
    /// held instead of being retried on every schedule.
    fn ready(&self, _room: &str) -> bool {
        true
    }
}

pub(crate) enum Command {
    Enqueue {
        source: String,
        binding: Binding,
        text: String,
    },
    Schedule {
        bindings: HashMap<String, Binding>,
        paused: bool,
        fused: bool,
        /// Rooms that reported themselves between sessions. Their new mail is
        /// held instead of sent; see [`PENDING_HOLD`].
        pending: Vec<String>,
    },
    /// Replaces the rooms considered between-sessions. Processed in command
    /// order, so a report's mark always precedes mail the router saves after
    /// it; periodic schedules repeat the same set.
    SetPending { rooms: Vec<String> },
    /// Adopts a pending room's held mail onto a binding AND drops the room
    /// from the between-sessions set in one write. Only messages held with
    /// [`PENDING_HOLD`] move; mail held for any other reason stays put.
    ReleasePending { room: String, binding: Binding },
    Acknowledge {
        id: String,
        binding: Binding,
        hash: String,
    },
    /// Settles an uncertain message from evidence gathered outside the outbox.
    Resolve {
        id: String,
        binding: Binding,
        hash: String,
        outcome: Resolution,
    },
    /// Ends one held row without sending it. The guard compares the row's
    /// current destination, hash, exact hold digest and held status.
    Discard {
        room: String,
        message: String,
        hash: String,
        hold_sha256: String,
    },
}

/// How an uncertain message was settled by outside evidence.
pub(crate) enum Resolution {
    /// A read-only check of the native inbox found the exact message.
    Accepted(Option<String>),
    Failed(String),
}

/// What the outbox reports for a message it just saved: the id it was saved
/// under and the status it was saved with. The status travels with the id so
/// a hold assigned at enqueue shows immediately instead of at the next
/// scheduling snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct QueuedMail {
    pub(crate) id: String,
    pub(crate) status: Status,
}

pub(crate) enum Event {
    Queued(QueuedMail),
    Updated(Vec<Message>),
    /// A release whose rename landed but whose directory sync failed. The
    /// write is kept as a success (D2): the router refreshes its snapshot
    /// exactly as for `Updated` and shows a warning, but never restores the
    /// room, which would stale-hold the mail it just adopted.
    UpdatedWithWarning {
        messages: Vec<Message>,
        warning: String,
    },
    Error(String),
    /// An error from a hold command, carrying the rooms it was about. Hold
    /// commands answer for themselves instead of taking the reply of
    /// whichever command happens to be waiting next; a release also keeps a
    /// waiter so a failed release can restore its pending mark.
    HoldFailed {
        rooms: Vec<String>,
        error: String,
    },
}

/// One command, with the id the router gave it. The worker answers under
/// that id, so a response reaches the command that asked for it instead of
/// whichever command happens to be waiting.
pub(crate) struct TaggedCommand {
    pub(crate) id: u64,
    pub(crate) command: Command,
}

/// One event, carrying the id of the command that produced it. Id 0 is
/// reserved for a failure that no command is behind, such as a state file
/// that could not be opened.
pub(crate) struct TaggedEvent {
    pub(crate) id: u64,
    pub(crate) event: Event,
}

/// Test-only: the one outbox path whose next pending-hold write must fail, so
/// a transient persistence failure can be driven without breaking the disk.
/// Keyed by path and armed for a single write, so only the test that asked
/// for it is affected and every other outbox keeps writing normally.
#[cfg(test)]
static PENDING_HOLD_FAILURE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Test-only: reports and disarms a pending-hold failure armed for `path`.
#[cfg(test)]
fn take_pending_hold_failure(path: &Path) -> bool {
    let mut guard = PENDING_HOLD_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.as_deref() == Some(path) {
        *guard = None;
        return true;
    }
    false
}

/// Test-only: makes the next pending-hold write for this outbox fail.
#[cfg(test)]
pub(crate) fn fail_pending_hold_at(path: &Path) {
    let mut guard = PENDING_HOLD_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(path.to_path_buf());
}

/// Test-only: the one outbox path whose nth release write must fail, so two
/// overlapping releases can be driven as fail-then-succeed or
/// succeed-then-fail without breaking the disk.
#[cfg(test)]
static RELEASE_PENDING_FAILURE: std::sync::Mutex<Option<(PathBuf, usize)>> =
    std::sync::Mutex::new(None);

/// Test-only: counts down to and disarms the armed release failure for `path`.
#[cfg(test)]
fn take_release_pending_failure(path: &Path) -> bool {
    let mut guard = RELEASE_PENDING_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some((armed, remaining)) = guard.as_mut() else {
        return false;
    };
    if armed.as_path() != path {
        return false;
    }
    if *remaining > 1 {
        *remaining -= 1;
        return false;
    }
    *guard = None;
    true
}

/// Test-only: makes the next release write for this outbox fail.
#[cfg(test)]
pub(crate) fn fail_release_pending_at(path: &Path) {
    fail_release_pending_nth(path, 1);
}

/// Test-only: makes the nth release write for this outbox fail.
#[cfg(test)]
pub(crate) fn fail_release_pending_nth(path: &Path, nth: usize) {
    let mut guard = RELEASE_PENDING_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some((path.to_path_buf(), nth.max(1)));
}

/// Test-only: the outbox path whose next discard write must fail.
#[cfg(test)]
static DISCARD_FAILURE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Test-only: reports and disarms a discard failure armed for `path`.
#[cfg(test)]
fn take_discard_failure(path: &Path) -> bool {
    let mut guard = DISCARD_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.as_deref() == Some(path) {
        *guard = None;
        return true;
    }
    false
}

/// Test-only: makes the next save for this outbox fail before its rename,
/// inside the save path, after the caller built its candidate state.
#[cfg(test)]
pub(crate) fn fail_discard_at(path: &Path) {
    let mut guard = DISCARD_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(path.to_path_buf());
}

/// Test-only: the outbox path whose next discard save must lose its directory
/// sync, so a rename that landed is reported as success with a warning.
#[cfg(test)]
static DISCARD_SYNC_FAILURE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Test-only: reports and disarms a discard dir-sync failure for `path`.
#[cfg(test)]
fn take_discard_sync_failure(path: &Path) -> bool {
    let mut guard = DISCARD_SYNC_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.as_deref() == Some(path) {
        *guard = None;
        return true;
    }
    false
}

/// Test-only: makes the next discard save for this outbox fail its directory
/// sync after the rename (durability uncertain).
#[cfg(test)]
pub(crate) fn fail_discard_dir_sync_at(path: &Path) {
    let mut guard = DISCARD_SYNC_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(path.to_path_buf());
}

/// Test-only: holds a discard before its save until the test resumes it, so
/// a real server reply timeout can be driven without sleeps.
#[cfg(test)]
static DISCARD_PAUSE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
#[cfg(all(test, unix))]
static DISCARD_ENTERED: std::sync::Mutex<Option<std::sync::mpsc::SyncSender<()>>> =
    std::sync::Mutex::new(None);
#[cfg(test)]
static DISCARD_RESUME: std::sync::Condvar = std::sync::Condvar::new();

/// Test-only: releases the pause when dropped, including on a panic.
#[cfg(all(test, unix))]
pub(crate) struct DiscardPause {
    _private: (),
}

#[cfg(all(test, unix))]
impl Drop for DiscardPause {
    fn drop(&mut self) {
        resume_discard_at();
    }
}

#[cfg(all(test, unix))]
fn wait_if_discard_paused(path: &Path) {
    let mut guard = DISCARD_PAUSE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.as_deref() == Some(path)
        && let Some(entered) = DISCARD_ENTERED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    {
        let _ = entered.try_send(());
    }
    while guard.as_deref() == Some(path) {
        guard = DISCARD_RESUME
            .wait(guard)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

/// Test-only: pauses the next discard write before its save and signals
/// `entered` once the worker reaches the gate.
#[cfg(all(test, unix))]
pub(crate) fn pause_discard_at(
    path: &Path,
    entered: std::sync::mpsc::SyncSender<()>,
) -> DiscardPause {
    let mut guard = DISCARD_PAUSE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(path.to_path_buf());
    *DISCARD_ENTERED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(entered);
    DiscardPause { _private: () }
}

/// Test-only: lets a paused discard write continue.
#[cfg(test)]
pub(crate) fn resume_discard_at() {
    let mut guard = DISCARD_PAUSE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = None;
    DISCARD_RESUME.notify_all();
}

/// Test-only: the one outbox path whose next schedule must fail, so a
/// schedule error can be driven while every other command still succeeds.
/// Keyed by path and armed for a single command, like the hold failure.
#[cfg(test)]
static SCHEDULE_FAILURE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Test-only: reports and disarms a schedule failure armed for `path`.
#[cfg(test)]
fn take_schedule_failure(path: &Path) -> bool {
    let mut guard = SCHEDULE_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.as_deref() == Some(path) {
        *guard = None;
        return true;
    }
    false
}

/// Test-only: makes the next schedule for this outbox fail.
#[cfg(test)]
pub(crate) fn fail_next_schedule_at(path: &Path) {
    let mut guard = SCHEDULE_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(path.to_path_buf());
}

/// Test-only: an outbox path whose delivery completions are held in the queue
/// instead of being applied, so a test can put a launch report in the outbox
/// before a claim's outcome settles its row. Keyed by path; release builds
/// compile none of this.
#[cfg(test)]
static COLLECTION_PAUSED: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn collection_paused(path: &Path) -> bool {
    let guard = COLLECTION_PAUSED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.as_deref() == Some(path)
}

/// Test-only: holds this outbox's completion collection until resumed.
#[cfg(test)]
pub(crate) fn pause_collection_at(path: &Path) {
    let mut guard = COLLECTION_PAUSED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(path.to_path_buf());
}

/// Test-only: lets a paused outbox collect again.
#[cfg(test)]
pub(crate) fn resume_collection_at(path: &Path) {
    let mut guard = COLLECTION_PAUSED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.as_deref() == Some(path) {
        *guard = None;
    }
}

/// Disk and adapter work run outside the terminal thread. A full command
/// channel rejects intake instead of blocking the caller.
pub(crate) struct BackgroundOutbox {
    commands: mpsc::SyncSender<TaggedCommand>,
    pub events: mpsc::Receiver<TaggedEvent>,
    /// Disconnects once the worker has dropped everything it owns.
    #[cfg(test)]
    exited: mpsc::Receiver<()>,
}

impl BackgroundOutbox {
    pub fn try_send(
        &self,
        id: u64,
        command: Command,
    ) -> Result<(), mpsc::TrySendError<TaggedCommand>> {
        self.commands.try_send(TaggedCommand { id, command })
    }

    pub fn start(
        path: PathBuf,
        capacity: usize,
        history: usize,
        max_in_flight: usize,
        adapter: Arc<dyn Adapter>,
    ) -> Self {
        let (commands, input) = mpsc::sync_channel(64);
        let (output, events) = mpsc::sync_channel(64);
        #[cfg(test)]
        let (exit_guard, exited) = mpsc::channel::<()>();
        thread::spawn(move || {
            // Locals drop in reverse order, so the guard outlives the channel
            // ends rebound here and disconnects only once they are gone.
            #[cfg(test)]
            let _exit_guard = exit_guard;
            let (input, output) = (input, output);
            let mut outbox = match Outbox::open(&path, capacity, history, max_in_flight) {
                Ok(outbox) => outbox,
                Err(error) => {
                    let _ = output.send(TaggedEvent {
                        id: 0,
                        event: Event::Error(error.to_string()),
                    });
                    return;
                }
            };
            while let Ok(TaggedCommand { id, command }) = input.recv() {
                // The hold commands answer for themselves: their failure
                // carries the rooms it was about instead of taking the reply
                // of whichever command is waiting next.
                let hold_rooms = match &command {
                    Command::SetPending { rooms } => Some(rooms.clone()),
                    Command::ReleasePending { room, .. } => Some(vec![room.clone()]),
                    _ => None,
                };
                let result = match command {
                    Command::Enqueue {
                        source,
                        binding,
                        text,
                    } => outbox.enqueue(source, binding, text).map(Event::Queued),
                    Command::Schedule {
                        bindings,
                        paused,
                        fused,
                        pending,
                    } => outbox
                        .schedule(&bindings, paused, fused, &pending, adapter.clone())
                        .map(|()| Event::Updated(outbox.state.messages.clone())),
                    Command::SetPending { rooms } => outbox
                        .set_pending(&rooms)
                        .map(|()| Event::Updated(outbox.state.messages.clone())),
                    Command::ReleasePending { room, binding } => outbox
                        .release_pending(&room, &binding)
                        .map(|warning| match warning {
                            None => Event::Updated(outbox.state.messages.clone()),
                            Some(warning) => Event::UpdatedWithWarning {
                                messages: outbox.state.messages.clone(),
                                warning,
                            },
                        }),
                    Command::Acknowledge { id, binding, hash } => outbox
                        .acknowledge(&id, &binding, &hash)
                        .map(|()| Event::Updated(outbox.state.messages.clone())),
                    Command::Resolve {
                        id,
                        binding,
                        hash,
                        outcome,
                    } => outbox
                        .resolve(&id, &binding, &hash, outcome)
                        .map(|()| Event::Updated(outbox.state.messages.clone())),
                    Command::Discard {
                        room,
                        message,
                        hash,
                        hold_sha256,
                    } => outbox
                        .discard(&room, &message, &hash, &hold_sha256)
                        .map(|warning| match warning {
                            None => Event::Updated(outbox.state.messages.clone()),
                            Some(warning) => Event::UpdatedWithWarning {
                                messages: outbox.state.messages.clone(),
                                warning,
                            },
                        }),
                };
                let event = match result {
                    Ok(event) => event,
                    Err(error) => match hold_rooms {
                        Some(rooms) => Event::HoldFailed {
                            rooms,
                            error: error.to_string(),
                        },
                        None => Event::Error(error.to_string()),
                    },
                };
                if output.send(TaggedEvent { id, event }).is_err() {
                    break;
                }
            }
        });
        Self {
            commands,
            events,
            #[cfg(test)]
            exited,
        }
    }

    /// Blocks until the worker thread has exited and dropped its channels.
    #[cfg(test)]
    pub fn await_worker_exit(&self) {
        assert!(
            matches!(
                self.exited.recv_timeout(std::time::Duration::from_secs(30)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ),
            "the outbox worker did not exit"
        );
    }
}

struct Completion {
    id: String,
    binding: Binding,
    result: AdapterResult,
}

/// Own this object on a background thread; persistence includes fsync.
pub(crate) struct Outbox {
    path: PathBuf,
    _lock: File,
    state: State,
    capacity: usize,
    history: usize,
    max_in_flight: usize,
    stale_held_limit: usize,
    active: HashSet<String>,
    tx: mpsc::Sender<Completion>,
    rx: mpsc::Receiver<Completion>,
    /// Rooms currently reported between sessions. Commands run in order on
    /// one thread, so mail enqueued while a room is listed here is held for
    /// the next session, while mail saved before the mark is stale.
    pending: HashSet<String>,
    /// Id of a state write that failed. The state it failed to write is
    /// already held in memory, so every later pass retries the write until
    /// it lands; the failure itself is reported once, when it happens.
    save_failed: Option<String>,
    #[cfg(test)]
    sync_parent: fn(&Path) -> io::Result<()>,
}

#[derive(Debug)]
struct DurabilityUncertain {
    id: String,
    source: io::Error,
}

impl std::fmt::Display for DurabilityUncertain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "message {} was persisted but durability is uncertain: {}",
            self.id, self.source
        )
    }
}

impl std::error::Error for DurabilityUncertain {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn sync_parent(parent: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = parent;
    Ok(())
}

impl Drop for Outbox {
    fn drop(&mut self) {
        let _ = self._lock.unlock();
    }
}

impl Outbox {
    /// The persisted rows before this process settles any of them. The router
    /// uses them as the prior snapshot so a transition during startup still
    /// produces one notice instead of looking like a first sighting.
    pub(crate) fn startup_messages(path: &Path) -> Vec<Message> {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice::<State>(&bytes)
                .map(|state| state.messages)
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    pub fn open(
        path: &Path,
        capacity: usize,
        history: usize,
        max_in_flight: usize,
    ) -> io::Result<Self> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("outbox has no parent"))?;
        fs::create_dir_all(parent)?;
        let mut lock_options = OpenOptions::new();
        lock_options
            .create(true)
            .truncate(false)
            .read(true)
            .write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            lock_options.mode(0o600);
        }
        let lock = lock_options.open(path.with_extension("lock"))?;
        // A lock file made by an older build may be more open than the state.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            lock.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        lock.try_lock().map_err(io::Error::other)?;
        let mut state: State = match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(e),
        };
        let mut ids = HashSet::new();
        if state.messages.iter().any(|m| {
            !ids.insert(&m.id)
                || m.hash != format!("{:x}", Sha256::digest(m.text.as_bytes()))
                || m.destination != m.binding.room
        }) {
            return Err(io::Error::other("invalid outbox state"));
        }
        let mut migrated = 0u64;
        let recovered = state.messages.iter_mut().fold(false, |changed, m| {
            if m.status == Status::Sending {
                m.status = Status::Uncertain;
                true
            } else if let Status::Queued { hold: Some(reason) } = &m.status {
                if is_never_sent_hold(reason) {
                    m.status = Status::Failed {
                        reason: reason.clone(),
                    };
                    migrated += 1;
                    true
                } else {
                    changed
                }
            } else {
                changed
            }
        });
        state.counters.failed += migrated;
        let (tx, rx) = mpsc::channel();
        let outbox = Self {
            path: path.into(),
            _lock: lock,
            state,
            capacity,
            history,
            max_in_flight,
            stale_held_limit: STALE_HELD_LIMIT,
            active: HashSet::new(),
            pending: HashSet::new(),
            save_failed: None,
            tx,
            rx,
            #[cfg(test)]
            sync_parent,
        };
        if recovered {
            if let Some(source) = outbox.save(&outbox.state)? {
                let ids = outbox
                    .state
                    .messages
                    .iter()
                    .filter(|m| m.status == Status::Uncertain)
                    .map(|m| m.id.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                return Err(io::Error::other(DurabilityUncertain { id: ids, source }));
            }
        }
        Ok(outbox)
    }

    fn save(&self, state: &State) -> io::Result<Option<io::Error>> {
        // Test-only: fails the save before the rename, after the candidate
        // state exists, so a discard test proves memory and disk survive.
        #[cfg(test)]
        if take_discard_failure(&self.path) {
            return Err(io::Error::other("the discard could not be written"));
        }
        let parent = self.path.parent().unwrap();
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut temp, state).map_err(io::Error::other)?;
        temp.flush()?;
        temp.as_file().sync_all()?;
        temp.persist(&self.path).map_err(|e| e.error)?;
        #[cfg(test)]
        let result = (self.sync_parent)(parent);
        #[cfg(not(test))]
        let result = sync_parent(parent);
        Ok(result.err())
    }

    fn update(&mut self, state: State, id: &str) -> io::Result<()> {
        let uncertain = self.save(&state)?;
        self.state = state;
        if let Some(source) = uncertain {
            return Err(io::Error::other(DurabilityUncertain {
                id: id.into(),
                source,
            }));
        }
        Ok(())
    }

    /// Remembers which rooms are between sessions. The set is replaced
    /// wholesale: reports set it eagerly in command order, and every schedule
    /// repeats the router's set, so a restart relearns it on the next tick.
    /// Mail still queued unheld for a room that just reported itself belongs
    /// to the session that ended, so it is classified as stale right here,
    /// where the pending command lands; a later report for the same session
    /// then has nothing to release. Mail saved after the mark carries
    /// [`PENDING_HOLD`] and is left alone.
    ///
    /// The classification reaches memory before the disk write, so a save
    /// that fails still leaves this mail held: a later same-session clear
    /// must never be able to release it to the adapter. The failure is
    /// reported once and the write is retried on every later pass.
    pub fn set_pending(&mut self, pending: &[String]) -> io::Result<()> {
        let rooms: HashSet<String> = pending.iter().cloned().collect();
        let mut next = self.state.clone();
        let mut classified = None;
        for message in next.messages.iter_mut() {
            if rooms.contains(&message.destination)
                && matches!(&message.status, Status::Queued { hold: None })
            {
                message.status = Status::Queued {
                    hold: Some(STALE_HOLD.to_owned()),
                };
                if classified.is_none() {
                    classified = Some(message.id.clone());
                }
            }
        }
        self.pending = rooms;
        if let Some(id) = classified {
            self.state = next;
            return self.persist(&id);
        }
        // A hold that never reached disk keeps being retried here. The
        // failure was already reported when it first happened, and the
        // in-memory hold blocks the mail either way.
        if let Some(id) = self.save_failed.clone() {
            let _ = self.persist(&id);
        }
        Ok(())
    }

    /// Writes the state as it stands in memory, remembering a failure so the
    /// next pass retries it. The caller has already placed in memory the
    /// state it needs held.
    fn persist(&mut self, id: &str) -> io::Result<()> {
        #[cfg(test)]
        if take_pending_hold_failure(&self.path) {
            self.save_failed = Some(id.to_owned());
            return Err(io::Error::other("the pending hold could not be written"));
        }
        let outcome = self.save(&self.state);
        match outcome {
            Ok(None) => {
                self.save_failed = None;
                Ok(())
            }
            Ok(Some(source)) => {
                self.save_failed = Some(id.to_owned());
                Err(io::Error::other(DurabilityUncertain {
                    id: id.to_owned(),
                    source,
                }))
            }
            Err(error) => {
                self.save_failed = Some(id.to_owned());
                Err(error)
            }
        }
    }

    /// Adopts a room's pending-held mail onto a binding and drops the room
    /// from the between-sessions set in ONE write. Only messages held with
    /// [`PENDING_HOLD`] move, and only onto a binding for the same room, so
    /// the open-time destination invariant always holds. Mail held for any
    /// other reason stays put and is never retargeted.
    ///
    /// `save` is called directly so a directory-sync failure (rename landed,
    /// parent fsync failed) stays a SUCCESS: the state is kept, `pending` is
    /// dropped and the caller gets a warning. A save error before the rename
    /// leaves both memory and `pending` untouched, so the rows stay
    /// `PENDING_HOLD` and the caller can restore its pending mark.
    pub fn release_pending(&mut self, room: &str, binding: &Binding) -> io::Result<Option<String>> {
        #[cfg(test)]
        if take_release_pending_failure(&self.path) {
            return Err(io::Error::other("the release could not be written"));
        }
        if binding.room != room {
            return Err(io::Error::other(
                "a pending room's mail is only ever adopted onto its own room",
            ));
        }
        let mut next = self.state.clone();
        let mut moved = false;
        for message in next
            .messages
            .iter_mut()
            .filter(|message| message.destination == room)
        {
            if matches!(&message.status, Status::Queued { hold: Some(reason) } if reason == PENDING_HOLD)
            {
                message.binding = binding.clone();
                message.status = Status::Queued { hold: None };
                moved = true;
            }
        }
        // Only the adopted rows need a durable write; the pending set is
        // memory-only. With nothing to adopt there is no write to fail, so
        // the release succeeds and its in-memory snapshot reaches the router.
        let uncertain = if moved { Some(self.save(&next)?) } else { None };
        self.state = next;
        self.pending.remove(room);
        Ok(uncertain.flatten().map(|source| {
            format!(
                "native delivery: {room} was released, but the state file's durability is uncertain ({source})"
            )
        }))
    }

    /// Moves mail held for a room whose mod was missing onto the room's
    /// current binding, so the next schedule can offer it.
    fn adopt_missing_mod(&mut self, id: &str, binding: &Binding) -> io::Result<()> {
        let mut next = self.state.clone();
        let Some(item) = next.messages.iter_mut().find(|message| message.id == id) else {
            return Ok(());
        };
        item.binding = binding.clone();
        item.status = Status::Queued { hold: None };
        self.update(next, id)
    }

    /// Holds a message under `reason` without sending it.
    fn set_hold(&mut self, id: &str, reason: &str) -> io::Result<()> {
        let mut next = self.state.clone();
        let Some(item) = next.messages.iter_mut().find(|message| message.id == id) else {
            return Ok(());
        };
        item.status = Status::Queued {
            hold: Some(reason.to_owned()),
        };
        self.update(next, id)
    }

    /// Trims terminal rows only, never a live, queued or Uncertain one, so such
    /// a row is never absent from a snapshot. The router's late-receipt
    /// reconciliation relies on that: a row missing from a snapshot received
    /// after the evidence was first peeked was trimmed, and its evidence can
    /// be acked.
    fn trim_history(&self, state: &mut State) {
        let mut terminal = state
            .messages
            .iter()
            .filter(|m| is_history(&m.status))
            .count();
        state.messages.retain(|m| {
            if terminal > self.history && is_history(&m.status) {
                terminal -= 1;
                false
            } else {
                true
            }
        });
    }

    pub fn enqueue(
        &mut self,
        source: String,
        binding: Binding,
        text: String,
    ) -> io::Result<QueuedMail> {
        let mut next = self.state.clone();
        // History is bounded on its own, so it can never fill the outbox.
        self.trim_history(&mut next);
        // Mail held for an earlier launch is kept but is not live work.
        let pending = next.messages.iter().filter(|m| is_live(m)).count();
        if pending >= self.capacity {
            return Err(io::Error::other("outbox full"));
        }
        let room_pending = next
            .messages
            .iter()
            .filter(|m| is_live(m) && m.destination == binding.room)
            .count();
        if room_pending >= PER_ROOM_LIVE_LIMIT {
            return Err(io::Error::other(format!(
                "room {room} already has {room_pending} unsent messages; nothing was dropped",
                room = binding.room
            )));
        }
        if next.messages.iter().filter(|m| is_stale_hold(m)).count() >= self.stale_held_limit {
            return Err(io::Error::other(
                "outbox holds too much mail from earlier launches; nothing was dropped",
            ));
        }
        let parent = self.path.parent().unwrap();
        let mut entropy = String::new();
        for _ in 0..4 {
            let file = tempfile::Builder::new()
                .prefix("message-")
                .tempfile_in(parent)?;
            entropy.push_str(&file.path().file_name().unwrap().to_string_lossy());
        }
        let id = format!("{:x}", Sha256::digest(entropy.as_bytes()));
        if next.messages.iter().any(|m| m.id == id) {
            return Err(io::Error::other("message ID collision"));
        }
        let sequence = next.sequences.entry(binding.room.clone()).or_insert(0);
        *sequence = sequence
            .checked_add(1)
            .ok_or_else(|| io::Error::other("sequence exhausted"))?;
        // The hold is decided here, where the message is saved, and travels
        // with the id: the router shows it from the moment it exists instead
        // of waiting for the next scheduling snapshot to carry it.
        let status = Status::Queued {
            hold: self
                .pending
                .contains(&binding.room)
                .then(|| PENDING_HOLD.to_owned()),
        };
        next.messages.push(Message {
            id: id.clone(),
            source,
            destination: binding.room.clone(),
            binding,
            hash: format!("{:x}", Sha256::digest(text.as_bytes())),
            text,
            created_ms: now()?,
            sequence: *sequence,
            attempts: Vec::new(),
            receipt: None,
            // Saved held first: if confirming the save fails, the message can
            // never be sent, in this run or after a restart.
            status: Status::Queued {
                hold: Some(UNCONFIRMED_HOLD.to_owned()),
            },
        });
        self.update(next, &id)?;
        // Release it. The room may already have reported itself between
        // sessions by the time this runs: then the mail is held for the next
        // session instead. Commands run in order on one thread, so this
        // classification can never mistake older mail for newer.
        // A failure before the new file is in place leaves it held with its
        // ID. A failure only of the directory sync after the rename leaves
        // the released file on disk and is not reported: the caller must not
        // retry what will be sent.
        let mut released = self.state.clone();
        if let Some(item) = released.messages.iter_mut().find(|m| m.id == id) {
            item.status = status.clone();
        }
        match self.update(released, &id) {
            Ok(()) => Ok(QueuedMail { id, status }),
            Err(error)
                if error
                    .get_ref()
                    .is_some_and(|inner| inner.is::<DurabilityUncertain>()) =>
            {
                Ok(QueuedMail { id, status })
            }
            Err(error) => Err(error),
        }
    }

    pub fn schedule(
        &mut self,
        bindings: &HashMap<String, Binding>,
        paused: bool,
        fused: bool,
        pending: &[String],
        adapter: Arc<dyn Adapter>,
    ) -> io::Result<()> {
        #[cfg(test)]
        if take_schedule_failure(&self.path) {
            return Err(io::Error::other("injected schedule failure"));
        }
        self.collect(bindings)?;
        self.retire_stale(bindings)?;
        self.expire_uncertain(now()?)?;
        self.set_pending(pending)?;
        if paused || fused {
            return Ok(());
        }
        let mut blocked = HashSet::new();
        // Rooms the adapter reported unable to receive, decided once per pass.
        // Their later mail is held, never sent ahead of an older hold, and
        // still gets an answer instead of waiting without one.
        let mut unready = HashSet::new();
        for mut message in self.state.messages.clone() {
            let room = &message.destination;
            if unready.contains(room) {
                // Mail this room cannot take now still gets an answer: no row
                // waits without a visible reason. A row of another launch is
                // classified stale once the room is ready.
                if matches!(&message.status, Status::Queued { hold: None }) {
                    self.set_hold(&message.id, CLAUDE_HOLD)?;
                }
                continue;
            }
            if blocked.contains(room) {
                continue;
            }
            if matches!(&message.status, Status::Queued { hold: Some(reason) } if is_retryable_hold(reason))
            {
                // The room's mod was not connected when this mail was saved.
                // It may be offered again only to the launch it belongs to:
                // the room's current binding, or the unreported placeholder of
                // this same generation that its real session replaces. Mail
                // bound to an older session or generation is never retargeted;
                // it belongs to a launch that is gone.
                let Some(current) = bindings.get(room) else {
                    continue;
                };
                if &message.binding != current {
                    if !same_launch_placeholder(&message.binding, current) {
                        self.set_hold(&message.id, STALE_HOLD)?;
                        continue;
                    }
                    self.adopt_missing_mod(&message.id, current)?;
                }
                // While the mod cannot receive, the room stays blocked for the
                // rest of this pass: a newer message must never overtake this
                // older held one.
                if !adapter.ready(room) {
                    blocked.insert(room.clone());
                    unready.insert(room.clone());
                    continue;
                }
                message.binding = current.clone();
                message.status = Status::Queued { hold: None };
            }
            match &message.status {
                Status::Queued { hold: None } => {
                    if bindings.get(room) != Some(&message.binding) {
                        // Mail from this launch's own placeholder may move to
                        // the session the placeholder became. Mail for another
                        // launch is held with a visible reason and never sent;
                        // it neither counts as live work nor stands in front of
                        // newer mail.
                        let Some(current) = bindings.get(room) else {
                            self.set_hold(&message.id, STALE_HOLD)?;
                            continue;
                        };
                        if !same_launch_placeholder(&message.binding, current) {
                            self.set_hold(&message.id, STALE_HOLD)?;
                            continue;
                        }
                        self.adopt_missing_mod(&message.id, current)?;
                        message.binding = current.clone();
                    }
                    if self.pending.contains(room) {
                        // The room reported itself between sessions after this
                        // mail was already saved, so the mail belongs to the
                        // ended session: hold it as stale like any other old
                        // mail. Only mail saved while the mark is set carries
                        // the pending hold, so a later report never moves
                        // anything saved before it.
                        let mut next = self.state.clone();
                        if let Some(item) = next.messages.iter_mut().find(|m| m.id == message.id) {
                            item.status = Status::Queued {
                                hold: Some(STALE_HOLD.to_owned()),
                            };
                        }
                        self.update(next, &message.id)?;
                        continue;
                    }
                    blocked.insert(room.clone());
                    if self.active.len() >= self.max_in_flight || self.active.contains(room) {
                        continue;
                    }
                    // Never spend the first attempt on a room that cannot take
                    // it: the room would look disconnected instead of busy, and
                    // a wedged row would need a later retry to recover. The
                    // hold is visible and retryable, and later mail waits
                    // behind it instead of showing no reason at all.
                    if !adapter.ready(room) {
                        self.set_hold(&message.id, CLAUDE_HOLD)?;
                        unready.insert(room.clone());
                        continue;
                    }
                    let mut next = self.state.clone();
                    let item = next
                        .messages
                        .iter_mut()
                        .find(|m| m.id == message.id)
                        .unwrap();
                    item.attempts.push(Attempt {
                        number: item.attempts.len() as u64 + 1,
                        started_ms: now()?,
                    });
                    item.status = Status::Sending;
                    let attempt = item.clone();
                    self.update(next, &message.id)?;
                    self.active.insert(room.clone());
                    let tx = self.tx.clone();
                    let adapter = adapter.clone();
                    thread::spawn(move || {
                        let binding = attempt.binding.clone();
                        let id = attempt.id.clone();
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            adapter.send(attempt)
                        }))
                        .unwrap_or(AdapterResult::Uncertain);
                        let _ = tx.send(Completion {
                            id,
                            binding,
                            result,
                        });
                    });
                }
                // Held mail of an earlier launch does not stand in front of newer mail.
                Status::Queued { hold: Some(reason) } if reason == STALE_HOLD => {}
                // A Claude hold that no later pass can clear - the mod refused
                // the prompt, or the message was too large, or its save was
                // unconfirmed - does not stand in front of newer mail either:
                // nothing would release it, so blocking would strand the room
                // until a relaunch. The row keeps its reason and attempt and is
                // never offered again. Any other non-retryable hold (Codex
                // reasons, routing failures, older unknown reasons) keeps
                // blocking, and so does pending mail, which a retarget still
                // sends.
                Status::Queued { hold: Some(reason) } if is_final_hold(reason) => {}
                // A message that may already have arrived is never resent, and
                // it does not hold the room's later mail: nothing can settle it
                // within a launch, so blocking would strand the room until a
                // relaunch. A later message may arrive without it; the
                // uncertain row stays visible.
                Status::Uncertain => {}
                Status::Queued { .. } | Status::Sending => {
                    blocked.insert(room.clone());
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Maps an adapter result to the status it leaves on disk. A cross-launch
    /// completion keeps its old binding and only a definite result: a hold
    /// written for a dead launch could never be released.
    fn completion_status(
        result: AdapterResult,
        cross_launch: bool,
        item: &mut Message,
    ) -> (Status, bool, bool) {
        match result {
            AdapterResult::Accepted(receipt) => {
                item.receipt = receipt;
                (Status::Accepted, true, false)
            }
            AdapterResult::Failed(reason) => (Status::Failed { reason }, false, true),
            AdapterResult::Uncertain => (Status::Uncertain, false, false),
            AdapterResult::Dropped(_reason) if cross_launch => (Status::Uncertain, false, false),
            AdapterResult::Dropped(reason) => (Status::Queued { hold: Some(reason) }, false, false),
        }
    }

    pub fn collect(&mut self, bindings: &HashMap<String, Binding>) -> io::Result<()> {
        #[cfg(test)]
        if collection_paused(&self.path) {
            return Ok(());
        }
        while let Ok(completion) = self.rx.try_recv() {
            self.active.remove(&completion.binding.room);
            let mut next = self.state.clone();
            let Some(item) = next.messages.iter_mut().find(|m| m.id == completion.id) else {
                continue;
            };
            if item.status != Status::Sending || item.binding != completion.binding {
                continue;
            }
            let current = bindings.get(&item.destination);
            let same_launch = current.is_some_and(|current| {
                current == &completion.binding
                    || same_launch_placeholder(&completion.binding, current)
            });
            if same_launch {
                // A completion from this launch's placeholder still describes
                // this launch: its first report only renamed the session.
                if let Some(current) = current {
                    item.binding = current.clone();
                }
            }
            let (status, accepted, failed) =
                Self::completion_status(completion.result, !same_launch, item);
            item.status = status;
            if accepted {
                next.counters.accepted += 1;
            }
            if failed {
                next.counters.failed += 1;
            }
            self.trim_history(&mut next);
            self.update(next, &completion.id)?;
        }
        Ok(())
    }

    /// Only an uncertain message, or one failed only because it was
    /// unconfirmed, can be settled with matching binding and hash; nothing is
    /// ever resent. A row already settled with the same outcome is re-saved
    /// and reported Ok, so a resolve whose directory sync failed after the
    /// rename can replay and the caller drops its evidence only after a
    /// successful save.
    pub fn resolve(
        &mut self,
        id: &str,
        binding: &Binding,
        hash: &str,
        outcome: Resolution,
    ) -> io::Result<()> {
        let mut next = self.state.clone();
        let item = next
            .messages
            .iter_mut()
            .find(|m| m.id == id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "message not found"))?;
        if &item.binding != binding || item.hash != hash {
            return Err(io::Error::other(
                "evidence does not match an uncertain message",
            ));
        }
        let same_outcome = match (&item.status, &outcome) {
            (Status::Accepted, Resolution::Accepted(receipt)) => item.receipt == *receipt,
            (Status::Failed { reason }, Resolution::Failed(same)) => reason == same,
            _ => false,
        };
        if same_outcome {
            return self.update(self.state.clone(), id);
        }
        let correcting = is_unconfirmed_failed(&item.status);
        if !is_correctable_unconfirmed(&item.status) {
            return Err(io::Error::other(
                "evidence does not match an uncertain message",
            ));
        }
        let (status, accepted, failed) = match outcome {
            Resolution::Accepted(receipt) => {
                item.receipt = receipt;
                (Status::Accepted, true, false)
            }
            Resolution::Failed(reason) => (Status::Failed { reason }, false, true),
        };
        item.status = status;
        if accepted {
            next.counters.accepted += 1;
        }
        if failed {
            next.counters.failed += 1;
        }
        if correcting {
            next.counters.late_corrected += 1;
        }
        self.trim_history(&mut next);
        self.update(next, id)
    }

    /// Ends one held row without sending it. Every guard reads the row's
    /// CURRENT state on the worker thread, so a schedule that ran first makes
    /// the discard refuse and a discard that ran first leaves nothing to send.
    pub fn discard(
        &mut self,
        room: &str,
        message: &str,
        hash: &str,
        hold_sha256: &str,
    ) -> io::Result<Option<String>> {
        let mut next = self.state.clone();
        let Some(item) = next.messages.iter().find(|m| m.id == message) else {
            return Err(io::Error::other("no message with that id"));
        };
        if item.destination != room {
            return Err(io::Error::other("the message belongs to another room"));
        }
        if item.hash != hash {
            return Err(io::Error::other("the message hash does not match"));
        }
        match &item.status {
            Status::Queued { hold: Some(reason) } => {
                if format!("{:x}", Sha256::digest(reason.as_bytes())) != hold_sha256 {
                    return Err(io::Error::other("the hold changed; list again"));
                }
            }
            Status::Queued { hold: None } => {
                return Err(io::Error::other(
                    "the message is no longer held; nothing was discarded",
                ));
            }
            Status::Sending => {
                return Err(io::Error::other(
                    "the message is being sent; nothing was discarded",
                ));
            }
            Status::Accepted | Status::Acknowledged => {
                return Err(io::Error::other(
                    "the message was already delivered; nothing was discarded",
                ));
            }
            Status::Failed { .. } => {
                return Err(io::Error::other(
                    "the message is already settled; nothing was discarded",
                ));
            }
            Status::Uncertain => {
                return Err(io::Error::other(
                    "the message is uncertain; it may have arrived",
                ));
            }
        }
        #[cfg(all(test, unix))]
        wait_if_discard_paused(&self.path);
        let item = next
            .messages
            .iter_mut()
            .find(|item| item.id == message)
            .unwrap();
        item.status = Status::Failed {
            reason: DISCARDED.to_owned(),
        };
        next.counters.failed += 1;
        self.trim_history(&mut next);
        #[cfg(test)]
        let restore_sync = if take_discard_sync_failure(&self.path) {
            let prior = self.sync_parent;
            self.sync_parent = |_| Err(io::Error::other("injected directory sync failure"));
            Some(prior)
        } else {
            None
        };
        let uncertain = self.save(&next);
        #[cfg(test)]
        if let Some(prior) = restore_sync {
            self.sync_parent = prior;
        }
        let uncertain = uncertain?;
        self.state = next;
        Ok(uncertain.map(|source| {
            format!(
                "native delivery: the message was discarded, but the state file's durability is uncertain ({source})"
            )
        }))
    }

    /// Rows held because their launch is gone can never be adopted or sent.
    /// Make that terminal in one save, after completions have been drained, so
    /// an answer still in flight wins over retirement.
    pub(crate) fn retire_stale(
        &mut self,
        bindings: &HashMap<String, Binding>,
    ) -> io::Result<usize> {
        let mut next = self.state.clone();
        let mut retired = 0;
        for message in next.messages.iter_mut() {
            if bindings.contains_key(&message.destination) && is_stale_hold(message) {
                message.status = Status::Failed {
                    reason: STALE_HOLD.to_owned(),
                };
                next.counters.stale_retired += 1;
                next.counters.failed += 1;
                retired += 1;
            }
        }
        if retired > 0 {
            self.trim_history(&mut next);
            self.update(next, "stale mail")?;
        }
        Ok(retired)
    }

    /// A row past its bound is terminal, never resent. Its reason leaves room
    /// for a late authenticated receipt to correct it through `resolve`.
    pub(crate) fn expire_uncertain(&mut self, now_ms: u128) -> io::Result<usize> {
        let mut next = self.state.clone();
        let mut expired = 0;
        for message in next.messages.iter_mut() {
            if uncertain_expired(message, now_ms) {
                message.status = Status::Failed {
                    reason: UNCONFIRMED_FAILED.to_owned(),
                };
                next.counters.unconfirmed_failed += 1;
                next.counters.failed += 1;
                expired += 1;
            }
        }
        if expired > 0 {
            self.trim_history(&mut next);
            self.update(next, "unconfirmed mail")?;
        }
        Ok(expired)
    }

    pub fn acknowledge(&mut self, id: &str, binding: &Binding, hash: &str) -> io::Result<()> {
        let mut next = self.state.clone();
        let item = next
            .messages
            .iter_mut()
            .find(|m| m.id == id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "message not found"))?;
        if &item.binding != binding || item.hash != hash || item.status != Status::Accepted {
            return Err(io::Error::other("receipt does not match accepted message"));
        }
        item.status = Status::Acknowledged;
        self.trim_history(&mut next);
        self.update(next, id)
    }
}
