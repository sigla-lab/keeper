# Perpetual grid

The component runs a new long or short grid on a main Hyperliquid perpetual.
The manifest subscribes to one-minute candles and selects the reduced builder
fee. Build with `cargo run -p keeper-strategy-build -- grid`.

## Inputs and checks

[vectors.json](vectors.json) is version 1 of the preview examples. Each case
has a complete `input` for the manifest and either an `output` or the human
readable `error` returned by the strategy. The examples use illustrative
market data. The Rust entry point `keeper_strategy_grid::estimate` takes the
same complete JSON text. Run `cargo test -p keeper-strategy-grid` to check
every field, or `cargo test -p keeper-engine --test grid` to run the component
against the replay exchange.

The user supplies `market`, `direction` (`long` or `short`), `lower`, `upper`,
`grids` (2–100), `investment` (USDC), `leverage`, `stop_loss` and
`entry_slippage` (0.01–5 percent, default 0.5). Prices and investment are
positive. The upper price must exceed the lower. The stop must be strictly
below the lower price for a long or strictly above the upper price for a short.
Both bounds and the stop must already be valid ticks.

The other inputs are facts to verify at deployment.

- `market_size_decimals` is the size precision and `market_max_leverage` the
  first tier's leverage limit. Keeper checks both against the start event.
- `maker_rate` and `taker_rate` are the user's Hyperliquid rates as fractions
  before the builder fee. A rebate is negative. Add 0.0001 to each for this
  package.
- `tier_2_notional` and `tier_3_notional` are inclusive lower bounds in
  USDC. Each has a corresponding `tier_N_max_leverage`. Use zero for both
  fields of an absent tier. Thresholds must increase and limits must
  decrease. The manifest has slots for up to three tiers.

The caller verifies the fee and tier snapshot, rejects unsupported tables,
checks available funds, account orders and positions, and derives the
deployment envelope. The strategy receives no account balances or fee table
from the host. An incompatible market, absent mark or unsupported start ends
the deployment with a notification before any write.

## Preview

Prices, sizes, rates, amounts and percentages are decimal strings. Counts and
leverage are integers. The arrays follow increasing price, including for
shorts. Set `N = grids`, `A = investment`, `L = leverage`, `S = stop_loss` and
`s = 1` for longs or `−1` for shorts. All fees below include the builder fee.

1. For each `i` from 0 through N, compute `lower + (upper − lower) × i / N`
   independently. Floor to the nearest valid perp tick. Non-integral prices
   have at most five significant digits and at most `6 − market_size_decimals`
   decimal places. Whole prices are always valid. Adjacent `lines` must differ.
2. Use `W = upper × (1 + entry_slippage / 100)` for a long or `W = upper`
   for a short. A buy may pay the worst entry limit and a sell may reserve at
   the mark. Floor `A × L / (N × W)` to the lot size to get `size` (q).
   `max_position` (Q) is `N × q`. `reserved_margin` is `Q × W / L`.
   The full reserve must fit the investment and its notional must permit L.
   Reject an investment that cannot fund a lot per cell. Require
   `q × lower ≥ 11` USDC and, for a long, `q × S ≥ 11` too.
3. Each cell opens at E and closes at C. For a long these are the lower
   and upper lines, respectively. For a short the order is reversed.
   `net_per_grid` is `q × (s × (C − E) − E × maker − C × maker)` for each
   cell. Every result must be positive. The three arrays prefixed with
   `entry_taker`, `exit_taker` and `both_taker` substitute the taker rate on
   the indicated legs at the same reference prices. Use the taker rate on an
   initial IOC or a crossing limit, and the actual execution price when known.
4. The full position on the opening lines has notional `V = q × sum(E)`.
   Its `margin` is `V / L`. This differs from the conservative reserve.
   The isolated collateral estimate is `B = margin − V × maker`.
   For each tier set `r = 1 / (2 × tier maximum leverage)`. The first
   deduction d is zero. For each subsequent tier add its threshold times
   the increase in r. Solve `x = (V − s × (B + d)) / (Q × (1 − s × r))`
   for the tier containing `Q × x`. `liquidation_price` is x, or null if
   there is no positive price. Require `s × (S − x) > 0` before rounding.
   Check this at the stop itself. Equity `B + s × (Q × S − V)` must exceed
   maintenance there. Scale both by a common denominator to preserve exact
   ties even with repeating rates.
5. `stop_loss_usdc` is `s × (V − Q × S) + V × maker + Q × S × taker`.
   It estimates a full position closing at the stop price. A market stop
   can slip. `max_drawdown_percent` is `min(100, 100 × stop_loss_usdc / A + 5)`.
   A rise followed by a fall can fill every cell, even if only one was
   active at deployment. Use this full loss for the envelope. The envelope
   also takes the chosen market, investment, leverage and
   `max_open_orders = 2 × N + 2`.

For the four outputs involving division (`margin`, `reserved_margin`,
`liquidation_price` and `max_drawdown_percent`), round to 12 decimal places
with ties to even. Remove trailing zeros. Keep the other outputs exact.
The preview assumes a full position at the grid lines. Actual collateral
changes with fills, fees, funding and partial exits. A later order still
has to pass the engine's gate and the exchange's margin check.

## Replay and view

The start mark determines which cells need inventory. A mark on an interior
line belongs to the higher cell for a long and the lower cell for a short.
The endpoints belong to the adjacent cells.

| Direction | Below the mark | Containing the mark | Above the mark |
| --- | --- | --- | --- |
| Long | Buy at lower line | Buy at lower line | Buy now, sell at upper line |
| Short | Sell now, buy at lower line | Sell at upper line | Sell at upper line |

A long above the range or a short below it starts with all entries resting.
A long below the range or a short above it ends with a notice before setting
leverage. After leverage is confirmed, each cell places its own opening order
with a stop. Resting entries use GTC. An immediate entry uses IOC. For a buy,
floor the mark times (1 + slippage / 100) to a valid tick. For a sell, round
the mark times (1 − slippage / 100) up to a valid tick.

A partial IOC activates its attached stop for the original size. Each next
one-minute close can trigger one IOC for the missing size, priced from that
close. The existing stop covers the gap, so the top-up has no second stop.
An IOC rejected without a trade leaves no stop. Its replacement carries one.
After five unsuccessful top-ups the grid pauses and reports the cell and
missing size. A refusal such as insufficient margin pauses the grid at once.

Only fills count toward the cell size. Keeper can hear that an IOC has ended
before its last fill arrives. It activates the stop immediately and keeps the
original report across restarts. The grid receives every close and waits for
that report before topping up this cell. Keeper delivers it after all fills
are accounted for, including a comparison with the venue if the remainder is
uncertain. A full cell gets its exit on the last fill. A confirmed gap after
the fifth top-up pauses the grid immediately.

A full entry gets one reduce-only GTC exit at the opposite line. A full exit
books the round and requests cancellation of the stop. The next entry waits
for the canceled status, including automatic cancellation when flat.

The key is `cell-round-leg-attempt`. Cell indices start at zero, rounds and
attempts at one. Legs are `open`, `stop`, `close` and `cancel`. A stop keeps
the attempt of the order that supplied it. Keeper looks up lost answers.
If a resting leg or initial IOC never reached the venue, the grid can retry
the same order with a new key, up to three attempts in all. An initial IOC
keeps its original limit and a fresh attached stop. These retries do not
consume the five top-ups.

This example shows a two-cell long grid after one round at 100 → 110.

```json
{
  "grid_profit": "9.9475",
  "completed_rounds": 1,
  "cells": [
    {"state": "opening", "round": 2},
    {"state": "closing", "round": 1}
  ]
}
```

- `grid_profit` is the sum in USDC of completed sells minus completed buys
  and their signed fill fees. A fill fee already includes the builder fee.
  Funding and the value of open positions belong to account P&L.
- `completed_rounds` counts fully closed cells across all rounds.
- `cells` runs from lowest to highest. `round` identifies the current cycle.
  `idle` means no entry scheduled, `opening` means waiting for the full entry,
  `closing` means waiting for the full exit, and `canceling_stop` means the
  exit is complete but its stop has yet to be confirmed canceled.

## Protection

The grid places a position-level stop at the same price as the attached
stops. It follows the whole position, including a partial fill. A partial
resting entry leaves its own stop waiting for the parent. Pausing cancels
entries and their waiting children, keeping the position stop. When the
position goes flat the venue removes active stops. The next position gets
a fresh key.

A close outside the range gives one notice until a close back inside.
An actual stop trigger or fill asks Keeper to end and close the remainder.
Keeper cancels the other legs, checks the book and position and tries at
most one reduce-only IOC. A remaining position keeps the deployment paused.
A canceled stop gets one replacement per cell round or position cycle.
Canceling that replacement pauses the grid and gives a warning.
A replacement that never reached the venue is sent again, up to three
attempts in all. If it is refused or lost for good, the grid pauses.

A resting entry that would fill without enough margin is canceled by the
venue with the status `marginCanceled`. Unlike after any other cancellation,
its waiting stop stays on the book and no report mentions it. The grid
cancels that stop itself, pauses and says why. A position stop still covers
a part that filled before.

After a restart, a partial entry following a flat position can be left
without protection. If comparison confirms that the whole position is such
a remainder, the grid asks Keeper to close it and end. If other inventory
is present, the grid asks for a position stop and pauses instead. A pending
stop is not evidence of protection. A partial IOC with an active child
keeps its protection.

## Pause and recovery

A pause withdraws entries and their waiting stops. Exits and active stops
remain on the book. The grid still accounts for fills and completed rounds.
Releasing the kill switch leaves it paused. A signed resume waits for all
entry cancellations and their fills, then confirms leverage and assigns the
empty cells from the current mark. If a position changed outside the grid,
the user can end and take over the remaining protection or ask the phone
to close the position. The grid cannot resume after such a change. Nor can
it resume while an exit or a stop that it already replaced is missing. An
exit that never reached the venue is sent again during the pause. A position
stop that the venue removed is placed again on resume. So is a request to
cancel the stop of a finished round, if the venue refused it.

After a restart or a lost connection, Keeper catches up on reports and
compares the account and the book before opening anything. It looks up
unanswered writes and records a fresh mark for the grid. A correctly
placed GTC keeps its key. If an empty cell needs a different entry, Keeper
withdraws a pending local entry or cancels its resting parent. The grid
waits for terminal reports, the remaining fills and a new comparison
before assigning a replacement. A partially filled resting entry keeps
its remaining order. If the parent was canceled, the grid buys or sells
only the shortfall, keeping its position stop and placing a cell stop
when complete. An existing active child stays in place.

The same range rules apply at resume as at deployment. A loss-side mark
ends the grid with a notice and hands over the position and active stops.
A restart or a lost connection is no such decision by the user, so there a
loss-side mark ends nothing. The grid says once that the price is outside,
keeps what rests and what protects the position, and withdraws a top-up
that was still on its way. A cell without an entry gets one after a candle
closes off the loss side. A grid that was paused stays paused until the phone
resumes it. A refusal such as insufficient margin pauses the deployment
and reports the failed leg. A late candle from before the fresh mark
cannot trigger a top-up.

Hyperliquid references
[Tick and lot size](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/tick-and-lot-size) ·
[Margin tiers](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/margin-tiers) ·
[Liquidations](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/liquidations) ·
[Fees](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/fees) ·
[Builder codes](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/builder-codes) ·
[Stops](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/take-profit-and-stop-loss-orders-tp-sl).
