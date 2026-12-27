//! Turns a strategy crate into the component that the strategy host runs.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

const TARGET: &str = "wasm32-unknown-unknown";

/// What to compile.
#[derive(Clone, Copy, Debug)]
pub enum Source<'a> {
    /// The library of a package.
    Package(&'a str),
    /// An example of a package, for tests.
    Example { package: &'a str, name: &'a str },
}

/// The root of this repository.
#[must_use]
pub fn repository() -> PathBuf {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    here.ancestors()
        .nth(2)
        .expect("this crate is two levels below the root")
        .to_owned()
}

/// Where strategies are built. Apart from everything else, because the cargo that
/// may be running right now has locked the usual directory.
#[must_use]
pub fn target_dir() -> PathBuf {
    env::var_os("CARGO_TARGET_DIR")
        .map_or_else(|| repository().join("target"), |dir| repository().join(dir))
        .join("strategies")
}

/// Compiles a strategy and wraps it as a component.
///
/// The same source gives the same bytes in every directory, but not on every
/// system: Linux and macOS put the functions in a different order. A package that
/// is published has to name the system it was built on.
pub fn component(source: Source) -> Result<Vec<u8>, String> {
    let target_dir = target_dir();
    let (package, artifact) = match source {
        Source::Package(package) => (package, format!("{}.wasm", package.replace('-', "_"))),
        Source::Example { package, name } => (package, format!("examples/{name}.wasm")),
    };

    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command
        .args(["build", "--locked", "--release", "--package", package])
        .args(["--target", TARGET, "--target-dir"])
        .arg(&target_dir)
        .current_dir(repository())
        // The flags of whoever called are not meant for the sandbox, and would
        // change the bytes.
        .env_remove("RUSTFLAGS")
        // Set when clippy looks at a program that builds a strategy on the way.
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env("CARGO_ENCODED_RUSTFLAGS", remapped_paths(&target_dir)?);
    match source {
        Source::Package(_) => command.arg("--lib"),
        Source::Example { name, .. } => command.args(["--example", name]),
    };
    let status = command
        .status()
        .map_err(|error| format!("cargo does not run: {error}"))?;
    if !status.success() {
        return Err(format!("{package} does not build"));
    }

    let module = target_dir.join(TARGET).join("release").join(artifact);
    let module = fs::read(&module).map_err(|error| format!("{}: {error}", module.display()))?;
    wit_component::ComponentEncoder::default()
        .validate(true)
        .module(&module)
        .and_then(|encoder| encoder.encode())
        .map_err(|error| format!("{package} is not a strategy: {error:#}"))
}

/// Panic messages contain the paths of the sources.
fn remapped_paths(target_dir: &Path) -> Result<OsString, String> {
    let cargo_home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(env::home_dir()?.join(".cargo")))
        .ok_or("neither CARGO_HOME nor a home directory is set")?;
    // The standard library comes with neutral paths, but where its source is
    // installed the compiler puts the path of that back in.
    let commit = rustc(&["-vV"])?;
    let commit = commit
        .lines()
        .find_map(|line| line.strip_prefix("commit-hash: "))
        .ok_or("rustc does not say which commit it is")?;
    let library = Path::new(rustc(&["--print", "sysroot"])?.trim()).join("lib/rustlib/src/rust");

    let mut flags = OsString::new();
    // The last matching prefix wins.
    for (from, to) in [
        (repository().as_path(), "/src"),
        (target_dir, "/target"),
        (&cargo_home, "/cargo"),
        (&library, &format!("/rustc/{commit}")),
    ] {
        if !flags.is_empty() {
            flags.push("\u{1f}");
        }
        flags.push("--remap-path-prefix=");
        flags.push(from);
        flags.push("=");
        flags.push(to);
    }
    Ok(flags)
}

/// Asks the compiler that cargo is going to use.
fn rustc(args: &[&str]) -> Result<String, String> {
    let output = Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args(args)
        .current_dir(repository())
        .output()
        .map_err(|error| format!("rustc does not run: {error}"))?;
    if !output.status.success() {
        return Err(format!("rustc {args:?} failed"));
    }
    String::from_utf8(output.stdout).map_err(|error| format!("rustc {args:?}: {error}"))
}
