//! `keeperd replay` on a package as `keeper-strategy-build` writes it.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use keeper_strategy_build::{Source, component, repository};

/// The package of `strategies/dca`.
fn package(directory: &Path) {
    let component = component(Source::Package("keeper-strategy-dca")).unwrap();
    std::fs::write(directory.join("component.wasm"), component).unwrap();
    std::fs::copy(
        repository().join("strategies/dca/manifest.json"),
        directory.join("manifest.json"),
    )
    .unwrap();
}

fn data(file: &str) -> PathBuf {
    repository()
        .join("crates/keeper-engine/tests/data")
        .join(file)
}

fn replay(package: &Path, events: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_keeperd"))
        .arg("replay")
        .arg(package)
        .arg("--params")
        .arg(data("dca-params.json"))
        .arg("--events")
        .arg(events)
        .output()
        .unwrap()
}

#[test]
fn two_runs_print_the_same_intents() {
    let directory = tempfile::tempdir().unwrap();
    package(directory.path());
    let [first, second] = [(); 2].map(|()| replay(directory.path(), &data("dca.jsonl")));
    assert!(first.status.success(), "{first:?}");
    assert_eq!(first.stdout, second.stdout);

    let output = String::from_utf8(first.stdout).unwrap();
    assert_eq!(output.matches("place-order").count(), 5, "{output}");
    let last = output.lines().last().unwrap();
    assert!(last.starts_with(r#"{"end":{"events":"#), "{last}");
}

#[test]
fn a_mistake_in_the_file_is_reported_with_its_line() {
    let directory = tempfile::tempdir().unwrap();
    package(directory.path());
    let events = directory.path().join("events.jsonl");
    std::fs::write(&events, "\n{\"event\":{}}\n").unwrap();
    let output = replay(directory.path(), &events);
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("events.jsonl:2: "), "{error}");
}
