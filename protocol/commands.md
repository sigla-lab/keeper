# Commands

How a paired device tells Keeper what to do, what the phone shows before it signs,
and how Keeper decides. The messages are in
[`proto/sigla/keeper/command/v1/command.proto`](proto/sigla/keeper/command/v1/command.proto),
examples in [`vectors/command.json`](vectors/command.json).

## The commands

| Command | Effect | Signed | Who may send it |
|---|---|---|---|
| `StartDeployment` | Starts a strategy with real orders, inside an envelope | yes | the phone |
| `ResumeDeployment` | Ends one pause of a deployment | yes | the phone |
| `ReleaseKillSwitch` | Ends one engagement of the kill switch. The deployments stay paused | yes | the phone |
| `EndDeployment` | Ends the deployment, keeping positions and stop losses | no | any pinned device, Keeper's own command line |
| `CloseDeployment` | Ends the deployment and closes its positions | yes | the phone |
| `PauseDeployment` | Cancels the deployment's unfilled opening orders and opens nothing more. Positions and the orders that protect them stay | no | any pinned device, Keeper's own command line |
| `EngageKillSwitch` | Pauses every deployment, and lets nothing start or resume until it is released. Positions and the orders that protect them stay | no | any pinned device, Keeper's own command line |

- **What loosens is signed, what tightens is not.** Every signature costs a
  biometric check, and stopping must never wait for one. Someone who can only
  tighten can stop trading but not cause a trade.
- **A command travels inside the encrypted channel**, one per stream: one
  `CommandRequest`, one `CommandResponse`. The stream is opened with the metadata
  `sigla.keeper.command.v1`. The command line on Keeper's own machine sends the same
  messages through a socket that only the user who runs Keeper can open. Nothing
  received in any other way is a command in the sense of this file.
- **The command line cannot sign.** Any program of the same user can run it, so once a
  phone is paired it can read the status, tighten, and [reset](pairing.md#reset), and
  nothing else. Before that, it may also start a deployment, which is not a command.
- **Releasing the kill switch lets nothing trade.** Engaging it pauses every deployment
  that has not ended, with the reason `PAUSE_REASON_KILL_SWITCH`. After the release, the
  user resumes them one by one, each with a signature of its own. This also holds if
  Keeper was not running when the switch was engaged, or was restarted since.
- **The kill switch hides no other reason.** A deployment that was paused already gets one
  more reason and a new `pause_id`, and keeps the ones it had. If its positions were
  changed, resuming it still takes `accept_changed_positions`; if it reached its drawdown
  limit, it still cannot be resumed.
- **A paused strategy gets no market data**, and timers that go off are reported to it as
  missed. So while the switch is engaged, the orders that protect a position stay, but the
  strategy places no new ones.
- **Pause and kill switch cancel what would open something.** That is every unfilled order of Keeper's
  own that is not reduce-only. Orders the user has placed by hand are not touched. An
  order that was on its way at that moment is cancelled as soon as Hyperliquid has it,
  but one that fills at once has filled. Cancelling takes Hyperliquid's answer, so the
  command is accepted before that is done; the status shows what is still open.

## Ending a deployment

Both commands stop the strategy permanently. Keeper withdraws the deployment's
opening orders and reduce-only limits. It leaves protective stop losses in place.
Only its own orders are affected. A request on its way may still fill. A
cancellation answer alone is no proof that nothing filled.

- **End** keeps the resulting positions. The user takes over the positions and
  the stop losses. An offline `keeperd end` records the request. Cancellation
  and confirmation wait for the daemon to run again.
  If the user traded by hand, Keeper can still finish End once it confirms
  the remaining orders. The ledger records the deployment's own fills.
- **Close** also asks Keeper to close the resulting positions. It may be signed
  while the kill switch is engaged, naming that engagement. The switch stays
  engaged. Keeper waits for outstanding writes, terminal order updates, fills
  and a fresh account and open-order read before it sizes an opposite-side
  reduce-only IOC in each market with a position. The price limit is within 5%
  of the latest price Keeper knows, rounded down to a valid tick. If the position
  goes to zero, Hyperliquid cancels its stops. Keeper checks the account again.
  If the position is already flat, Keeper waits for the stops to clear and ends
  without a trade. If a nonzero position still differs from the ledger after
  reconciliation, Keeper reports `position-mismatch` without sizing an IOC
  from the old position.
  A fresh signed Close after that failure authorizes one attempt against the
  actual positions. Keeper requires two matching account reads after all
  outstanding writes and fills settle. A restart requires both reads again.
  The ledger keeps its original history.
- **One attempt per command.** Keeper records each close order before sending
  it. After a restart it looks up an uncertain write. A partial or refused close
  leaves the deployment paused, with protection for the remaining position.
  A new signed command with a new id is needed to try again. The user may also
  end it and keep the rest.
- **The receipt** in `CommandAccepted.end` says which attempt is in force.
  While `remaining` is absent, the request is pending. The phone shows that
  Keeper is waiting and follows `DeploymentStatus.end`. Once `remaining` is
  present, it lists the deployment's orders at settlement, including an empty
  list if none remain. Show the market, side, size, stop and limit prices where
  applicable, and the client order id. A position-level stop covers the position
  at trigger time. A nonempty `error` such as `position-remains` means the close
  failed. Show the remaining position from the ledger, the orders and the error.
  For `position-mismatch`, show the ledger position as unconfirmed and direct
  the user to check Hyperliquid.
  An accepted command alone is insufficient to report success.
- **Repeats** return the latest receipt of the original attempt in
  `earlier_result.end`. Once settled it stays as it was then, even if the user
  tries again or a stop fills later. A strategy that ends itself uses the same
  settlement rules, with an empty command id.
- **An ended deployment** cannot be resumed. Its markets are available for a new
  deployment, subject to the usual account checks. A retained position or stop
  can still prevent a start.

## What the phone shows

The biometric prompt of the operating system does not say what is being signed. So
the phone's **native code** decodes the payload, shows it on a screen of its own, and
signs only after the user has confirmed there. JavaScript may propose a payload; it
can neither sign nor change what is shown.

Native code signs exactly the bytes it decoded. It refuses to sign when

- it does not know the payload's type or `protocol_version`;
- the payload has a field it does not know, at any depth. Libraries that keep unknown
  fields can report them. With one that drops them, encode the decoded message again:
  the bytes must be the same;
- a required field is missing or has a value the `.proto` file does not allow;
- `keeper_identity_public_key` is not a Keeper this phone has pinned;
- by its own clock, `issued_at_ms` is in the future or `expires_at_ms` has passed;
- the parameters break a rule under [Parameters](#parameters), or their hash is not
  `envelope.params_sha256`.

Text from a payload is shown on one line, with every character outside printable
ASCII escaped. Decimal strings are shown digit for digit, never rounded.

### In every signed command

| Show | From |
|---|---|
| What the command does, in a fixed sentence of the app | the payload's type |
| Which account it is for | the phone's own pin of `keeper_identity_public_key`: master address |
| Mainnet or testnet, impossible to overlook | the same pin |

Not shown, because a person cannot judge them: `command_id`, `deployment_id`,
`issued_at_ms`, `expires_at_ms`, `engagement_id`, `pause_id`.

### `StartDeployment`

Sentence: this strategy will trade with real money, without asking again, within the
limits below.

| Show | From |
|---|---|
| Strategy and version | `envelope.strategy`: `publisher`, `id`, `version` |
| Both hashes, at least on request | `envelope.strategy`: `component_sha256`, `manifest_sha256` |
| Markets, every one of them | `envelope.markets` |
| Funds it may use, in USDC | `envelope.allocated_usdc` |
| Highest leverage | `envelope.max_leverage` |
| Largest total position, in USDC | `allocated_usdc` × `max_leverage`, calculated by native code |
| Most open orders at a time | `envelope.max_open_orders` |
| Loss limit, in percent below the highest equity | `envelope.max_drawdown_percent` |
| Every parameter, name and value | `params` |

- The strategy's name is only what the payload claims. Keeper makes it true; see
  [Strategy names](#strategy-names).
- A parameter is shown under its `name`. Its title and unit may be added next to it, if
  native code has the manifest and its hash is `manifest_sha256`.

### `ResumeDeployment`

Sentence: this deployment will trade again. If `accept_changed_positions` is set, also:
its positions were changed from outside, and it goes on from the ones Hyperliquid reports
now.

Show the envelope as for `StartDeployment`. Keeper refuses the command unless it is
exactly the envelope the deployment was started with, so what is shown is what
applies. The parameters are not in the payload. Say that they are unchanged, which
`envelope.params_sha256` guarantees.

### `ReleaseKillSwitch`

Sentence: the kill switch is taken back. Every deployment stays paused until it is
resumed. There is nothing else to show.

### `CloseDeployment`

Sentence: stop this deployment and place real orders to close its positions.
Show the strategy and every market from the envelope as for a resume. Say that
orders may fill before cancellation, that the closing orders may fill only in
part, and that stop losses stay for any position that remains.

### `EndDeployment`, `PauseDeployment` and `EngageKillSwitch`

Not signed, so no native screen is needed and the app may send them with one tap. If
it asks first, it shows

- for an end: the strategy and markets from the status, that the strategy ends
  for good, and that the positions and stop losses stay;
- for a pause: the strategy and markets of the deployment, from the status, and that
  positions stay open;
- for the kill switch: that it pauses every deployment, that opening orders are
  cancelled and positions stay open, and that only a phone can take it back and then has
  to resume each deployment.

## Parameters

`params` is text, and two programs that read it must not see different values. It is
valid only if

- it is one JSON object, at most 8192 bytes of UTF-8;
- no member name appears twice, compared after resolving escapes;
- every value is a string, an integer or a boolean, as its type in the
  [manifest](manifest/README.md) says. There are no nested objects, no `null`, and no
  numbers with a fraction or an exponent. Integers are between -9007199254740991 and
  9007199254740991;
- no string has an unpaired surrogate.

The hash is over the text as it is. Keeper stores the text and hands it to the strategy
unchanged.

## Strategy names

A manifest can claim any publisher. Keeper therefore installs, lists and starts a package
only if its publisher is proven: the package came inside the Keeper program itself, or it
carries a valid signature by that publisher's key. Otherwise any program on the machine
could offer its own strategy under a familiar name, and the phone would show that name.

## How Keeper decides

In this order, stopping at the first failure:

| # | Check | Rejection |
|---|---|---|
| 1 | `CommandRequest` parses, its `protocol_version` is known, one command is set | `MALFORMED`, `UNSUPPORTED_VERSION` |
| 2 | Signed commands: the signature over the received payload bytes is by the command key pinned **together with this channel's device**, under the context that belongs to the field the command came in | `INVALID_SIGNATURE` |
| 3 | The payload parses, its version is known, all required fields are there and allowed | `UNSUPPORTED_VERSION`, `MALFORMED` |
| 4 | Signed commands: `keeper_identity_public_key` is its own | `WRONG_KEEPER` |
| 5 | `command_id` is new | `DUPLICATE_COMMAND_ID` |
| 6 | Signed commands: the time is right, see below | `EXPIRED` |
| 7 | What the command itself needs | the other reasons |

Step 7, again in order:

| Command | Check | Rejection |
|---|---|---|
| Start, resume | The kill switch is not engaged | `KILL_SWITCH_ENGAGED` |
| | `engagement_id` is the current one, or both are empty | `SUPERSEDED` |
| Start | The deployment id was never paused before its start | `SUPERSEDED` |
| | The deployment id is free | `DEPLOYMENT_EXISTS` |
| | A package with exactly this `StrategyVersion` is installed | `STRATEGY_MISMATCH` |
| | The parameters have the hash, fit the manifest and lead to exactly the envelope's markets | `PARAMS_MISMATCH` |
| | No other deployment, position or order is in these markets | `MARKET_IN_USE` |
| | The account can trade | `NOT_READY` |
| Resume | The deployment exists | `UNKNOWN_DEPLOYMENT` |
| | It is paused and has no request to end | `WRONG_STATE` |
| | `pause_id` is the current one | `SUPERSEDED` |
| | The envelope is the deployment's own | `ENVELOPE_MISMATCH` |
| | It never reached its drawdown limit | `DRAWDOWN_LIMIT` |
| | The positions are as the ledger says, or the command accepts the change | `POSITION_MISMATCH` |
| | The account can trade | `NOT_READY` |
| Release | The kill switch is engaged | `WRONG_STATE` |
| | `engagement_id` is the current one | `SUPERSEDED` |
| Pause | The deployment has not ended | `WRONG_STATE` |
| Close | `engagement_id` is the current one, or both are empty | `SUPERSEDED` |
| End, close | The deployment exists | `UNKNOWN_DEPLOYMENT` |
| Close | The envelope is the deployment's own | `ENVELOPE_MISMATCH` |
| End, close | The deployment has neither ended nor an attempt in progress | `WRONG_STATE` |

A device without a command key, such as a browser, always fails check 2.

- **The effect, the command id and the answer are stored in one transaction**, before
  the answer is sent.
- Some checks wait for Hyperliquid, and other commands may arrive meanwhile. Everything
  that depends on Keeper's own state, check 5 included, is therefore checked again
  inside that transaction. So is that the phone is still pinned; if not, the answer is
  `INVALID_SIGNATURE`.
- **A command waits at most 30 seconds.** If Keeper could not decide by then, or
  Hyperliquid did not answer, the answer is `TEMPORARY_FAILURE` and the command is over
  until the phone sends the same bytes again. Signed commands are decided one after the
  other, in the order they arrive.
- **Tightening never waits for Hyperliquid.** Pause and kill switch take effect in memory first and are
  stored afterwards, ahead of everything else. They do not wait for a start or resume
  that is still being checked. If storing fails, they stay in effect, and the answer has
  `durable` false.
- **End** records the request with the command id before acknowledging it.
  A failed write gives `TEMPORARY_FAILURE`. Only a pause can bar an unknown id.
- **A pause may overtake its start**, since each command has its own stream. A pause
  for an unknown deployment is accepted and blocks that id for good.

### Repeats

Phones lose connections, so the same request may arrive twice.

- Keeper remembers the id of every command that got as far as check 5, with its answer,
  until it is reset. `TEMPORARY_FAILURE` and a command that could not be stored leave no
  trace.
- An id it knows is answered with `DUPLICATE_COMMAND_ID` and the earlier result, even
  if the rest of the command differs. Nothing is carried out.
- So after a lost answer the phone sends the **same bytes** again, without a new
  biometric check. `DUPLICATE_COMMAND_ID` with `earlier_result.accepted` means that it
  worked the first time. It says nothing about now: someone may have undone it since.
- A new tap by the user is a new command with a new id, never a repeat.
- Never use the signature to recognize a repeat: anyone can turn a valid ECDSA
  signature into a second valid one.

A rejected command is over as well. A start that was refused because the market was
taken must not succeed a minute later, when the user has moved on.

### Time

A signed command is valid from `issued_at_ms` to `expires_at_ms`, at most five minutes.
Keeper allows five minutes of clock difference on both sides. These are points in time
and not a duration, because the danger is a command that somebody holds back.

The clock is not the only protection. **What was signed before a stop cannot undo it**,
however soon it arrives:

- Every signed command names the last engagement of the kill switch the phone knows of.
  Engaging the switch voids them all.
- A resume also names the pause it ends.

Keeper picks these ids at random, so nobody can have a command signed for a stop that is
still to come. The phone takes them from the status. If they are out of date, the answer is
`SUPERSEDED`, and the user looks at the new state and signs again.

An older copy of Keeper's database does not know the ids used since. After restoring one,
Keeper refuses signed commands issued before the restore, with `EXPIRED`.

## Why it is bound this way

| Attempt | What stops it |
|---|---|
| Compromised JavaScript shows one thing and has another signed | Native code decodes, shows and signs the same bytes |
| A signature for one kind of command is presented as another | Each kind has its own context |
| A command for one Keeper is sent to another, or to the same one after a reset | `keeper_identity_public_key`; a reset creates a new identity |
| Another pinned device sends a phone's signed command | Check 2 expects the command key pinned with that device |
| A command is recorded and sent again | `command_id` |
| A command is held back and sent later | `expires_at_ms`, `pause_id`, `engagement_id` |
| The start of a different program under a familiar name | Keeper only starts packages with a proven publisher, and only if every field of `StrategyVersion` fits |

Not stopped: a compromised phone operating system, a user who confirms without reading,
and someone who can replace Keeper's program or, unnoticed, its database.
