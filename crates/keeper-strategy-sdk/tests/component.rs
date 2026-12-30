//! Builds `examples/empty.rs` the way a strategy package is built and loads it
//! in wasmtime: the interface compiles, and the sandbox has no way out.

use std::sync::LazyLock;

use keeper_strategy_build::Source;
use wasmtime::component::{Component, Linker};
use wasmtime::{Config, Engine, Store};

mod host {
    wasmtime::component::bindgen!({
        path: "../../protocol/wit",
        world: "strategy-component",
    });
}

use host::exports::sigla::strategy::strategy::{
    Event, EventPayload, MarketClass, MarketInfo, Setup, Start, StartCause,
};

/// The empty strategy as a component.
static EMPTY: LazyLock<Vec<u8>> = LazyLock::new(|| {
    keeper_strategy_build::component(Source::Example {
        package: env!("CARGO_PKG_NAME"),
        name: "empty",
    })
    .expect("the empty strategy builds")
});

fn engine() -> Engine {
    let mut config = Config::new();
    config.wasm_component_model(true);
    Engine::new(&config).expect("wasmtime supports this machine")
}

#[test]
fn an_empty_strategy_imports_nothing() {
    let engine = engine();
    let component = Component::new(&engine, &*EMPTY).expect("the component loads");
    let ty = component.component_type();

    let imports: Vec<_> = ty.imports(&engine).map(|(name, _)| name).collect();
    assert_eq!(imports, [""; 0], "no WASI and nothing else either");

    let exports: Vec<_> = ty.exports(&engine).map(|(name, _)| name).collect();
    assert_eq!(exports, ["sigla:strategy/strategy@0.2.0"]);
}

#[test]
fn an_empty_strategy_runs_in_wasmtime() {
    let engine = engine();
    let component = Component::new(&engine, &*EMPTY).expect("the component loads");
    let mut store = Store::new(&engine, ());
    // Nothing is added to the linker, so an import would fail right here.
    let linker = Linker::new(&engine);
    let instance = host::StrategyComponent::instantiate(&mut store, &component, &linker)
        .expect("the component needs nothing from the host");
    let strategy = instance.sigla_strategy_strategy();

    let setup = Setup {
        params: "{}".into(),
        script: None,
    };
    strategy
        .call_init(&mut store, &setup)
        .expect("init does not trap")
        .expect("init succeeds");

    let event = Event {
        seq: 1,
        time: 1_767_225_600_000,
        payload: EventPayload::Start(Start {
            cause: StartCause::Deployed,
            markets: vec![MarketInfo {
                market: "BTC".into(),
                class: MarketClass::Perp,
                size_decimals: 5,
                max_leverage: Some(40),
                mark_price: None,
            }],
            positions: Vec::new(),
        }),
    };
    let output = strategy
        .call_evaluate(&mut store, b"state", &event)
        .expect("evaluate does not trap")
        .expect("evaluate succeeds");
    assert_eq!(output.state, b"state");
    assert!(output.intents.is_empty());
}
