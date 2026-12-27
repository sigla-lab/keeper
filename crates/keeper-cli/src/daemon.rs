//! The commands that trade, and what belongs to them.
//!
//! Everything is in one directory: `keeper.db` with the event log and the ledger,
//! the packages of the strategies that were started, a lock, so that no two
//! programs trade from the same ledger, and the socket that the other commands use
//! while one runs. The keys are not in there.
//!
//! Until a phone is paired, the command line is trusted to start a deployment. The
//! engine is what refuses that later; see [`Origin`].

use std::convert::Infallible;
use std::error::Error;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use keeper_agent_key::AgentKeyStore;
use keeper_channel::{Obey, Service, StatusFeed, local::Socket, of_engine};
use keeper_engine::{
    Engine, Envelope, Hash, Installation, Limits, Origin, Package, Refusal, Store, Strategy,
    StrategyHost, clock,
};
use keeper_hyperliquid::{Address, Network};
use keeper_hyperliquid_client::{Client, Config};
use keeper_live::{AGENT_NAME, Hyperliquid, Live, NewDeployment, Observer, builder, remote};

use crate::envelope::{named, read, read_envelope};
use crate::time;

/// The only network this version trades on.
const NETWORK: Network = Network::Testnet;
/// Where phones find this Keeper. It is not trusted with anything.
pub const RELAY: &str = "https://relay.testnet.sigla.pro";

type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;

#[derive(clap::Args)]
pub struct Data {
    /// Directory that everything is kept in. `init` makes it.
    #[arg(long = "data", value_name = "DIRECTORY")]
    path: PathBuf,
}

impl Data {
    /// Makes sure that no other program uses the directory, for as long as the
    /// result is there.
    pub fn lock(&self) -> Result<File> {
        let path = self.path.join("keeper.lock");
        let file = File::create(&path).map_err(|error| named(&path, &error))?;
        file.try_lock()
            .map_err(|_| format!("another keeperd is using {}", self.path.display()))?;
        Ok(file)
    }

    pub fn socket(&self) -> PathBuf {
        self.path.join("keeper.sock")
    }

    /// Whether there was ever a Keeper in the directory.
    pub fn exists(&self) -> bool {
        self.path.join("keeper.db").exists()
    }

    pub fn store(&self) -> Result<Store> {
        Ok(Store::open(&self.path.join("keeper.db"))?)
    }

    /// Where the package of a strategy is kept.
    fn package(&self, component: Hash, manifest: Hash) -> PathBuf {
        self.path
            .join("packages")
            .join(format!("{component}-{manifest}"))
    }

    /// The version of a strategy that a deployment was started with.
    pub fn strategy(&self, host: &StrategyHost, envelope: &Envelope) -> Result<Arc<Strategy>> {
        let version = &envelope.strategy;
        let package = Package::read(&self.package(version.component_hash, version.manifest_hash))?;
        Ok(Arc::new(host.compile(&package)?))
    }

    /// Keeps a copy of a package: after a restart, the deployment needs exactly
    /// this version, whatever became of the place it came from.
    fn keep(&self, package: &Package) -> Result<()> {
        let hashes = |package: &Package| (package.component_hash, package.manifest_hash);
        let is_right = |directory: &Path| {
            Package::read(directory).is_ok_and(|copy| hashes(&copy) == hashes(package))
        };
        let directory = self.package(package.component_hash, package.manifest_hash);
        // Other deployments may be using it, so it is not touched.
        if is_right(&directory) {
            return Ok(());
        }
        let parent = self.path.join("packages");
        let part = parent.join("incomplete");
        for old in [&part, &directory] {
            if old.exists() {
                fs::remove_dir_all(old).map_err(|error| named(old, &error))?;
            }
        }
        fs::create_dir_all(&part).map_err(|error| named(&part, &error))?;
        for (name, bytes) in [
            ("component.wasm", &*package.component),
            ("manifest.json", package.manifest_text.as_bytes()),
        ] {
            let mut file = File::create(part.join(name))?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        File::open(&part)?.sync_all()?;
        fs::rename(&part, &directory).map_err(|error| named(&directory, &error))?;
        for changed in [&parent, &self.path] {
            File::open(changed)?.sync_all()?;
        }
        Ok(())
    }
}

/// The strategies that come inside this program. Those are the only ones whose publisher
/// is certain, so a phone can start no others.
fn built_in() -> Result<[Package; 1]> {
    let manifest = include_str!(concat!(env!("OUT_DIR"), "/dca.json"));
    let component = include_bytes!(concat!(env!("OUT_DIR"), "/dca.wasm"));
    Ok([Package::new(manifest, component.to_vec())?])
}

/// Whom this Keeper trades for. Nobody, once a reset has begun.
pub fn installation(store: &Store) -> Result<Installation> {
    if store.reset_stage()?.is_some() {
        return Err("a reset was begun and is not finished; run `keeperd reset` again".into());
    }
    let installation = store
        .installation()?
        .ok_or("there is no account yet; run `keeperd init` first")?;
    if installation.network != NETWORK {
        return Err("this version only trades on testnet".into());
    }
    Ok(installation)
}

/// Creates the keys of this Keeper and records which account it trades for.
///
/// Prints what the account has to approve before Keeper can trade. That takes the
/// key of the account, which Keeper never sees. Testnet only for now.
#[derive(clap::Args)]
pub struct Init {
    #[command(flatten)]
    data: Data,
    /// Address of the account to trade for. After a reset, it can only be the same as
    /// before, and may be left out.
    #[arg(long, value_name = "ADDRESS")]
    account: Option<Address>,
}

impl Init {
    pub fn run(&self) -> Result<()> {
        let path = &self.data.path;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|error| named(path, &error))?;
        let _lock = self.data.lock()?;
        let mut store = self.data.store()?;
        let former = store.former_account()?;
        if store.installation()?.is_some() {
            // Tells about a reset that is not finished.
            let account = installation(&store)?.account;
            return Err(format!("{} trades for {account} already", path.display()).into());
        }
        let account = match (self.account, former.map(|former| former.account)) {
            (Some(account), Some(former)) if account != former => {
                let path = path.display();
                let error = format!("the ledger in {path} belongs to {former}, not to {account}");
                return Err(error.into());
            }
            (account, former) => account
                .or(former)
                .ok_or("which account is it for? Use --account")?,
        };
        let keys = AgentKeyStore::new()?;
        let agent = keys.create()?;
        let identity = keys.create_identity()?.public_key();
        store.set_installation(&Installation {
            network: NETWORK,
            account,
            agent,
            identity,
        })?;
        println!("identity {identity}");
        println!("agent {agent}");
        println!("The account has to approve the agent, under the name {AGENT_NAME}.");
        println!("The app can do that once it is paired: `keeperd run`, and then `keeperd pair`.");
        if let Some(builder) = builder::address(NETWORK) {
            println!("Keeper's fee goes to {builder}, if the account approves that as well.");
        }
        Ok(())
    }
}

/// Goes on with the deployments that were started, and lets paired phones connect,
/// until it is stopped.
#[derive(clap::Args)]
pub struct Run {
    #[command(flatten)]
    data: Data,
}

impl Run {
    pub fn run(&self) -> Result<()> {
        trade(&self.data, None)
    }
}

/// Starts a strategy with real orders, and then does the same as `run`.
///
/// Refuses, and says why, if anything else is going on in the market, if the money
/// is not where it is needed, if the account has not approved the agent, or if the
/// clock of this machine is wrong.
#[derive(clap::Args)]
pub struct Start {
    #[command(flatten)]
    data: Data,
    /// Directory of the strategy package.
    package: PathBuf,
    /// File with the parameters: a JSON object. What it leaves out gets the
    /// default from the manifest.
    #[arg(long, value_name = "FILE")]
    params: PathBuf,
    /// File with the limits of the deployment: a JSON object with
    /// `allocated_usdc`, `max_leverage`, `max_open_orders` and
    /// `max_drawdown_percent`.
    #[arg(long, value_name = "FILE")]
    envelope: PathBuf,
}

impl Start {
    pub fn run(&self) -> Result<()> {
        trade(&self.data, Some(self))
    }

    fn deployment(&self, host: &StrategyHost, data: &Data) -> Result<NewDeployment> {
        let package = Package::read(&self.package)?;
        let params = package.manifest.complete_params(&read(&self.params)?)?;
        let strategy = Arc::new(host.compile(&package)?);
        let envelope = read_envelope(&self.envelope, &strategy, &params)?;
        data.keep(&package)?;
        let mut id = [0; 16];
        getrandom::fill(&mut id)?;
        Ok(NewDeployment {
            id: hex::encode(id),
            strategy,
            envelope,
            params,
        })
    }
}

fn trade(data: &Data, start: Option<&Start>) -> Result<()> {
    let _lock = data.lock()?;
    let store = data.store()?;
    let Installation {
        network,
        account,
        agent,
        identity,
    } = installation(&store)?;
    // The engine would refuse it as well, but only after reading and storing a lot.
    if start.is_some() && store.paired_at()?.is_some() {
        return Err(Refusal::CommandLineNotTrusted.into());
    }
    // Before anything else, and without a second try: a key that is missing or has
    // been replaced is for the user to deal with.
    let keys = AgentKeyStore::new()?;
    let signer = keys.open(agent, network)?;
    let identity = keys.open_identity(identity)?;
    // The devices are written from another thread than everything else.
    let devices = data.store()?;

    let host = StrategyHost::new(Limits::LIVE)?;
    let mut engine = Engine::open(store)?;
    for (id, envelope) in engine.not_loaded()? {
        engine.load(&id, data.strategy(&host, &envelope)?)?;
    }
    for package in built_in()? {
        // Before a phone can start it: a later version of this program has another.
        data.keep(&package)?;
        engine.install(Arc::new(host.compile(&package)?));
    }
    let new = start
        .map(|start| start.deployment(&host, data))
        .transpose()?;

    let feed = StatusFeed::new(of_engine(&engine, clock::now())?);
    let (remote, commands) = remote();
    let obey: Obey = Arc::new(move |instruction| {
        let remote = remote.clone();
        Box::pin(async move { remote.obey(instruction).await })
    });
    let service = Service::new(
        RELAY,
        Arc::new(identity),
        devices,
        feed.clone(),
        obey,
        Box::new(say),
    )?;
    let client = Client::new(&Config::new(network))?;
    let exchange = Hyperliquid::new(client, account, signer);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(async {
        // Neither waits for Hyperliquid, and trading does not wait for them.
        let socket = data.socket();
        let listening = Socket::bind(&socket).map_err(|error| named(&socket, &error))?;
        let reset = tokio::spawn(listening.serve(service.desk()));
        tokio::spawn(service.run());

        let trading = async {
            let mut live = Live::new(engine, exchange, commands, Box::new(say)).await?;
            live.observe(publisher(feed));
            if let Some(new) = new {
                live.start(Origin::CommandLine, new).await?;
            }
            Ok::<Infallible, Box<dyn Error>>(live.run().await?)
        };
        tokio::select! {
            result = trading => result.map(|never| match never {}),
            _ = reset => {
                say("stopped, because a reset has begun");
                Ok(())
            }
        }
    })
}

pub fn say(line: &str) {
    // Nobody may be reading any more. That is no reason to stop.
    let _ = writeln!(io::stdout(), "{} {line}", time::text(clock::now()));
}

/// Tells everyone who follows the status what has become of the engine.
fn publisher(feed: StatusFeed) -> Observer {
    let mut trouble = String::new();
    Box::new(move |engine| match of_engine(engine, clock::now()) {
        Ok(status) => {
            trouble.clear();
            feed.publish(status);
        }
        Err(error) => {
            let error = format!("cannot tell the status: {error}");
            if trouble != error {
                say(&error);
                trouble = error;
            }
        }
    })
}

/// Checks that no file has one of Keeper's keys in it.
///
/// Looks for the agent key and the identity key as they are and in the usual ways of
/// writing them down, and never prints them. Directories are searched with
/// everything in them. Fails if a key is found, or if there was nothing to look at.
#[derive(clap::Args)]
pub struct CheckKeyLeaks {
    #[command(flatten)]
    data: Data,
    /// Files and directories to search, besides the data directory.
    paths: Vec<PathBuf>,
}

impl CheckKeyLeaks {
    pub fn run(&self) -> Result<()> {
        // Kept open: closing it would clear the write-ahead log away before it is
        // searched.
        let store = self.data.store()?;
        let Installation {
            agent, identity, ..
        } = installation(&store)?;
        let keys = AgentKeyStore::new()?;
        let searches = [
            ("agent", keys.search(agent)?),
            ("identity", keys.search_identity(identity)?),
        ];
        let (mut files, mut bytes, mut mentions) = (0, 0, 0);
        let mut pending = self.paths.clone();
        pending.push(self.data.path.clone());
        while let Some(path) = pending.pop() {
            if path == self.data.socket() {
                continue;
            }
            if path.is_dir() {
                for entry in fs::read_dir(&path).map_err(|error| named(&path, &error))? {
                    pending.push(entry?.path());
                }
                continue;
            }
            let content = fs::read(&path).map_err(|error| named(&path, &error))?;
            for (name, search) in &searches {
                if let Some(form) = search.find(&content) {
                    let path = path.display();
                    return Err(format!("{path} has the {name} key in it, as {form}").into());
                }
            }
            // The address is in the database, so this shows that the search looked
            // at the real thing.
            let address = agent.to_string().into_bytes();
            mentions += usize::from(content.windows(address.len()).any(|part| part == address));
            files += 1;
            bytes += content.len();
        }
        if mentions == 0 {
            return Err(
                "none of the files even mentions the agent; are they the right ones?".into(),
            );
        }
        println!("no key in {files} files, {bytes} bytes; {mentions} of them mention the agent");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A phone can start what is in the program, and a restart finds it again, whatever
    /// the program brings along by then.
    #[test]
    fn the_strategies_in_the_program_are_kept() {
        let directory = tempfile::tempdir().unwrap();
        let data = Data {
            path: directory.path().to_owned(),
        };
        let host = StrategyHost::new(Limits::LIVE).unwrap();
        let [dca] = built_in().unwrap();
        let built = host.compile(&dca).unwrap();
        assert_eq!(built.manifest().publisher, "sigla");
        assert_eq!(built.manifest_text(), dca.manifest_text);
        // The second time, it is there already.
        for _ in 0..2 {
            data.keep(&dca).unwrap();
        }
        let copy = data.package(dca.component_hash, dca.manifest_hash);
        let component = copy.join("component.wasm");
        assert_eq!(fs::read(&component).unwrap(), dca.component);
        // What somebody has changed is put right.
        fs::write(&component, b"other").unwrap();
        data.keep(&dca).unwrap();
        assert_eq!(fs::read(&component).unwrap(), dca.component);
    }
}
