# Protocol

The single source of truth for every interface that crosses a process or
sandbox boundary. Types on the other side are generated from here, never
written by hand.

| Path | Contents |
|---|---|
| `proto/` | Protobuf: messages between Keeper, the relay and the app |
| `wit/` | WIT: the interface between the strategy host and a strategy component |

Both are empty for now.

## Rules

- **Amounts, prices and sizes are decimal strings.** No float types anywhere in
  this directory; `scripts/check` rejects them.
- **Protobuf packages are versioned**: `sigla.keeper.<area>.v1`, in the directory
  that matches the package name. `buf lint` enforces both.
- **Published messages only grow.** `scripts/check` runs `buf breaking` (category
  `FILE`) against the commit the branch started from. An incompatible change goes
  into a new package version.
- **Signatures cover the serialized bytes as received.** Verify first, then
  parse. Never re-serialize a message to check its signature.
