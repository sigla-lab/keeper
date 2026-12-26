//! The program that `scripts/check-agent-key` signs and runs. It is not a tool:
//! it only accepts service names made for tests, never the real one.
//!
//! ```text
//! signed_check <service> create                    prints the address
//! signed_check <service> start <address>           opens the key, signs a request
//! signed_check <service> replace <address>         stores another key in its place
//! signed_check <service> scan <address> <dir>      looks for the key in all files
//! signed_check <service> destroy
//! ```

#[cfg(target_os = "macos")]
#[path = "../src/leaks.rs"]
mod leaks;

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    match macos::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("refused: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("this check needs the macOS keychain");
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
mod macos {
    use crate::leaks;
    use keeper_agent_key::AgentKeyStore;
    use keeper_hyperliquid::{Action, Address, Cancel, L1Request, Network};
    use security_framework::os::macos::{keychain::SecKeychain, passwords::find_generic_password};
    use std::{error::Error, fs, path::Path};
    use zeroize::Zeroizing;

    const TEST_PREFIX: &str = "pro.sigla.keeperd.test-";

    /// Differs between two builds, so that they have different code hashes.
    const BUILD: Option<&str> = option_env!("KEEPER_CHECK_BUILD");

    type Result<T> = std::result::Result<T, Box<dyn Error>>;

    pub fn run() -> Result<()> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let [service, command, rest @ ..] = &args[..] else {
            return Err("usage: signed_check <service> <command> ...".into());
        };
        if !service.starts_with(TEST_PREFIX) {
            return Err(format!("the service name must start with {TEST_PREFIX}").into());
        }
        eprintln!("build {}", BUILD.unwrap_or("unnamed"));
        let store = AgentKeyStore::with_service(service)?;
        match (*command, rest) {
            ("create", []) => println!("{}", store.create()?),
            ("start", [address]) => {
                let agent = store.open(address.parse()?, Network::Testnet)?;
                let action = Action::Cancel {
                    cancels: vec![Cancel { asset: 0, oid: 1 }],
                    fast: false,
                };
                let signed = agent.sign(&L1Request::new(action, 1));
                println!("{agent:?}\n{}", signed.body());
            }
            ("replace", [address]) => {
                let mut key = Zeroizing::new([0; 32]);
                getrandom::fill(&mut *key)?;
                let (_, mut item) = find_generic_password(None, service, address)?;
                item.set_password(&key[..])?;
            }
            ("scan", [address, dir]) => scan(service, address.parse()?, Path::new(dir))?,
            ("destroy", []) => store.destroy_all()?,
            _ => return Err("unknown command".into()),
        }
        Ok(())
    }

    /// The crate does not give out the key, so this reads the item itself. That
    /// works because it carries the same signature. The key is never printed.
    fn scan(service: &str, address: Address, dir: &Path) -> Result<()> {
        let keychain = SecKeychain::default()?;
        let (stored, _) = keychain.find_generic_password(service, &address.to_string())?;
        let key: Zeroizing<[u8; 32]> = Zeroizing::new(stored.as_ref().try_into()?);
        let (mut files, mut bytes) = (0, 0);
        let mut pending = vec![dir.to_owned()];
        while let Some(path) = pending.pop() {
            if path.is_dir() {
                for entry in fs::read_dir(path)? {
                    pending.push(entry?.path());
                }
                continue;
            }
            let data = fs::read(&path)?;
            if let Some(form) = leaks::find(&data, &key) {
                return Err(format!("{} holds the key as {form}", path.display()).into());
            }
            files += 1;
            bytes += data.len();
        }
        if bytes == 0 {
            return Err("there was nothing to look at".into());
        }
        println!("no key in {files} files, {bytes} bytes");
        Ok(())
    }
}
