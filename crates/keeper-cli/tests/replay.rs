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
    replay_with(package, events, &[])
}

fn replay_with(package: &Path, events: &Path, more: &[&Path]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_keeperd"))
        .arg("replay")
        .arg(package)
        .arg("--params")
        .arg(data("dca-params.json"))
        .arg("--events")
        .arg(events)
        .args(more)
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

/// The same file without what the exchange said back then.
#[test]
fn a_simulated_exchange_closes_the_loop() {
    let directory = tempfile::tempdir().unwrap();
    package(directory.path());
    let events: String = std::fs::read_to_string(data("dca.jsonl"))
        .unwrap()
        .lines()
        .filter(|line| {
            !["intent-result", "order-update", "\"fill\""]
                .iter()
                .any(|kind| line.contains(kind))
        })
        .flat_map(|line| [line, "\n"])
        .collect();
    let path = directory.path().join("events.jsonl");
    std::fs::write(&path, events).unwrap();
    let envelope = data("envelope.json");
    let output = replay_with(
        directory.path(),
        &path,
        &[Path::new("--envelope"), &envelope],
    );
    assert!(output.status.success(), "{output:?}");

    let output = String::from_utf8(output.stdout).unwrap();
    assert_eq!(output.matches(r#""place-order""#).count(), 4, "{output}");
    assert_eq!(output.matches(r#"{"fill":"#).count(), 4, "{output}");
    let last = output.lines().last().unwrap();
    assert!(last.contains(r#""fills":4"#), "{last}");

    // With the answers in the file as well, there would be two of each.
    let output = replay_with(
        directory.path(),
        &data("dca.jsonl"),
        &[Path::new("--envelope"), &envelope],
    );
    assert!(!output.status.success());
}

#[test]
fn the_simulated_exchange_prints_the_funding_it_generates() {
    let directory = tempfile::tempdir().unwrap();
    package(directory.path());
    let events = directory.path().join("events.jsonl");
    let mut lines = std::fs::read_to_string(data("dca.jsonl"))
        .unwrap()
        .lines()
        .filter(|line| line.contains("start") || line.contains("candle-closed"))
        .take(2)
        .map(str::to_string)
        .collect::<Vec<_>>();
    lines.push(r#"{"funding-rate":{"time":1767225660300,"market":"BTC","oracle_price":"88000","rate":"0.0000125"}}"#.into());
    std::fs::write(&events, lines.join("\n")).unwrap();
    let output = replay_with(
        directory.path(),
        &events,
        &[Path::new("--envelope"), &data("envelope.json")],
    );
    assert!(output.status.success(), "{output:?}");
    let output = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        output
            .matches(r#"{"funding":{"market":"BTC","amount":"-0.000308""#)
            .count(),
        1,
        "{output}"
    );
    assert!(
        output
            .lines()
            .last()
            .unwrap()
            .contains(r#""funding":"-0.000308""#),
        "{output}"
    );
}
