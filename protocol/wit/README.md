# Strategy interface

`strategy.wit` is the interface between Keeper's strategy host and a strategy
component. The WIT file says what the types are; this file says what they mean.

A strategy is a pure function: `(state, event) -> (new state, intents, control, view)`. It
returns what it wants done and learns the outcome from a later event.

The component imports nothing: no WASI, and no functions from the host either.
It therefore has no clock, randomness, network or files, and no way to reach a
key or Hyperliquid. Time comes from `event.time` only.

## Calls

| Call | When |
|---|---|
| `init(setup)` | Once on every new instance, before anything else |
| `evaluate(state, event)` | Once per event, in the order of the event log |

- **An instance is not a place to keep things.** The engine may use a new one for
  every event, or one for many. Keep what `init` was given if you like, since it
  never changes. Everything else goes into `state`.
- **`state` is opaque to the engine.** It is whatever the last successful
  `evaluate` returned, and empty for the first event of a deployment.
- **Nothing happens before it is on disk.** The engine stores the event, calls
  `evaluate`, stores the state, intents, control and view in one transaction, and only
  then carries the intents out. Replaying the log carries nothing out again.
- **`control`** is optional and concerns the deployment itself. It takes effect
  before the gate judges the intents of the same evaluation. Neither control
  nor a view needs an intent declaration.
  - `pause(reason)` pauses the deployment as a user request would. The reason
    is 1 to 256 UTF-8 bytes and goes into status. Opening orders are withdrawn.
    Reduce-only orders and stops stay. A paired phone must sign a resume.
  - `end(false)` asks the engine to end the deployment, keeping positions and
    stop losses. It cancels the other resting orders, including reduce-only
    limits. The strategy receives no further events and the engine ignores
    any writes in that output. Late reports still update the ledger.
  - `end(true)` asks the engine to close the positions too. This follows the
    same [settlement rules](../commands.md#ending-a-deployment) as a signed
    close. Each market gets at most one reduce-only IOC. If a position remains,
    the deployment stays paused and the user can ask for a new attempt.
    Only a successful settlement releases the markets.
- **`view`** is optional JSON for a device. Keeper keeps the latest valid
  text exactly as returned, including whitespace. Missing, malformed or
  larger than 16 KiB (16,384 UTF-8 bytes) leaves the previous view in place.
  A discarded view has no effect on the state, intents, gate or ledger.
  The usual sandbox limits still apply to the whole call.
- **Scripts.** A component that runs scripts gets the script in `setup.script`
  and installs it in `init`. A strategy package gets `none` and ignores it.

### When a call fails

All of these are a *failed evaluation*:

- `init` or `evaluate` returns an error;
- the component traps, runs out of fuel or exceeds its memory limit;
- the output breaks a rule of this interface: a malformed decimal, key or timer
  id; a price, leverage or ordinary size that is not positive; a `modify-order` that
  changes nothing; a timer that is not in the future; a kind of intent or a
  market that the [manifest](../manifest/README.md) does not declare.

The whole output is discarded: the state stays as it was and no intent is
carried out. The failure is written to the event log, and a replay takes it from
there instead of judging again.

An intent that is well formed but not allowed or not possible is no failed
evaluation. It is answered with [`intent-result`](#intent-result).

## Keys

`place-order`, `modify-order`, `cancel-order` and `set-leverage` each carry a
`key` chosen by the strategy. All four share one namespace per deployment.

- **A key is carried out at most once.** An intent whose key was already used in
  this deployment is ignored, even if its other fields differ. It gets no second
  `intent-result`.
- **Derive the key from what the write is for**, not from how often you tried.
  A purchase planned for a certain time can use that time: whatever happens
  around a crash, it is bought once.
- **To try again after a rejection, use a new key.**
- An order is known by the key of the `place-order` that created it, also after
  it was modified. The engine derives Hyperliquid's client order id from it.
- **The engine never sends a write twice.** If the answer to a request is lost,
  it looks up what became of it. Until that is known there is no `intent-result`,
  so do not take silence for a rejection and do not place a substitute.

## Events

`event.time` is when the engine recorded the event. Records that come from
Hyperliquid also have their own time.

Until it ends, the deployment's own affairs (`start`, `stop`, `intent-result`, `order-update`,
`fill`, `funding`) are always delivered, exactly once. If they happened while
Keeper was not running, they are delivered when it is back, before any new market
data. Market data and timers are different: what was missed is not made up for.

### `start`

The deployment begins (`deployed`) or continues after a pause (`resumed`).

- `markets` has the current limits and the mark price of every market of the
  deployment. `mark-price` may be absent in replays recorded before this field
  was added. The strategy has it before the first candle or quote.
- `positions` is what Hyperliquid reported at that moment. After `resumed` it
  replaces whatever the strategy had worked out, because the user may have traded
  in between.
- A restart of Keeper is not a `start`. The strategy does not notice it, apart
  from the market data and timers it missed.

### `stop`

The deployment is paused (`paused`) or over (`ended`).

- From here on the engine rejects everything that could increase risk. Cancelling
  and reduce-only orders still go through, including those returned for this event.
- During an ordinary pause the strategy still hears about its own orders and funding, but
  gets no market data and no timers.

### `candle-closed`

A candle of a `candle` channel in the manifest has closed.

- Sent once per candle, in order, and never revised.
- Candles that closed while Keeper was not running or the deployment was paused
  are not sent. Compare `open-time` with the previous one to find a gap.

### `quote`

New prices for a `quote` channel in the manifest.

- Sent at most once per `min_interval_ms`. In between, newer prices replace older
  ones; they do not queue up.
- A backtest from candles has no quotes.

### `intent-result`

The answer to one `place-order`, `modify-order`, `cancel-order` or
`set-leverage`. Exactly one per key, and before any `order-update` or `fill` of
the order it created.

| Outcome | Meaning |
|---|---|
| `accepted` | Hyperliquid carried it out |
| `rejected`, by `engine` | The engine refused it, for example because it exceeds what the user approved for the deployment, or the kill switch is on. Nothing was sent |
| `rejected`, by `venue` | Hyperliquid refused it |

A rejected intent changed nothing. In particular, a rejected `place-order` left no
order behind, and a rejected `modify-order` left the order as it was.

### `order-update`

The status of one of the strategy's own orders changed.

- Every accepted order ends with exactly one final status: `filled`, `canceled`
  or `rejected`.
- `canceled` covers every cause: the strategy, the user, Hyperliquid, and the
  unfilled rest of an `ioc` order. `detail` tells them apart with
  [Hyperliquid's name](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint#query-order-status-by-oid-or-cloid).
- `fill` and `order-update` are not ordered with respect to each other: `filled`
  may arrive before the last `fill`. Count sizes from `fill` only.

### `fill`

One of the strategy's own orders traded. One event per trade, so an order can
have many.

Trades the strategy did not ask for are not reported as fills: the user trading by
hand, or a liquidation. The engine compares positions with Hyperliquid and pauses
the deployment when they differ; `start(resumed)` then brings the position to go
on from.

### `funding`

A funding payment on a position of the deployment. Hyperliquid
[pays funding every hour](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/funding).

### `timer-fired`

A timer registered with `set-timer` is due. It is gone afterwards; set it again to
repeat it.

### `timer-missed`

A timer came due while Keeper was not running, the machine was asleep or the
deployment was paused. It is sent instead of `timer-fired`, once Keeper notices.

The moment has passed: do not do now what was planned for then. Usually the only
thing to do is to set the next timer, counting from `event.time`.

## Intents

The engine takes the intents of one output in the order of the list, but does not
wait for the result of one before sending the next. If one depends on another,
wait for its `intent-result`. Risk-reducing writes may overtake others.

### `place-order`

Places one order. Answered with `intent-result`.

- `limit` rests or trades at `price` or better. There is no market order: use
  `ioc` with the worst price you accept. An `ioc` order that matches nothing is
  rejected.
- `trigger` waits until the
  [mark price](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/take-profit-and-stop-loss-orders-tp-sl)
  reaches `trigger-price`. It rests at Hyperliquid, so it works while Keeper is
  offline.
- A limit order opening a position can carry an `attached-stop` with a positive
  trigger price and a separate key in the same namespace. The stop is
  reduce-only. Its updates and fills use its own key.
- A `position-level` trigger must be reduce-only with size zero. It closes the
  whole position as it stands at the time of the trigger.
- The parent and its stop share one intent result. A resting parent must fill
  completely before the stop can trigger. A partially filled IOC arms the
  stop for the full original size. Canceling a resting parent also cancels
  its waiting stop. Both orders count towards the deployment's limit.
- In replay a quote supplies the mark and the market stop's execution price.
  With only one-minute candles the low stands in for a sell stop's mark and
  execution price, the high for a buy stop's. Reaching the trigger is enough.
  Orders are checked oldest first. A stop placed or armed during that candle
  sees only the close. Candle prices are a proxy for the mark and cannot
  establish the sequence of trades inside the minute.
- `reduce-only` orders can only shrink a position. The engine lets them through
  when it blocks others.
- The engine does not round. A price or size that does not follow the
  [tick and lot size](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/tick-and-lot-size)
  is rejected. So is an order below Hyperliquid's
  [minimum value](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/error-responses).
- The engine adds the client order id, the expiry and the builder fee. A strategy
  neither sees nor chooses them.

### `modify-order`

Changes the size or prices of an order that is still `open`. Answered with
`intent-result`, and with an `order-update` if accepted.

- `size` is what is still to be filled. If a fill crosses paths with the change,
  the order can fill more in total than you had in mind.
- The changed order must still rest. A price that would match at once is rejected;
  cancel and place a new order instead.
- An order that has been filled, triggered or cancelled in the meantime is
  rejected.

### `cancel-order`

Cancels an order. Answered with `intent-result`, and with an `order-update` if
accepted.

- Allowed at any time, also while paused and with the kill switch on.
- Allowed before the `place-order` has been answered.
- Rejected if the order is already finished.

### `set-leverage`

Sets the leverage of a market, as a whole number. Answered with `intent-result`.

- Rejected above what the user approved for the deployment or what the market
  allows (`max-leverage`).
- The margin mode belongs to the deployment. A strategy cannot change it.

### `set-timer`

Asks for `timer-fired` at a time later than `event.time`. A timer with the same
`id` is replaced. Timers survive a restart. There is no `intent-result`.

### `cancel-timer`

Removes a timer. Does nothing if there is none with that `id`. There is no
`intent-result`.

### `log`

Writes a line to the deployment's log on this machine. There is no
`intent-result`.

### `notify`

Sends the user a notification. Best effort: the engine may drop or combine
notifications when there are too many. There is no `intent-result`, so never let
anything depend on it.

## Recovery after restart

A manifest with `recovery: true` requires the additional export in
[recovery.wit](recovery.wit). It uses the same strategy types and the same
sandbox. A component without the declaration must omit that export.

On restart, Keeper first brings the ledger up to date and compares it with
the account and the book. Unanswered requests must be looked up. A pending
order is still local and cannot count as protection. After comparison, Keeper
records a recovery input in the log. It calls `init` and then `reconcile` on
a fresh instance. A replay uses that input again, including the recorded marks
and the keys of active reduce-only stops. A child waiting for its parent, a
trigger already fired and an unsent order are excluded.

Recovery is neither a new deployment nor a signed resume. A paused strategy
stays paused. The same checks on state, intents, control and view apply to
`reconcile` as to `evaluate`. An ordinary replay file cannot supply this input.

## Changing the interface

A component only fits a host that has the same types. A new field or a new case is
therefore a breaking change and needs a new package version, unlike in protobuf.
Version `0.2.0` adds the start mark, the two forms of protection, control
and the view. Rebuild components against this version before installing them.
