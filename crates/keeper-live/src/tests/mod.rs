//! The whole way against a [made-up exchange](venue), on a made-up clock.

mod venue;

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use keeper_engine::{
    Approved, Command, Durability, Engine, Envelope, Hash, Installation, Instruction, Limits,
    Loosening, Origin, Package, PauseReason, Phone, Refusal, Store, Strategy, StrategyHost,
    StrategyVersion, Tightening, Verdict,
};
use keeper_events::{Decimal, Funding, OrderStatus, Side, Timestamp};
use keeper_hyperliquid::{Action, HexBytes, Network};
use keeper_hyperliquid_client::{FundsMode, Leverage, Role};
use keeper_strategy_build::{Source, component};
use serde_json::json;
use tokio::task::LocalSet;
use tokio::time::Instant;

use crate::exchange::Exchange;
use crate::live::{Live, LiveError, Report};
use crate::remote::{Commands, Remote, remote};
use crate::start::{NewDeployment, NotReady};
use crate::wind_down::{Holdings, WITHDRAW_WITHIN, withdraw_with_clock};
use venue::{AGENT, Fake, Fault, T0, times_placed};

fn compile(manifest: &str, component: Vec<u8>) -> Arc<Strategy> {
    let package = Package::new(manifest, component).unwrap();
    let host = StrategyHost::new(Limits::LIVE).unwrap();
    Arc::new(host.compile(&package).unwrap())
}

static DCA: LazyLock<Arc<Strategy>> = LazyLock::new(|| {
    compile(
        include_str!("../../../../strategies/dca/manifest.json"),
        component(Source::Package("keeper-strategy-dca")).unwrap(),
    )
});

static PUPPET: LazyLock<Vec<u8>> = LazyLock::new(|| {
    component(Source::Example {
        package: "keeper-strategy-sdk",
        name: "puppet",
    })
    .unwrap()
});

fn deployment(strategy: Arc<Strategy>, params: &str) -> NewDeployment {
    NewDeployment {
        id: "test".into(),
        envelope: Envelope {
            strategy: StrategyVersion::of(&strategy),
            markets: vec!["BTC".into()],
            allocated_usdc: Decimal::from(100),
            max_leverage: 1,
            max_open_orders: 5,
            max_drawdown_percent: Decimal::from(30),
            params_hash: Hash::of(params.as_bytes()),
        },
        strategy,
        params: params.into(),
    }
}

/// Four purchases of 25 USDC, one a minute.
fn dca() -> NewDeployment {
    let params = r#"{"market":"BTC","amount_per_purchase":"25","total_amount":"100","interval":60,"max_slippage":"0.5"}"#;
    deployment(DCA.clone(), params)
}

/// Follows `examples/puppet.rs` in the strategy SDK.
fn puppet(script: &str) -> NewDeployment {
    puppet_with_tier(script, "standard")
}

fn puppet_with_tier(script: &str, tier: &str) -> NewDeployment {
    let manifest = json!({
        "manifest_version": 1,
        "id": "puppet",
        "version": "0.1.0",
        "publisher": "test",
        "title": "Puppet",
        "description": "Follows a script.",
        "interface": "sigla:strategy@0.2.0",
        "markets": [{
            "market": { "param": "market" },
            "channels": [{ "type": "candle", "interval": "1m" }]
        }],
        "intents": ["place-order", "cancel-order", "set-leverage", "set-timer"],
        "params": [
            { "name": "market", "type": "market", "title": "Market" },
            {
                "name": "script",
                "type": "choice",
                "title": "Script",
                "options": [{ "value": script, "title": "The only one" }]
            }
        ],
        "backtest": { "fidelity": "none" },
        "builder_fee": { "tier": tier }
    });
    let params = json!({ "market": "BTC", "script": script }).to_string();
    deployment(compile(&manifest.to_string(), PUPPET.clone()), &params)
}

/// A machine with Keeper on it. Its files outlive the program.
struct Machine {
    files: tempfile::TempDir,
    venue: Fake,
    /// How far the clock of the machine is ahead.
    skew: Rc<Cell<i64>>,
    began: Instant,
    strategy: Arc<Strategy>,
}

type Program = Live<Fake>;

impl Machine {
    fn new(strategy: &Arc<Strategy>) -> Self {
        Self {
            files: tempfile::tempdir().unwrap(),
            venue: Fake::new(),
            skew: Rc::default(),
            began: Instant::now(),
            strategy: strategy.clone(),
        }
    }

    fn path(&self) -> &Path {
        self.files.path()
    }

    /// Starts the program, on whatever is on the disk.
    async fn boot(&self) -> Program {
        self.boot_with_remote().await.0
    }

    async fn boot_with_remote(&self) -> (Program, Remote) {
        let (remote, commands) = remote();
        (self.boot_on(commands).await, remote)
    }

    async fn boot_on(&self, commands: Commands) -> Program {
        let venue = self.venue.clone();
        Live::with_clock(self.engine(), venue, commands, report(), self.wall())
            .await
            .unwrap()
    }

    /// On whatever is on the disk.
    fn engine(&self) -> Engine {
        let mut engine = Engine::open(self.store()).unwrap();
        for (id, _) in engine.not_loaded().unwrap() {
            engine.load(&id, self.strategy.clone()).unwrap();
        }
        engine
    }

    fn store(&self) -> Store {
        Store::open(&self.path().join("keeper.db")).unwrap()
    }

    fn wall(&self) -> Rc<dyn Fn() -> Timestamp> {
        let (began, skew) = (self.began, self.skew.clone());
        Rc::new(move || {
            let passed = u64::try_from(began.elapsed().as_millis()).unwrap();
            (T0 + passed).saturating_add_signed(skew.get())
        })
    }

    /// Lets time pass, with a candle at the end of each minute.
    async fn run(&self, program: &mut Program, seconds: u64) {
        let end = Instant::now() + Duration::from_secs(seconds);
        let mut minute = self.venue.now() / 60_000;
        while Instant::now() < end {
            program.step().await.unwrap();
            if self.venue.now() / 60_000 > minute {
                minute += 1;
                self.venue.close_candle();
            }
        }
    }
}

fn report() -> Report {
    Box::new(|line: &str| println!("{line}"))
}

/// Time passes only while everybody waits, and then at once.
fn on_a_made_up_clock(test: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    LocalSet::new().block_on(&runtime, test);
}

fn number(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn pause_reasons(program: &Program) -> Vec<PauseReason> {
    let pause = program.engine().ledger("test").unwrap().pause();
    pause.map_or_else(Vec::new, |pause| {
        pause.causes.iter().map(|cause| cause.reason).collect()
    })
}

/// The four purchases are there, each of them once, and the ledger knows it.
fn assert_bought_four_times(machine: &Machine, program: &Program) {
    let venue = machine.venue.0.borrow();
    assert_eq!(venue.orders.len(), 4);
    assert!(times_placed(&venue).values().all(|times| *times == 1));
    // 25 USDC at the worst price, which is 0.5% above 50000.
    assert_eq!(venue.position, number("0.00049") * Decimal::from(4));
    let ledger = program.engine().ledger("test").unwrap();
    assert_eq!(ledger.markets()["BTC"].holding.size, venue.position);
    assert_eq!(ledger.fills, 4);
    assert_eq!(program.engine().unresolved().unwrap(), []);
    assert_eq!(pause_reasons(program), []);
}

#[test]
fn a_start_reads_the_mark_before_the_first_candle() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let mut program = machine.boot().await;
        machine
            .venue
            .by_hand(|venue| venue.price = number("50123.4"));
        program.start(Origin::CommandLine, dca()).await.unwrap();
        let events = program.engine().store().log("test", 0).unwrap();
        let keeper_events::EventPayload::Start(start) = &events[0].event.payload else {
            panic!("expected a start");
        };
        assert_eq!(start.markets[0].mark_price, Some(number("50123.4")));
    });
}

#[test]
fn dca_buys_with_an_expiry_and_a_builder_fee() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, dca()).await.unwrap();
        machine.run(&mut program, 600).await;
        assert_bought_four_times(&machine, &program);

        let venue = machine.venue.0.borrow();
        assert!(venue.leverage.is_isolated);
        assert_eq!(venue.leverage.value, 1);
        for order in &venue.orders {
            assert_eq!(order.builder_fee, Some(50));
        }
        for (_, nonce, expires_after) in &venue.sent {
            assert_eq!(*expires_after, Some(nonce + 30_000));
        }
    });
}

#[test]
fn a_reduced_tier_strategy_starts_and_pays_one_basis_point() {
    on_a_made_up_clock(async {
        let new = puppet_with_tier(
            "start leverage l 1\ncandle-1 place buy buy 0.001 91000 ioc",
            "reduced",
        );
        let machine = Machine::new(&new.strategy);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 120).await;
        let venue = machine.venue.0.borrow();
        assert_eq!(venue.orders.len(), 1);
        assert_eq!(venue.orders[0].builder_fee, Some(10));
    });
}

/// A Keeper without deployments keeps running, and whoever watches it sees every
/// purchase of one that is started later.
#[test]
fn an_observer_sees_all_that_happens() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let mut program = machine.boot().await;
        let seen: Rc<RefCell<Vec<Option<u64>>>> = Rc::default();
        let notes = seen.clone();
        program.observe(Box::new(move |engine| {
            let fills = engine.ledger("test").map(|ledger| ledger.fills);
            notes.borrow_mut().push(fills);
        }));
        machine.run(&mut program, 60).await;
        program.start(Origin::CommandLine, dca()).await.unwrap();
        machine.run(&mut program, 600).await;
        let mut seen = seen.take();
        seen.dedup();
        assert_eq!(seen, [None, Some(0), Some(1), Some(2), Some(3), Some(4)]);
    });
}

/// The program dies at every moment of the first three minutes, in steps of the
/// loop: with nothing sent, with an order on its way, with an answer not told yet.
#[test]
fn a_kill_at_any_moment_neither_repeats_nor_loses_an_order() {
    let mut steps = 1;
    let mut kills = 0;
    loop {
        let mut is_over = false;
        on_a_made_up_clock(async {
            let machine = Machine::new(&DCA);
            let mut program = machine.boot().await;
            program.start(Origin::CommandLine, dca()).await.unwrap();
            machine.venue.close_candle();
            for _ in 0..steps {
                program.step().await.unwrap();
            }
            is_over = machine.venue.now() > T0 + 70_000;
            // Whatever it was waiting for is gone with it.
            drop(program);
            let sent = machine.venue.0.borrow().sent.len();

            let mut program = machine.boot().await;
            // Nothing goes out before the comparison.
            program.step().await.unwrap();
            assert_eq!(machine.venue.0.borrow().sent.len(), sent);
            machine.run(&mut program, 700).await;
            assert_bought_four_times(&machine, &program);
        });
        if is_over {
            break;
        }
        kills += 1;
        steps += 1;
    }
    assert!(kills > 60, "{kills}");
}

#[test]
fn a_lost_order_is_given_up_after_its_expiry_and_never_sent_again() {
    for (fault, arrives) in [
        (Fault::Lost, false),
        (Fault::AnswerLost, true),
        (Fault::Late(10), true),
        // Hyperliquid refuses it, and it cannot be looked up.
        (Fault::Late(45), false),
    ] {
        on_a_made_up_clock(async move {
            let machine = Machine::new(&DCA);
            // The first is the leverage.
            machine
                .venue
                .by_hand(|venue| venue.faults = [None, Some(fault)].into());
            let mut program = machine.boot().await;
            program.start(Origin::CommandLine, dca()).await.unwrap();
            machine.venue.close_candle();
            machine.run(&mut program, 20).await;
            let orders = || {
                let venue = machine.venue.0.borrow();
                let is_order =
                    |(action, ..): &&(Action, _, _)| matches!(action, Action::Order { .. });
                venue.sent.iter().filter(is_order).count()
            };
            assert_eq!(orders(), 1);
            let unresolved = program.engine().unresolved().unwrap().len();
            assert_eq!(unresolved, usize::from(!arrives), "{fault:?}");

            machine.run(&mut program, 30).await;
            assert_eq!(program.engine().unresolved().unwrap(), []);
            // The money that was not spent is spent by a later purchase.
            machine.run(&mut program, 600).await;
            assert_bought_four_times(&machine, &program);
            assert_eq!(orders(), if arrives { 4 } else { 5 }, "{fault:?}");
        });
    }
}

const PROTECTED: &str = "start leverage l 1
l-accepted place entry buy 0.001 40000 gtc stop guard 35000";

#[test]
fn an_attached_stop_has_its_own_order_id_and_waits_for_the_parent() {
    let new = puppet(PROTECTED);
    on_a_made_up_clock(async move {
        let machine = Machine::new(&new.strategy);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 10).await;
        let ledger = program.engine().ledger("test").unwrap();
        let orders: Vec<_> = ledger.open_orders().collect();
        assert_eq!(orders.len(), 2);
        assert!(orders[1].waiting_for_parent());
        assert_eq!(orders[1].terms.size, number("0.001"));
        assert_eq!(ledger.order_id(&orders[0].terms.key), Some(1000));
        assert_eq!(ledger.order_id(&orders[1].terms.key), Some(1001));
        assert_eq!(ledger.address_requests(), 2);
        assert_eq!(ledger.pending_address_requests(), 0);
        assert_eq!(machine.venue.0.borrow().orders.len(), 2);
    });
}

#[test]
fn restarting_at_either_side_of_the_send_never_places_the_stop_twice() {
    for arrived in [false, true] {
        let new = puppet(PROTECTED);
        on_a_made_up_clock(async move {
            let machine = Machine::new(&new.strategy);
            machine.venue.by_hand(|venue| {
                venue.faults = [None, Some(Fault::AnswerLost)].into();
                venue.silent = true;
            });
            let mut program = machine.boot().await;
            program.start(Origin::CommandLine, new).await.unwrap();
            for _ in 0..100 {
                program.step().await.unwrap();
                if !arrived && !machine.venue.0.borrow().arrived.is_empty() {
                    machine
                        .venue
                        .by_hand(|venue| venue.queue = Duration::from_secs(120));
                }
                let submitted = program
                    .engine()
                    .ledger("test")
                    .unwrap()
                    .pending_address_requests()
                    == 2;
                if submitted && (!arrived || !machine.venue.0.borrow().orders.is_empty()) {
                    break;
                }
            }
            drop(program);
            let disk = machine.engine();
            let writes = disk.unresolved().unwrap();
            assert_eq!(writes.len(), 1);
            assert!(writes[0].attached_cloid.is_some());
            assert_eq!(disk.ledger("test").unwrap().pending_address_requests(), 2);
            let mut program = machine.boot().await;
            machine.run(&mut program, 60).await;
            let ledger = program.engine().ledger("test").unwrap();
            assert_eq!(ledger.pending_address_requests(), 0);
            assert_eq!(ledger.address_requests(), if arrived { 2 } else { 0 });
            assert_eq!(ledger.open_orders().count(), if arrived { 2 } else { 0 });
            let venue = machine.venue.0.borrow();
            assert_eq!(
                venue
                    .sent
                    .iter()
                    .filter(|(action, ..)| matches!(action, Action::Order { .. }))
                    .count(),
                usize::from(arrived)
            );
            for order in ledger.open_orders() {
                assert!(ledger.order_id(&order.terms.key).is_some());
            }
        });
    }
}

#[test]
fn a_parent_canceled_before_the_lost_reply_is_recovered_releases_its_remainder() {
    for (partial, feed) in [(false, false), (true, false), (false, true), (true, true)] {
        let new = puppet(
            "start leverage l 1
l-accepted place entry buy 0.001 40000 gtc stop guard 35000
guard-canceled timer retry 15000
retry-fired place next buy 0.0016 40000 gtc",
        );
        on_a_made_up_clock(async move {
            let machine = Machine::new(&new.strategy);
            machine.venue.by_hand(|venue| {
                venue.faults = [None, Some(Fault::AnswerLost)].into();
                venue.silent = true;
            });
            let mut program = machine.boot().await;
            program.start(Origin::CommandLine, new).await.unwrap();
            for _ in 0..100 {
                program.step().await.unwrap();
                if !machine.venue.0.borrow().orders.is_empty() {
                    break;
                }
            }
            drop(program);
            let disk = machine.engine();
            assert_eq!(disk.unresolved().unwrap().len(), 1);
            assert!(disk.owner_by_id(1000).is_none());
            machine.venue.by_hand(|venue| {
                if partial {
                    venue.cancel_after_partial_fill();
                } else {
                    venue.cancel(venue.orders[0].state.update.cloid.unwrap());
                }
                venue.cancel(venue.orders[1].state.update.cloid.unwrap());
                venue.silent = false;
                if feed {
                    for index in [0, 1] {
                        let update = venue.orders[index].state.update.clone();
                        venue.report(keeper_hyperliquid_client::Event::OrderUpdate(update));
                    }
                }
            });
            let mut program = machine.boot().await;
            machine.run(&mut program, 30).await;
            let ledger = program.engine().ledger("test").unwrap();
            assert!(pause_reasons(&program).is_empty());
            assert_eq!(ledger.fills, u64::from(partial));
            assert_eq!(
                ledger.markets()["BTC"].holding.size,
                if partial {
                    number("0.0004")
                } else {
                    Decimal::ZERO
                }
            );
            assert_eq!(
                ledger.open_orders().count(),
                1,
                "partial={partial} feed={feed}"
            );
            assert_eq!(machine.venue.0.borrow().orders.len(), 3);
        });
    }
}

#[test]
fn comparison_uses_book_sizes_and_recovers_the_unreported_end_of_a_stop() {
    let new = puppet(PROTECTED);
    on_a_made_up_clock(async move {
        let machine = Machine::new(&new.strategy);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 10).await;
        drop(program);
        machine.venue.by_hand(|venue| {
            venue.orders[0].state.update.remaining_size = number("0.0006");
            venue.orders[1].state.update.status = Some(OrderStatus::Canceled);
            venue.orders[1].state.update.detail = "selfTradeCanceled".into();
        });
        let mut program = machine.boot().await;
        machine.run(&mut program, 15).await;
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.open_orders().count(), 1);
        assert_eq!(
            ledger.open_orders().next().unwrap().terms.size,
            number("0.0006")
        );
        assert!(pause_reasons(&program).is_empty());
        let state = program.engine().deployment("test").unwrap().state();
        assert!(
            std::str::from_utf8(state)
                .unwrap()
                .contains("guard-selfTradeCanceled")
        );
    });
}

#[test]
fn a_fill_during_the_book_read_is_counted_once_even_when_it_arrives_first() {
    let new = puppet(PROTECTED);
    on_a_made_up_clock(async move {
        let machine = Machine::new(&new.strategy);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 10).await;
        drop(program);
        let at = machine.venue.now() - 1_000;
        machine.venue.by_hand(|venue| {
            venue.orders[0].state.update.remaining_size = number("0.0006");
            venue.position = number("0.0004");
        });
        let mut program = machine.boot().await;
        machine.run(&mut program, 5).await;
        machine.venue.by_hand(|venue| {
            venue.orders[0].state.update.remaining_size = number("0.0004");
            venue.position = number("0.0006");
            venue.is_offline = true;
            for (trade_id, size, time) in [(2, "0.0002", at + 1), (1, "0.0004", at)] {
                venue.report(keeper_hyperliquid_client::Event::Fill(
                    keeper_hyperliquid_client::Fill {
                        order_id: 1000,
                        cloid: None,
                        twap_id: None,
                        market: "BTC".into(),
                        side: Side::Buy,
                        price: number("40000"),
                        size: number(size),
                        fee: number("0.01"),
                        fee_token: "USDC".into(),
                        closed_pnl: Decimal::ZERO,
                        liquidity: keeper_events::Liquidity::Maker,
                        trade_id,
                        time,
                    },
                ));
            }
        });
        machine.run(&mut program, 2).await;
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.fills, 2);
        assert_eq!(
            ledger.open_orders().next().unwrap().terms.size,
            number("0.0004")
        );
    });
}

#[test]
fn a_lookup_cancellation_keeps_its_margin_across_a_restart_until_the_fill_arrives() {
    let new = puppet(
        "start leverage l 1
l-accepted place entry buy 0.001 40000 gtc
entry-selfTradeCanceled timer retry 3000
retry-fired place next buy 0.002 40000 gtc",
    );
    on_a_made_up_clock(async move {
        let machine = Machine::new(&new.strategy);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 10).await;
        drop(program);
        machine.venue.by_hand(|venue| {
            venue.position = number("0.0006");
            let update = &mut venue.orders[0].state.update;
            update.status = Some(OrderStatus::Canceled);
            update.detail = "selfTradeCanceled".into();
        });
        let mut program = machine.boot().await;
        machine.run(&mut program, 2).await;
        assert_eq!(
            program
                .engine()
                .ledger("test")
                .unwrap()
                .open_orders()
                .count(),
            0
        );
        drop(program);
        let mut engine = machine.engine();
        engine.poll(machine.venue.now() + 5_000).unwrap();
        let state = engine.deployment("test").unwrap().state();
        assert!(
            std::str::from_utf8(state)
                .unwrap()
                .contains("next-rejected"),
            "{:?}",
            std::str::from_utf8(state)
        );
        assert_eq!(machine.venue.0.borrow().orders.len(), 1);
    });
}

#[test]
fn a_cancellation_lookup_recovers_a_missed_fill_before_releasing_the_remainder() {
    let new = puppet(
        "start leverage l 1
l-accepted place entry buy 0.001 40000 gtc",
    );
    on_a_made_up_clock(async move {
        let machine = Machine::new(&new.strategy);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 10).await;
        machine
            .venue
            .by_hand(|venue| venue.cancel_after_partial_fill());
        machine.run(&mut program, 20).await;
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.fills, 1);
        assert_eq!(ledger.fees, number("0.01"));
        assert_eq!(ledger.markets()["BTC"].holding.size, number("0.0004"));
        assert!(ledger.awaiting_comparison().next().is_none());
        assert!(pause_reasons(&program).is_empty());
    });
}

#[test]
fn an_ioc_partial_fill_activates_the_full_stop_even_before_the_feed_catches_up() {
    let new = puppet(
        "start leverage l 1
l-accepted place entry buy 0.001 51000 ioc stop guard 35000",
    );
    on_a_made_up_clock(async move {
        let machine = Machine::new(&new.strategy);
        machine.venue.by_hand(|venue| {
            venue.silent = true;
            venue.liquidity = Some(number("0.0004"));
        });
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 5).await;
        let ledger = program.engine().ledger("test").unwrap();
        let child = ledger.open_orders().next().unwrap();
        assert!(!child.waiting_for_parent());
        assert_eq!(child.terms.size, number("0.001"));
        assert_eq!(machine.venue.0.borrow().position, number("0.0004"));
        assert_eq!(ledger.address_requests(), 2);
        assert_eq!(ledger.fills, 0);
    });
}

#[test]
fn a_partial_ioc_releases_only_its_untraded_remainder_after_comparison() {
    let new = puppet(
        "start leverage l 1
l-accepted place entry buy 0.001 51000 ioc stop guard 35000
entry-filled timer retry 20000
retry-fired place next buy 0.0015 40000 gtc",
    );
    on_a_made_up_clock(async move {
        let machine = Machine::new(&new.strategy);
        machine
            .venue
            .by_hand(|venue| venue.liquidity = Some(number("0.0004")));
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 25).await;
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.markets()["BTC"].holding.size, number("0.0004"));
        assert_eq!(ledger.open_orders().count(), 2);
        assert_eq!(machine.venue.0.borrow().orders.len(), 3);
    });
}

#[test]
fn a_partial_reduce_only_ioc_waits_for_comparison_before_releasing_the_rest() {
    let new = puppet(
        "start leverage l 1
l-accepted place entry buy 0.001 40000 gtc
entry-fill place exit sell 0.001 49000 ioc reduce-only",
    );
    on_a_made_up_clock(async move {
        let machine = Machine::new(&new.strategy);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 10).await;
        machine.venue.by_hand(|venue| {
            venue.liquidity = Some(number("0.0004"));
            venue.fill_first();
        });
        for _ in 0..100 {
            program.step().await.unwrap();
            if machine.venue.0.borrow().orders.len() == 2 {
                break;
            }
        }
        machine.venue.by_hand(|venue| venue.is_offline = true);
        machine.run(&mut program, 2).await;
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.markets()["BTC"].holding.size, number("0.0006"));
        assert_eq!(ledger.awaiting_comparison().count(), 1);
        drop(program);
        machine.venue.by_hand(|venue| venue.is_offline = false);
        let mut program = machine.boot().await;
        machine.run(&mut program, 15).await;
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.awaiting_comparison().count(), 0);
        assert_eq!(ledger.markets()["BTC"].holding.size, number("0.0006"));
        assert_eq!(ledger.fills, 2);
        assert!(pause_reasons(&program).is_empty());
    });
}

#[test]
fn an_oid_only_fill_before_the_reply_is_delivered_once_even_after_replay() {
    let new = puppet(
        "start leverage l 1
l-accepted place entry buy 0.001 51000 ioc stop guard 35000",
    );
    on_a_made_up_clock(async move {
        let machine = Machine::new(&new.strategy);
        machine.venue.by_hand(|venue| {
            venue.oid_only = true;
            venue.reply_delay = Duration::from_secs(2);
        });
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 10).await;
        assert_eq!(program.engine().ledger("test").unwrap().fills, 1);
        let state = program.engine().deployment("test").unwrap().state();
        assert!(std::str::from_utf8(state).unwrap().contains("guard-open"));
        drop(program);
        let mut program = machine.boot().await;
        machine.run(&mut program, 10).await;
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.fills, 1);
        assert_eq!(ledger.markets()["BTC"].holding.size, number("0.001"));
        assert_eq!(ledger.address_requests(), 2);
        assert!(pause_reasons(&program).is_empty());
    });
}

#[test]
fn an_oid_only_child_fill_keeps_its_fee_through_a_comparison_and_restart() {
    let new = puppet(
        "start leverage l 1
l-accepted place entry buy 0.001 51000 ioc stop guard 35000",
    );
    on_a_made_up_clock(async move {
        let machine = Machine::new(&new.strategy);
        machine.venue.by_hand(|venue| {
            venue.oid_only = true;
            venue.status_delayed = true;
        });
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 5).await;
        machine.venue.by_hand(|venue| venue.trigger_stop());
        machine.run(&mut program, 7).await;
        machine.venue.by_hand(|venue| venue.status_delayed = false);
        machine.run(&mut program, 15).await;
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.fills, 2);
        assert_eq!(ledger.fees, number("0.02"));
        assert_eq!(ledger.markets()["BTC"].holding.size, Decimal::ZERO);
        drop(program);
        let mut program = machine.boot().await;
        machine.run(&mut program, 15).await;
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.fills, 2);
        assert_eq!(ledger.fees, number("0.02"));
        assert!(pause_reasons(&program).is_empty());
    });
}

#[test]
fn a_rejected_order_costs_one_request_and_the_strategy_hears_why() {
    let new = puppet(
        "start leverage l 1
l-accepted place entry buy 0.0001 40000 gtc",
    );
    on_a_made_up_clock(async move {
        let machine = Machine::new(&new.strategy);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 10).await;
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.address_requests(), 1);
        assert_eq!(ledger.open_orders().count(), 0);
        let state = program.engine().deployment("test").unwrap().state();
        assert!(
            std::str::from_utf8(state)
                .unwrap()
                .contains("entry-minTradeNtlRejected")
        );
    });
}

#[test]
fn an_old_report_with_a_reused_client_id_cannot_claim_a_new_order() {
    let new = puppet(PROTECTED);
    on_a_made_up_clock(async move {
        let machine = Machine::new(&new.strategy);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 10).await;
        machine.venue.by_hand(|venue| {
            let mut update = venue.orders[0].state.update.clone();
            update.order_id = 42;
            update.time = T0 - 60_000;
            update.status = Some(OrderStatus::Canceled);
            update.detail = "canceled".into();
            venue.report(keeper_hyperliquid_client::Event::OrderUpdate(update));
            venue.fill_first();
        });
        machine.run(&mut program, 10).await;
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.fills, 1);
        assert_eq!(ledger.open_orders().count(), 1);
        assert_eq!(ledger.address_requests(), 2);
        assert!(pause_reasons(&program).is_empty());
        let state = program.engine().deployment("test").unwrap().state();
        assert!(std::str::from_utf8(state).unwrap().contains("guard-open"));
    });
}

#[test]
fn a_flat_account_loses_a_position_stop_and_the_strategy_hears_the_reason() {
    let new = puppet(
        "start leverage l 1
l-accepted place entry buy 0.001 51000 ioc
entry-fill position-stop guard 35000",
    );
    on_a_made_up_clock(async move {
        let machine = Machine::new(&new.strategy);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 10).await;
        let ledger = program.engine().ledger("test").unwrap();
        let stop = ledger.open_orders().next().unwrap();
        assert_eq!(stop.terms.size, Decimal::ZERO);
        assert_eq!(ledger.order_id(&stop.terms.key), Some(1001));
        machine.venue.by_hand(|venue| {
            let mut update = venue.orders[1].state.update.clone();
            update.status = Some(OrderStatus::Canceled);
            update.detail = "reduceOnlyCanceled".into();
            venue.orders[1].state.update = update.clone();
            venue.report(keeper_hyperliquid_client::Event::OrderUpdate(update));
        });
        machine.run(&mut program, 10).await;
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.open_orders().count(), 0);
        let state = program.engine().deployment("test").unwrap().state();
        assert!(
            std::str::from_utf8(state)
                .unwrap()
                .contains("guard-reduceOnlyCanceled")
        );
    });
}

const RESTING: &str = "start leverage l 1
l-accepted place low buy 0.001 40000 gtc";

/// A cancellation has no expiry. Its nonce is used up instead.
#[test]
fn a_lost_cancellation_is_made_impossible_before_there_is_another() {
    let new = puppet(RESTING);
    let strategy = new.strategy.clone();
    drop(new);
    for (fault, cancels, noops) in [
        (Fault::Lost, 2, 1),
        (Fault::AnswerLost, 1, 0),
        // Arrives after the `noop`, and is refused.
        (Fault::Late(20), 2, 1),
    ] {
        let strategy = strategy.clone();
        on_a_made_up_clock(async move {
            let machine = Machine::new(&strategy);
            let mut program = machine.boot().await;
            program
                .start(Origin::CommandLine, puppet(RESTING))
                .await
                .unwrap();
            machine.run(&mut program, 10).await;
            assert_eq!(machine.venue.0.borrow().open().count(), 1);

            // Somebody else's position appears, so the engine withdraws the order.
            machine.venue.by_hand(|venue| {
                venue.position = Decimal::ONE;
                venue.faults = [Some(fault)].into();
            });
            machine.run(&mut program, 340).await;
            assert_eq!(pause_reasons(&program), [PauseReason::PositionMismatch]);
            assert_eq!(machine.venue.0.borrow().open().count(), 0);
            let venue = machine.venue.0.borrow();
            let count = |is_it: fn(&Action) -> bool| {
                venue
                    .sent
                    .iter()
                    .filter(|(action, ..)| is_it(action))
                    .count()
            };
            let cancelled = count(|action| matches!(action, Action::CancelByCloid { .. }));
            assert_eq!(cancelled, cancels, "{fault:?}");
            let used_up = count(|action| matches!(action, Action::Noop));
            assert_eq!(used_up, noops, "{fault:?}");
            // Of two cancellations, only the second was carried out.
            let carried_out = venue
                .arrived
                .iter()
                .filter(|action| matches!(action, Action::CancelByCloid { .. }));
            assert_eq!(carried_out.count(), 1, "{fault:?}");
            for (action, _, expires_after) in &venue.sent {
                let reduces = matches!(action, Action::CancelByCloid { .. } | Action::Noop);
                assert_eq!(expires_after.is_none(), reduces);
            }
            assert_eq!(program.engine().unresolved().unwrap(), []);
        });
    }
}

/// While the program is not running, the user does something in the market.
#[test]
fn what_changed_while_the_program_was_off_pauses_the_deployment() {
    type Change = (&'static str, fn(&mut venue::Venue));
    let changes: [Change; 3] = [
        ("position", |venue| venue.position += Decimal::ONE),
        ("position", |venue| venue.position = Decimal::ZERO),
        ("leverage", |venue| {
            venue.leverage = Leverage {
                is_isolated: false,
                value: 1,
            };
        }),
    ];
    for (what, change) in changes {
        on_a_made_up_clock(async move {
            let machine = Machine::new(&DCA);
            let mut program = machine.boot().await;
            program.start(Origin::CommandLine, dca()).await.unwrap();
            machine.run(&mut program, 70).await;
            assert_eq!(machine.venue.0.borrow().orders.len(), 1);
            drop(program);

            machine.venue.by_hand(change);
            let sent = machine.venue.0.borrow().sent.len();
            let mut program = machine.boot().await;
            machine.run(&mut program, 300).await;
            assert_eq!(pause_reasons(&program), [PauseReason::PositionMismatch]);
            let ledger = program.engine().ledger("test").unwrap();
            let message = &ledger.pause().unwrap().causes[0].message;
            assert!(message.contains(what), "{message}");
            assert_eq!(machine.venue.0.borrow().sent.len(), sent, "nothing is sent");
        });
    }
}

#[test]
fn somebody_elses_order_in_the_market_pauses_the_deployment() {
    let new = puppet(RESTING);
    let strategy = new.strategy.clone();
    on_a_made_up_clock(async move {
        let machine = Machine::new(&strategy);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 400).await;
        assert_eq!(pause_reasons(&program), [], "its own order is fine");
        machine.venue.by_hand(|venue| {
            let own = &venue.orders[0];
            let mut state = own.state.clone();
            state.update.cloid = None;
            state.update.order_id = 7;
            venue.orders.push(venue::Order {
                attached: None,
                state,
                side: own.side,
                builder_fee: None,
            });
        });
        machine.run(&mut program, 400).await;
        assert_eq!(pause_reasons(&program), [PauseReason::PositionMismatch]);
        // Its own is withdrawn, the other one is not Keeper's to touch.
        let venue = machine.venue.0.borrow();
        let left: Vec<_> = venue
            .open()
            .map(|order| order.state.update.order_id)
            .collect();
        assert_eq!(left, [7]);
    });
}

#[test]
fn a_deployment_starts_only_if_everything_is_ready() {
    type Case = (fn(&mut venue::Venue), fn(&NotReady) -> bool);
    let cases: [Case; 8] = [
        (
            |venue| venue.position = Decimal::ONE,
            |reason| matches!(reason, NotReady::MarketInUse { by, .. } if by.contains("position")),
        ),
        (
            |venue| {
                let order = keeper_hyperliquid::Order {
                    asset: 0,
                    is_buy: true,
                    price: "40000".parse().unwrap(),
                    size: "0.001".parse().unwrap(),
                    reduce_only: false,
                    order_type: keeper_hyperliquid::OrderType::Limit {
                        tif: keeper_hyperliquid::Tif::Gtc,
                    },
                    cloid: None,
                };
                venue.rest(&order);
            },
            |reason| matches!(reason, NotReady::MarketInUse { by, .. } if by.contains("order")),
        ),
        (
            |venue| (venue.perp, venue.spot) = (Decimal::ONE, Decimal::from(500)),
            |reason| matches!(reason, NotReady::FundsOnSpotSide { .. }),
        ),
        (
            |venue| venue.perp = Decimal::from(99),
            |reason| matches!(reason, NotReady::NotEnoughFunds { .. }),
        ),
        (
            |venue| venue.mode = FundsMode::Unified,
            |reason| matches!(reason, NotReady::NotEnoughFunds { .. }),
        ),
        (
            |venue| venue.mode = FundsMode::Other("portfolioMargin".into()),
            |reason| matches!(reason, NotReady::UnknownFundsMode(_)),
        ),
        (
            |venue| venue.elsewhere = 999,
            |reason| matches!(reason, NotReady::TooManyOrders { others: 999, .. }),
        ),
        (
            |venue| venue.request_limit.used = 9_999,
            |reason| matches!(reason, NotReady::TooFewRequests { left: 1, .. }),
        ),
    ];
    for (index, (change, expected)) in cases.into_iter().enumerate() {
        on_a_made_up_clock(async move {
            let machine = Machine::new(&DCA);
            machine.venue.by_hand(change);
            let mut program = machine.boot().await;
            let result = program.start(Origin::CommandLine, dca()).await;
            let Err(LiveError::NotReady(reason)) = result else {
                panic!("case {index} started");
            };
            assert!(expected(&reason), "case {index}: {reason}");
            assert_eq!(program.engine().deployments().count(), 0);
            assert!(machine.venue.0.borrow().sent.is_empty());
        });
    }
}

/// Boots a program, changes what Hyperliquid says about the agent, and tries to
/// start a deployment.
async fn refusal(machine: &Machine, change: impl FnOnce(&mut venue::Venue)) -> NotReady {
    machine.venue.by_hand(change);
    let mut program = machine.boot().await;
    let result = program.start(Origin::CommandLine, dca()).await;
    let Err(LiveError::NotReady(reason)) = &result else {
        panic!("it started");
    };
    assert_eq!(program.engine().deployments().count(), 0);
    assert!(machine.venue.0.borrow().sent.is_empty());
    let text = result.as_ref().unwrap_err().to_string();
    assert!(text.ends_with(&format!("[{}]", reason.code())), "{text}");
    reason.clone()
}

#[test]
fn nothing_starts_without_an_approved_agent() {
    // Unknown, and the agent of another account.
    for role in [Role::Other("missing".into()), Role::Agent { user: AGENT }] {
        on_a_made_up_clock(async move {
            let machine = Machine::new(&DCA);
            let reason = refusal(&machine, |venue| {
                venue.agents[0].address = venue::ACCOUNT;
                venue.role = role;
            })
            .await;
            assert_eq!(reason, NotReady::AgentNotApproved(AGENT));
            assert_eq!(reason.code(), "agent-not-approved");
        });
    }
}

#[test]
fn nothing_starts_with_an_expired_agent() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let reason = refusal(&machine, |venue| {
            venue.agents[0].valid_until = Some(T0);
        })
        .await;
        let expected = NotReady::AgentExpired {
            agent: AGENT,
            since: T0,
        };
        assert_eq!(reason, expected);
        assert_eq!(reason.code(), "agent-expired");
    });
    // Hyperliquid has forgotten it, but Keeper has seen it.
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let until = T0 + 60_000;
        machine.venue.by_hand(|venue| {
            (venue.agents[0].valid_until, venue.perp) = (Some(until), "0".parse().unwrap())
        });
        let mut program = machine.boot().await;
        let result = program.start(Origin::CommandLine, dca()).await;
        let expected = |reason: &NotReady| matches!(reason, NotReady::NotEnoughFunds { .. });
        assert!(matches!(result, Err(LiveError::NotReady(reason)) if expected(&reason)));
        drop(program);
        tokio::time::sleep(Duration::from_secs(61)).await;
        let reason = refusal(&machine, |venue| {
            venue.agents.clear();
            venue.role = Role::Other("missing".into());
        })
        .await;
        assert_eq!(reason.code(), "agent-expired");
    });
}

#[test]
fn nothing_starts_with_an_agent_of_another_name() {
    for name in [Some("sigla-keeper"), None] {
        on_a_made_up_clock(async move {
            let machine = Machine::new(&DCA);
            let reason = refusal(&machine, |venue| match name {
                Some(name) => venue.agents[0].name = name.into(),
                // Hyperliquid lists only those that have one.
                None => venue.agents.clear(),
            })
            .await;
            let expected = NotReady::AgentNameWrong {
                agent: AGENT,
                name: name.map(str::to_owned),
            };
            assert_eq!(reason, expected);
            assert_eq!(reason.code(), "agent-name-wrong");
        });
    }
}

#[test]
fn a_wrong_clock_starts_nothing() {
    for skew in [-3_600_000, -8_000, 8_000, 86_400_000] {
        on_a_made_up_clock(async move {
            let machine = Machine::new(&DCA);
            machine.skew.set(skew);
            let mut program = machine.boot().await;
            let result = program.start(Origin::CommandLine, dca()).await;
            assert!(
                matches!(result, Err(LiveError::NotReady(NotReady::ClockIsWrong(_)))),
                "{skew}"
            );
        });
    }
}

/// The clock runs a day ahead for some minutes. The log does not get stuck there.
#[test]
fn a_clock_that_jumps_and_is_set_right_does_no_lasting_harm() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, dca()).await.unwrap();
        machine.run(&mut program, 70).await;
        assert_eq!(machine.venue.0.borrow().orders.len(), 1);

        machine.skew.set(86_400_000);
        machine.run(&mut program, 180).await;
        assert_eq!(
            machine.venue.0.borrow().orders.len(),
            1,
            "nothing is opened"
        );
        let last = |program: &Program| -> Timestamp {
            program.engine().deployment("test").unwrap().last_time()
        };
        assert!(last(&program) <= machine.venue.now());

        machine.skew.set(0);
        machine.run(&mut program, 600).await;
        assert_bought_four_times(&machine, &program);
    });
}

#[test]
fn without_an_approval_orders_have_no_builder_fee() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, dca()).await.unwrap();
        machine.run(&mut program, 10).await;
        // Taken back while it runs: one order is refused, the next has no fee.
        machine.venue.by_hand(|venue| venue.approved_fee = 0);
        machine.run(&mut program, 600).await;
        assert_bought_four_times(&machine, &program);
        let venue = machine.venue.0.borrow();
        let last = venue.orders.last().unwrap();
        assert_eq!(last.builder_fee, None);
        assert_eq!(last.state.update.status, Some(OrderStatus::Filled));
    });
}

/// Nothing can be read when the program starts. It waits, and then goes on.
#[test]
fn an_unreachable_exchange_is_waited_for() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, dca()).await.unwrap();
        machine.run(&mut program, 10).await;
        machine.venue.by_hand(|venue| venue.is_offline = true);
        machine.run(&mut program, 100).await;
        machine.venue.by_hand(|venue| venue.is_offline = false);
        machine.run(&mut program, 700).await;
        assert_bought_four_times(&machine, &program);
    });
}

/// The machine sleeps for ten minutes. The connection has died meanwhile, but does
/// not know it, and an order was filled.
#[test]
fn after_a_sleep_nothing_is_missed() {
    let new = puppet(RESTING);
    let strategy = new.strategy.clone();
    on_a_made_up_clock(async move {
        let machine = Machine::new(&strategy);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 90).await;
        machine.venue.by_hand(|venue| {
            venue.cut_silently();
            venue.fill_first();
        });
        // To the program, a sleep looks as if only the wall clock went on.
        machine.skew.set(600_000);
        machine.venue.by_hand(|venue| venue.pass(600_000));
        machine.run(&mut program, 400).await;
        assert_eq!(pause_reasons(&program), []);
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.fills, 1);
        assert_eq!(ledger.markets()["BTC"].holding.size, number("0.001"));
    });
}

/// An order that would open something waits for the fee, a cancellation does not.
#[test]
fn what_reduces_risk_does_not_wait_for_the_builder_fee() {
    let new = puppet(RESTING);
    let strategy = new.strategy.clone();
    on_a_made_up_clock(async move {
        let machine = Machine::new(&strategy);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 10).await;
        drop(program);
        machine.venue.by_hand(|venue| {
            venue.is_fee_unreadable = true;
            venue.position = Decimal::ONE;
        });
        let mut program = machine.boot().await;
        machine.run(&mut program, 30).await;
        assert_eq!(pause_reasons(&program), [PauseReason::PositionMismatch]);
        assert_eq!(machine.venue.0.borrow().open().count(), 0);
    });
}

/// Without the agent, nobody can find out about a lost cancellation. The position
/// is compared all the same.
#[test]
fn a_request_that_stays_unknown_does_not_stop_the_comparison() {
    let new = puppet(
        "start leverage l 1\nl-accepted place low buy 0.001 40000 gtc\ncandle-1 cancel c low",
    );
    let strategy = new.strategy.clone();
    on_a_made_up_clock(async move {
        let machine = Machine::new(&strategy);
        machine
            .venue
            .by_hand(|venue| venue.faults = [None, None, Some(Fault::Lost)].into());
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 30).await;
        machine.venue.by_hand(|venue| {
            venue.is_agent_gone = true;
            venue.position = Decimal::ONE;
        });
        machine.run(&mut program, 400).await;
        assert_eq!(program.engine().unresolved().unwrap().len(), 1);
        assert_eq!(pause_reasons(&program), [PauseReason::PositionMismatch]);
    });
}

/// A timer goes off while the program is off, and so does something else: the
/// position changes. What the timer sets off must not get out before the
/// comparison.
#[test]
fn nothing_is_opened_before_the_first_comparison() {
    let new = puppet(
        "start leverage l 1
start timer t 60000
l-accepted place low buy 0.001 40000 gtc
t-fired place more buy 0.001 51000 ioc",
    );
    let strategy = new.strategy.clone();
    on_a_made_up_clock(async move {
        let machine = Machine::new(&strategy);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 50).await;
        drop(program);
        tokio::time::sleep(Duration::from_secs(12)).await;

        machine.venue.by_hand(|venue| venue.position = Decimal::ONE);
        let mut program = machine.boot().await;
        machine.run(&mut program, 60).await;
        assert_eq!(pause_reasons(&program), [PauseReason::PositionMismatch]);
        let deployment = program.engine().deployment("test").unwrap();
        let state = String::from_utf8(deployment.state().to_vec()).unwrap();
        assert!(state.contains("more-rejected:paused"), "{state}");
        assert_eq!(machine.venue.0.borrow().orders.len(), 1);
    });
}

// ---- Commands ----

fn engage(id: u8) -> Command {
    Command {
        id: [id; 16],
        what: Tightening::EngageKillSwitch,
    }
}

fn pause(id: u8) -> Command {
    Command {
        id: [id; 16],
        what: Tightening::Pause("test".into()),
    }
}

const STORED: Option<Verdict> = Some(Verdict::Accepted(Durability::Stored));

/// Gives a command and goes on until it is answered.
async fn tell(
    program: &mut Program,
    remote: &Remote,
    command: impl Into<Instruction>,
) -> Option<Verdict> {
    let mut verdict = std::pin::pin!(remote.obey(command));
    loop {
        tokio::select! {
            biased;
            verdict = &mut verdict => return verdict,
            stepped = program.step() => stepped.unwrap(),
        }
    }
}

/// Both commands take back Keeper's own opening order and nothing else.
#[test]
fn a_stop_withdraws_the_opening_order_and_touches_nothing_of_the_user() {
    let script = "start leverage l 1
l-accepted place hold buy 0.001 51000 ioc
hold-fill place low buy 0.001 40000 gtc
low-accepted place protection sell 0.001 60000 gtc reduce-only";
    for command in [engage(1), pause(1)] {
        let new = puppet(script);
        let strategy = new.strategy.clone();
        on_a_made_up_clock(async move {
            let machine = Machine::new(&strategy);
            let (mut program, remote) = machine.boot_with_remote().await;
            program.start(Origin::CommandLine, new).await.unwrap();
            machine.run(&mut program, 10).await;
            machine.venue.by_hand(|venue| {
                assert_eq!(venue.open().count(), 2);
                let order = keeper_hyperliquid::Order {
                    asset: 0,
                    is_buy: true,
                    price: "39000".parse().unwrap(),
                    size: "0.001".parse().unwrap(),
                    reduce_only: false,
                    order_type: keeper_hyperliquid::OrderType::Limit {
                        tif: keeper_hyperliquid::Tif::Gtc,
                    },
                    cloid: None,
                };
                venue.rest(&order);
            });
            assert_eq!(tell(&mut program, &remote, command).await, STORED);
            machine.run(&mut program, 5).await;

            let venue = machine.venue.0.borrow();
            let left: Vec<_> = venue
                .open()
                .map(|order| (order.side, order.state.limit_price))
                .collect();
            let expected = [
                (Side::Sell, Decimal::from(60_000)),
                (Side::Buy, Decimal::from(39_000)),
            ];
            assert_eq!(left, expected);
            assert_eq!(venue.position, number("0.001"));
            let cancels = venue.sent.iter().filter(|(action, ..)| {
                !matches!(action, Action::Order { .. } | Action::UpdateLeverage { .. })
            });
            let cancels: Vec<_> = cancels.map(|(action, ..)| action).collect();
            assert!(
                matches!(cancels[..], [Action::CancelByCloid { .. }]),
                "{cancels:?}"
            );
        });
    }
}

/// An order can wait for its turn for a while. It must not go out after a stop.
#[test]
fn an_order_that_waits_for_its_turn_is_not_sent_after_a_stop() {
    for command in [engage(1), pause(1)] {
        on_a_made_up_clock(async move {
            let machine = Machine::new(&DCA);
            let (mut program, remote) = machine.boot_with_remote().await;
            program.start(Origin::CommandLine, dca()).await.unwrap();
            machine.run(&mut program, 5).await;
            let sent = machine.venue.0.borrow().sent.len();
            machine
                .venue
                .by_hand(|venue| venue.queue = Duration::from_secs(10));
            machine.run(&mut program, 60).await;
            assert_eq!(program.engine().open_writes("test").unwrap().in_flight, 1);

            assert_eq!(tell(&mut program, &remote, command).await, STORED);
            machine.run(&mut program, 200).await;
            assert_eq!(machine.venue.0.borrow().sent.len(), sent);
            assert_eq!(program.engine().unresolved().unwrap(), []);
        });
    }
}

/// Hyperliquid cannot be reached when the program starts, and after that a start is
/// being checked. Neither holds up a stop.
#[test]
fn a_stop_waits_for_nothing() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        machine.venue.by_hand(|venue| venue.is_offline = true);
        let (remote, commands) = remote();
        let mut booting = std::pin::pin!(machine.boot_on(commands));
        let verdict = tokio::select! {
            _ = &mut booting => panic!("it cannot have started"),
            verdict = remote.obey(engage(1)) => verdict,
        };
        assert_eq!(verdict, STORED);
        machine.venue.by_hand(|venue| venue.is_offline = false);
        let mut program = booting.await;
        assert!(program.engine().is_kill_switch_engaged());
        let started = program.start(Origin::CommandLine, dca()).await;
        assert!(started.unwrap_err().to_string().contains("kill switch"));
    });
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let (mut program, remote) = machine.boot_with_remote().await;
        machine
            .venue
            .by_hand(|venue| venue.answers_after = Duration::from_secs(20));
        let (started, verdict) = tokio::join!(program.start(Origin::CommandLine, dca()), async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let asked = Instant::now();
            let verdict = remote.obey(pause(1)).await;
            assert!(asked.elapsed() < Duration::from_secs(1));
            verdict
        });
        // The pause has overtaken the start.
        assert_eq!(verdict, STORED);
        assert!(started.unwrap_err().to_string().contains("paused before"));
        assert_eq!(program.engine().deployments().count(), 0);
        assert!(machine.venue.0.borrow().sent.is_empty());
    });
}

/// The clock jumps, and a pause comes before Hyperliquid was asked for the time. The
/// log must not get stuck at the wrong time.
#[test]
fn a_pause_while_nobody_knows_the_time_does_not_get_into_the_future() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let (mut program, remote) = machine.boot_with_remote().await;
        program.start(Origin::CommandLine, dca()).await.unwrap();
        machine.run(&mut program, 10).await;
        machine.venue.by_hand(|venue| venue.is_offline = true);
        machine.skew.set(86_400_000);
        assert_eq!(tell(&mut program, &remote, pause(1)).await, STORED);
        assert_eq!(pause_reasons(&program), [PauseReason::Requested]);
        let deployment = program.engine().deployment("test").unwrap();
        assert!(deployment.last_time() <= machine.venue.now());
    });
}

// ---- Commands that a phone has signed ----

const PHONE: [u8; 65] = [1; 65];

impl Machine {
    /// Pairs a phone, and starts the program with DCA for it to start.
    async fn boot_for_phone(&self) -> (Program, Remote) {
        let phone = Phone {
            channel_key: PHONE,
            command_key: [2; 65],
            claims_sha256: [3; 32],
            receipt: vec![],
        };
        self.store().pair(T0, &phone, 1).unwrap();
        let (remote, commands) = remote();
        let mut engine = self.engine();
        engine.install(DCA.clone());
        let venue = self.venue.clone();
        let program = Live::with_clock(engine, venue, commands, report(), self.wall());
        (program.await.unwrap(), remote)
    }

    /// As the phone signs it now.
    fn approved(&self, id: u8, program: &Program, what: Loosening) -> Approved {
        let kill_switch = program.engine().kill_switch();
        Approved {
            id: [id; 16],
            device: PHONE,
            issued_at: self.venue.now(),
            expires_at: self.venue.now() + 300_000,
            engagement: kill_switch.map(|state| state.engagement),
            what,
        }
    }

    fn start(&self, id: u8, program: &Program) -> Approved {
        let new = dca();
        let start = Loosening::Start {
            deployment: new.id,
            envelope: new.envelope,
            params: new.params,
        };
        self.approved(id, program, start)
    }

    fn resume(&self, id: u8, program: &Program, accept_changed_positions: bool) -> Approved {
        let ledger = program.engine().ledger("test").unwrap();
        let resumption = Loosening::Resume {
            deployment: "test".into(),
            envelope: dca().envelope,
            pause: ledger.pause().unwrap().id,
            accept_changed_positions,
        };
        self.approved(id, program, resumption)
    }
}

#[test]
fn ending_releases_a_market_after_the_user_flattens_by_hand() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let (mut program, remote) = machine.boot_for_phone().await;
        let start = machine.start(1, &program);
        assert_eq!(tell(&mut program, &remote, start).await, STORED);
        machine.run(&mut program, 100).await;
        assert_eq!(tell(&mut program, &remote, pause(2)).await, STORED);
        machine.venue.by_hand(|venue| {
            assert!(venue.position > Decimal::ZERO);
            venue.position = Decimal::ZERO;
        });
        let end = Command {
            id: [3; 16],
            what: Tightening::End("test".into()),
        };
        assert!(matches!(
            tell(&mut program, &remote, end).await,
            Some(Verdict::End {
                repeated: false,
                ..
            })
        ));
        machine.run(&mut program, 90).await;
        assert_eq!(
            program.engine().deployment("test").unwrap().status(),
            keeper_engine::Status::Ended
        );
        let receipt = program
            .engine()
            .ledger("test")
            .unwrap()
            .end_receipt()
            .unwrap();
        assert_eq!(receipt.remaining.as_deref(), Some(&[][..]));
    });
}

#[test]
fn closing_reports_a_persistent_position_mismatch_without_sending_a_trade() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let (mut program, remote) = machine.boot_for_phone().await;
        let start = machine.start(1, &program);
        assert_eq!(tell(&mut program, &remote, start).await, STORED);
        machine.run(&mut program, 100).await;
        let sent = machine.venue.0.borrow().sent.len();
        machine.venue.by_hand(|venue| venue.position = Decimal::ONE);
        let close = machine.approved(
            2,
            &program,
            Loosening::Close {
                deployment: "test".into(),
                envelope: dca().envelope,
            },
        );
        assert!(matches!(
            tell(&mut program, &remote, close.clone()).await,
            Some(Verdict::End {
                repeated: false,
                ..
            })
        ));
        machine.run(&mut program, 90).await;
        assert_eq!(machine.venue.0.borrow().sent.len(), sent);
        assert_eq!(
            program.engine().deployment("test").unwrap().status(),
            keeper_engine::Status::Paused
        );
        assert!(pause_reasons(&program).contains(&PauseReason::PositionMismatch));
        let Some(Verdict::End {
            receipt,
            repeated: true,
        }) = tell(&mut program, &remote, close).await
        else {
            panic!("lost the close receipt");
        };
        assert_eq!(receipt.error.as_deref(), Some("position-mismatch"));
        assert_eq!(receipt.remaining.as_deref(), Some(&[][..]));
        let end = Command {
            id: [3; 16],
            what: Tightening::End("test".into()),
        };
        assert!(matches!(
            tell(&mut program, &remote, end).await,
            Some(Verdict::End {
                repeated: false,
                ..
            })
        ));
    });
}

#[test]
fn closing_an_already_flat_account_sends_no_order() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let (mut program, remote) = machine.boot_for_phone().await;
        let start = machine.start(1, &program);
        assert_eq!(tell(&mut program, &remote, start).await, STORED);
        machine.run(&mut program, 100).await;
        let sent = machine.venue.0.borrow().sent.len();
        machine.venue.by_hand(|venue| {
            assert!(venue.position > Decimal::ZERO);
            venue.position = Decimal::ZERO;
        });
        let close = machine.approved(
            2,
            &program,
            Loosening::Close {
                deployment: "test".into(),
                envelope: dca().envelope,
            },
        );
        assert!(matches!(
            tell(&mut program, &remote, close).await,
            Some(Verdict::End {
                repeated: false,
                ..
            })
        ));
        machine.run(&mut program, 90).await;
        assert_eq!(machine.venue.0.borrow().sent.len(), sent);
        assert_eq!(
            program.engine().deployment("test").unwrap().status(),
            keeper_engine::Status::Ended
        );
        let ledger = program.engine().ledger("test").unwrap();
        let receipt = ledger.end_receipt().unwrap();
        assert!(receipt.error.is_none());
        assert_eq!(receipt.remaining.as_deref(), Some(&[][..]));
    });
}

#[test]
fn ending_recovers_a_missed_fill_even_when_the_user_changed_the_position() {
    let new = puppet(RESTING);
    on_a_made_up_clock(async move {
        let machine = Machine::new(&new.strategy);
        let (mut program, remote) = machine.boot_with_remote().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 10).await;
        machine.venue.by_hand(|venue| {
            venue.cancel_after_partial_fill();
            venue.position += Decimal::ONE;
        });
        machine.run(&mut program, 30).await;
        assert!(pause_reasons(&program).contains(&PauseReason::PositionMismatch));
        let end = Command {
            id: [1; 16],
            what: Tightening::End("test".into()),
        };
        assert!(matches!(
            tell(&mut program, &remote, end).await,
            Some(Verdict::End {
                repeated: false,
                ..
            })
        ));
        machine.run(&mut program, 90).await;
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.fills, 1);
        assert_eq!(ledger.markets()["BTC"].holding.size, number("0.0004"));
        assert!(ledger.awaiting_comparison().next().is_none());
        assert_eq!(
            ledger.end_receipt().unwrap().remaining.as_deref(),
            Some(&[][..])
        );
        assert_eq!(
            program.engine().deployment("test").unwrap().status(),
            keeper_engine::Status::Ended
        );
    });
}

#[test]
fn ending_identifies_a_retained_stop_by_its_venue_id_after_restart() {
    let new = puppet(
        "start leverage l 1
l-accepted place entry buy 0.001 51000 ioc stop guard 35000",
    );
    on_a_made_up_clock(async move {
        let machine = Machine::new(&new.strategy);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, new).await.unwrap();
        machine.run(&mut program, 10).await;
        let cloid = machine
            .venue
            .0
            .borrow()
            .open()
            .next()
            .unwrap()
            .state
            .update
            .cloid
            .unwrap();
        drop(program);
        machine.venue.by_hand(|venue| venue.oid_only = true);
        let (mut program, remote) = machine.boot_with_remote().await;
        let end = Command {
            id: [1; 16],
            what: Tightening::End("test".into()),
        };
        assert!(matches!(
            tell(&mut program, &remote, end).await,
            Some(Verdict::End {
                repeated: false,
                ..
            })
        ));
        machine.run(&mut program, 90).await;
        let ledger = program.engine().ledger("test").unwrap();
        let orders = ledger.end_receipt().unwrap().remaining.as_ref().unwrap();
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].cloid, cloid);
        assert_eq!(orders[0].terms.size, number("0.001"));
        assert_eq!(machine.venue.0.borrow().open().count(), 1);
    });
}

#[test]
fn a_phone_can_close_while_the_kill_switch_is_engaged() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let (mut program, remote) = machine.boot_for_phone().await;
        let start = machine.start(1, &program);
        assert_eq!(tell(&mut program, &remote, start).await, STORED);
        machine.run(&mut program, 100).await;
        assert!(program.engine().ledger("test").unwrap().fills > 0);
        assert_eq!(tell(&mut program, &remote, engage(2)).await, STORED);
        let close = machine.approved(
            3,
            &program,
            Loosening::Close {
                deployment: "test".into(),
                envelope: dca().envelope,
            },
        );
        let verdict = tell(&mut program, &remote, close.clone()).await;
        assert!(matches!(
            verdict,
            Some(Verdict::End {
                repeated: false,
                ..
            })
        ));
        machine.run(&mut program, 90).await;
        assert!(program.engine().is_kill_switch_engaged());
        assert_eq!(
            program.engine().deployment("test").unwrap().status(),
            keeper_engine::Status::Ended
        );
        machine
            .venue
            .by_hand(|venue| assert_eq!(venue.position, Decimal::ZERO));
        let repeated = tell(&mut program, &remote, close).await;
        assert!(matches!(
            repeated,
            Some(Verdict::End { repeated: true, .. })
        ));
    });
}

#[test]
fn a_phone_starts_a_deployment_that_trades() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let (mut program, remote) = machine.boot_for_phone().await;
        let start = machine.start(1, &program);
        assert_eq!(tell(&mut program, &remote, start.clone()).await, STORED);
        machine.run(&mut program, 600).await;
        assert_bought_four_times(&machine, &program);

        let repeated = Some(Verdict::Repeated(Ok(())));
        assert_eq!(tell(&mut program, &remote, start).await, repeated);
        drop(program);
        let (mut program, _remote) = machine.boot_for_phone().await;
        machine.run(&mut program, 100).await;
        assert_bought_four_times(&machine, &program);
    });
}

/// The phone has lost its connection and sends the same bytes again, while Keeper still
/// asks Hyperliquid.
#[test]
fn a_repeat_waits_for_the_first_one() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let (mut program, remote) = machine.boot_for_phone().await;
        let start = machine.start(1, &program);
        let answers = async { tokio::join!(remote.obey(start.clone()), remote.obey(start)) };
        let mut answers = std::pin::pin!(answers);
        let (first, second) = loop {
            tokio::select! {
                answers = &mut answers => break answers,
                stepped = program.step() => stepped.unwrap(),
            }
        };
        assert_eq!(first, STORED);
        assert_eq!(second, Some(Verdict::Repeated(Ok(()))));
    });
}

#[test]
fn a_phone_is_told_why_nothing_starts() {
    type Case = (fn(&mut venue::Venue), Verdict);
    let cases: [Case; 7] = [
        (
            |venue| venue.agents[0].valid_until = Some(T0),
            Verdict::NotReady("agent-expired"),
        ),
        (
            |venue| venue.agents[0].name = "other".into(),
            Verdict::NotReady("agent-name-wrong"),
        ),
        (
            |venue| venue.perp = Decimal::from(99),
            Verdict::NotReady("not-enough-funds"),
        ),
        (
            |venue| venue.elsewhere = 999,
            Verdict::NotReady("too-many-orders"),
        ),
        (
            |venue| venue.request_limit.used = 9_999,
            Verdict::NotReady("too-few-requests"),
        ),
        (
            |venue| venue.position = Decimal::ONE,
            Verdict::Refused(Refusal::MarketInUse),
        ),
        // What is in the market comes first.
        (
            |venue| (venue.position, venue.perp) = (Decimal::ONE, Decimal::ZERO),
            Verdict::Refused(Refusal::MarketInUse),
        ),
    ];
    for (change, expected) in cases {
        on_a_made_up_clock(async move {
            let machine = Machine::new(&DCA);
            let (mut program, remote) = machine.boot_for_phone().await;
            machine.venue.by_hand(change);
            let start = machine.start(1, &program);
            let verdict = tell(&mut program, &remote, start.clone()).await;
            assert_eq!(verdict, Some(expected));
            assert_eq!(program.engine().deployments().count(), 0);
            let repeated = tell(&mut program, &remote, start).await;
            assert!(matches!(repeated, Some(Verdict::Repeated(Err(_)))));
        });
    }
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        machine.skew.set(8_000);
        let (mut program, remote) = machine.boot_for_phone().await;
        let start = machine.start(1, &program);
        let verdict = tell(&mut program, &remote, start).await;
        assert_eq!(verdict, Some(Verdict::NotReady("clock-is-wrong")));
    });
}

/// Reading the account takes long. Both stops are in force at once, and the start that
/// was being checked comes to nothing.
#[test]
fn a_stop_does_not_wait_for_a_signed_start() {
    for (stop, expected) in [
        (engage(2), Refusal::KillSwitchEngaged),
        (pause(2), Refusal::Superseded),
    ] {
        on_a_made_up_clock(async move {
            let machine = Machine::new(&DCA);
            let (mut program, remote) = machine.boot_for_phone().await;
            machine
                .venue
                .by_hand(|venue| venue.answers_after = Duration::from_secs(20));
            let start = machine.start(1, &program);
            let stopped = async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let asked = Instant::now();
                let verdict = remote.obey(stop).await;
                assert!(asked.elapsed() < Duration::from_secs(1));
                verdict
            };
            let (verdict, stopped) = tokio::join!(tell(&mut program, &remote, start), stopped);
            assert_eq!(stopped, STORED);
            assert_eq!(verdict, Some(Verdict::Refused(expected)));
            machine.run(&mut program, 100).await;
            assert!(machine.venue.0.borrow().sent.is_empty());
        });
    }
}

/// It must not start much later, when the user has moved on. The same bytes work as soon
/// as Hyperliquid answers again.
#[test]
fn a_command_is_given_up_when_hyperliquid_does_not_answer() {
    let faults: [fn(&mut venue::Venue); 2] = [
        |venue| venue.answers_after = Duration::from_secs(100),
        |venue| venue.is_offline = true,
    ];
    for fault in faults {
        on_a_made_up_clock(async move {
            let machine = Machine::new(&DCA);
            let (mut program, remote) = machine.boot_for_phone().await;
            machine.run(&mut program, 5).await;
            machine.venue.by_hand(fault);
            let start = machine.start(1, &program);
            let asked = Instant::now();
            assert_eq!(tell(&mut program, &remote, start.clone()).await, None);
            assert!(asked.elapsed() < Duration::from_secs(32));
            machine.venue.by_hand(|venue| {
                (venue.answers_after, venue.is_offline) = (Duration::ZERO, false);
            });
            machine.run(&mut program, 110).await;
            assert_eq!(program.engine().deployments().count(), 0);
            assert_eq!(tell(&mut program, &remote, start).await, STORED);
        });
    }
}

#[test]
fn a_phone_resumes_only_what_can_trade() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let (mut program, remote) = machine.boot_for_phone().await;
        let start = machine.start(1, &program);
        assert_eq!(tell(&mut program, &remote, start).await, STORED);
        machine.run(&mut program, 70).await;
        assert_eq!(tell(&mut program, &remote, pause(2)).await, STORED);

        let agents = machine.venue.0.borrow().agents.clone();
        machine.venue.by_hand(|venue| {
            venue.agents.clear();
            venue.role = Role::Other("missing".into());
        });
        let resume = machine.resume(3, &program, false);
        let verdict = tell(&mut program, &remote, resume).await;
        assert_eq!(verdict, Some(Verdict::NotReady("agent-not-approved")));
        assert_eq!(pause_reasons(&program), [PauseReason::Requested]);
        machine.venue.by_hand(|venue| venue.agents = agents);

        // The user sells a part of it.
        let left = number("0.0002");
        machine.venue.by_hand(|venue| venue.position = left);
        let resume = machine.resume(4, &program, false);
        let verdict = tell(&mut program, &remote, resume).await;
        let refused = Some(Verdict::Refused(Refusal::PositionMismatch));
        assert_eq!(verdict, refused);
        let resume = machine.resume(5, &program, true);
        assert_eq!(tell(&mut program, &remote, resume).await, STORED);
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.markets()["BTC"].holding.size, left);
        assert_eq!(pause_reasons(&program), []);
        let orders = machine.venue.0.borrow().orders.len();
        machine.run(&mut program, 400).await;
        assert!(machine.venue.0.borrow().orders.len() > orders);
        assert_eq!(pause_reasons(&program), []);
    });
}

/// A restart, a release and time change nothing until the phone resumes.
#[test]
fn a_deployment_trades_again_only_when_the_phone_resumes_it() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let (mut program, remote) = machine.boot_for_phone().await;
        let start = machine.start(1, &program);
        assert_eq!(tell(&mut program, &remote, start).await, STORED);
        machine.run(&mut program, 70).await;
        machine.venue.by_hand(|venue| venue.is_offline = true);
        let asked = Instant::now();
        assert_eq!(tell(&mut program, &remote, engage(2)).await, STORED);
        assert!(asked.elapsed() < Duration::from_secs(1));
        machine.venue.by_hand(|venue| venue.is_offline = false);
        drop((program, remote));

        let (mut program, remote) = machine.boot_for_phone().await;
        machine.run(&mut program, 100).await;
        let sent = machine.venue.0.borrow().sent.len();
        let release = machine.approved(3, &program, Loosening::ReleaseKillSwitch);
        assert_eq!(tell(&mut program, &remote, release).await, STORED);
        machine.run(&mut program, 200).await;
        assert_eq!(pause_reasons(&program), [PauseReason::KillSwitch]);
        assert_eq!(machine.venue.0.borrow().sent.len(), sent);

        let resume = machine.resume(4, &program, false);
        assert_eq!(tell(&mut program, &remote, resume).await, STORED);
        machine.run(&mut program, 600).await;
        assert_bought_four_times(&machine, &program);
    });
}

/// It needs nothing from Hyperliquid but the time.
#[test]
fn a_phone_releases_the_kill_switch() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let (mut program, remote) = machine.boot_for_phone().await;
        machine.run(&mut program, 5).await;
        assert_eq!(tell(&mut program, &remote, engage(1)).await, STORED);
        let release = |id| machine.approved(id, &program, Loosening::ReleaseKillSwitch);
        let (mut late, good) = (release(2), release(3));
        late.issued_at -= 700_000;
        late.expires_at -= 700_000;
        machine
            .venue
            .by_hand(|venue| venue.answers_after = Duration::from_secs(100));
        let expired = Some(Verdict::Refused(Refusal::Expired));
        assert_eq!(tell(&mut program, &remote, late).await, expired);
        assert_eq!(tell(&mut program, &remote, good).await, STORED);
        assert!(!program.engine().is_kill_switch_engaged());
    });
}

// ---- Before the keys are destroyed ----

/// A position, two orders that would open something, and one that protects.
const BUSY: &str = "start leverage l 1
l-accepted place hold buy 0.0005 51000 ioc
hold-fill place low buy 0.0005 40000 gtc
low-accepted place lower buy 0.0005 30000 gtc
lower-accepted place protection sell 0.0005 60000 gtc reduce-only";

/// A deployment that is busy, and the program has ended. The user has an order, too.
async fn busy() -> Machine {
    let new = puppet(BUSY);
    let machine = Machine::new(&new.strategy);
    let mut program = machine.boot().await;
    program.start(Origin::CommandLine, new).await.unwrap();
    machine.run(&mut program, 10).await;
    machine.venue.by_hand(|venue| {
        assert_eq!(venue.open().count(), 3);
        venue.rest(&keeper_hyperliquid::Order {
            asset: 0,
            is_buy: true,
            price: "39000".parse().unwrap(),
            size: "0.001".parse().unwrap(),
            reduce_only: false,
            order_type: keeper_hyperliquid::OrderType::Limit {
                tif: keeper_hyperliquid::Tif::Gtc,
            },
            cloid: None,
        });
    });
    machine
}

/// What a reset does first, whether or not a program was running before: it always has
/// the ledger to itself. Tells whether all was cancelled, and what is left.
async fn wind_down(machine: &Machine) -> (bool, Holdings) {
    let began = Instant::now();
    let venue = machine.venue.clone();
    let done = withdraw_with_clock(machine.engine(), venue, report(), machine.wall()).await;
    assert!(began.elapsed() <= WITHDRAW_WITHIN + Duration::from_secs(1));
    (done.unwrap(), holdings(machine).await)
}

async fn holdings(machine: &Machine) -> Holdings {
    let books = machine.store().books().unwrap();
    let orders = machine.venue.open_orders().await.ok();
    let state = machine.venue.state().await.ok();
    Holdings::left(&books, orders.as_deref().zip(state.as_ref()))
}

/// The prices of what is open.
fn open_prices(machine: &Machine) -> Vec<Decimal> {
    let venue = machine.venue.0.borrow();
    venue.open().map(|order| order.state.limit_price).collect()
}

fn assert_kept(left: &Holdings) {
    assert_eq!(left.positions, [("BTC".to_owned(), number("0.0005"))]);
    let is_protection = |order: &String| order.contains("sell 0.0005 BTC at 60000, only reduces");
    assert!(left.open.iter().chain(&left.unknown).any(is_protection));
}

#[test]
fn a_reset_cancels_what_opens_and_leaves_what_protects() {
    on_a_made_up_clock(async {
        let machine = busy().await;
        let books = machine.store().books().unwrap();
        assert_eq!(Holdings::remembered(&books).open.len(), 3);
        let (is_done, left) = wind_down(&machine).await;
        assert!(is_done);
        // The one at 39000 is the user's.
        assert_eq!(open_prices(&machine), [60_000, 39_000].map(Decimal::from));
        assert!(left.is_confirmed);
        assert_kept(&left);
        assert_eq!((left.open.len(), left.unknown.len()), (1, 0));
        assert!(!left.to_string().contains("39000"));
        assert_eq!(machine.engine().kill_switch(), None);
        let venue = machine.venue.0.borrow();
        let schedules = |action: &&Action| matches!(action, Action::ScheduleCancel { .. });
        assert_eq!(venue.arrived.iter().filter(schedules).count(), 0);
    });
}

#[test]
fn a_reset_does_not_wait_longer_for_cancellations_than_it_says() {
    on_a_made_up_clock(async {
        let machine = busy().await;
        machine
            .venue
            .by_hand(|venue| venue.queue = Duration::from_secs(60));
        let (is_done, left) = wind_down(&machine).await;
        assert!(!is_done);
        assert_eq!(open_prices(&machine).len(), 4);
        assert_kept(&left);
        assert_eq!((left.open.len(), left.unknown.len()), (3, 0));
    });
}

/// Nothing may count as cancelled then.
#[test]
fn a_reset_without_hyperliquid_says_that_nothing_is_known() {
    on_a_made_up_clock(async {
        let machine = busy().await;
        machine.venue.by_hand(|venue| venue.is_offline = true);
        let (is_done, left) = wind_down(&machine).await;
        assert!(!is_done && !left.is_confirmed);
        assert_kept(&left);
        assert_eq!((left.open.len(), left.unknown.len()), (0, 3));
        assert_eq!(left.to_string().matches("NOT KNOWN").count(), 3);
        assert_eq!(machine.engine().kill_switch(), None);
    });
}

#[test]
fn a_reset_names_the_order_that_could_not_be_cancelled() {
    on_a_made_up_clock(async {
        let machine = busy().await;
        let price = Decimal::from(30_000);
        machine.venue.by_hand(|venue| venue.stubborn = Some(price));
        let (is_done, left) = wind_down(&machine).await;
        assert!(!is_done);
        assert_eq!(
            open_prices(&machine),
            [30_000, 60_000, 39_000].map(Decimal::from)
        );
        assert_kept(&left);
        assert_eq!(left.open.len(), 2);
        assert!(left.to_string().contains("buy 0.0005 BTC at 30000, opens"));
    });
    // The account has taken back its approval, so nothing can be cancelled.
    on_a_made_up_clock(async {
        let machine = busy().await;
        machine.venue.by_hand(|venue| venue.is_agent_gone = true);
        let (is_done, left) = wind_down(&machine).await;
        assert!(!is_done);
        assert_eq!(left.open.len(), 3);
    });
}

/// The answer to an order got lost, and Hyperliquid does not list it.
#[test]
fn a_reset_does_not_call_an_order_cancelled_that_nobody_knows_of() {
    on_a_made_up_clock(async {
        let machine = busy().await;
        machine.venue.by_hand(|venue| {
            venue
                .orders
                .retain(|order| order.state.limit_price != Decimal::from(40_000))
        });
        let left = holdings(&machine).await;
        assert!(left.is_confirmed);
        assert_eq!((left.open.len(), left.unknown.len()), (2, 1));
        assert!(left.unknown[0].contains("at 40000"));
    });
}

/// The program is killed at any moment of it, and the reset is run again.
#[test]
fn a_reset_that_is_killed_while_it_cancels_does_so_the_next_time() {
    for moment in (0..1_500).step_by(75) {
        on_a_made_up_clock(async move {
            let machine = busy().await;
            let venue = machine.venue.clone();
            let work = withdraw_with_clock(machine.engine(), venue, report(), machine.wall());
            let _ = tokio::time::timeout(Duration::from_millis(moment), work).await;
            let (is_done, left) = wind_down(&machine).await;
            assert!(is_done, "{moment}");
            assert_eq!(open_prices(&machine), [60_000, 39_000].map(Decimal::from));
            assert_kept(&left);
        });
    }
}

/// The rest of a reset, and new keys. Then tries to start a deployment.
async fn begin_again(machine: &Machine) -> Result<(), LiveError> {
    let mut store = machine.store();
    store.finish_reset(T0).unwrap();
    let installation = Installation {
        network: Network::Testnet,
        account: venue::ACCOUNT,
        agent: AGENT,
        identity: HexBytes([4; 32]),
    };
    assert!(store.set_installation(&installation).unwrap());
    // The user has closed what was left.
    machine.venue.by_hand(|venue| {
        venue.orders.clear();
        venue.position = Decimal::ZERO;
    });
    let new = NewDeployment {
        id: "another".into(),
        ..puppet(BUSY)
    };
    let mut program = machine.boot().await;
    program.start(Origin::CommandLine, new).await
}

/// Nobody could take back a kill switch that only the reset has engaged.
#[test]
fn a_reset_leaves_the_kill_switch_as_the_user_had_it() {
    // Also if it is killed on the way and run again.
    for (is_engaged, is_killed) in [(false, false), (false, true), (true, false), (true, true)] {
        on_a_made_up_clock(async move {
            let machine = busy().await;
            let before = is_engaged.then(|| {
                let mut engine = machine.engine();
                let _ = engine.engage_kill_switch(T0);
                engine.kill_switch().unwrap()
            });
            machine.store().begin_reset(T0).unwrap();
            if is_killed {
                let venue = machine.venue.clone();
                let work = withdraw_with_clock(machine.engine(), venue, report(), machine.wall());
                let killed = tokio::time::timeout(Duration::from_millis(100), work).await;
                assert!(killed.is_err());
            }
            let (is_done, _) = wind_down(&machine).await;
            assert!(is_done);
            assert_eq!(open_prices(&machine), [60_000, 39_000].map(Decimal::from));

            // Only the user's kill switch has paused anything.
            let engine = machine.engine();
            let pause = engine.ledger("test").unwrap().pause();
            assert_eq!(pause.is_some(), is_engaged);

            let started = begin_again(&machine).await;
            assert_eq!(machine.engine().kill_switch(), before);
            match started {
                Ok(()) => assert!(!is_engaged),
                Err(error) => {
                    assert!(is_engaged, "{error}");
                    assert!(error.to_string().contains("kill switch"), "{error}");
                }
            }
        });
    }
}

fn grid_machine() -> Machine {
    let params = json!({
        "market":"BTC", "direction":"long", "lower":"48000", "upper":"52000",
        "grids":2, "investment":"160", "leverage":2, "stop_loss":"44000",
        "entry_slippage":"0.5", "market_size_decimals":5, "market_max_leverage":40,
        "maker_rate":"0.00015", "taker_rate":"0.00045",
        "tier_2_notional":"0", "tier_2_max_leverage":0, "tier_3_notional":"0", "tier_3_max_leverage":0
    });
    grid_machine_with(&params, "52000")
}

/// Starts a grid that may use everything it is given.
fn grid_machine_with(params: &serde_json::Value, mark: &str) -> Machine {
    static GRID: LazyLock<Arc<Strategy>> = LazyLock::new(|| {
        compile(
            include_str!("../../../../strategies/grid/manifest.json"),
            component(Source::Package("keeper-strategy-grid")).unwrap(),
        )
    });
    let strategy = GRID.clone();
    let machine = Machine::new(&strategy);
    let grids = u32::try_from(params["grids"].as_u64().unwrap()).unwrap();
    let investment = number(params["investment"].as_str().unwrap());
    let params = params.to_string();
    let mut new = deployment(strategy.clone(), &params);
    new.envelope.allocated_usdc = investment;
    new.envelope.max_leverage = 2;
    new.envelope.max_open_orders = 2 * grids + 2;
    let mut engine = machine.engine();
    engine
        .start(
            Origin::Phone,
            "test",
            T0,
            strategy,
            new.envelope,
            &params,
            vec![keeper_events::MarketInfo {
                market: "BTC".into(),
                class: keeper_events::MarketClass::Perp,
                size_decimals: 5,
                max_leverage: Some(40),
                mark_price: Some(number(mark)),
            }],
            vec![],
        )
        .unwrap();
    drop(engine);
    machine
}

#[test]
fn a_hundred_entries_go_out_one_by_one() {
    on_a_made_up_clock(async {
        let mut params = json!({
            "market":"BTC", "direction":"long", "lower":"40000", "upper":"60000",
            "grids":100, "investment":"5000", "leverage":2, "stop_loss":"35000",
            "entry_slippage":"0.5", "market_size_decimals":5, "market_max_leverage":40,
            "maker_rate":"0.00015", "taker_rate":"0.00045"
        });
        for tier in ["tier_2", "tier_3"] {
            params[format!("{tier}_notional")] = json!("0");
            params[format!("{tier}_max_leverage")] = json!(0);
        }
        let machine = grid_machine_with(&params, "61000");
        machine
            .venue
            .by_hand(|venue| (venue.price, venue.perp) = (number("61000"), number("5000")));
        let mut program = machine.boot().await;
        machine.run(&mut program, 60).await;
        assert_eq!(pause_reasons(&program), []);
        let venue = machine.venue.0.borrow();
        assert_eq!(venue.open().count(), 200);
        // Each has a weight of its own, which the client makes it wait for.
        let sizes: Vec<_> = venue
            .sent
            .iter()
            .filter_map(|(action, ..)| match action {
                keeper_hyperliquid::Action::Order { orders, .. } => Some(orders.len()),
                _ => None,
            })
            .collect();
        assert_eq!(sizes, [2; 100], "an entry and its stop");
    });
}

#[test]
fn a_restarted_grid_reads_a_fresh_mark_before_sending_waiting_entries() {
    on_a_made_up_clock(async {
        let machine = grid_machine();
        machine.venue.by_hand(|venue| venue.price = number("53000"));
        let mut program = machine.boot().await;
        machine.run(&mut program, 10).await;
        assert!(!program.engine().recovering("test"));
        let events = program.engine().store().log("test", 0).unwrap();
        assert!(
            matches!(&events[1].event.payload, keeper_events::EventPayload::Reconciled{markets,armed} if armed.is_empty() && markets[0].mark_price==Some(number("53000")))
        );
        assert_eq!(machine.venue.0.borrow().orders.len(), 4);
    });
}

#[test]
fn a_reconnected_grid_rechecks_the_book_before_repricing_a_single_entry() {
    on_a_made_up_clock(async {
        let machine = grid_machine();
        machine.venue.by_hand(|venue| venue.price = number("53000"));
        let mut program = machine.boot().await;
        machine.run(&mut program, 10).await;
        assert_eq!(machine.venue.0.borrow().open().count(), 4);
        machine.venue.by_hand(|venue| {
            venue.report(keeper_hyperliquid_client::Event::Down {
                reason: "offline".into(),
            });
            venue.price = number("49000");
            venue.report(keeper_hyperliquid_client::Event::Live);
        });
        machine.run(&mut program, 15).await;
        assert!(!program.engine().recovering("test"));
        assert_eq!(pause_reasons(&program), []);
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.fills, 1);
        assert!(
            ledger
                .open_orders()
                .any(|o| o.terms.key.as_str() == "0-1-open-1")
        );
        assert!(
            ledger
                .open_orders()
                .any(|o| o.terms.key.as_str() == "1-1-close-1")
        );
        assert!(
            !ledger
                .open_orders()
                .any(|o| o.terms.key.as_str() == "1-1-open-1")
        );
        let events = program.engine().store().log("test", 0).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e.event.payload, keeper_events::EventPayload::Start(_)))
                .count(),
            1
        );
    });
}

#[test]
fn a_known_mismatch_does_not_hold_up_what_was_heard() {
    on_a_made_up_clock(async {
        let machine = grid_machine();
        machine.venue.by_hand(|venue| venue.price = number("53000"));
        let mut program = machine.boot().await;
        machine.run(&mut program, 10).await;
        // The user trades by hand while the entries of the grid rest.
        machine.venue.by_hand(|venue| venue.position = Decimal::ONE);
        machine.run(&mut program, 700).await;
        assert_eq!(pause_reasons(&program), [PauseReason::PositionMismatch]);
        let ledger = program.engine().ledger("test").unwrap();
        assert!(ledger.awaiting_comparison().next().is_some());
        let before = program.engine().store().heard_until().unwrap();
        machine.run(&mut program, 180).await;
        let after = program.engine().store().heard_until().unwrap();
        assert!(after > before, "{before:?} {after:?}");
    });
}

#[test]
fn grid_resume_cannot_admit_an_external_order_in_the_same_market() {
    on_a_made_up_clock(async {
        let machine = grid_machine();
        machine.venue.by_hand(|venue| venue.price = number("53000"));
        let (mut program, remote) = machine.boot_for_phone().await;
        machine.run(&mut program, 10).await;
        assert_eq!(tell(&mut program, &remote, pause(1)).await, STORED);
        machine.run(&mut program, 15).await;
        machine.venue.by_hand(|venue| {
            venue.rest(&keeper_hyperliquid::Order {
                asset: 0,
                is_buy: true,
                price: "39000".parse().unwrap(),
                size: "0.001".parse().unwrap(),
                reduce_only: false,
                order_type: keeper_hyperliquid::OrderType::Limit {
                    tif: keeper_hyperliquid::Tif::Gtc,
                },
                cloid: None,
            });
        });
        let before = machine.venue.0.borrow().sent.len();
        let resume = grid_resume(&machine, &program);
        let verdict = tell(&mut program, &remote, resume).await;
        assert_ne!(verdict, STORED);
        machine.run(&mut program, 10).await;
        assert_eq!(machine.venue.0.borrow().sent.len(), before);
        assert_eq!(machine.venue.0.borrow().open().count(), 1);
        assert_eq!(
            program.engine().deployment("test").unwrap().status(),
            keeper_engine::Status::Paused
        );
    });
}

#[test]
fn grid_resume_waits_for_an_unreported_exit_or_stop_cancellation() {
    for leg in ["1-1-close-1", "1-1-stop-1"] {
        on_a_made_up_clock(async move {
            let machine = grid_machine();
            machine.venue.by_hand(|venue| venue.price = number("49000"));
            let (mut program, remote) = machine.boot_for_phone().await;
            machine.run(&mut program, 10).await;
            assert_eq!(tell(&mut program, &remote, pause(1)).await, STORED);
            machine.run(&mut program, 15).await;
            let id = program
                .engine()
                .ledger("test")
                .unwrap()
                .open_orders()
                .find(|order| order.terms.key.as_str() == leg)
                .unwrap()
                .cloid;
            machine.venue.by_hand(|venue| {
                venue.silent = true;
                venue.cancel(id);
                venue.silent = false;
            });
            let before = machine.venue.0.borrow().sent.len();
            let resume = grid_resume(&machine, &program);
            let verdict = tell(&mut program, &remote, resume).await;
            machine.run(&mut program, 10).await;
            let ledger = program.engine().ledger("test").unwrap();
            assert!(!ledger.open_orders().any(|o| o.cloid == id));
            if leg.contains("stop") {
                assert!(
                    ledger
                        .open_orders()
                        .any(|o| o.terms.key.as_str() == "1-1-stop-replacement")
                );
            } else {
                assert_eq!(machine.venue.0.borrow().sent.len(), before);
                assert_eq!(
                    program.engine().deployment("test").unwrap().status(),
                    keeper_engine::Status::Paused
                );
            }
            assert!(verdict.is_some());
        });
    }
}

fn grid_resume(machine: &Machine, program: &Program) -> Approved {
    machine.approved(
        2,
        program,
        Loosening::Resume {
            deployment: "test".into(),
            envelope: program.engine().envelope("test").unwrap().clone(),
            pause: program.engine().ledger("test").unwrap().pause().unwrap().id,
            accept_changed_positions: false,
        },
    )
}

#[test]
fn only_a_new_phone_approval_resumes_a_paused_grid_at_the_current_mark() {
    on_a_made_up_clock(async {
        let machine = grid_machine();
        machine.venue.by_hand(|venue| venue.price = number("53000"));
        let (mut program, remote) = machine.boot_for_phone().await;
        machine.run(&mut program, 10).await;
        assert_eq!(tell(&mut program, &remote, pause(1)).await, STORED);
        machine.run(&mut program, 15).await;
        assert_eq!(machine.venue.0.borrow().open().count(), 0);
        drop(program);
        machine.venue.by_hand(|venue| venue.price = number("49000"));
        let (mut program, remote) = machine.boot_with_remote().await;
        machine.run(&mut program, 10).await;
        assert_eq!(pause_reasons(&program), [PauseReason::Requested]);
        assert_eq!(machine.venue.0.borrow().open().count(), 0);
        let resume = grid_resume(&machine, &program);
        assert_eq!(tell(&mut program, &remote, resume.clone()).await, STORED);
        assert_eq!(
            tell(&mut program, &remote, resume).await,
            Some(Verdict::Repeated(Ok(())))
        );
        machine.run(&mut program, 10).await;
        assert_eq!(pause_reasons(&program), []);
        let ledger = program.engine().ledger("test").unwrap();
        assert_eq!(ledger.fills, 1);
        assert_eq!(ledger.open_orders().count(), 5);
        assert!(
            ledger
                .open_orders()
                .any(|o| o.terms.key.as_str() == "1-1-close-1")
        );
    });
}

#[test]
fn a_candle_from_the_disconnection_cannot_trigger_an_inventory_top_up() {
    on_a_made_up_clock(async {
        let machine = grid_machine();
        machine.venue.by_hand(|venue| {
            venue.price = number("49000");
            venue.liquidity = Some(number("0.001"));
        });
        let mut program = machine.boot().await;
        machine.run(&mut program, 20).await;
        assert_eq!(machine.venue.0.borrow().position, number("0.001"));
        let count = machine.venue.0.borrow().sent.len();
        machine.venue.by_hand(|venue| {
            venue.report(keeper_hyperliquid_client::Event::Down {
                reason: "offline".into(),
            });
            venue.price = number("49500");
        });
        machine.run(&mut program, 45).await;
        machine
            .venue
            .by_hand(|venue| venue.report(keeper_hyperliquid_client::Event::Live));
        machine.run(&mut program, 20).await;
        assert!(!program.engine().recovering("test"));
        assert_eq!(machine.venue.0.borrow().sent.len(), count);
        assert_eq!(machine.venue.0.borrow().position, number("0.001"));
        machine.run(&mut program, 45).await;
        assert_eq!(machine.venue.0.borrow().position, number("0.00306"));
    });
}

/// Hyperliquid pays and says nothing. What it paid while the program did not run
/// counts as well, and so does a payment from just before the end.
#[test]
fn funding_reaches_the_ledger_once_and_only_from_the_deployment_s_own_time() {
    fn pay(machine: &Machine, market: &str, amount: &str) {
        machine.venue.by_hand(|venue| {
            venue.funding.push(Funding {
                market: market.into(),
                amount: number(amount),
                position_size: venue.position,
                rate: number("0.0000125"),
                time: 0,
            });
        });
        let now = machine.venue.now();
        machine
            .venue
            .by_hand(|venue| venue.funding.last_mut().unwrap().time = now);
    }
    fn funding(program: &Program) -> Decimal {
        program.engine().ledger("test").unwrap().funding
    }

    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let (mut program, remote) = machine.boot_for_phone().await;
        pay(&machine, "BTC", "-100");
        machine.run(&mut program, 10).await;
        let start = machine.start(1, &program);
        assert_eq!(tell(&mut program, &remote, start).await, STORED);
        machine.run(&mut program, 100).await;
        pay(&machine, "ETH", "-10");
        pay(&machine, "BTC", "-0.25");
        machine.run(&mut program, 700).await;
        assert_eq!(
            funding(&program),
            number("-0.25"),
            "told twice, counted once"
        );

        drop((program, remote));
        pay(&machine, "BTC", "0.05");
        tokio::time::sleep(Duration::from_secs(600)).await;
        let (mut program, remote) = machine.boot_for_phone().await;
        machine.run(&mut program, 60).await;
        assert_eq!(funding(&program), number("-0.20"));

        // It stays paused, but the position goes on paying.
        assert_eq!(tell(&mut program, &remote, pause(2)).await, STORED);
        pay(&machine, "BTC", "-0.01");
        let end = Command {
            id: [3; 16],
            what: Tightening::End("test".into()),
        };
        tell(&mut program, &remote, end).await;
        machine.run(&mut program, 90).await;
        let status = program.engine().deployment("test").unwrap().status();
        assert_eq!(status, keeper_engine::Status::Ended);
        // The position is the user's now.
        pay(&machine, "BTC", "-50");
        machine.run(&mut program, 700).await;
        assert_eq!(funding(&program), number("-0.21"));
    });
}

#[test]
fn a_funding_payment_can_reach_the_drawdown_limit() {
    on_a_made_up_clock(async {
        let machine = Machine::new(&DCA);
        let mut program = machine.boot().await;
        program.start(Origin::CommandLine, dca()).await.unwrap();
        machine.run(&mut program, 100).await;
        let time = machine.venue.now();
        machine.venue.by_hand(|venue| {
            venue.funding.push(Funding {
                market: "BTC".into(),
                amount: number("-31"),
                position_size: venue.position,
                rate: number("0.01"),
                time,
            });
        });
        machine.run(&mut program, 400).await;
        assert_eq!(pause_reasons(&program), [PauseReason::DrawdownLimit]);
    });
}
