//! The commands that trade, and what belongs to them.
//!
//! Everything is in one directory: `keeper.db` with the event log and the ledger,
//! the packages of the strategies that were started, a lock, so that no two
//! programs trade from the same ledger, and the socket that the other commands use
//! while one runs. The keys are not in there.
//!
//! Until a phone is paired, the command line is trusted to start a deployment.

use std::convert::Infallible;
use std::error::Error;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use keeper_agent_key::AgentKeyStore;
use keeper_channel::{Service, StatusFeed, local::Socket, of_engine};
use keeper_engine::{
    Engine, Hash, Installation, Limits, Package, Store, Strategy, StrategyHost, clock,
};
use keeper_hyperliquid::{Address, Network};
use keeper_hyperliquid_client::{Client, Config};
use keeper_live::{Hyperliquid, Live, NewDeployment, Observer, builder};

use crate::envelope::{named, read, read_envelope};
use crate::time;

/// The only network this version trades on.
const NETWORK: Network = Network::Testnet;
/// The name the account approves the agent under. Approving another agent with the
/// same name replaces the first, so an account has one Keeper at a time.
const AGENT_NAME: &str = "sigla-keeperd";
/// Where phones find this Keeper. It is not trusted with anything.
const RELAY: &str = "https://relay.testnet.sigla.pro";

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
    fn lock(&self) -> Result<File> {
        let path = self.path.join("keeper.lock");
        let file = File::create(&path).map_err(|error| named(&path, &error))?;
        file.try_lock()
            .map_err(|_| format!("another keeperd is using {}", self.path.display()))?;
        Ok(file)
    }

    pub fn socket(&self) -> PathBuf {
        self.path.join("keeper.sock")
    }

    fn store(&self) -> Result<Store> {
        Ok(Store::open(&self.path.join("keeper.db"))?)
    }

    /// Where the package of a strategy is kept.
    fn package(&self, component: Hash, manifest: Hash) -> PathBuf {
        self.path
            .join("packages")
            .join(format!("{component}-{manifest}"))
    }

    /// Keeps a copy of a package: after a restart, the deployment needs exactly
    /// this version, whatever became of the directory it came from.
    fn keep(&self, from: &Path, package: &Package) -> Result<()> {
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
        for name in ["component.wasm", "manifest.json"] {
            let bytes = fs::read(from.join(name)).map_err(|error| named(from, &error))?;
            let mut file = File::create(part.join(name))?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        if !is_right(&part) {
            return Err(format!("{} has just changed", from.display()).into());
        }
        File::open(&part)?.sync_all()?;
        fs::rename(&part, &directory).map_err(|error| named(&directory, &error))?;
        for changed in [&parent, &self.path] {
            File::open(changed)?.sync_all()?;
        }
        Ok(())
    }
}

fn installation(store: &Store) -> Result<Installation> {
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
    /// Address of the account to trade for.
    #[arg(long, value_name = "ADDRESS")]
    account: Address,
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
        if let Some(existing) = store.installation()? {
            let account = existing.account;
            return Err(format!("{} trades for {account} already", path.display()).into());
        }
        let keys = AgentKeyStore::new()?;
        let agent = keys.create()?;
        let identity = keys.create_identity()?.public_key();
        store.set_installation(&Installation {
            network: NETWORK,
            account: self.account,
            agent,
            identity,
        })?;
        println!("identity {identity}");
        println!("agent {agent}");
        println!("The account has to approve the agent, under the name {AGENT_NAME}.");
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
        data.keep(&self.package, &package)?;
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
    // Before anything else, and without a second try: a key that is missing or has
    // been replaced is for the user to deal with.
    let keys = AgentKeyStore::new()?;
    let signer = keys.open(agent, network)?;
    let identity = keys.open_identity(identity)?;
    let (devices, link_generation) = (store.devices()?, store.link_generation()?);

    let host = StrategyHost::new(Limits::LIVE)?;
    let mut engine = Engine::open(store)?;
    for (id, envelope) in engine.not_loaded()? {
        let version = &envelope.strategy;
        let package = Package::read(&data.package(version.component_hash, version.manifest_hash))?;
        let strategy: Strategy = host.compile(&package)?;
        engine.load(&id, Arc::new(strategy))?;
    }
    let new = start
        .map(|start| start.deployment(&host, data))
        .transpose()?;

    let feed = StatusFeed::new(of_engine(&engine, clock::now())?);
    let service = Service::new(
        RELAY,
        identity,
        devices,
        link_generation,
        feed.clone(),
        Box::new(say),
    )?;
    let client = Client::new(&Config::new(network))?;
    let exchange = Hyperliquid::new(client, account, signer);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result: Result<Infallible> = runtime.block_on(async {
        // Neither waits for Hyperliquid, and trading does not wait for them.
        let socket = data.socket();
        let listening = Socket::bind(&socket).map_err(|error| named(&socket, &error))?;
        tokio::spawn(listening.serve(feed.clone()));
        tokio::spawn(service.run());

        let mut live = Live::new(engine, exchange, Box::new(say)).await?;
        live.observe(publisher(feed));
        if let Some(new) = new {
            live.start(new).await?;
        }
        Ok(live.run().await?)
    });
    result.map(|never| match never {})
}

fn say(line: &str) {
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
