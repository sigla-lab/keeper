//! `keeperd replay` on a package as `keeper-strategy-build` writes it.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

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

/// The package of `strategies/grid` with files for one deployment of it.
fn grid(directory: &Path) {
    let component = component(Source::Package("keeper-strategy-grid")).unwrap();
    std::fs::write(directory.join("component.wasm"), component).unwrap();
    std::fs::copy(
        repository().join("strategies/grid/manifest.json"),
        directory.join("manifest.json"),
    )
    .unwrap();
    for (file, content) in [
        (
            "params.json",
            r#"{"market":"ETH","direction":"long","lower":"100","upper":"140","grids":4,
            "investment":"281.4","leverage":2,"stop_loss":"90","entry_slippage":"0.5",
            "market_size_decimals":2,"market_max_leverage":25,
            "maker_rate":"0.00025","taker_rate":"0.00055",
            "tier_2_notional":"0","tier_2_max_leverage":0,
            "tier_3_notional":"0","tier_3_max_leverage":0}"#,
        ),
        (
            "envelope.json",
            r#"{"allocated_usdc":"281.4","max_leverage":2,"max_open_orders":10,"max_drawdown_percent":"50"}"#,
        ),
        (
            "venue.json",
            r#"{"maker_rate":"0.00025","taker_rate":"0.00055","margin_tiers":{"ETH":[["0",25]]}}"#,
        ),
    ] {
        std::fs::write(directory.join(file), content).unwrap();
    }
}

/// A start at the first price, and then a candle a minute from price to price.
fn candles(prices: &[&str]) -> String {
    const START: u64 = 1_767_225_600_000;
    let mut lines = format!(
        r#"{{"event":{{"time":{START},"payload":{{"start":{{"cause":"deployed","markets":[{{"market":"ETH","class":"perp","size_decimals":2,"max_leverage":25,"mark_price":"{}"}}],"positions":[]}}}}}}}}"#,
        prices[0]
    );
    for (minute, pair) in (0u64..).zip(prices.windows(2)) {
        let open_time = START + minute * 60_000;
        let close_time = open_time + 59_999;
        let (open, close) = (pair[0], pair[1]);
        let (low, high) = if open.parse::<u32>().unwrap() < close.parse().unwrap() {
            (open, close)
        } else {
            (close, open)
        };
        lines += &format!(
            "\n{{\"event\":{{\"time\":{close_time},\"payload\":{{\"candle-closed\":{{\"market\":\"ETH\",\"interval\":\"1m\",\"open_time\":{open_time},\"close_time\":{close_time},\"open\":\"{open}\",\"high\":\"{high}\",\"low\":\"{low}\",\"close\":\"{close}\",\"volume\":\"1\",\"trades\":1}}}}}}}}"
        );
    }
    lines
}

/// Runs the grid on what is written to its standard input.
fn grid_summary(directory: &Path, events: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_keeperd"))
        .arg("replay")
        .arg(directory)
        .arg("--params")
        .arg(directory.join("params.json"))
        .args(["--events", "-", "--envelope"])
        .arg(directory.join("envelope.json"))
        .arg("--venue")
        .arg(directory.join("venue.json"))
        .arg("--summary")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Dropped at the end of the statement, which closes the input.
    child
        .stdin
        .take()
        .unwrap()
        .write_all(events.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn summary_of(output: &Output) -> serde_json::Value {
    assert!(output.status.success(), "{output:?}");
    let text = std::str::from_utf8(&output.stdout).unwrap();
    assert_eq!(text.lines().count(), 1, "{text}");
    serde_json::from_str::<serde_json::Value>(text).unwrap()["summary"].take()
}

#[test]
fn a_summary_is_one_line_and_the_same_every_time() {
    let directory = tempfile::tempdir().unwrap();
    grid(directory.path());
    let events = candles(&["120", "108", "122", "108", "122"]);
    let [first, second] = [(); 2].map(|()| grid_summary(directory.path(), &events));
    assert_eq!(first.stdout, second.stdout);

    let summary = summary_of(&first);
    assert_eq!(summary["view"]["completed_rounds"], 2, "{summary}");
    assert_eq!(summary["stop_loss_triggered"], false, "{summary}");
    assert_eq!(summary["liquidated"], false, "{summary}");
    assert_eq!(summary["ended_at"], serde_json::Value::Null, "{summary}");
    assert_eq!(summary["paused"], serde_json::json!([]), "{summary}");
    assert_ne!(summary["max_drawdown_usdc"], "0", "{summary}");
}

#[test]
fn a_summary_says_that_the_stop_loss_was_hit() {
    let directory = tempfile::tempdir().unwrap();
    grid(directory.path());
    let output = grid_summary(directory.path(), &candles(&["120", "108", "88", "89"]));
    let summary = summary_of(&output);
    assert_eq!(summary["stop_loss_triggered"], true, "{summary}");
    assert_eq!(summary["liquidated"], false, "{summary}");
    assert!(summary["ended_at"].is_u64(), "{summary}");
    assert!(
        summary["total_pnl"].as_str().unwrap().starts_with('-'),
        "{summary}"
    );
}

#[test]
fn the_rates_of_the_venue_are_charged() {
    let directory = tempfile::tempdir().unwrap();
    grid(directory.path());
    let events = candles(&["120", "108", "122"]);
    let dear = summary_of(&grid_summary(directory.path(), &events));
    std::fs::write(
        directory.path().join("venue.json"),
        r#"{"maker_rate":"0","taker_rate":"0"}"#,
    )
    .unwrap();
    let free = summary_of(&grid_summary(directory.path(), &events));
    assert_eq!(free["fees"], "0", "{free}");
    assert_ne!(dear["fees"], "0", "{dear}");

    std::fs::write(
        directory.path().join("venue.json"),
        r#"{"maker_rate":"0.025","taker_rate":"1"}"#,
    )
    .unwrap();
    assert!(!grid_summary(directory.path(), &events).status.success());
}
