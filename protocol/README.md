# Protocol

The single source of truth for every interface that crosses a process or
sandbox boundary. Types on the other side are generated from here, never
written by hand.

| Path | Contents |
|---|---|
| `proto/` | Protobuf: messages between Keeper, the relay and the app |
| `vectors/` | Examples that every implementation is tested against |
| [`wit/`](wit/README.md) | WIT: the interface between the strategy host and a strategy component |
| [`manifest/`](manifest/README.md) | JSON Schema: what a strategy declares about itself |
| [`pairing.md`](pairing.md) | How a phone and a Keeper come to trust each other, and how a reset ends that |
| [`commands.md`](commands.md) | What a device can tell Keeper to do, and what the phone shows before it signs |
| [`status.md`](status.md) | How a device follows what Keeper is doing |

The encrypted channel between Keeper and a device is not defined here: its wire
format belongs to the channel library. This directory defines what runs inside it,
and the frames that carry it.

| Protobuf package | Contents |
|---|---|
| `sigla.keeper.identity.v1` | What Keeper signs about itself: agent address, channel key |
| `sigla.keeper.pairing.v1` | Pairing code, request, receipt |
| `sigla.keeper.relay.v1` | Ticket, link and its generation, heartbeat, frames |
| `sigla.keeper.command.v1` | Deployment envelope, commands and their answers |
| `sigla.keeper.status.v1` | Status snapshot, deltas and the subscription cursor |
| `sigla.keeper.local.v1` | What only the command line on Keeper's own machine can ask |

## Rules

- **Amounts, prices and sizes are decimal strings.** No float types anywhere in
  this directory; `scripts/check` rejects them. The format is that of `decimal` in
  [`wit/strategy.wit`](wit/strategy.wit): no exponent, no plus sign. A receiver that
  cannot hold a value exactly refuses it and never rounds.
- **Protobuf packages are versioned**: `sigla.keeper.<area>.v1`, in the directory
  that matches the package name. `buf lint` enforces both.
- **Published messages only grow.** `scripts/check` runs `buf breaking` (category
  `FILE`) against the commit the branch started from. An incompatible change goes
  into a new package version. The WIT package has
  [its own rule](wit/README.md#changing-the-interface).
- **Every message that travels on its own, and every payload that is signed,
  starts with `uint32 protocol_version = 1`.** A test enforces it. A `Signed…`
  wrapper has none; the payload inside does. The value is 1.
  Raise it when a receiver that does not know the change would act wrongly;
  a field that can safely be ignored does not need it. A receiver refuses a
  version it does not know and says so. Versions are never negotiated.
- **A missing field reads as zero or empty, so treat those as invalid** wherever a
  value is required, including the `UNSPECIFIED` value of an enum. Check the
  length of every key, hash, address and signature.
- **Times** are `int64` Unix milliseconds, **durations** `uint32` milliseconds.
  Both end in `_ms`. Send a deadline of a few minutes as a duration, because the
  other clock may be off by as much.

## Signatures

Protobuf does not promise the same bytes for the same message, so a signature is
never over a message but over bytes:

- A signed payload is serialized once, by the signer, and travels as a `bytes`
  field next to its signature.
- The signature covers `context ‖ 0x00 ‖ payload`. The context is an ASCII string
  that says what is being signed. One key signs several kinds of statement, and
  protobuf bytes do not say which message they are; without the context, a
  signature on one kind could be presented as another.
- **Verify the bytes as received, then parse them.** Never serialize a parsed
  message to check its signature, and store the received bytes if a signature has
  to be checked again later.

| Payload | Context | Key | Signature |
|---|---|---|---|
| `AgentAttestation` | `sigla-keeper/v1/agent-attestation` | identity | Ed25519 |
| `ChannelKeyCertificate` | `sigla-keeper/v1/channel-key` | identity | Ed25519 |
| `PairingReceipt` | `sigla-keeper/v1/pairing-receipt` | identity | Ed25519 |
| `TicketClaims` | `sigla-keeper/v1/relay-ticket` | identity | Ed25519 |
| `PairingClaims` | `sigla-keeper/v1/pairing-claims` | command | ECDSA P-256 |
| `StartDeployment` | `sigla-keeper/v1/start-deployment` | command | ECDSA P-256 |
| `ResumeDeployment` | `sigla-keeper/v1/resume-deployment` | command | ECDSA P-256 |
| `CloseDeployment` | `sigla-keeper/v1/close-deployment` | command | ECDSA P-256 |
| `ReleaseKillSwitch` | `sigla-keeper/v1/release-kill-switch` | command | ECDSA P-256 |

- Ed25519 keys are 32 bytes and signatures 64. Verify strictly: reject keys of
  small order and non-canonical encodings.
- P-256 keys are 65 bytes, an uncompressed SEC1 point. ECDSA uses SHA-256 and
  signatures are `r ‖ s`, 64 bytes. **Accept high-S**: about half of what secure
  hardware produces is high-S. A valid signature can therefore be turned into a
  second valid one, so recognize repeats by an id in the payload, never by the
  signature.

## Vectors

`vectors/<area>.json`, one file per area. All of them are test data; the private
keys in them are public.

- `messages`: a message in both forms. `json` is the
  [ProtoJSON](https://protobuf.dev/programming-guides/json/) form, `encoded` the
  serialized bytes. Each must convert to the other.
- `signatures`: `payload` and `signature` under a `context`. `valid` is what a
  verifier must answer. Where `reencodes_differently` is `true`, the payload is
  bytes that an encoder would not produce again: an implementation that parses
  first and re-serializes gives the wrong answer.
- `keys`: the keys behind the signatures.
- `status-subscription.json` also has `subscriptions`, described below.
- `pairing.json` also has `derived`: every value defined in
  [`pairing.md`](pairing.md), from one invite and one set of claims.

Each entry of `subscriptions` is one run of the exchange in [`status.md`](status.md).
All names refer to `messages`.

| Member | Meaning |
|---|---|
| `history` | Keeper's status at the sequences 1, 2, 3 and so on. Missing where a correct Keeper would not send these updates |
| `kept_deltas` | How many of the latest deltas Keeper still has |
| `request` | What the device sends. It also has the device's cursor |
| `updates` | Everything Keeper sends then |
| `before` | The status the device has, `null` if none |
| `after` | The status it ends up with. `taken_at_ms` is the time of the last update that had one |
| `result` | `live`, or `subscribe-again` if the last update does not fit and the device has to start over without a cursor |

Bytes are lowercase hexadecimal, except inside `json`, where ProtoJSON uses
base64. New vectors are added to these files or to a new file next to them. A
published vector does not change unless it was wrong.

## Generated code

`crates/keeper-protocol` holds the Rust types, generated with `prost` and
committed. Building it needs neither `protoc` nor `buf`, so other repositories can
depend on it by commit. After editing a `.proto` file, run:

```bash
UPDATE_GENERATED=1 cargo test -p keeper-protocol --test generated
```

Without the variable the same test fails when the committed code does not match.

## Versions

A tag `protocol-v<semver>` names a state of this whole directory. Other
repositories pin to a tag. Tags cannot be moved or deleted, so a mistake is fixed
by the next one.

| Change since the last tag | Below 1.0.0 | From 1.0.0 |
|---|---|---|
| Something was removed or changed incompatibly, including a package version | minor | major |
| Messages, fields, enum values or rules were added | minor | minor |
| Only comments, documents or vectors | patch | patch |
