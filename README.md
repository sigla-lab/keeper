# Sigla Keeper

Keeper is the program you run on your own machine to trade on
[Hyperliquid](https://hyperliquid.xyz) while you are away. It holds its
trading key on that machine. Sigla's servers never hold a key that can sign
on your behalf.

## Status

Early development. Nothing has been released yet. Do not use it with real
funds.

## Source-available, not open source

The code is published under the [Functional Source License, Version 1.1,
ALv2 Future License](LICENSE.md) (`FSL-1.1-ALv2`).

- You may read it, audit it, build it and run it for yourself.
- You may not use it to offer a competing product or service.
- Each version becomes available under Apache License 2.0 two years after
  it is published.

`LICENSE.md` is the authoritative text. The list above is a summary.

## Building

You need [rustup](https://rustup.rs); it picks up the pinned toolchain.

```bash
scripts/build-release   # target/release/keeperd
scripts/check           # every check CI runs
```

[AGENTS.md](AGENTS.md) describes the layout and the rules of the codebase.

## Contributing

We do not accept pull requests from outside the team at this time. See
[CONTRIBUTING.md](CONTRIBUTING.md).

## Security

Please report vulnerabilities privately. See [SECURITY.md](SECURITY.md).
