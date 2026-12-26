//! What a strategy author builds on: typed events, order intents and helpers
//! over the host interface in `protocol/wit`.
//!
//! For now this is only the generated bindings. A strategy implements
//! [`strategy::Guest`] and hands the type to [`export!`]; `examples/empty.rs`
//! is the smallest one that works.

mod bindings {
    wit_bindgen::generate!({
        path: "../../protocol/wit",
        world: "strategy-component",
        pub_export_macro: true,
        default_bindings_module: "keeper_strategy_sdk",
    });
}

pub use bindings::export;
pub use bindings::exports;
pub use bindings::exports::sigla::strategy::strategy;
