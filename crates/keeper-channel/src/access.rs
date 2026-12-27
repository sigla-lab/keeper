//! Who may reach this Keeper: the devices that are pinned, the pairing code that
//! is on the screen, and the link at the relay.
//!
//! Everything about it that can change while the program runs is in one place, so
//! that a decision never rests on two things that do not belong together. What has
//! to survive the program is in the [`Store`], which is written first.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use keeper_agent_key::IdentityKey;
use keeper_engine::{DeviceKey, Installation, Phone, Store, StoreError, clock};
use keeper_events::Timestamp;
use keeper_protocol::PROTOCOL_VERSION;
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::identity::v1::AgentAttestation;
use keeper_protocol::sigla::keeper::pairing::v1::{
    PairingAccepted, PairingReceipt, PairingRejected, PairingRejectionReason as Reason,
    PairingRequest, SignedPairingReceipt,
};
use sigla_channel::DeviceAdmission;
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use zeroize::Zeroizing;

use crate::invite::{
    CONFIRM_WITHIN, Claims, End, Invite, check_version, network_of, rejected, sha256,
};
use crate::relay::Log;
use crate::status::time;

/// How many devices that are not pinned can be in the channel at a time.
const MAX_STRANGERS: usize = 4;

const MINUTE_MS: u64 = 60 * 1_000;
/// The longest that `identity.proto` allows.
const AGENT_LIFETIME_MS: u64 = 90 * 24 * 60 * MINUTE_MS;
/// The longest that `identity.proto` allows.
const ATTESTATION_LIFETIME_MS: u64 = 15 * MINUTE_MS;

/// Shared by everything that lets somebody in. Clones are the same thing.
#[derive(Clone)]
pub struct Access(Arc<Inner>);

struct Inner {
    identity: Arc<IdentityKey>,
    installation: Installation,
    state: watch::Sender<State>,
    /// Locked before `state` is changed to something that is in here as well.
    store: Mutex<Store>,
    /// Only one device at a time makes a new link.
    linking: tokio::sync::Mutex<()>,
    log: Arc<Log>,
}

struct State {
    /// Also after the phone was removed.
    is_paired: bool,
    /// With what is known about those that are phones.
    devices: BTreeMap<DeviceKey, Option<Phone>>,
    link_generation: u64,
    code: Option<Code>,
    /// A phone is being written to the disk. Until that is done, nobody can say
    /// whether it is pinned.
    is_pinning: bool,
    /// Devices in the channel that are not pinned, the oldest first.
    strangers: Vec<u64>,
    last_stranger: u64,
}

/// The pairing code that is on the screen.
struct Code {
    invite: Arc<Invite>,
    claim: Option<Claim>,
}

struct Claim {
    claims: Vec<u8>,
    label: String,
    /// The stranger that has sent them last.
    holder: u64,
    confirm_until: Instant,
    is_confirmed: bool,
}

impl State {
    /// The code of this invite, unless it has ended.
    fn code(&mut self, invite: &Arc<Invite>) -> Option<&mut Code> {
        let code = self.code.as_mut();
        code.filter(|code| Arc::ptr_eq(&code.invite, invite))
    }

    fn end(&mut self, invite: &Arc<Invite>, end: End) {
        if self.code(invite).is_some() {
            self.code = None;
            // Nothing else sets it.
            let _ = invite.end.set(end);
        }
    }
}

impl Code {
    fn is_over(&self, now: Instant) -> bool {
        now >= match self.claim {
            Some(_) => self.invite.over_at(),
            None => self.invite.claim_until(),
        }
    }
}

/// What a request of a stranger has led to.
#[derive(Debug)]
pub enum Requested {
    /// The device was pinned in the meantime, and this is its answer.
    Accepted(PairingAccepted),
    /// The code belongs to this device now. The user has so long to confirm, or
    /// has done so already.
    Claimed(Claims, Option<Duration>),
}

impl Access {
    /// `store` may be another one on the same file as that of the engine.
    pub(crate) fn new(identity: Arc<IdentityKey>, store: Store, log: Arc<Log>) -> io::Result<Self> {
        let installation = store
            .installation()
            .map_err(io::Error::other)?
            .filter(|installation| installation.identity == identity.public_key())
            .ok_or_else(|| io::Error::other("the store belongs to another Keeper"))?;
        let read = || {
            let mut devices: BTreeMap<_, _> = store
                .devices()?
                .into_iter()
                .map(|key| (key, None))
                .collect();
            for phone in store.phones()? {
                devices.insert(phone.channel_key, Some(phone));
            }
            Ok::<_, StoreError>(State {
                is_paired: store.paired_at()?.is_some(),
                devices,
                link_generation: store.link_generation()?,
                code: None,
                is_pinning: false,
                strangers: Vec::new(),
                last_stranger: 0,
            })
        };
        let state = read().map_err(io::Error::other)?;
        Ok(Self(Arc::new(Inner {
            identity,
            installation,
            state: watch::Sender::new(state),
            store: Mutex::new(store),
            linking: tokio::sync::Mutex::default(),
            log,
        })))
    }

    // ---- The command line ----

    /// Makes a pairing code. It replaces the one there may be, and it is gone when
    /// the result is dropped.
    pub fn invite(&self) -> Result<Invitation, NoInvitation> {
        let (invite, code_text) =
            Invite::new(self.0.installation.identity, clock::now(), Instant::now())
                .map_err(NoInvitation::Failed)?;
        let invite = Arc::new(invite);
        let is_open = self.0.state.send_if_modified(|state| {
            // Pinned without being paired: that was done by hand.
            if state.is_paired || !state.devices.is_empty() {
                return false;
            }
            if let Some(code) = &state.code {
                let previous = code.invite.clone();
                state.end(&previous, End::Replaced);
            }
            state.code = Some(Code {
                invite: invite.clone(),
                claim: None,
            });
            true
        });
        if !is_open {
            return Err(NoInvitation::AlreadyPaired);
        }
        Ok(Invitation {
            access: self.clone(),
            invite,
            code_text,
        })
    }

    /// Lets a device in no longer, and ends the channels it has. Tells whether it
    /// was pinned. Whoever calls this must not hold up other tasks: it writes to the
    /// disk.
    ///
    /// Without any device left, this Keeper still counts as paired.
    pub fn remove_device(&self, key: &DeviceKey) -> Result<bool, StoreError> {
        let mut store = self.store();
        let was_pinned = store.remove_device(clock::now(), key)?;
        self.0.state.send_modify(|state| {
            state.devices.remove(key);
        });
        Ok(was_pinned)
    }

    /// Notes that everything in here is about to be destroyed. From then on this
    /// Keeper only starts again after that is done.
    pub(crate) async fn begin_reset(&self) -> Result<(), String> {
        let access = self.clone();
        blocking(move || access.store().begin_reset(clock::now())).await
    }

    // ---- Devices ----

    pub(crate) fn admit(&self, key: &DeviceKey) -> DeviceAdmission {
        let state = self.0.state.borrow();
        let now = Instant::now();
        if state.devices.contains_key(key) {
            DeviceAdmission::Trusted
        } else if state.code.as_ref().is_some_and(|code| !code.is_over(now)) {
            DeviceAdmission::Untrusted
        } else {
            DeviceAdmission::Reject
        }
    }

    /// The key that commands of this device are signed with. `None` unless it is a
    /// phone that is pinned.
    pub(crate) fn command_key(&self, key: &DeviceKey) -> Option<[u8; 65]> {
        let state = self.0.state.borrow();
        Some(state.devices.get(key)?.as_ref()?.command_key)
    }

    /// The key by which phones know this Keeper.
    pub(crate) fn identity(&self) -> [u8; 32] {
        self.0.installation.identity.0
    }

    /// Waits until a device is not pinned any more.
    pub(crate) async fn removed(&self, key: &DeviceKey) {
        self.until(|state| (!state.devices.contains_key(key)).then_some(()))
            .await;
    }

    /// Counts a device that is not pinned. At most [`MAX_STRANGERS`] can stay.
    pub(crate) fn enter(&self) -> Stranger {
        let mut stranger = Stranger {
            access: self.clone(),
            id: 0,
            invite: None,
        };
        self.0.state.send_modify(|state| {
            if state.strangers.len() >= MAX_STRANGERS {
                let claim = state.code.as_ref().and_then(|code| code.claim.as_ref());
                let holder = claim.map(|claim| claim.holder);
                let oldest = state.strangers.iter().position(|id| Some(*id) != holder);
                state.strangers.remove(oldest.unwrap_or(0));
            }
            state.last_stranger += 1;
            stranger.id = state.last_stranger;
            stranger.invite = state.code.as_ref().map(|code| code.invite.clone());
            state.strangers.push(stranger.id);
        });
        stranger
    }

    /// The answer to a pairing request of a device that is pinned: the same as the
    /// first time if it is the same request. `None` if the device is not pinned.
    pub(crate) fn repeat(
        &self,
        key: &DeviceKey,
        request: &PairingRequest,
    ) -> Option<Result<PairingAccepted, PairingRejected>> {
        let phone = self.0.state.borrow().devices.get(key)?.clone();
        if let Err(rejected) = check_version(request.protocol_version) {
            return Some(Err(rejected));
        }
        let accepted = phone
            .filter(|phone| phone.claims_sha256 == sha256(&request.claims))
            .and_then(|phone| self.accepted(&phone));
        Some(accepted.ok_or_else(|| rejected(Reason::AlreadyPaired)))
    }

    fn accepted(&self, phone: &Phone) -> Option<PairingAccepted> {
        Some(PairingAccepted {
            receipt: Some(SignedPairingReceipt::decode(&*phone.receipt).ok()?),
            agent_attestation: Some(
                self.0
                    .identity
                    .attest_agent(&self.attestation(clock::now())),
            ),
        })
    }

    fn attestation(&self, now: Timestamp) -> AgentAttestation {
        let keeper = &self.0.installation;
        AgentAttestation {
            protocol_version: PROTOCOL_VERSION,
            agent_address: keeper.agent.0.to_vec(),
            master_address: keeper.account.0.to_vec(),
            network: network_of(keeper).into(),
            agent_valid_until_ms: time(now.saturating_add(AGENT_LIFETIME_MS)),
            issued_at_ms: time(now),
            expires_at_ms: time(now.saturating_add(ATTESTATION_LIFETIME_MS)),
        }
    }

    // ---- The relay ----

    pub(crate) fn link_generation(&self) -> u64 {
        self.0.state.borrow().link_generation
    }

    /// The relay does not know the link any more.
    pub(crate) fn forget_link(&self) {
        self.0.state.send_modify(|state| state.link_generation = 0);
    }

    /// Whether the relay should let devices through that have no link.
    pub(crate) fn needs_window(&self) -> bool {
        let state = self.0.state.borrow();
        // The answer to somebody whose code has just ended still has to get out.
        let is_pairing = !state.is_paired && (state.code.is_some() || !state.strangers.is_empty());
        // The link was revoked. A device that is pinned can make another.
        let is_cut_off = state.link_generation == 0 && !state.devices.is_empty();
        is_pairing || is_cut_off
    }

    /// Tells about every change.
    pub(crate) fn changes(&self) -> Changes {
        Changes(self.0.state.subscribe())
    }

    /// Makes a new link through a device that is pinned, if there is none.
    /// `establish` asks the relay. Tells the generation.
    pub(crate) async fn link_again(
        &self,
        establish: impl Future<Output = Option<u64>>,
    ) -> Result<Option<u64>, String> {
        let _turn = self.0.linking.lock().await;
        if self.link_generation() != 0 {
            return Ok(None);
        }
        let Some(generation) = establish.await else {
            return Err("the relay did not make a new link".into());
        };
        let access = self.clone();
        blocking(move || {
            let mut store = access.store();
            store.set_link_generation(clock::now(), generation)?;
            let state = &access.0.state;
            state.send_modify(|state| state.link_generation = generation);
            Ok(Some(generation))
        })
        .await
    }

    // ---- Inside ----

    pub(crate) fn log(&self, line: &str) {
        self.0.log.line(line);
    }

    /// Waits until no phone is being pinned.
    async fn settled(&self) {
        self.until(|state| (!state.is_pinning).then_some(())).await;
    }

    fn store(&self) -> std::sync::MutexGuard<'_, Store> {
        self.0.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until `look` finds something. Can be dropped without harm.
    async fn until<T>(&self, mut look: impl FnMut(&State) -> Option<T>) -> T {
        let mut changes = self.0.state.subscribe();
        loop {
            if let Some(found) = look(&changes.borrow_and_update()) {
                return found;
            }
            // The sender is in `self`.
            let _ = changes.changed().await;
        }
    }
}

/// Runs something that waits for the disk. It is finished even if nobody waits for
/// the result any more.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, StoreError> + Send + 'static,
) -> Result<T, String> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    }
}

pub struct Changes(watch::Receiver<State>);

impl Changes {
    /// Waits for the next change. Can be dropped without losing one.
    pub async fn next(&mut self) {
        // Whoever has this has the sender as well.
        let _ = self.0.changed().await;
    }
}

/// Why there is no pairing code.
#[derive(Debug)]
pub enum NoInvitation {
    AlreadyPaired,
    Failed(io::Error),
}

impl fmt::Display for NoInvitation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyPaired => f.write_str("this Keeper has been paired before"),
            Self::Failed(error) => write!(f, "cannot make a pairing code: {error}"),
        }
    }
}

/// What the user has to answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    /// What the phone calls itself. Printable ASCII only, and not to be trusted.
    pub label: String,
    /// The phone has to show the same.
    pub verification_code: String,
    pub confirm_until: Instant,
}

/// A pairing code on the screen. When this is dropped, the code is worth nothing.
///
/// First [`claimed`](Self::claimed), then [`answer`](Self::answer). Somebody has to
/// wait in one of them for the code to end in time; what a phone can do with it
/// does not depend on that.
pub struct Invitation {
    access: Access,
    invite: Arc<Invite>,
    code_text: Zeroizing<String>,
}

impl Invitation {
    /// For the screen, and for nothing else.
    #[must_use]
    pub fn code_text(&self) -> &str {
        &self.code_text
    }

    /// Waits until a phone has claimed the code.
    pub async fn claimed(&self) -> Result<Question, End> {
        let claimed = self.access.until(|state| {
            if let Some(end) = self.invite.end.get() {
                return Some(Err(*end));
            }
            let code = state.code.as_ref()?;
            let claim = code.claim.as_ref()?;
            Some(Ok(Question {
                label: claim.label.clone(),
                verification_code: self.invite.verification_code(&claim.claims),
                confirm_until: claim.confirm_until,
            }))
        });
        let mut claimed = std::pin::pin!(claimed);
        if let Ok(result) = timeout_at(self.invite.claim_until(), &mut claimed).await {
            return result;
        }
        self.access.0.state.send_modify(|state| {
            if state
                .code(&self.invite)
                .is_some_and(|code| code.claim.is_none())
            {
                state.end(&self.invite, End::Expired);
            }
        });
        // Now it is one or the other.
        claimed.await
    }

    /// Waits until it has ended without this doing anything for it.
    pub async fn ended(&self) -> End {
        self.access.until(|_| self.invite.end.get().copied()).await
    }

    /// Gives the answer of the user. After a yes, waits until the phone is pinned.
    pub async fn answer(&self, is_same: bool) -> Result<(), End> {
        self.access.0.state.send_modify(|state| {
            let now = Instant::now();
            let claim = state
                .code(&self.invite)
                .and_then(|code| code.claim.as_mut());
            match claim {
                Some(claim) if is_same && now < claim.confirm_until => claim.is_confirmed = true,
                // Without a claim, there was nothing to compare.
                _ => state.end(&self.invite, End::Declined),
            }
        });
        let end = match timeout_at(self.invite.over_at(), self.ended()).await {
            Ok(end) => end,
            Err(_) => self.end(End::Expired),
        };
        // The code may have ended while the phone was being pinned.
        self.access.settled().await;
        let is_paired = self.access.0.state.borrow().is_paired;
        if is_paired { Ok(()) } else { Err(end) }
    }

    /// Ends it, and tells how it has ended if that was before.
    fn end(&self, end: End) -> End {
        let state = &self.access.0.state;
        state.send_modify(|state| state.end(&self.invite, end));
        self.invite.end.get().copied().unwrap_or(end)
    }
}

impl Drop for Invitation {
    fn drop(&mut self) {
        // Nobody can answer any more.
        self.end(End::Declined);
    }
}

/// However the attempt to pin a phone ends, it ends.
struct Pinning<'a>(&'a Access);

impl Drop for Pinning<'_> {
    fn drop(&mut self) {
        let state = &self.0.0.state;
        state.send_if_modified(|state| std::mem::take(&mut state.is_pinning));
    }
}

/// A device in the channel that is not pinned.
pub struct Stranger {
    access: Access,
    id: u64,
    /// The code that was on the screen when it came. Kept so that somebody who is a
    /// moment too late learns why.
    invite: Option<Arc<Invite>>,
}

impl Stranger {
    /// Waits until this one has to go: there are too many, or the same phone has
    /// come back on another connection.
    pub async fn evicted(&self) {
        let is_gone = |state: &State| (!state.strangers.contains(&self.id)).then_some(());
        self.access.until(is_gone).await;
    }

    /// Step 6 of `protocol/pairing.md`.
    pub fn request(
        &self,
        device: &DeviceKey,
        request: &PairingRequest,
    ) -> Result<Requested, PairingRejected> {
        // It must never hear a no if it is pinned: it would forget this Keeper.
        if let Some(answer) = self.access.repeat(device, request) {
            return answer.map(Requested::Accepted);
        }
        let Some(invite) = &self.invite else {
            return Err(rejected(Reason::InviteExpired));
        };
        let claims = invite.check(request, &self.access.0.installation, device)?;
        let mut result = Err(Reason::InviteExpired);
        self.access.0.state.send_modify(|state| {
            result = self.claim(state, invite, &claims, Instant::now());
        });
        result
            .map(|within| Requested::Claimed(claims, within))
            .map_err(rejected)
    }

    /// Has to be asked before a request is turned down: an earlier connection of
    /// the same phone may have got it pinned, or be about to.
    pub async fn pinned_after_all(
        &self,
        device: &DeviceKey,
        request: &PairingRequest,
    ) -> Option<PairingAccepted> {
        self.access.settled().await;
        self.access.repeat(device, request)?.ok()
    }

    /// Checks 8 and 9.
    fn claim(
        &self,
        state: &mut State,
        invite: &Arc<Invite>,
        claims: &Claims,
        now: Instant,
    ) -> Result<Option<Duration>, Reason> {
        let Some(code) = state.code(invite) else {
            return Err(match invite.end.get() {
                Some(End::Paired) => Reason::InviteUsed,
                _ => Reason::InviteExpired,
            });
        };
        let is_over = code.is_over(now);
        let mut before = None;
        let claim = match &mut code.claim {
            Some(claim) if claim.claims != claims.bytes => return Err(Reason::InviteUsed),
            _ if is_over => return Err(Reason::InviteExpired),
            Some(claim) => {
                before = Some(claim.holder);
                claim.holder = self.id;
                claim
            }
            none => none.insert(Claim {
                claims: claims.bytes.clone(),
                label: claims.label.clone(),
                holder: self.id,
                confirm_until: now + CONFIRM_WITHIN,
                is_confirmed: false,
            }),
        };
        let within = claim.confirm_until.saturating_duration_since(now);
        let within = (!claim.is_confirmed).then_some(within);
        if let Some(before) = before.filter(|before| *before != self.id) {
            state.strangers.retain(|id| *id != before);
        }
        Ok(within)
    }

    /// Waits until the user has confirmed.
    pub async fn confirmed(&self) -> Result<(), PairingRejected> {
        let answer = self.access.until(|state| {
            let Some(invite) = &self.invite else {
                return Some(Err(End::Expired));
            };
            if let Some(end) = invite.end.get() {
                return Some(Err(*end));
            }
            let claim = state.code.as_ref()?.claim.as_ref()?;
            claim.is_confirmed.then_some(Ok(()))
        });
        answer.await.map_err(|end| {
            rejected(match end {
                End::Expired => Reason::InviteExpired,
                End::Paired => Reason::InviteUsed,
                End::Declined | End::Replaced => Reason::Declined,
            })
        })
    }

    /// Pins the phone. The user has confirmed it, and the relay has made the link
    /// with this generation. `Err` is for the log, and the phone may try again.
    pub async fn pin(
        &self,
        device: &DeviceKey,
        claims: Claims,
        link_generation: u64,
    ) -> Result<PairingAccepted, String> {
        let (access, id, device) = (self.access.clone(), self.id, *device);
        let Some(invite) = self.invite.clone() else {
            return Err("there is no code".into());
        };
        // To the end, even if the connection is lost: what is on the disk has to be
        // what this program goes by.
        let pinned = blocking(move || {
            let mut store = access.store();
            let is_wanted = access.0.state.send_if_modified(|state| {
                let code = state.code(&invite);
                let code = code.filter(|code| !code.is_over(Instant::now()));
                let claim = code.and_then(|code| code.claim.as_ref());
                state.is_pinning = claim.is_some_and(|claim| {
                    claim.is_confirmed && claim.holder == id && claim.claims == claims.bytes
                });
                state.is_pinning
            });
            if !is_wanted {
                return Ok(None);
            }
            let _pinning = Pinning(&access);
            let now = clock::now();
            let claims_sha256 = sha256(&claims.bytes);
            let receipt = access.0.identity.sign_pairing_receipt(&PairingReceipt {
                protocol_version: PROTOCOL_VERSION,
                claims_sha256: claims_sha256.to_vec(),
                paired_at_ms: time(now),
            });
            let phone = Phone {
                channel_key: device,
                command_key: claims.command_key,
                claims_sha256,
                receipt: receipt.encode_to_vec(),
            };
            if !store.pair(now, &phone, link_generation)? {
                return Ok(None);
            }
            let accepted = access.accepted(&phone);
            access.0.state.send_modify(|state| {
                state.is_pinning = false;
                state.is_paired = true;
                state.devices.insert(device, Some(phone));
                state.link_generation = link_generation;
                // Whichever is on the screen by now: there will be no other phone.
                if let Some(code) = &state.code {
                    let current = code.invite.clone();
                    state.end(&current, End::Paired);
                }
                // The other strangers stay for the seconds they have: one of them may
                // be the same phone, waiting for its answer on another connection.
            });
            Ok(accepted)
        });
        pinned
            .await?
            .ok_or_else(|| "the code has ended in the meantime".into())
    }
}

impl Drop for Stranger {
    fn drop(&mut self) {
        let state = &self.access.0.state;
        state.send_modify(|state| state.strangers.retain(|id| *id != self.id));
    }
}

/// How time ends a code, on a made-up clock. The rest is in `tests/channel`.
#[cfg(test)]
mod tests {
    use keeper_hyperliquid::{HexBytes, Network};
    use tokio::time::advance;

    use super::*;
    use crate::invite::request_for;

    const PHONE: DeviceKey = [7; 65];
    const OTHER: DeviceKey = [8; 65];

    fn access() -> Access {
        let identity = IdentityKey::ephemeral().unwrap();
        let mut store = Store::in_memory().unwrap();
        store
            .set_installation(&Installation {
                network: Network::Testnet,
                account: HexBytes([1; 20]),
                agent: HexBytes([2; 20]),
                identity: identity.public_key(),
            })
            .unwrap();
        let log = Arc::new(Log::new(Box::new(|_| {})));
        Access::new(Arc::new(identity), store, log).unwrap()
    }

    fn seconds(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    fn ask(
        access: &Access,
        invitation: &Invitation,
        stranger: &Stranger,
        device: &DeviceKey,
    ) -> Result<Requested, Reason> {
        let request = request_for(&invitation.invite, &access.0.installation, device);
        let result = stranger.request(device, &request);
        result.map_err(|rejected| rejected.reason())
    }

    #[tokio::test(start_paused = true)]
    async fn a_code_can_be_claimed_for_five_minutes() {
        let access = access();
        let invitation = access.invite().unwrap();
        let stranger = access.enter();
        advance(seconds(300)).await;
        // Its channel was open before. Nobody has told the code that it is over.
        let late = ask(&access, &invitation, &stranger, &PHONE);
        assert_eq!(late.unwrap_err(), Reason::InviteExpired);
        assert_eq!(access.admit(&PHONE), DeviceAdmission::Reject);
        assert_eq!(invitation.claimed().await, Err(End::Expired));
        let late = ask(&access, &invitation, &stranger, &PHONE);
        assert_eq!(late.unwrap_err(), Reason::InviteExpired);
        assert_eq!(invitation.answer(true).await, Err(End::Expired));
    }

    #[tokio::test(start_paused = true)]
    async fn a_claim_in_time_can_be_confirmed_later() {
        let access = access();
        let invitation = access.invite().unwrap();
        advance(seconds(299)).await;
        let stranger = access.enter();
        let claimed = ask(&access, &invitation, &stranger, &PHONE).unwrap();
        let Requested::Claimed(claims, within) = claimed else {
            panic!("not claimed");
        };
        assert_eq!(within, Some(seconds(120)));
        advance(seconds(60)).await;
        assert_eq!(access.admit(&PHONE), DeviceAdmission::Untrusted);
        // The same request does not start the time again.
        let again = access.enter();
        let repeated = ask(&access, &invitation, &again, &PHONE).unwrap();
        assert!(matches!(repeated, Requested::Claimed(_, Some(within)) if within == seconds(60)));
        // The connection before is not the one to be pinned.
        let answer = async { tokio::join!(invitation.answer(true), again.confirmed()) };
        let pinned = async {
            again.confirmed().await.unwrap();
            let Requested::Claimed(same, None) = ask(&access, &invitation, &again, &PHONE).unwrap()
            else {
                panic!("it was confirmed");
            };
            assert!(stranger.pin(&PHONE, claims, 1).await.is_err());
            assert_eq!(access.admit(&PHONE), DeviceAdmission::Untrusted);
            again.pin(&PHONE, same, 1).await.unwrap();
        };
        let ((answered, confirmed), ()) = tokio::join!(answer, pinned);
        assert_eq!((answered, confirmed.is_ok()), (Ok(()), true));
        assert_eq!(access.admit(&PHONE), DeviceAdmission::Trusted);
        assert_eq!(access.admit(&OTHER), DeviceAdmission::Reject);
    }

    #[tokio::test(start_paused = true)]
    async fn a_yes_that_comes_too_late_is_a_no() {
        let access = access();
        let invitation = access.invite().unwrap();
        let stranger = access.enter();
        ask(&access, &invitation, &stranger, &PHONE).unwrap();
        advance(seconds(120)).await;
        assert_eq!(invitation.answer(true).await, Err(End::Declined));
        let rejected = stranger.confirmed().await.unwrap_err();
        assert_eq!(rejected.reason(), Reason::Declined);
    }

    #[tokio::test(start_paused = true)]
    async fn a_code_is_over_after_ten_minutes_even_with_a_yes() {
        let access = access();
        let invitation = access.invite().unwrap();
        let stranger = access.enter();
        let claimed = ask(&access, &invitation, &stranger, &PHONE).unwrap();
        let Requested::Claimed(claims, _) = claimed else {
            panic!("not claimed");
        };
        // The phone has gone away, and time passes by itself.
        let began = Instant::now();
        assert_eq!(invitation.answer(true).await, Err(End::Expired));
        assert_eq!(began.elapsed(), seconds(600));
        assert!(stranger.pin(&PHONE, claims, 1).await.is_err());
        assert_eq!(access.admit(&PHONE), DeviceAdmission::Reject);
    }

    #[tokio::test]
    async fn only_one_of_many_claims_the_code() {
        let access = access();
        let invitation = Arc::new(access.invite().unwrap());
        let start = Arc::new(std::sync::Barrier::new(4));
        let phones = [1, 2, 3, 4].map(|number| {
            let (access, invitation) = (access.clone(), invitation.clone());
            let start = start.clone();
            std::thread::spawn(move || {
                let stranger = access.enter();
                start.wait();
                ask(&access, &invitation, &stranger, &[number; 65]).map(|_| ())
            })
        });
        let results = phones.map(|phone| phone.join().unwrap());
        let claimed = results.iter().filter(|result| result.is_ok()).count();
        let refused = results.iter().filter(|r| **r == Err(Reason::InviteUsed));
        assert_eq!((claimed, refused.count()), (1, 3));
    }
}
