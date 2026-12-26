//! The status and its latest changes, for everyone who follows it.
//!
//! The rules are in `protocol/status.md`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use keeper_protocol::PROTOCOL_VERSION;
use keeper_protocol::sigla::keeper::status::v1::{
    DeploymentState, StatusCursor, StatusDelta, StatusLive, StatusSnapshot, StatusUpdate,
    status_update::Update,
};
use tokio::sync::watch;

use crate::status::changes;

/// How many changes are kept for devices that come back. A deployment that trades
/// once a minute, with a few changes per order, fills this in some hours. Whoever
/// was away for longer gets a snapshot, which is about as large as a few changes.
const KEPT_DELTAS: usize = 1_000;

/// The status of this Keeper since it was started.
///
/// Clones are the same feed.
#[derive(Clone)]
pub struct StatusFeed(Arc<Shared>);

struct Shared {
    history: Mutex<History>,
    /// The latest sequence.
    latest: watch::Sender<u64>,
}

struct History {
    generation: u64,
    sequence: u64,
    status: StatusSnapshot,
    /// The latest is the one that led to `sequence`.
    deltas: VecDeque<StatusDelta>,
    kept: usize,
}

impl StatusFeed {
    /// Begins a new generation.
    ///
    /// # Panics
    ///
    /// If the operating system has no random numbers. Nothing works then.
    #[must_use]
    pub fn new(status: StatusSnapshot) -> Self {
        let generation = getrandom::u64().expect("the operating system gives random numbers");
        Self::with_generation(generation.max(1), KEPT_DELTAS, status)
    }

    pub(crate) fn with_generation(generation: u64, kept: usize, status: StatusSnapshot) -> Self {
        let sequence = 1;
        Self(Arc::new(Shared {
            history: Mutex::new(History {
                generation,
                sequence,
                status,
                deltas: VecDeque::new(),
                kept,
            }),
            latest: watch::Sender::new(sequence),
        }))
    }

    /// Takes in the status as it is now. Does nothing if only the time is another.
    pub fn publish(&self, status: StatusSnapshot) {
        let mut history = self.history();
        let changes = changes(&history.status, &status);
        if changes.is_empty() {
            return;
        }
        history.sequence += 1;
        if history.deltas.len() == history.kept {
            history.deltas.pop_front();
        }
        history.deltas.push_back(StatusDelta {
            changed_at_ms: status.taken_at_ms,
            changes,
        });
        history.status = status;
        let sequence = history.sequence;
        drop(history);
        self.0.latest.send_replace(sequence);
    }

    /// Whether a deployment is trading.
    #[must_use]
    pub fn is_trading(&self) -> bool {
        let history = self.history();
        let mut deployments = history.status.deployments.iter();
        deployments.any(|deployment| deployment.state() == DeploymentState::Running)
    }

    /// Follows the status from `cursor` on, or from a snapshot if that is not
    /// possible.
    #[must_use]
    pub fn subscribe(&self, cursor: Option<StatusCursor>) -> Subscription {
        let history = self.history();
        let position = cursor
            .filter(|cursor| {
                cursor.generation == history.generation && history.has_deltas_after(cursor.sequence)
            })
            .map(|cursor| cursor.sequence);
        drop(history);
        Subscription {
            latest: self.0.latest.subscribe(),
            feed: self.clone(),
            position,
            is_live: false,
        }
    }

    fn history(&self) -> MutexGuard<'_, History> {
        // Nothing in here can panic halfway through a change.
        let history = self.0.history.lock();
        history.unwrap_or_else(PoisonError::into_inner)
    }
}

impl History {
    fn has_deltas_after(&self, sequence: u64) -> bool {
        let oldest = self.sequence - self.deltas.len() as u64;
        (oldest..=self.sequence).contains(&sequence)
    }

    fn update(&self, sequence: u64, update: Update) -> StatusUpdate {
        StatusUpdate {
            protocol_version: PROTOCOL_VERSION,
            cursor: Some(StatusCursor {
                generation: self.generation,
                sequence,
            }),
            update: Some(update),
        }
    }
}

/// One device that follows the status.
pub struct Subscription {
    feed: StatusFeed,
    latest: watch::Receiver<u64>,
    /// Where the device is. `None` if it needs a snapshot.
    position: Option<u64>,
    is_live: bool,
}

impl Subscription {
    /// Waits for the next update for this device. Can be dropped without losing
    /// one.
    ///
    /// A device that reads so slowly that the changes it needs are gone gets
    /// another snapshot.
    pub async fn next(&mut self) -> StatusUpdate {
        loop {
            // Before looking, so that nothing that comes later goes unnoticed.
            self.latest.borrow_and_update();
            if let Some(update) = self.ready() {
                return update;
            }
            // The feed is right here, so its sender is too.
            let _ = self.latest.changed().await;
        }
    }

    fn ready(&mut self) -> Option<StatusUpdate> {
        let history = self.feed.history();
        let here = self
            .position
            .filter(|sequence| history.has_deltas_after(*sequence));
        let Some(here) = here else {
            self.position = Some(history.sequence);
            self.is_live = false;
            let snapshot = history.status.clone();
            return Some(history.update(history.sequence, Update::Snapshot(snapshot)));
        };
        if here < history.sequence {
            let back = usize::try_from(history.sequence - here).ok()?;
            let delta = history.deltas[history.deltas.len() - back].clone();
            self.position = Some(here + 1);
            return Some(history.update(here + 1, Update::Delta(delta)));
        }
        (!std::mem::replace(&mut self.is_live, true))
            .then(|| history.update(here, Update::Live(StatusLive {})))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use futures_util::FutureExt;
    use keeper_protocol::prost::Message;
    use keeper_protocol::sigla::keeper::status::v1::{
        DeploymentStatus, KillSwitchStatus, StatusSubscribeRequest,
    };
    use serde_json::Value;

    use super::*;

    fn text(value: &Value) -> &str {
        value.as_str().unwrap()
    }

    /// Keeper's end of `protocol/vectors/status-subscription.json`.
    #[test]
    fn subscriptions_get_what_the_vectors_say() {
        let file = include_str!("../../../protocol/vectors/status-subscription.json");
        let file: Value = serde_json::from_str(file).unwrap();
        let messages = file["messages"].as_array().unwrap().iter();
        let messages: HashMap<_, _> = messages
            .map(|message| {
                let encoded = hex::decode(text(&message["encoded"])).unwrap();
                (text(&message["name"]), encoded)
            })
            .collect();
        let bytes = |name: &Value| messages[text(name)].as_slice();
        let live = StatusUpdate::decode(messages["live-4"].as_slice()).unwrap();
        let generation = live.cursor.unwrap().generation;

        let mut checked = 0;
        for case in file["subscriptions"].as_array().unwrap() {
            // The others are mistakes that Keeper does not make.
            let Some(history) = case["history"].as_array() else {
                continue;
            };
            let mut statuses = history
                .iter()
                .map(|name| StatusSnapshot::decode(bytes(name)).unwrap());
            let kept = case["kept_deltas"].as_u64().unwrap() as usize;
            let feed = StatusFeed::with_generation(generation, kept, statuses.next().unwrap());
            statuses.for_each(|status| feed.publish(status));

            let request = StatusSubscribeRequest::decode(bytes(&case["request"])).unwrap();
            let mut subscription = feed.subscribe(request.resume_from);
            let name = &case["name"];
            for update in case["updates"].as_array().unwrap() {
                let expected = StatusUpdate::decode(bytes(update)).unwrap();
                let given = subscription.next().now_or_never();
                assert_eq!(given, Some(expected), "{name}: {update}");
            }
            assert_eq!(subscription.next().now_or_never(), None, "{name}");
            checked += 1;
        }
        assert_eq!(checked, 8);
    }

    fn status(time: i64) -> StatusSnapshot {
        StatusSnapshot {
            taken_at_ms: time,
            kill_switch: Some(KillSwitchStatus {
                changed_at_ms: time,
                ..KillSwitchStatus::default()
            }),
            ..StatusSnapshot::default()
        }
    }

    #[test]
    fn the_time_alone_is_no_change() {
        let feed = StatusFeed::new(status(1));
        feed.publish(StatusSnapshot {
            taken_at_ms: 2,
            ..status(1)
        });
        let mut subscription = feed.subscribe(None);
        let first = subscription.next().now_or_never().unwrap();
        assert_eq!(first.cursor.unwrap().sequence, 1);
        assert_ne!(first.cursor.unwrap().generation, 0);
    }

    #[test]
    fn whoever_reads_too_slowly_gets_another_snapshot() {
        let feed = StatusFeed::with_generation(1, 2, status(1));
        let mut subscription = feed.subscribe(None);
        let mut next = || subscription.next().now_or_never().unwrap().update.unwrap();
        assert!(matches!(next(), Update::Snapshot(_)));
        assert!(matches!(next(), Update::Live(_)));
        feed.publish(status(2));
        assert!(matches!(next(), Update::Delta(_)));
        for time in 3..=5 {
            feed.publish(status(time));
        }
        assert_eq!(next(), Update::Snapshot(status(5)));
        assert!(matches!(next(), Update::Live(_)));
    }

    #[test]
    fn only_a_running_deployment_trades() {
        let with = |state: DeploymentState| {
            let deployment = DeploymentStatus {
                state: state.into(),
                ..DeploymentStatus::default()
            };
            StatusFeed::new(StatusSnapshot {
                deployments: vec![deployment],
                ..status(1)
            })
        };
        assert!(with(DeploymentState::Running).is_trading());
        assert!(!with(DeploymentState::Paused).is_trading());
        assert!(!StatusFeed::new(status(1)).is_trading());
    }
}
