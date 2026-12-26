//! Keeps this program below its own share of Hyperliquid's request limit, and
//! decides who goes first while requests have to wait.
use keeper_hyperliquid::Action;
use std::{
    collections::{BTreeSet, VecDeque},
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{
    select,
    sync::Notify,
    time::{Instant, sleep_until},
};

/// Requests that have to wait are sent in this order, and in the order of their
/// arrival within one priority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    /// Cancels, orders that can only reduce a position, and using up a nonce, which
    /// is how a lost cancel is found out about.
    ReduceRisk,
    /// Finding out what became of the account's own orders.
    Reconcile,
    /// Every other action.
    OpenRisk,
    /// Filling in market data.
    MarketData,
}

impl Priority {
    /// The priority of an action that is about to be sent.
    pub fn of(action: &Action) -> Self {
        let reduces = match action {
            Action::Cancel { .. }
            | Action::CancelByCloid { .. }
            | Action::TwapCancel { .. }
            | Action::Noop => true,
            Action::Order { orders, .. } => orders.iter().all(|order| order.reduce_only),
            Action::Modify { modify, .. } => modify.order.reduce_only,
            Action::BatchModify { modifies, .. } => {
                modifies.iter().all(|modify| modify.order.reduce_only)
            }
            Action::TwapOrder { twap, .. } => twap.reduce_only,
            Action::ScheduleCancel { time } => time.is_some(),
            _ => false,
        };
        if reduces {
            Self::ReduceRisk
        } else {
            Self::OpenRisk
        }
    }
}

/// Hyperliquid counts weight per minute.
const WINDOW: Duration = Duration::from_secs(60);
/// How long to leave Hyperliquid alone after it said that this address sends too
/// much. The documentation gives no number and the answer names none; testnet
/// kept refusing for close to a minute.
const PAUSE: Duration = Duration::from_secs(10);

pub(crate) struct Limiter {
    limit: u32,
    window: Duration,
    pause: Duration,
    state: Mutex<State>,
    /// Something changed that may let the first in the queue go.
    changed: Notify,
}

#[derive(Default)]
struct State {
    next_id: u64,
    waiting: BTreeSet<(Priority, u64)>,
    /// What was let through within the window, oldest first.
    spent: VecDeque<Spent>,
    paused_until: Option<Instant>,
}

struct Spent {
    id: u64,
    at: Instant,
    weight: u32,
}

/// What a request was let through with.
pub(crate) struct Reservation<'a> {
    limiter: &'a Limiter,
    id: u64,
}

impl Limiter {
    pub fn new(limit: u32) -> Self {
        Self::with_times(limit, WINDOW, PAUSE)
    }

    pub fn with_times(limit: u32, window: Duration, pause: Duration) -> Self {
        Self {
            limit,
            window,
            pause,
            state: Mutex::default(),
            changed: Notify::new(),
        }
    }

    /// Waits until a request of this weight may be sent. Never refuses. Within any
    /// window, the weights add up to no more than the limit; only a request that
    /// is heavier than the limit by itself exceeds it, and goes alone.
    pub async fn acquire(&self, priority: Priority, weight: u32) -> Reservation<'_> {
        let place = Place {
            limiter: self,
            key: self.lock().join(priority),
        };
        loop {
            let changed = self.changed.notified();
            match self.reserve(place.key, weight) {
                Ok(reservation) => return reservation,
                Err(Some(at)) => select! {
                    () = changed => {}
                    () = sleep_until(at) => {}
                },
                Err(None) => changed.await,
            }
        }
    }

    /// If it is not this request's turn, returns when to look again.
    fn reserve(
        &self,
        key: (Priority, u64),
        weight: u32,
    ) -> Result<Reservation<'_>, Option<Instant>> {
        let (mut state, now, id) = (self.lock(), Instant::now(), key.1);
        match state.ready_at(key, weight, self, now) {
            Some(at) if at <= now => {
                state.spent.push_back(Spent {
                    id,
                    at: now,
                    weight,
                });
                Ok(Reservation { limiter: self, id })
            }
            later => Err(later),
        }
    }

    /// Hyperliquid refused a request because of its limit, which other programs
    /// behind the same address share. Holds back everything but what reduces risk.
    pub fn pause(&self) {
        self.lock().paused_until = Some(Instant::now() + self.pause);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn join(&mut self, priority: Priority) -> (Priority, u64) {
        self.next_id += 1;
        let key = (priority, self.next_id);
        self.waiting.insert(key);
        key
    }

    /// When this request fits, as things stand now. `None` while others go first.
    ///
    /// A light request never overtakes a heavy one of higher priority, or the
    /// heavy one might wait forever.
    fn ready_at(
        &mut self,
        key: (Priority, u64),
        weight: u32,
        rules: &Limiter,
        now: Instant,
    ) -> Option<Instant> {
        if self.waiting.first() != Some(&key) {
            return None;
        }
        while self
            .spent
            .front()
            .is_some_and(|spent| spent.at + rules.window <= now)
        {
            self.spent.pop_front();
        }
        let mut used: u32 = self.spent.iter().map(|spent| spent.weight).sum();
        let mut at = now;
        for spent in &self.spent {
            if used + weight <= rules.limit {
                break;
            }
            used -= spent.weight;
            at = spent.at + rules.window;
        }
        match self.paused_until {
            Some(until) if key.0 != Priority::ReduceRisk => Some(at.max(until)),
            _ => Some(at),
        }
    }
}

/// A place in the queue. Whoever stops waiting must not block the others.
struct Place<'a> {
    limiter: &'a Limiter,
    key: (Priority, u64),
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.limiter.lock().waiting.remove(&self.key);
        self.limiter.changed.notify_waiters();
    }
}

impl Reservation<'_> {
    /// Gives back what was reserved for a longer answer than the one that came.
    pub fn settle(self, weight: u32) {
        let mut state = self.limiter.lock();
        if let Some(spent) = state.spent.iter_mut().find(|spent| spent.id == self.id) {
            spent.weight = spent.weight.min(weight);
        }
        drop(state);
        self.limiter.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keeper_hyperliquid::{
        Action, Cancel, Grouping, Modify, OidOrCloid, Order, OrderType, Tif, Tpsl,
    };
    use std::sync::{Arc, Mutex};
    use tokio::time::sleep;

    const MINUTE: Duration = Duration::from_secs(60);

    /// Lets the requests join the queue in this order and returns the second at
    /// which each of them was let through.
    async fn run(
        limiter: Limiter,
        requests: &[(&'static str, Priority, u32)],
    ) -> Vec<(&'static str, u64)> {
        let (limiter, start) = (Arc::new(limiter), Instant::now());
        let done = Arc::new(Mutex::new(Vec::new()));
        let tasks: Vec<_> = requests
            .iter()
            .map(|&(name, priority, weight)| {
                let (limiter, done) = (limiter.clone(), done.clone());
                tokio::spawn(async move {
                    limiter.acquire(priority, weight).await;
                    let second = start.elapsed().as_secs();
                    done.lock().unwrap().push((name, second));
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        let done = done.lock().unwrap();
        done.clone()
    }

    #[tokio::test(start_paused = true)]
    async fn queue_is_sorted_by_priority_and_then_by_arrival() {
        use Priority::{MarketData, OpenRisk, Reconcile, ReduceRisk};
        let done = run(
            Limiter::new(10),
            &[
                ("fills the limit", OpenRisk, 10),
                ("candles", MarketData, 5),
                ("open 1", OpenRisk, 5),
                ("open 2", OpenRisk, 5),
                ("fills", Reconcile, 10),
                ("cancel", ReduceRisk, 10),
            ],
        );
        assert_eq!(
            done.await,
            [
                ("fills the limit", 0),
                ("cancel", 60),
                ("fills", 120),
                ("open 1", 180),
                ("open 2", 180),
                ("candles", 240),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn light_request_does_not_overtake_a_heavy_one() {
        let done = run(
            Limiter::new(10),
            &[
                ("first", Priority::Reconcile, 5),
                ("heavy", Priority::Reconcile, 8),
                ("light", Priority::MarketData, 1),
            ],
        );
        assert_eq!(done.await, [("first", 0), ("heavy", 60), ("light", 60)]);
    }

    #[tokio::test(start_paused = true)]
    async fn no_minute_exceeds_the_limit_and_nothing_is_lost() {
        let limiter = Limiter::new(600);
        let mut sent = Vec::new();
        // Uneven weights at uneven times, 6000 in all.
        for step in 0..240_u32 {
            let weight = 10 + step % 31;
            limiter.acquire(Priority::Reconcile, weight).await;
            sent.push((Instant::now(), weight));
            sleep(Duration::from_millis(u64::from(step * 37 % 900))).await;
        }
        assert_eq!(sent.len(), 240);
        for (end, _) in &sent {
            let within = |at: &Instant| *at <= *end && *at + MINUTE > *end;
            let used: u32 = sent
                .iter()
                .filter(|sent| within(&sent.0))
                .map(|s| s.1)
                .sum();
            assert!(used <= 600, "{used}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn request_above_the_limit_goes_alone_instead_of_never() {
        let done = run(
            Limiter::new(100),
            &[
                ("small", Priority::Reconcile, 20),
                ("too heavy", Priority::Reconcile, 120),
                ("next", Priority::Reconcile, 20),
            ],
        );
        assert_eq!(done.await, [("small", 0), ("too heavy", 60), ("next", 120)]);
    }

    #[tokio::test(start_paused = true)]
    async fn unused_reservation_is_given_back() {
        let (limiter, start) = (Limiter::new(120), Instant::now());
        let reservation = limiter.acquire(Priority::Reconcile, 120).await;
        reservation.settle(21);
        limiter.acquire(Priority::Reconcile, 99).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
        limiter.acquire(Priority::Reconcile, 1).await;
        assert_eq!(start.elapsed(), MINUTE);
    }

    #[tokio::test(start_paused = true)]
    async fn whoever_stops_waiting_makes_room() {
        let (limiter, start) = (Limiter::new(10), Instant::now());
        limiter.acquire(Priority::Reconcile, 5).await;
        let gives_up = limiter.acquire(Priority::Reconcile, 10);
        let waits = async {
            sleep(Duration::from_secs(1)).await;
            limiter.acquire(Priority::Reconcile, 5).await;
        };
        let gives_up = tokio::time::timeout(Duration::from_secs(2), gives_up);
        let (gave_up, ()) = tokio::join!(gives_up, waits);
        assert!(gave_up.is_err());
        assert_eq!(start.elapsed().as_secs(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn pause_holds_back_all_but_what_reduces_risk() {
        let limiter = Limiter::new(10);
        limiter.pause();
        let done = run(
            limiter,
            &[
                ("open", Priority::OpenRisk, 1),
                ("cancel", Priority::ReduceRisk, 1),
            ],
        );
        assert_eq!(done.await, [("cancel", 0), ("open", 10)]);
    }

    #[test]
    fn priority_follows_from_the_action() {
        let order = |reduce_only| Order {
            asset: 0,
            is_buy: false,
            price: "1".parse().unwrap(),
            size: "1".parse().unwrap(),
            reduce_only,
            order_type: OrderType::Trigger {
                is_market: true,
                trigger_price: "1".parse().unwrap(),
                tpsl: Tpsl::Sl,
            },
            cloid: None,
        };
        let orders = |orders| Action::Order {
            orders,
            grouping: Grouping::Na,
            builder: None,
        };
        let modify = |reduce_only| Action::Modify {
            modify: Modify {
                oid: OidOrCloid::Oid(1),
                order: Order {
                    order_type: OrderType::Limit { tif: Tif::Gtc },
                    ..order(reduce_only)
                },
            },
            always_place: false,
        };
        let cancel = Action::Cancel {
            cancels: vec![Cancel { asset: 0, oid: 1 }],
            fast: false,
        };
        for (action, priority) in [
            (cancel, Priority::ReduceRisk),
            (orders(vec![order(true), order(true)]), Priority::ReduceRisk),
            (orders(vec![order(true), order(false)]), Priority::OpenRisk),
            (modify(true), Priority::ReduceRisk),
            (modify(false), Priority::OpenRisk),
            (
                Action::ScheduleCancel { time: Some(1) },
                Priority::ReduceRisk,
            ),
            (Action::ScheduleCancel { time: None }, Priority::OpenRisk),
        ] {
            assert_eq!(Priority::of(&action), priority, "{action:?}");
        }
    }
}
