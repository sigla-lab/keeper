# Strategy manifest

Every strategy comes with a `manifest.json` that says what it needs. The engine
reads it before it loads the component: to subscribe to market data, to check
limits, to show the parameters to the user, and to refuse intents that were not
declared. [`strategies/dca/manifest.json`](../../strategies/dca/manifest.json) is
an example.

`strategy-manifest.schema.json` defines the format and describes each field.

## Why JSON and JSON Schema

- A manifest is written by hand and reviewed in a diff, and is read by the engine,
  the app and the web. All of them can parse JSON, and JSON Schema 2020-12 has
  validators for Rust and TypeScript. Protobuf suits messages between programs
  better than files people write.
- **`params` is a short list of types of our own, not an embedded JSON Schema.**
  JSON Schema cannot compare decimal strings, so it could not express the minimum
  of an amount, and it has a type for floats. A closed list is also what a form
  can be drawn from.

## Rules a schema cannot express

- `interface` is the package in `../wit`, including the version.
- `intents` lists the cases of `intent` in the WIT interface.
- Parameter names are unique.
- A `param` under `markets` names a parameter of type `market`.
- `min` is not above `max`, and `default` lies between them. Both ends are allowed.
- The `default` of a `choice` is one of its options.

`crates/keeper-strategy-sdk/tests/manifest.rs` checks the schema, these rules and
every manifest in `strategies/`.

## What the declarations mean

- **`markets`**: the only markets the strategy may trade, each with the market data
  it wants. An empty `channels` list means trading without market data. Events
  about the strategy's own orders, funding and timers need no declaration.
- **`intents`**: returning any other kind is a failed evaluation.
- **`params`**: a parameter without a `default` must be filled in. `setup.params`
  holds a value for every parameter, defaults included. A direction can use
  `choice` with the values `long` and `short`. A count of grid intervals can
  use `integer` with inclusive bounds.
- **`backtest`**: with `candles`, a strategy must not depend on `quote`, because a
  replay of candles has none. `none` means that no result should be shown.
- **`resume_after_position_change`**: defaults to `true`. With `false`, Keeper
  refuses a resume with `POSITION_MISMATCH` after a position mismatch, even if
  the user accepts the change. This applies also when the position has since
  been restored. An ordinary pause can still be resumed.
- **`wait_for_ioc_fills`**: defaults to `false`. With `true`, Keeper still delivers
  each subscribed candle. It rejects opening IOC orders from that candle with
  `ioc-unconfirmed` while an earlier opening IOC in the same deployment and
  market has missing fills or awaits comparison with the position. Nothing is
  sent for a rejected key. Use a new key to try again on a later close.
- **`builder_fee`**: a tier, not a rate, so that a change of rates needs no new
  package. The rate never exceeds the maximum the user approved. Per side,
  `standard` is 0.05% and `reduced` is 0.01% (10 tenths of a basis point).
- **`publisher`**: a claim, not a proof. The signature on the package is the proof.

The hash of the component is not in the manifest. It belongs to the package that
holds both.
