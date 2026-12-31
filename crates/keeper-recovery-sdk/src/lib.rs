//! Strategy bindings with the optional recovery export.
#[path = "../../keeper-strategy-sdk/src/component.rs"]
mod component;
#[path = "../../keeper-strategy-sdk/src/market.rs"]
mod market;

mod bindings {
    wit_bindgen::generate!({
        path: "../../protocol/wit",
        world: "sigla:recovery/recovering-strategy-component@0.1.0",
        pub_export_macro: true,
        default_bindings_module: "keeper_strategy_sdk",
    });
}
pub use bindings::exports::sigla::recovery::recovery;
include!("../../keeper-strategy-sdk/src/shared.rs");
