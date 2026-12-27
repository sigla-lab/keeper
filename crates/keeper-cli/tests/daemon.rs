//! What `keeperd` does before it needs a key or Hyperliquid. The rest was run on
//! testnet by hand: see "Trade on testnet" in AGENTS.md.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use keeper_engine::{Engine, Installation, Phone, Store};
use keeper_hyperliquid::{HexBytes, Network};

fn keeperd(data: &Path, command: &str, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_keeperd"))
        .args([command, "--data"])
        .arg(data)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn refused(data: &Path, command: &str) -> String {
    refused_with(data, command, &[])
}

fn refused_with(data: &Path, command: &str, arguments: &[&str]) -> String {
    let output = keeperd(data, command, arguments);
    assert!(!output.status.success(), "{output:?}");
    String::from_utf8(output.stderr).unwrap()
}

/// It must never make a key by itself.
#[test]
fn nothing_runs_before_init() {
    let data = tempfile::tempdir().unwrap();
    for command in ["run", "check-key-leaks"] {
        let error = refused(data.path(), command);
        assert!(error.contains("keeperd init"), "{error}");
    }
}

#[test]
fn two_programs_do_not_share_a_ledger() {
    let data = tempfile::tempdir().unwrap();
    let lock = std::fs::File::create(data.path().join("keeper.lock")).unwrap();
    lock.try_lock().unwrap();
    let error = refused(data.path(), "run");
    assert!(error.contains("another keeperd"), "{error}");
}

/// The code must not get into a file, so this needs a terminal.
#[test]
fn a_pairing_code_is_shown_on_a_terminal_only() {
    let data = tempfile::tempdir().unwrap();
    let error = refused(data.path(), "pair");
    assert!(error.contains("run it in a terminal"), "{error}");
}

#[test]
fn status_says_that_nothing_runs() {
    let data = tempfile::tempdir().unwrap();
    let error = refused(data.path(), "status");
    assert!(error.contains("no keeperd is running"), "{error}");
}

/// A Keeper whose keys do not exist, so whatever gets as far as needing them fails.
fn installed() -> (tempfile::TempDir, Store) {
    let data = tempfile::tempdir().unwrap();
    let mut store = Store::open(&data.path().join("keeper.db")).unwrap();
    store
        .set_installation(&Installation {
            network: Network::Testnet,
            account: HexBytes([0xb2; 20]),
            agent: HexBytes([0xa1; 20]),
            identity: HexBytes([4; 32]),
        })
        .unwrap();
    (data, store)
}

fn pair(store: &mut Store) {
    let phone = Phone {
        channel_key: [1; 65],
        command_key: [2; 65],
        claims_sha256: [3; 32],
        receipt: vec![],
    };
    assert!(store.pair(1, &phone, 1).unwrap());
}

const START: [&str; 5] = ["package", "--params", "p.json", "--envelope", "e.json"];

/// No `keeperd` runs, so nothing but the command itself can refuse it.
#[test]
fn the_command_line_starts_no_deployment_once_a_phone_is_paired() {
    let (data, mut store) = installed();
    let error = refused_with(data.path(), "start", &START);
    assert!(!error.contains("a phone was paired"), "{error}");
    pair(&mut store);
    let error = refused_with(data.path(), "start", &START);
    assert!(error.contains("a phone was paired"), "{error}");
    // Removing the phone does not give the trust back.
    assert!(store.remove_device(2, &[1; 65]).unwrap());
    let error = refused_with(data.path(), "start", &START);
    assert!(error.contains("a phone was paired"), "{error}");
}

#[test]
fn the_kill_switch_works_while_nothing_runs() {
    let (data, mut store) = installed();
    pair(&mut store);
    let output = keeperd(data.path(), "kill-switch", &[]);
    assert!(output.status.success(), "{output:?}");
    let out = String::from_utf8(output.stdout).unwrap();
    assert!(
        out.contains("engaged") && out.contains("No keeperd is running"),
        "{out}"
    );
    assert!(Engine::open(store).unwrap().is_kill_switch_engaged());
    let id = "27a9997721aa170df6f38add8c64ea8c";
    let error = refused_with(data.path(), "pause", &[id]);
    assert!(error.contains("there is no deployment"), "{error}");
}

/// Otherwise a Keeper could go on with keys that are about to be destroyed.
#[test]
fn nothing_works_until_a_reset_is_finished() {
    let (data, mut store) = installed();
    store.begin_reset(1).unwrap();
    for (command, arguments) in [
        ("run", &[][..]),
        ("start", &START),
        ("init", &[]),
        ("kill-switch", &[]),
        ("check-key-leaks", &[]),
    ] {
        let error = refused_with(data.path(), command, arguments);
        assert!(error.contains("keeperd reset"), "{command}: {error}");
    }
}

/// Neither gets as far as the keychain.
#[test]
fn a_reset_is_not_done_by_mistake() {
    let nothing = tempfile::tempdir().unwrap();
    let error = refused_with(nothing.path(), "reset", &["--yes"]);
    assert!(error.contains("no Keeper"), "{error}");
    let (data, store) = installed();
    // It shows what there is, and without an answer it changes nothing.
    let output = keeperd(data.path(), "reset", &[]);
    assert!(!output.status.success());
    let (out, error) = (output.stdout, output.stderr);
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("no position and no order")
    );
    assert!(
        String::from_utf8(error)
            .unwrap()
            .contains("asks a question")
    );
    assert_eq!(store.reset_stage().unwrap(), None);
    assert!(store.installation().unwrap().is_some());
    assert_eq!(Engine::open(store).unwrap().kill_switch(), None);
}

#[test]
fn after_a_reset_the_ledger_stays_with_its_account() {
    let (data, mut store) = installed();
    store.begin_reset(1).unwrap();
    store.finish_reset(1).unwrap();
    let error = refused(data.path(), "run");
    assert!(error.contains("keeperd init"), "{error}");
    let other = format!("0x{}", "c3".repeat(20));
    let error = refused_with(data.path(), "init", &["--account", &other]);
    assert!(error.contains("belongs to"), "{error}");
}
