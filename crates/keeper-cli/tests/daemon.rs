//! What `keeperd` does before it needs a key or Hyperliquid. The rest was run on
//! testnet by hand: see "Trade on testnet" in AGENTS.md.

use std::path::Path;
use std::process::Command;

fn refused(data: &Path, command: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_keeperd"))
        .args([command, "--data"])
        .arg(data)
        .output()
        .unwrap();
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
