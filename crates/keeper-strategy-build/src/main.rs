//! Builds the package of a strategy in `strategies/`:
//!
//! ```text
//! cargo run -p keeper-strategy-build -- <name> [directory]
//! ```
//!
//! writes `component.wasm`, `manifest.json` and `SHA256SUMS`, by default to
//! `target/strategies/packages/<name>`, and prints the hashes.

use std::path::PathBuf;
use std::process::ExitCode;
use std::{env, fs, io};

use keeper_strategy_build::{Source, component, repository, target_dir};
use sha2::{Digest, Sha256};

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let (Some(name), directory, None) = (args.next(), args.next(), args.next()) else {
        eprintln!("usage: keeper-strategy-build <name> [directory]");
        return ExitCode::from(2);
    };
    match build(&name.to_string_lossy(), directory.map(PathBuf::from)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn build(name: &str, directory: Option<PathBuf>) -> Result<(), String> {
    let manifest = repository()
        .join("strategies")
        .join(name)
        .join("manifest.json");
    let manifest =
        fs::read(&manifest).map_err(|error| format!("{}: {error}", manifest.display()))?;
    let component = component(Source::Package(&format!("keeper-strategy-{name}")))?;

    let sums: String = [("component.wasm", &component), ("manifest.json", &manifest)]
        .map(|(file, bytes)| format!("{}  {file}\n", hex::encode(Sha256::digest(bytes))))
        .concat();
    let directory = directory.unwrap_or_else(|| target_dir().join("packages").join(name));
    let write = || -> io::Result<()> {
        fs::create_dir_all(&directory)?;
        fs::write(directory.join("component.wasm"), &component)?;
        fs::write(directory.join("manifest.json"), &manifest)?;
        fs::write(directory.join("SHA256SUMS"), &sums)
    };
    write().map_err(|error| format!("{}: {error}", directory.display()))?;
    print!("{}\n{sums}", directory.display());
    Ok(())
}
