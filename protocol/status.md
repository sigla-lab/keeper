# Status

How a device learns what Keeper is doing, and keeps up after a lost connection. The
messages are in
[`proto/sigla/keeper/status/v1/status.proto`](proto/sigla/keeper/status/v1/status.proto),
examples in [`vectors/status.json`](vectors/status.json), and whole exchanges in
[`vectors/status-subscription.json`](vectors/status-subscription.json).

## Subscribing

Only pinned devices may subscribe. The device opens a stream with the metadata
`sigla.keeper.status.v1`, sends one `StatusSubscribeRequest`, and receives
`StatusUpdate`s for as long as the stream is open.

1. If the request has a cursor, and Keeper is still in that generation and has every
   delta after that sequence, it sends those deltas. There may be none.
2. Otherwise it sends one snapshot.
3. Then it sends `live`, once.
4. From then on it sends each change as a delta.

If a device reads so slowly that Keeper no longer has the next delta, Keeper goes back to
step 2: the device gets another snapshot and another `live`.

A cursor that Keeper cannot make sense of, such as one from the future, is no error. It
gets a snapshot.

## Applying updates

The device keeps the status together with its cursor and stores both in one step.

| Update | The device |
|---|---|
| `snapshot` | replaces everything and takes the cursor |
| `delta` | applies it if the cursor has the same generation and exactly the next sequence. Otherwise it changes nothing and subscribes again without a cursor |
| `live` | checks that the cursor is its own; if not, as above |
| `refused` | shows that an update is needed, or reports a bug |

- **Before `live`, and whenever the channel is gone, the status is old.** A device may
  show it, marked as not live, with the time from `taken_at_ms` or `changed_at_ms`.
- A cursor belongs to one Keeper identity. After a reset the phone has a new Keeper and
  starts without a cursor.
- An app that was updated to newer protocol definitions drops its cursor. The old version
  may have skipped something the new one understands.
- An update with an enum value or a change the device does not know is not an error.
  Show such a state as unknown, never as the nearest known one, and take the cursor.
  A pause with a reason the device does not know is still a pause: it shows the
  deployment as paused, names the reasons it knows, and says that there is another one
  which a newer version of the app can name. `PAUSE_REASON_KILL_SWITCH` is such a reason
  for apps from before it was added. The pause can be resumed as usual, since Keeper
  decides whether that is allowed.

## Generations

Within a generation, one sequence number always means the same status. **Keeper picks a
new random generation every time it starts.** It could not promise this otherwise: its
database may have been replaced by an older copy, and an updated Keeper may report more
than the old one did. The history therefore need not be stored, and a restart costs each
device one snapshot.

How many deltas Keeper keeps is its own choice, since a snapshot always works.

## What it contains

| Part | Contents |
|---|---|
| `KillSwitchStatus` | Whether the kill switch is engaged, and the id that a release must name |
| `DeploymentStatus` | Envelope, parameters, state, and the id that a resume must name |
| `LedgerSummary` | Positions, orders, writes, fills and money, from Keeper's records |
| `StrategyPackage` | What can be started: publisher, id, version, hashes, and the manifest with the parameter schema |

A deployment carries the strategy's latest valid JSON view as text, exactly as
returned. It is for display only. Treat the view and the strategy's pause reason
as untrusted text. A device that does not understand the view can still show the
ledger. See [the strategy interface](wit/README.md) for the limits.

When `PAUSE_REASON_STRATEGY_REQUESTED` is present, `strategy_pause_reason` explains
the request. The ordinary rules for resuming still apply. If the deployment is
paused for `POSITION_MISMATCH` and `resume_after_position_change` is false, do
not offer to resume it. A missing declaration means true for older packages.

- **Hyperliquid is right about positions and orders, not Keeper.** The summary says what
  Keeper believes. If the two differ, the deployment is paused with `POSITION_MISMATCH`.
- Nothing depends on the current price, so there is no equity and no unrealized profit. A
  device works them out from the positions and a price of its own.
- Status is not signed. It is only as trustworthy as the channel it came through, so a
  device must not pass it on as proof.
- What a user is about to sign is never taken from the status but from the command itself;
  see [`commands.md`](commands.md#what-the-phone-shows).

## End requests

`DeploymentStatus.end` is the latest receipt described in [Commands](commands.md#ending-a-deployment).
While settlement is pending or the close failed, the deployment is paused.
After success it is ended. The receipt describes the orders at settlement.
A later report about a retained stop can still change the ledger summary.
