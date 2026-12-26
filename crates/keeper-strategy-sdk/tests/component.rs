//! Builds `examples/empty.rs` the way a strategy package is built and loads it
//! in wasmtime: the interface compiles, and the sandbox has no way out.

use std::path::PathBuf;
use std::process::Command;
use std::sync::LazyLock;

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

const TARGET: &str = "wasm32-unknown-unknown";

/// The empty strategy as a component.
static EMPTY: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("empty-strategy");
    let status = Command::new(env!("CARGO"))
        .args(["build", "--locked", "--release", "--package"])
        .args([env!("CARGO_PKG_NAME"), "--example", "empty"])
        .args(["--target", TARGET, "--target-dir"])
        .arg(&target_dir)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .expect("cargo runs");
    assert!(status.success(), "the empty strategy does not build");

    let module = target_dir.join(TARGET).join("release/examples/empty.wasm");
    let module = std::fs::read(&module).expect("cargo wrote the module");
    wit_component::ComponentEncoder::default()
        .validate(true)
        .module(&module)
        .and_then(|encoder| encoder.encode())
        .expect("the module is a valid component for the world it names")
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
    assert_eq!(exports, ["sigla:strategy/strategy@0.1.0"]);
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
