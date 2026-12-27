//! Builds the strategies that come inside the program. That is what proves who made them:
//! a phone may start these, and no other. See "Strategy names" in `protocol/commands.md`.

use std::path::Path;
use std::{env, fs};

use keeper_strategy_build::{Source, component, repository};

fn main() {
    // Everything that the bytes depend on.
    for path in [
        "Cargo.lock",
        "Cargo.toml",
        "rust-toolchain.toml",
        "crates/keeper-strategy-build",
        "crates/keeper-strategy-sdk",
        "protocol/wit",
        "strategies/dca",
    ] {
        println!(
            "cargo::rerun-if-changed={}",
            repository().join(path).display()
        );
    }
    let component =
        component(Source::Package("keeper-strategy-dca")).unwrap_or_else(|error| panic!("{error}"));
    let manifest = repository().join("strategies/dca/manifest.json");
    let directory = env::var_os("OUT_DIR").expect("cargo sets it");
    let directory = Path::new(&directory);
    fs::write(directory.join("dca.wasm"), component).expect("the directory can be written to");
    fs::copy(manifest, directory.join("dca.json")).expect("the manifest is there");
}
