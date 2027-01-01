# Working in this repository

Keeper trades on Hyperliquid from the user's own machine and holds the trading
key there. This repository is public: everything in it, including commit
messages and pull requests, is written in English and can be read by anyone.

## Check your work

```bash
scripts/check
```

CI runs this same script on Linux and macOS, so a green run here means a green
run there, apart from platform differences. It installs the pinned Rust
toolchain, `cargo-deny`, `buf` and `wasm-tools` on first use; you need `rustup`,
`git` and `curl`. It covers formatting, clippy with warnings as errors, tests,
dependency licenses and advisories, and the protocol rules.

To add a check, add it to `scripts/check`, never to the workflow file alone.

## Layout

| Path | Contents |
|---|---|
| `crates/keeper-engine` | Deterministic core, strategy host, risk gate, ledger, reconciliation |
| `crates/keeper-events` | The engine's events and order intents. For whoever produces or consumes them without needing the engine |
| `crates/keeper-cli` | The `keeperd` binary: daemon and command line in one |
| `crates/keeper-hyperliquid` | Hyperliquid wire format and signing. Depends on no other crate here |
| `crates/keeper-hyperliquid-client` | The connection to Hyperliquid: limits, priorities, subscriptions and recovery. Holds no key |
| `crates/keeper-live` | Drives the engine against the real Hyperliquid: sending, looking up, reconciling, checks before a start, the builder fee |
| `crates/keeper-channel` | How devices reach Keeper: pairing and reset, the relay, the encrypted channel, the status they follow, commands on their way to the engine, and the local socket. Places no orders |
| `crates/keeper-agent-key` | Creates, stores and uses the agent key and the identity key. The only crate that touches key storage |
| `crates/keeper-protocol` | Rust types generated from `protocol/`. Other repositories depend on it by commit, so it depends on no other crate here |
| `crates/keeper-strategy-sdk` | What strategies are built on |
| `crates/keeper-strategy-build` | Turns a strategy crate into a package: component, manifest and their hashes |
| `strategies/*` | Built-in strategies, one crate each |
| `protocol/` | Protobuf, WIT and the manifest schema, the source of truth for every interface. Read `protocol/README.md` before editing |

A new crate goes under `crates/` or `strategies/`, takes its package fields from
the workspace, and has `[lints] workspace = true`.

Two boundaries hold everywhere:

- A strategy is a pure function of its state and an event. It has no clock, no
  randomness, no network and no files, and it only returns order intents.
- Only the engine talks to Hyperliquid and only the engine asks for signatures.

## Run a strategy

```bash
cargo run -p keeper-strategy-build -- dca
```

builds `strategies/dca` into `target/strategies/packages/dca` and prints the
hashes. This runs it over a file of events and prints its intents, without
sending anything:

```bash
cargo run -p keeper-cli -- replay target/strategies/packages/dca \
  --params crates/keeper-engine/tests/data/dca-params.json \
  --events crates/keeper-engine/tests/data/dca.jsonl
```

The format of the file is described in `crates/keeper-engine/src/replay.rs`.

With `--envelope crates/keeper-engine/tests/data/envelope.json`, the intents go
through the risk gate and the ledger to a simulated exchange, which fills them from
the candles and answers. The file must then have no answers, order updates or fills
of its own.

`--events -` reads the events from the standard input, `--venue` sets the fee rates
and margin tiers of that exchange, and `--summary` prints one line with what a
backtest reports instead of every event. The Sigla cloud runs its backtests this
way, so the format of that line is an interface: add to it, do not rename.

## Trade on testnet

`keeperd` only knows testnet so far. Use a throwaway account: its key goes into a
file outside the repository, and `testnet_account` does with it what a user would
do.

```bash
cargo build -p keeper-cli && cargo build -p keeper-live --example testnet_account
target/debug/examples/testnet_account "$key_file" new        # prints the address
# send it testnet USDC, then:
target/debug/examples/testnet_account "$key_file" to-perp 90
target/debug/keeperd init --data "$data" --account "$address"  # prints agent and builder
target/debug/keeperd run --data "$data"                       # leave it running, and in
target/debug/keeperd pair --data "$data"                      # another terminal; optional
target/debug/examples/testnet_account "$key_file" approve "$agent" "$builder"
target/debug/keeperd start --data "$data" target/strategies/packages/dca \
  --params params.json --envelope envelope.json
target/debug/keeperd run --data "$data"                       # goes on after a stop
target/debug/keeperd status --data "$data"                    # asks the one that runs
target/debug/keeperd pause --data "$data" "$deployment"       # or `kill-switch`
target/debug/keeperd check-key-leaks --data "$data" keeperd.log
```

- `init` puts the agent key and the identity key into the login keychain. With an
  ad-hoc signature, only the very same binary can read them again, so keep a copy of
  the one you began with.
- `pair` needs a `keeperd` that runs, a terminal and the app. It works once: a
  Keeper that was paired stays paired, also without its phone. `start` cannot run
  at the same time as `run`, and is refused for good once a phone is paired.
- `pause` and `kill-switch` also work while nothing runs. Only a paired phone can undo
  them, with commands it signs. The kill switch also pauses every deployment, so after
  the release each one has to be resumed.
- A phone can start only the strategies that come inside `keeperd`: `dca`, built by
  `crates/keeper-cli/build.rs`. `start` takes any package.
- `reset` stops the `keeperd` that runs, tells the relay, and destroys **every** key
  under the service below, also those of other data directories. Afterwards `init` makes
  new ones for the same account. Before that it tries for 30 seconds to cancel what opens
  a position. The rest stays at Hyperliquid, and the kill switch stays as it was.
- `start` refuses unless Hyperliquid lists the agent for this account, under the
  name `sigla-keeperd` and not expired. The end of the message is a code such as
  `[agent-expired]`.
- `run` and `start` also connect to the testnet relay, under the identity key.
- Give the money back and delete all keys afterwards. The keychain items are generic
  passwords of the service `pro.sigla.keeperd`. The account of one is the address of
  the agent, that of the other `identity` and the public key that `init` prints.

## No floats

Amounts, prices, sizes, margin, profit and fees are decimal types in code and
decimal strings across every process or sandbox boundary. Binary floats would
round them silently.

This is enforced for the whole workspace, not just for money code, because no
tool can tell which `f64` is a price:

- clippy rejects the types `f32` and `f64`, float arithmetic, and the conversion
  methods listed in `clippy.toml`;
- `scripts/check` rejects float types in `protocol/`.

When you add a dependency with its own to-float or from-float methods, add them
to `clippy.toml`. One gap remains: a bare literal such as
`Decimal::try_from(1.5)` names no type and is not caught. Do not write it.

**Exceptions.** A value that is not money may need a float, for example in a
third-party API. Say on the ticket what the value is and why a decimal does not
work, and wait for a maintainer to agree. Then put this on the smallest item
that needs it, and list it in the pull request:

```rust
#[expect(clippy::disallowed_types, reason = "SIG-123: CPU load, not money")]
```

`#[allow]` is rejected. `protocol/` has no exceptions.

## Land a ticket

One ticket, one branch, one pull request. Tickets are in the team's private
tracker and look like `SIG-123`. The tracker's workspace id and the path of the
private repository are not written down here; they come with your task. Ask if
they did not.

1. **Claim it.** Read the ticket and its comments, check that nobody is on it,
   then `multica issue status SIG-123 in_progress --no-start`.
2. **Branch** from an up-to-date `main`: `<type>/sig-123-short-name`, for example
   `feat/sig-123-order-ledger`.
3. **Commit** as `<type>(<scope>): <summary>`, imperative, no final period.
   - Types: `feat`, `fix`, `refactor`, `test`, `docs`, `build`, `ci`, `chore`.
   - Scope: a crate without its `keeper-` prefix, or `protocol`. Leave it out when
     the change is repository-wide.
   - The body says why. Its last line is `Refs SIG-123`.
   - The author email is a GitHub `noreply` address. No other email appears
     anywhere in the message, so no `Co-authored-by` lines.
4. **Run `scripts/check`** until it passes.
5. **Push the branch and open a pull request.** `main` takes changes only through
   one. The title follows the commit format. The description says what changed,
   how it was verified, and what was not.
6. **Read the whole diff once more** before merging. It must contain no secret, no
   internal host name or link, no personal email, and no text copied from the
   private repository. Merged history is public and cannot be rewritten.
7. **Merge** once `ci-ok` is green. No approval is needed. Pass the email, or
   GitHub writes your account's own address into the commit:

   ```bash
   gh pr merge <number> --squash --author-email "$(git config user.email)"
   ```

8. **Check that CI on `main` is green** for the merge commit.
9. **Close the ticket.** It does not move by itself.
   - Tick the acceptance items you verified, and only those.
   - Add a comment with: the pull request, the merge commit, the CI run, the
     evidence for each item, every deviation from the ticket, and what was not
     done or not verified.
   - All items verified: set the status to `done`, then run the private
     repository's advance script on the parent ticket so the next ones open up.
   - Anything unverified: set it to `in_review`, say what is missing, and do not
     run the advance script.

## Tag the protocol

Other repositories generate their types from a tag `protocol-v<semver>` that
covers the whole of `protocol/`. When a ticket asks for one, you may create it:

1. Only on a commit of `main` whose `ci-ok` is green, after the pull request is
   merged.
2. Pick the number from the table under "Versions" in `protocol/README.md`:
   incompatible changes raise the major version, additions the minor, comments
   and vectors the patch. Below 1.0.0, incompatible changes raise the minor.
3. `git tag -a protocol-v0.1.0 -m "<what changed>" <commit>`, then push that one
   tag.
4. Write the tag name on the ticket.

The tag cannot be moved or deleted afterwards. A mistake gets a new tag.

## Never

- Create a `v*` tag or a GitHub release. Release tags cannot be changed or
  deleted. If a ticket needs a tag other than `protocol-v*`, stop and ask.
- Publish to crates.io, npm or any other registry, or remove `publish = false`.
- Weaken a check, a ruleset or secret scanning to get a change through.
- Use a self-hosted runner, or an action that is not pinned to a full commit
  SHA. Workflows start from `permissions: contents: read`.
- Commit a key, certificate, password or token, or print one in a log.
- Upgrade the toolchain in `rust-toolchain.toml` as part of other work. It is an
  input to the reproducible build.

## Release builds and signing

`scripts/build-release` builds `keeperd` so that the build directory does not
leak into the bytes. Use it instead of a plain `cargo build --release` for
anything whose hash matters.

A `v*` tag on `main` makes `.github/workflows/release.yml` publish what
`scripts/package-release` builds: `keeperd` for Linux, the package of the grid, and
`SHA256SUMS`. Whoever runs these files pins the tag and the hashes. Components differ
between build systems, so take the hashes from the release and not from a local
build. Pull requests that touch the packaging run the same build without publishing.

`scripts/sign-macos <binary>` signs on macOS with the hardened runtime and the
identifier `pro.sigla.keeperd`. Set `KEEPER_SIGN_IDENTITY` to a Developer ID
Application identity in a keychain, or to `-` for an ad-hoc signature. A program
signed ad hoc cannot read its own keychain items after a rebuild, so work on key
storage needs the real identity.

`scripts/check-agent-key` checks what the keychain does with those signatures: a
rebuilt program still opens its key, a program with another identifier does not.
CI has no Developer ID and skips it. When `KEEPER_SIGN_IDENTITY` names one,
`scripts/check` runs it too. Do that before merging a change to
`crates/keeper-agent-key` or `scripts/sign-macos`, and put the output on the
ticket. It creates items of its own in the login keychain and deletes them.
