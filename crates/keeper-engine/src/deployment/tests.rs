use std::path::Path;
use std::sync::LazyLock;

use keeper_events::{
    Candle, CandleInterval, Decimal, Fill, Liquidity, MarketClass, MarketInfo, OrderStatus,
    OrderUpdate, Quote, Side,
};
use keeper_strategy_build::Source;
use serde_json::json;

use super::*;
use crate::replay::{Replay, ReplayError};
use crate::{FailureKind, Limits, LogEntry, Package, StrategyHost};

const DCA_MANIFEST: &str = include_str!("../../../../strategies/dca/manifest.json");
const DCA_PARAMS: &str = include_str!("../../tests/data/dca-params.json");
const DCA_EVENTS: &str = include_str!("../../tests/data/dca.jsonl");
const FAULTY_PARAMS: &str = r#"{"market":"BTC"}"#;

/// Enough for `faulty` when it behaves, and soon used up when it does not.
const LITTLE_FUEL: Limits = Limits {
    fuel: 2_000_000,
    ..Limits::LIVE
};

static DCA: LazyLock<Package> = LazyLock::new(|| {
    let component = keeper_strategy_build::component(Source::Package("keeper-strategy-dca"));
    Package::new(DCA_MANIFEST, component.unwrap()).unwrap()
});

/// `examples/faulty.rs` of the SDK. Its manifest leaves out `cancel-order`.
static FAULTY: LazyLock<Package> = LazyLock::new(|| {
    let component = keeper_strategy_build::component(Source::Example {
        package: "keeper-strategy-sdk",
        name: "faulty",
    });
    let manifest = json!({
        "manifest_version": 1,
        "id": "faulty",
        "version": "0.1.0",
        "publisher": "test",
        "title": "Faulty",
        "description": "Misbehaves on request.",
        "interface": "sigla:strategy@0.2.0",
        "markets": [{
            "market": { "param": "market" },
            "channels": [{ "type": "candle", "interval": "1m" }]
        }],
        "intents": ["place-order", "modify-order", "set-timer", "log"],
        "params": [{ "name": "market", "type": "market", "title": "Market" }],
        "backtest": { "fidelity": "none" },
        "builder_fee": { "tier": "standard" }
    });
    Package::new(&manifest.to_string(), component.unwrap()).unwrap()
});

fn compile(package: &Package, limits: Limits) -> Arc<Strategy> {
    let host = StrategyHost::new(limits).unwrap();
    Arc::new(host.compile(package).unwrap())
}

fn start(cause: StartCause) -> EventPayload {
    EventPayload::Start(Start {
        cause,
        markets: vec![MarketInfo {
            market: "BTC".into(),
            class: MarketClass::Perp,
            size_decimals: 5,
            max_leverage: Some(40),
            mark_price: None,
        }],
        positions: vec![],
    })
}

/// Asks `faulty` for something.
fn ask(detail: &str, time: Timestamp) -> EventPayload {
    EventPayload::OrderUpdate(OrderUpdate {
        order: "order".parse().unwrap(),
        market: "BTC".into(),
        status: OrderStatus::Open,
        remaining_size: Decimal::ONE,
        detail: detail.into(),
        time,
    })
}

fn candle(open_time: Timestamp) -> EventPayload {
    EventPayload::CandleClosed(Candle {
        market: "BTC".into(),
        interval: CandleInterval::M1,
        open_time,
        close_time: open_time + 59_999,
        open: Decimal::ONE,
        high: Decimal::ONE,
        low: Decimal::ONE,
        close: Decimal::ONE,
        volume: Decimal::ONE,
        trades: 1,
    })
}

/// A running deployment of `faulty`, started at 1000.
fn faulty(limits: Limits) -> (Deployment, Store) {
    let mut store = Store::in_memory().unwrap();
    let mut deployment =
        Deployment::create(&mut store, "test", compile(&FAULTY, limits), FAULTY_PARAMS).unwrap();
    deployment
        .handle(&mut store, 1000, start(StartCause::Deployed))
        .unwrap();
    (deployment, store)
}

fn payloads(steps: &[Step]) -> Vec<&EventPayload> {
    steps.iter().map(|step| &step.event.payload).collect()
}

fn timer(at: Timestamp) -> Timer {
    Timer {
        id: "timer".parse().unwrap(),
        at,
    }
}

// ---- Crashes ----

fn new_dca(store: &mut Store, strategy: &Arc<Strategy>) -> Deployment {
    let params = DCA.manifest.complete_params(DCA_PARAMS).unwrap();
    Deployment::create(store, "dca", strategy.clone(), &params).unwrap()
}

/// Everything a crash must not change.
fn result(deployment: &Deployment, store: &Store) -> (Vec<LogEntry>, Vec<u8>, Vec<Timer>) {
    assert_eq!(
        store.record("dca").unwrap().unwrap().state,
        deployment.state
    );
    (
        store.log("dca", 0).unwrap(),
        deployment.state.clone(),
        store.timers("dca").unwrap(),
    )
}

/// Feeds the lines from `next` on. A program that was restarted gets the line it
/// died in again, unless its event is in the log already.
fn feed(
    deployment: &mut Deployment,
    store: &mut Store,
    lines: &[&str],
    next: &mut usize,
) -> Result<(), ReplayError> {
    let mut clock = Replay::default();
    while let Some(line) = lines.get(*next) {
        let logged = store.log("dca", 0).unwrap().iter().any(|entry| {
            let payload = serde_json::to_value(&entry.event.payload).unwrap();
            let line: serde_json::Value = serde_json::from_str(line).unwrap();
            line["event"]["payload"] == payload
        });
        if !logged {
            clock.line(deployment, store, line)?;
        }
        *next += 1;
    }
    deployment.poll(store, 0)?;
    Ok(())
}

/// Ends the program after every single commit of the run: after each event that
/// was written and not evaluated, and after each outcome that was written and
/// not passed on.
#[test]
fn a_crash_at_any_point_changes_nothing() {
    let strategy = compile(&DCA, Limits::LIVE);
    let lines: Vec<_> = DCA_EVENTS.lines().collect();

    let mut store = Store::in_memory().unwrap();
    let mut deployment = new_dca(&mut store, &strategy);
    feed(&mut deployment, &mut store, &lines, &mut 0).unwrap();
    let expected = result(&deployment, &store);
    deployment.verify(&store).unwrap();

    let commits = expected.0.len() * 2;
    assert!(commits > 80);
    for commit in 1..=commits {
        let mut store = Store::in_memory().unwrap();
        let mut deployment = new_dca(&mut store, &strategy);
        store.commits_left = Some(commit);
        let mut next = 0;
        feed(&mut deployment, &mut store, &lines, &mut next).unwrap_err();
        drop(deployment);

        let mut deployment = Deployment::open(&store, "dca", strategy.clone()).unwrap();
        feed(&mut deployment, &mut store, &lines, &mut next).unwrap();
        assert!(
            result(&deployment, &store) == expected,
            "after commit {commit}"
        );
    }
}

/// The files as they are while the program runs are what a killed program leaves.
#[test]
fn a_killed_program_leaves_a_usable_file() {
    fn copy(from: &Path, to: &Path) {
        for file in std::fs::read_dir(from).unwrap() {
            let file = file.unwrap();
            std::fs::copy(file.path(), to.join(file.file_name())).unwrap();
        }
    }

    let strategy = compile(&DCA, Limits::LIVE);
    let lines: Vec<_> = DCA_EVENTS.lines().collect();
    let (live, killed) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());

    let mut store = Store::open(&live.path().join("keeper.db")).unwrap();
    let mut deployment = new_dca(&mut store, &strategy);
    let mut next = 0;
    feed(&mut deployment, &mut store, &lines[..20], &mut next).unwrap();
    copy(live.path(), killed.path());
    feed(&mut deployment, &mut store, &lines, &mut next).unwrap();
    let expected = result(&deployment, &store);

    let mut store = Store::open(&killed.path().join("keeper.db")).unwrap();
    let mut deployment = Deployment::open(&store, "dca", strategy).unwrap();
    feed(&mut deployment, &mut store, &lines, &mut 20).unwrap();
    assert!(result(&deployment, &store) == expected);
}

/// What was done before an error is not lost: these can be orders to be sent.
#[test]
fn steps_before_an_error_are_returned_later() {
    // The timer is written, then its outcome, then the candle and its outcome.
    for commits in 1..=4 {
        let (mut deployment, mut store) = with_timer();
        store.commits_left = Some(commits);
        deployment.handle(&mut store, 2500, candle(0)).unwrap_err();
        let mut steps = deployment.poll(&mut store, 2500).unwrap();
        steps.extend(deployment.handle(&mut store, 2500, candle(0)).unwrap());
        assert_eq!(
            payloads(&steps),
            [&EventPayload::TimerFired(timer(2001)), &candle(0)],
            "{commits}"
        );
        assert_eq!(deployment.poll(&mut store, 2500).unwrap(), []);
    }
}

// ---- Failed evaluations ----

#[test]
fn a_failed_evaluation_is_logged_and_leaves_no_trace() {
    use FailureKind::{Error, InvalidOutput, OutOfFuel, OutOfMemory, Trap};

    let (mut deployment, mut store) = faulty(LITTLE_FUEL);
    for (time, (detail, kind)) in (2000..).zip([
        ("spin", OutOfFuel),
        ("hog", OutOfMemory),
        ("panic", Trap),
        ("recurse", Trap),
        ("error", Error),
        ("bad size", InvalidOutput),
        ("zero size", InvalidOutput),
        ("bad key", InvalidOutput),
        ("other market", InvalidOutput),
        ("empty change", InvalidOutput),
        ("timer now", InvalidOutput),
        ("timer never", InvalidOutput),
        ("undeclared", InvalidOutput),
    ]) {
        let steps = deployment
            .handle(&mut store, time, ask(detail, time))
            .unwrap();
        let [Step { event, outcome }] = steps.as_slice() else {
            panic!("{detail}: {steps:?}");
        };
        assert!(
            matches!(outcome, Outcome::Failed(failure) if failure.kind == kind),
            "{detail}: {outcome:?}"
        );
        assert_eq!(deployment.state(), b"1", "{detail}");
        assert_eq!(deployment.next_timer(), None, "{detail}");
        let log = store.log("test", event.seq - 1).unwrap();
        assert_eq!(log[0].outcome.as_ref(), Some(outcome), "{detail}");
    }

    // The deployment goes on as if nothing had happened.
    let steps = deployment
        .handle(&mut store, 3000, ask("good order", 3000))
        .unwrap();
    assert!(
        matches!(&steps[0].outcome, Outcome::Evaluated(intents) if intents.len() == 2),
        "{steps:?}"
    );
    assert_eq!(deployment.state(), b"2");
    deployment.verify(&store).unwrap();
}

/// The log does not take in whatever a strategy likes to say.
#[test]
fn a_flood_of_output_is_a_failure() {
    let (mut deployment, mut store) = faulty(Limits::LIVE);
    let steps = deployment
        .handle(&mut store, 2000, ask("flood", 2000))
        .unwrap();
    assert!(
        matches!(&steps[0].outcome, Outcome::Failed(failure) if failure.kind == FailureKind::Trap),
        "too much came through"
    );
    assert_eq!(deployment.state(), b"1");
}

/// Neither side of the judgement is repeated, whatever the limits are by then.
#[test]
fn a_replay_does_not_judge_again() {
    let (mut deployment, mut store) = faulty(LITTLE_FUEL);
    for (time, detail) in [(2000, "good timer"), (3000, "hog"), (4000, "good order")] {
        deployment
            .handle(&mut store, time, ask(detail, time))
            .unwrap();
    }
    let log = store.log("test", 0).unwrap();
    let failures = log
        .iter()
        .filter(|entry| matches!(entry.outcome, Some(Outcome::Failed(_))));
    assert_eq!(failures.count(), 1);
    let state = deployment.state().to_vec();

    let generous = Limits {
        fuel: 1_000_000_000,
        memory: 1 << 30,
        output: 1 << 30,
    };
    let stingy = Limits {
        fuel: 1,
        memory: 1,
        output: 1,
    };
    for limits in [generous, stingy] {
        let strategy = compile(&FAULTY, limits);
        let mut deployment = Deployment::open(&store, "test", strategy).unwrap();
        assert_eq!(deployment.poll(&mut store, 4000).unwrap(), []);
        assert_eq!(deployment.state(), state);
        deployment.verify(&store).unwrap();
    }
    assert_eq!(store.log("test", 0).unwrap(), log);
}

#[test]
fn a_changed_log_does_not_go_unnoticed() {
    let (mut deployment, mut store) = faulty(Limits::LIVE);
    deployment.handle(&mut store, 2000, candle(0)).unwrap();
    deployment.verify(&store).unwrap();
    deployment.state = b"7".to_vec();
    assert!(matches!(
        deployment.verify(&store),
        Err(super::Error::Diverged { seq: None })
    ));
}

#[test]
fn a_component_that_wants_something_from_the_host_is_refused() {
    let host = StrategyHost::new(Limits::LIVE).unwrap();
    let component = wat::parse_str(
        r#"(component (import "wasi:clocks/monotonic-clock@0.2.0" (instance
            (export "now" (func (result u64))))))"#,
    )
    .unwrap();
    let package = Package::new(DCA_MANIFEST, component).unwrap();
    let error = host.compile(&package).err().unwrap().to_string();
    assert!(error.contains("wasi:clocks"), "{error}");
}

#[test]
fn a_strategy_that_refuses_its_parameters_is_not_deployed() {
    let mut store = Store::in_memory().unwrap();
    let too_little = Limits {
        fuel: 1,
        ..Limits::LIVE
    };
    let created = Deployment::create(
        &mut store,
        "test",
        compile(&FAULTY, too_little),
        FAULTY_PARAMS,
    );
    assert!(matches!(created, Err(super::Error::Refused(_))));
    assert!(store.record("test").unwrap().is_none());
}

#[test]
fn a_deployment_stays_with_its_strategy() {
    let (_, mut store) = faulty(Limits::LIVE);
    let dca = compile(&DCA, Limits::LIVE);
    assert!(matches!(
        Deployment::open(&store, "test", dca),
        Err(super::Error::OtherStrategy { .. })
    ));
    let faulty = compile(&FAULTY, Limits::LIVE);
    assert!(matches!(
        Deployment::create(&mut store, "test", faulty.clone(), FAULTY_PARAMS),
        Err(super::Error::Exists)
    ));
    assert!(matches!(
        Deployment::open(&store, "other", faulty),
        Err(super::Error::Unknown)
    ));
}

// ---- Timers ----

/// Sets a timer for 2001.
fn with_timer() -> (Deployment, Store) {
    let (mut deployment, mut store) = faulty(Limits::LIVE);
    deployment
        .handle(&mut store, 2000, ask("good timer", 2000))
        .unwrap();
    assert_eq!(deployment.next_timer(), Some(2001));
    (deployment, store)
}

#[test]
fn a_timer_is_missed_when_it_is_too_late() {
    for (now, expected) in [
        (2001, EventPayload::TimerFired(timer(2001))),
        (2001 + TIMER_GRACE_MS, EventPayload::TimerFired(timer(2001))),
        (
            2002 + TIMER_GRACE_MS,
            EventPayload::TimerMissed(timer(2001)),
        ),
    ] {
        let (mut deployment, mut store) = with_timer();
        assert_eq!(deployment.poll(&mut store, 2000).unwrap(), []);

        // As after a restart: the timer is in the store.
        let strategy = deployment.strategy.clone();
        let mut deployment = Deployment::open(&store, "test", strategy).unwrap();
        let steps = deployment.poll(&mut store, now).unwrap();
        assert_eq!(payloads(&steps), [&expected], "{now}");
        assert_eq!(steps[0].event.time, now);
        assert_eq!(deployment.poll(&mut store, now).unwrap(), [], "only once");
    }
}

#[test]
fn a_timer_goes_off_before_what_happens_later() {
    let (mut deployment, mut store) = with_timer();
    let steps = deployment.handle(&mut store, 2500, candle(0)).unwrap();
    assert_eq!(
        payloads(&steps),
        [&EventPayload::TimerFired(timer(2001)), &candle(0)]
    );
}

#[test]
fn a_pause_misses_timers_and_market_data() {
    let (mut deployment, mut store) = with_timer();
    let paused = EventPayload::Stop(StopCause::Paused);
    deployment.handle(&mut store, 2000, paused).unwrap();

    assert_eq!(deployment.poll(&mut store, 2100).unwrap(), []);
    assert_eq!(deployment.handle(&mut store, 2100, candle(0)).unwrap(), []);
    // The strategy still hears about its own orders.
    let steps = deployment
        .handle(&mut store, 2100, ask("good order", 2100))
        .unwrap();
    assert_eq!(steps.len(), 1);

    // Missed, although it is only 199 milliseconds late.
    let resumed = start(StartCause::Resumed);
    let steps = deployment
        .handle(&mut store, 2200, resumed.clone())
        .unwrap();
    assert_eq!(
        payloads(&steps),
        [&resumed, &EventPayload::TimerMissed(timer(2001))]
    );
}

#[test]
fn time_never_goes_backwards() {
    let (mut deployment, mut store) = faulty(Limits::LIVE);
    deployment.handle(&mut store, 5000, candle(0)).unwrap();
    let steps = deployment.handle(&mut store, 4000, candle(60_000)).unwrap();
    assert_eq!(steps[0].event.time, 5000);
    assert!(matches!(
        deployment.poll(&mut store, u64::MAX),
        Err(super::Error::TimeOutOfRange(_))
    ));
}

// ---- What may be fed ----

#[test]
fn the_same_thing_is_not_told_twice() {
    let (mut deployment, mut store) = faulty(Limits::LIVE);
    let fill = |trade_id| {
        EventPayload::Fill(Fill {
            order: "order".parse().unwrap(),
            market: "BTC".into(),
            side: Side::Buy,
            price: Decimal::ONE,
            size: Decimal::ONE,
            fee: Decimal::ZERO,
            fee_token: "USDC".into(),
            closed_pnl: Decimal::ZERO,
            liquidity: Liquidity::Taker,
            trade_id,
            time: 1500,
        })
    };
    for (payload, new) in [
        (fill(1), true),
        (fill(1), false),
        (fill(2), true),
        (candle(0), true),
        (candle(0), false),
        (candle(60_000), true),
    ] {
        let steps = deployment.handle(&mut store, 2000, payload).unwrap();
        assert_eq!(steps.len(), usize::from(new));
    }
}

#[test]
fn refuses_what_does_not_fit() {
    let (mut deployment, mut store) = faulty(Limits::LIVE);
    let quote = EventPayload::Quote(Quote {
        market: "BTC".into(),
        mark_price: Decimal::ONE,
        mid_price: None,
        oracle_price: None,
    });
    for payload in [
        start(StartCause::Deployed),
        start(StartCause::Resumed),
        quote,
        EventPayload::TimerFired(timer(1500)),
    ] {
        let result = deployment.handle(&mut store, 2000, payload.clone());
        assert!(
            matches!(result, Err(super::Error::Unexpected(_))),
            "{payload:?}"
        );
    }

    let ended = EventPayload::Stop(StopCause::Ended);
    deployment.handle(&mut store, 2000, ended.clone()).unwrap();
    assert_eq!(deployment.status(), Status::Ended);
    assert!(deployment.handle(&mut store, 2000, ended).is_err());
    assert!(
        deployment
            .handle(&mut store, 2000, start(StartCause::Resumed))
            .is_err()
    );
}
