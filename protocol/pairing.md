# Pairing the first phone

This is the specification of how a phone and a Keeper that have never met come
to trust each other. The messages are in
[`proto/sigla/keeper/pairing/v1/pairing.proto`](proto/sigla/keeper/pairing/v1/pairing.proto),
examples of every byte string below in [`vectors/pairing.json`](vectors/pairing.json).

It covers the first phone only. A second phone, a browser or a desktop app is
let in by a phone that is already pinned, which is a different exchange and not
specified here.

## The problem

After pairing, two pins hold the system together:

| Who | Pins | Used for |
|---|---|---|
| Phone | Keeper's **identity key** (Ed25519) | Checking Keeper's channel certificate, agent address and receipts |
| Keeper | the phone's **device channel key** (P-256) | Letting the phone into the encrypted channel |
| Keeper | the phone's **command key** (P-256, biometrics for every signature) | Accepting commands that loosen a limit or start trading |

Phone and Keeper only reach each other through a relay that neither trusts. The
channel admits only pinned devices, and before pairing there are none. So the
first phone needs another way to show that it belongs to the person at the
machine, and that way must not pass through the relay. It is the pairing code:
Keeper's screen shows it, the phone's camera reads it.

## In short

1. The code carries Keeper's identity key and a fresh 32-byte secret.
2. The identity key lets the phone open an encrypted channel that ends at this
   Keeper and nowhere else.
3. While a code is on screen, Keeper lets an unknown device open a channel, but
   only to send one pairing request.
4. The request names the phone's two public keys and carries an HMAC over them,
   made with the secret. Only someone who saw the screen can make it.
5. Once Keeper has accepted the request for this code, both sides show the same
   six digits. The user compares them and confirms in the terminal.
6. Keeper pins the phone and signs a receipt. The phone checks the receipt and
   pins Keeper.

## Values

`HMAC(context, message)` is HMAC-SHA256 with the 32-byte invite secret as the key,
over `context ‖ 0x00 ‖ message`. Signatures use the same shape; see
[Signatures](README.md#signatures).

| Value | Definition |
|---|---|
| keeper id | identity public key, 64 lowercase hexadecimal digits |
| channel target id | `sigla-keeper/` followed by the keeper id. This is the "environment id" of the channel library, so it is part of the Noise prologue |
| invite | serialized `PairingInvite`, 77 bytes in version 1 |
| code text | `SIGLA-KEEPER-PAIR.` followed by the invite in base32 (RFC 4648, upper case, no padding). All characters are in the QR alphanumeric set |
| invite id | first 16 bytes of `HMAC("sigla-keeper/v1/pairing-invite-id", "")` |
| claims | serialized `PairingClaims`, exactly as the phone produced them |
| invite proof | `HMAC("sigla-keeper/v1/pairing-proof", claims)` |
| command key signature | ECDSA P-256 with SHA-256, context `sigla-keeper/v1/pairing-claims`, over the claims |
| verification code | first 8 bytes of `HMAC("sigla-keeper/v1/pairing-code", claims)` as a big-endian integer, modulo 1,000,000, written with six digits |
| receipt | serialized `PairingReceipt`; contains SHA-256 of the claims |

## The exchange

`K` is Keeper, `P` the phone, `R` the relay.

### 0. Before the scan

- **P** makes sure biometrics are enrolled and creates both keys if they do not
  exist. Without enrolled biometrics it cannot hold a command key, so it stops
  here and says so.
- **K** refuses to start pairing if it was ever paired, even if the phone has been
  removed since. The local command line is trusted only until then. Afterwards the
  way back is a reset, which destroys the agent key, **the identity key**, the
  channel key and all pins.

### 1. K opens an invite

1. K creates a 32-byte random secret. It is held in memory only, is never logged,
   and a restart cancels it. At most one invite exists; opening another replaces
   it.
2. It can be claimed (step 6) for five minutes and then ends. Once claimed, it
   ends ten minutes after it was opened at the latest. Both times are on K's
   monotonic clock.
3. K connects to R (ticket signed by the identity key, link generation 0), sends
   its channel key certificate in `KeeperHello`, and sends `OpenPairing` for ten
   minutes, again after every reconnect. It sends `ClosePairing` as soon as the
   invite has ended and the last answer is out: the relay forwards nothing to an
   unlinked phone after that.
4. K ends the invite when the command line that shows it goes away: nobody could
   confirm any more.
5. K shows the QR code. If it cannot be scanned, the code text can be copied to
   the phone by hand or clipboard.

### 2. P scans

1. P accepts the code only from its own scanner or a paste into the pairing
   screen, never from a link. The prefix has no colon so that it is not a URL.
2. P checks `protocol_version` and the lengths. It does not refuse a code because
   of `expires_at_ms`: P's clock may be wrong.
3. P now knows K's identity key. It does **not** pin it yet: at this moment K may
   already have been claimed by someone else.
4. The invite names no relay host. P uses the relay it was built for. A code that
   could choose the host would make P send its account session to a stranger.

### 3. P opens the channel

1. P connects to R for this keeper id and receives `KeeperStatus` with the channel
   key certificate.
2. P checks the certificate: signature by the **scanned** identity key, known
   version, not expired, lifetime at most seven days. It allows five minutes of
   clock difference. If anything fails, P stops.
3. P runs the initiator side of `Noise_NK_P256_AESGCM_SHA256` with the channel key
   from the certificate. What gets hashed and signed is defined by the channel
   library:
   - the prologue contains the channel version and the channel target id;
   - the pre-message is K's static channel key;
   - the first message contains, encrypted, the device channel public key and its
     ECDSA signature over the handshake hash.
4. P uses the channel library's certified-key form: the first message is prefixed
   with `0x02` and the channel key P chose. If K answers with a replacement
   certificate, P checks it as in point 2 and tries once more on a new
   connection.
5. P sends no early data. The first message can be replayed, and pairing must not
   start from something that can be.

### 4. K admits a stranger, briefly

K's admission callback answers for a device channel key:

| Situation | Answer |
|---|---|
| The key is pinned | `Trusted` |
| Not pinned, and an invite exists, claimed or not | `Untrusted` |
| Otherwise | `Reject`: the handshake fails |

An `Untrusted` session has no access to anything. K puts nothing into its
handshake reply for one. It waits until the session is authenticated, meaning P
proved it received K's reply, so a replayed first message ends here. K then
accepts one stream, opened with the metadata `sigla.keeper.pairing.v1`, with one
message of at most 1,024 bytes within ten seconds, and closes the channel on
anything else. It keeps at most four such sessions and drops the oldest for a new
one, but never the one whose claims hold the invite.

### 5. P sends `PairingRequest`

P builds the claims: invite id, K's identity key from the code, its device channel
and command public keys, the Hyperliquid master address and network, and a label.
It adds the invite proof and the command key signature, for which the user passes
one biometric check.

The invite, the claims and the pin belong in native code. If JavaScript could
choose the identity key or the command key, compromised JavaScript could replace
them.

Before sending, P stores a *pending record*: the request, the identity key and the
verification code, but not the secret. It sends the request on a stream with the
metadata `sigla.keeper.pairing.v1`. It does **not** show the verification code
yet; step 7 says when, and [Threats](#threats) why.

### 6. K checks the request

In this order, stopping at the first failure:

| # | Check | Rejection |
|---|---|---|
| 1 | `PairingRequest.protocol_version` is known | `UNSUPPORTED_VERSION` |
| 2 | The invite proof matches the received claims bytes, compared in constant time | `INVALID_PROOF` |
| 3 | The claims' version is known; they parse and all lengths are right | `UNSUPPORTED_VERSION`, `INVALID_CLAIMS` |
| 4 | Invite id and K's identity key are this invite's | `INVALID_CLAIMS` |
| 5 | `device_channel_public_key` equals the key the channel authenticated | `INVALID_CLAIMS` |
| 6 | The command key signature is valid over the received claims bytes | `INVALID_CLAIMS` |
| 7 | The network and the account are the ones K was set up for | `NETWORK_MISMATCH`, `ACCOUNT_MISMATCH` |
| 8 | The invite is not claimed by other claims bytes | `INVITE_USED` |
| 9 | The invite is claimed by exactly these claims bytes, or its five minutes are not over | `INVITE_EXPIRED` |

Nothing is parsed before check 2 except the outer `PairingRequest`. A failed proof
does not use up the invite: a stranger could otherwise cancel every attempt.

A device that was pinned after its channel had opened is treated as pinned; see
[If the answer gets lost](#if-the-answer-gets-lost). It must not get a rejection,
because it would then forget a Keeper that has pinned it.

The first request to pass all checks **claims** the invite. From now on no other
claims are accepted for it, whatever happens next. The same request may arrive
again, because phones change networks: K then continues on the new channel, closes
the old one, and does not start the confirmation over.

### 7. The user confirms

1. K sends `PairingPending` and prints the label, and on a line of its own the
   verification code:

   ```text
   A phone wants to pair. It calls itself: iPhone
   482 913
   Does the phone show the same number? [y/N]
   ```

2. **P shows its verification code only when `PairingPending` arrives.** From then
   on its claims hold the invite. A phone that gets any other answer shows an
   error and no number.
3. The user compares and answers. "No", or two minutes without an answer, sends
   `DECLINED` and ends the invite. The next attempt needs a new code.
4. K remembers a "yes" until the invite ends. If P is not connected at that
   moment, K goes on when the same request arrives again.

### 8. K pins P

1. K sends `EstablishLink` for P's current carrier. The link gives no trust, so it
   comes first: if the relay refuses, or does not answer within ten seconds,
   nothing has been pinned. K answers `TEMPORARY_FAILURE` and tries again when the
   same request comes back.
2. K writes in one transaction: the device channel key, the command key, the
   master address and network, SHA-256 of the claims, the receipt, the link
   generation, and the paired state. **This is the moment K pins P.** The
   secret is erased, at the latest seconds later with the last `Untrusted` session.
   While K writes, nobody can say whether P is pinned, so K rejects nothing.
3. K sends `ClosePairing` to R, and to P `PairingAccepted` with the signed receipt
   and a signed attestation of its agent address.

### 9. P pins K

P checks, in native code, that

- the receipt is signed by the identity key it scanned;
- `claims_sha256` is the hash of the claims it sent;
- the attestation is signed by the same key and names P's own master address and
  network.

**Then P pins the identity key.** Both sides close the channel, and P reconnects as
a pinned device.

Approving the agent on Hyperliquid is a separate step with its own confirmation.
Until the user does that, K cannot trade for the account. The attestation is valid
for minutes only, so P keeps the stored request until the approval is done and
sends it again to get a fresh one.

### If the answer gets lost

K may have pinned P while P never saw the receipt. P reconnects using the pending
identity key and is `Trusted` now. It sends the stored request again, on a stream
with the same metadata; P need not know which of the two it is. K compares the
hash of the claims with the one it stored and answers with the same receipt and a
fresh attestation. The secret is not needed. Any other `PairingRequest` from a
pinned device is answered with `ALREADY_PAIRED`.

P gives up its pending record only when K itself, inside the channel, rejects the
request with a reason other than `TEMPORARY_FAILURE`, or when the user cancels. A
message from the relay, a failed handshake or a lost connection is never a reason:
the relay could make K and P disagree that way.

If P loses the pending record after K pinned it, K has to be reset.

### If the link is revoked later

Pins and link are independent. When the relay ends the link, K's stored generation
is refused. K then connects with generation 0, sends `OpenPairing` without an
invite, so that unknown devices are rejected, repeats it before it runs out, and
sends `EstablishLink` for the first pinned phone that connects.

## Reset

A reset is the way back when the phone is lost, and it takes no permission but that of
the user who runs Keeper. It makes K another Keeper. K first shows the user which
positions and orders it has, and that it will not look after them any more. Once the user
has agreed, in this order:

1. K writes down that a reset has begun. From then on it does not connect, trade, pair
   or make keys until the reset is finished.
2. K opens nothing any more and cancels its own unfilled orders that would open
   something. Nobody can do that for the user once the agent key is gone. K waits at most
   30 seconds, goes on whatever came of it, and tells the user what is left at
   Hyperliquid: positions, orders that only reduce them, orders it could not cancel, and
   orders of which it does not know. It does not touch orders placed by hand. If the reset
   was interrupted, K does this again as long as it has the key. The kill switch is not
   part of this: it stays engaged if somebody had engaged it, and only then.
3. K sends `RevokeLink` with its stored generation and waits for `LinkRevoked`, which
   the relay sends only after storing that the generation is over. A ticket refused with
   `LINK_REVOKED` means the same. If the relay cannot be reached within 20 seconds, K
   goes on without it: whoever controls the relay must not be able to prevent a reset,
   and nobody can use the link without the identity key.
4. K destroys the agent key and the identity key. The channel key is in memory only and
   is gone already.
5. In one transaction, K forgets the pinned devices, the paired state, the link
   generation, the ids of commands, every deployment envelope, and that a reset has
   begun. The account, the ledger and the kill switch stay.

**K counts as paired until no key is left.** Otherwise somebody could interrupt a reset
and use the old agent key with the trust that a new Keeper has in its command line. A
reset that is interrupted goes on with the step it was in when it is run again.

Without an envelope nothing trades for a deployment. Afterwards K makes new keys, and
the user pairs, approves the new agent and starts deployments again.

## The four cases

**First pairing.** Steps 0 to 9.

**The relay swaps a public key.** Every key is bound to something the relay does
not have:

| The relay replaces | What stops it |
|---|---|
| K's identity key | It is read from the screen. The relay never delivers it |
| K's channel key or certificate | The certificate must be signed by the scanned identity key (step 3.2) |
| K's end of the channel, answering itself | It lacks K's static channel key, so it cannot decrypt P's first message or produce a reply P accepts |
| P's device channel key, by opening its own channel | It is let in as `Untrusted`, but cannot make the invite proof (check 2) |
| P's command key | It is inside the encrypted channel, under the invite proof (check 2) |
| K's agent address | The attestation must be signed by the pinned identity key |

**The code is used a second time.** During confirmation a second phone gets
`INVITE_USED` (check 8). After pairing the invite is gone and the window is
closed, so the handshake itself fails (step 4). The phone cannot learn a
trustworthy reason from a failed handshake; it says that the code has expired or
was used.

**The code has expired.** K has dropped the secret and rejects unknown devices in
the handshake. If the channel was opened just before the deadline, K answers
`INVITE_EXPIRED` (check 9). Only K's clock counts, so a phone with a wrong clock
cannot extend a code. A request that passed the checks in time may still be
confirmed after the deadline.

## Threats

### Stopped

**A compromised relay, or a compromised Sigla server.** See the table above. It
sees that a pairing takes place, between which account and which keeper id, and
when. It does not see the secret, the phone's keys or the master address.

**Someone photographs the code.** They hold a valid secret and can race the owner.
The terminal then shows a number while the owner's phone shows an error, and the
owner answers "no". Once the owner's phone has claimed the invite, the photograph
is worthless.

The order in step 7 matters. Whoever knows the secret can vary the label until
their claims give any number they want; a million tries take a moment. If the
owner's phone showed its number before its claims held the invite, someone who
sees that phone and has the relay hold back its request could claim the invite
first with the same number.

If the owner confirms without comparing, the stranger's phone is pinned. The
owner's own phone then never receives a receipt, does not pin K, and will refuse
to approve its agent. The stranger controls a Keeper that has no access to the
owner's account. This is why the phone pins only after the receipt (step 2.3).

**Replay.**
- A recorded first handshake message: K answers with a new ephemeral key, the
  replayer cannot continue, and the session is never authenticated.
- A recorded request cannot be extracted from the channel. If it could, it names
  a device key the replayer cannot use (check 5) and a one-time invite.
- An old receipt has the hash of other claims, because every invite id differs.
- An old agent attestation expires within 15 minutes, and after a reset it is
  signed by an identity key no phone accepts for the new Keeper.

**Downgrade.** Nothing is negotiated, so there is nothing to talk down. Every
party accepts the versions it knows and refuses the rest. K's version reaches the
phone on the screen, inside the invite; the channel version is in the Noise
prologue; every signed or authenticated payload repeats its own version, and its
context string names the major version. The relay can change the version in its
own envelopes, which only breaks the connection.

**One signature passed off as another.** The identity key signs four kinds of
statement and the command key will sign many. Each has its own context string, so
bytes signed as one kind never verify as another.

**A reset by malware on K's machine.** Any program running as the user may reset
K and pair another phone with it. Because a reset destroys the identity key too,
the owner's phone sees an unknown Keeper and does not approve its new agent. If
the identity survived, the phone would take that agent for a routine renewal.

### Not stopped

- **A code from an attacker.** If someone persuades the user to scan the code of
  *their* Keeper, everything checks out, because it is a valid pairing with the
  wrong machine. What remains is the separate approval of the agent on the phone,
  and that an agent cannot withdraw. The app should say before scanning: only scan
  a code you just produced yourself, on your own machine.
- **Confirming without comparing** gives up the protection against a photographed
  code, with the limits described above.
- **Malware on K's machine before pairing** can read the secret from the screen or
  memory, or replace Keeper altogether.
- **A compromised phone operating system** controls everything the phone does.
  Compromised JavaScript alone cannot change the pinned keys or sign a command,
  but it can read state and use the device channel key while the app runs.
- **Denial of service.** The relay can always drop, delay or hide. Someone with a
  photographed code can claim it first, and anyone who learns the keeper id can
  crowd the pairing window. Pairing then fails and needs a new code.

## Alternatives

- **Put the secret into the Noise handshake** (a `psk` pattern). It would make the
  channel itself fail without the secret. It needs a second handshake pattern in
  the channel library, on the wire and in the audit, to be used once in the life
  of a Keeper. The proof inside the channel gives the same guarantee, because the
  channel is already bound to K's identity key and to P's device key.
- **Send the proof as early data** to save a round trip. Early data can be
  replayed, and one round trip does not matter here.
- **A short code to type** instead of the QR code. This exchange must not be used
  with a short secret. A short code cannot carry the identity key, so the relay
  could stand in for K, receive a proof, and try all short codes offline. A short
  code needs a password-authenticated key exchange, which is a separate design.
- **No confirmation in the terminal.** It saves a few seconds and leaves a
  photographed code able to win the race. The messages stay the same either way;
  Keeper would skip step 7.
