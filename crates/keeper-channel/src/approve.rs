//! Commands that take the signature of a phone: checks 2 to 4 of "How Keeper decides" in
//! `protocol/commands.md`. The engine makes the others.
//!
//! The signature is over the bytes as they came, and nothing in them is read before it
//! has been checked.

use keeper_engine::{Approved, CommandId, DeviceKey, Loosening, StopId};
use keeper_events::Timestamp;
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::command::v1::{
    CloseDeployment, CommandRejected, CommandRejectionReason as Reason, ReleaseKillSwitch,
    ResumeDeployment, SignedCommand, StartDeployment,
};
use keeper_protocol::{context, signing_input};

use crate::commands::{check_version, id, rejected};
use crate::invite::is_signed;
use crate::status::read_envelope;

/// The longest that a command may be valid.
const LONGEST_VALIDITY_MS: u64 = 5 * 60 * 1_000;
/// What `command.proto` allows.
const MAX_PARAMS: usize = 8_192;

type Result<T, E = CommandRejected> = std::result::Result<T, E>;

/// A phone that is pinned.
pub struct Signer {
    pub device: DeviceKey,
    pub command_key: [u8; 65],
}

pub fn start(
    signed: &SignedCommand,
    phone: Option<&Signer>,
    keeper: &[u8; 32],
) -> Result<Approved> {
    let device = verify(signed, context::START_DEPLOYMENT, phone)?;
    let command = parse::<StartDeployment>(signed)?;
    let common = Common::read(
        command.protocol_version,
        &command.command_id,
        &command.keeper_identity_public_key,
        (command.issued_at_ms, command.expires_at_ms),
        &command.engagement_id,
    )?;
    let what = || {
        Some(Loosening::Start {
            deployment: hex::encode(id(&command.deployment_id)?),
            envelope: read_envelope(command.envelope?)?,
            params: Some(command.params)
                .filter(|params| !params.is_empty() && params.len() <= MAX_PARAMS)?,
        })
    };
    common.approved(device, what(), keeper)
}

pub fn resume(
    signed: &SignedCommand,
    phone: Option<&Signer>,
    keeper: &[u8; 32],
) -> Result<Approved> {
    let device = verify(signed, context::RESUME_DEPLOYMENT, phone)?;
    let command = parse::<ResumeDeployment>(signed)?;
    let common = Common::read(
        command.protocol_version,
        &command.command_id,
        &command.keeper_identity_public_key,
        (command.issued_at_ms, command.expires_at_ms),
        &command.engagement_id,
    )?;
    let what = || {
        Some(Loosening::Resume {
            deployment: hex::encode(id(&command.deployment_id)?),
            envelope: read_envelope(command.envelope?)?,
            pause: StopId(id(&command.pause_id)?),
            accept_changed_positions: command.accept_changed_positions,
        })
    };
    common.approved(device, what(), keeper)
}

pub fn close(
    signed: &SignedCommand,
    phone: Option<&Signer>,
    keeper: &[u8; 32],
) -> Result<Approved> {
    let device = verify(signed, context::CLOSE_DEPLOYMENT, phone)?;
    let command = parse::<CloseDeployment>(signed)?;
    let common = Common::read(
        command.protocol_version,
        &command.command_id,
        &command.keeper_identity_public_key,
        (command.issued_at_ms, command.expires_at_ms),
        &command.engagement_id,
    )?;
    let what = || {
        Some(Loosening::Close {
            deployment: hex::encode(id(&command.deployment_id)?),
            envelope: read_envelope(command.envelope?)?,
        })
    };
    common.approved(device, what(), keeper)
}

pub fn release(
    signed: &SignedCommand,
    phone: Option<&Signer>,
    keeper: &[u8; 32],
) -> Result<Approved> {
    let device = verify(signed, context::RELEASE_KILL_SWITCH, phone)?;
    let command = parse::<ReleaseKillSwitch>(signed)?;
    let common = Common::read(
        command.protocol_version,
        &command.command_id,
        &command.keeper_identity_public_key,
        (command.issued_at_ms, command.expires_at_ms),
        &command.engagement_id,
    )?;
    // Here it says what to release, so it cannot be left out.
    let what = common.engagement.map(|_| Loosening::ReleaseKillSwitch);
    common.approved(device, what, keeper)
}

/// Check 2. The signature has to be by the key that was pinned together with the device
/// that sends it. Gives that device.
fn verify(signed: &SignedCommand, context: &str, phone: Option<&Signer>) -> Result<DeviceKey> {
    let input = signing_input(context, &signed.payload);
    phone
        .filter(|phone| is_signed(&phone.command_key, &input, &signed.signature))
        .map(|phone| phone.device)
        .ok_or_else(|| rejected(Reason::InvalidSignature))
}

fn parse<T: Message + Default>(signed: &SignedCommand) -> Result<T> {
    T::decode(&*signed.payload).map_err(|_| rejected(Reason::Malformed))
}

/// What every signed command has.
struct Common {
    id: CommandId,
    keeper: [u8; 32],
    issued_at: Timestamp,
    expires_at: Timestamp,
    engagement: Option<StopId>,
}

impl Common {
    fn read(
        version: u32,
        command_id: &[u8],
        keeper: &[u8],
        (issued_at, expires_at): (i64, i64),
        engagement: &[u8],
    ) -> Result<Self> {
        check_version(version)?;
        let read = || {
            let issued_at = Timestamp::try_from(issued_at).ok().filter(|at| *at > 0)?;
            let expires_at = Timestamp::try_from(expires_at).ok()?;
            let validity = expires_at.checked_sub(issued_at)?;
            if validity > LONGEST_VALIDITY_MS {
                return None;
            }
            Some(Self {
                id: id(command_id)?,
                keeper: keeper.try_into().ok()?,
                issued_at,
                expires_at,
                engagement: match engagement {
                    [] => None,
                    engagement => Some(StopId(id(engagement)?)),
                },
            })
        };
        read().ok_or_else(|| rejected(Reason::Malformed))
    }

    /// The end of check 3, and check 4. `what` is `None` if something in it is not
    /// allowed.
    fn approved(
        self,
        device: DeviceKey,
        what: Option<Loosening>,
        keeper: &[u8; 32],
    ) -> Result<Approved> {
        let what = what.ok_or_else(|| rejected(Reason::Malformed))?;
        if self.keeper != *keeper {
            return Err(rejected(Reason::WrongKeeper));
        }
        Ok(Approved {
            id: self.id,
            device,
            issued_at: self.issued_at,
            expires_at: self.expires_at,
            engagement: self.engagement,
            what,
        })
    }
}

#[cfg(test)]
mod tests {
    use keeper_protocol::sigla::keeper::command::v1::{
        CommandRequest, command_request::Command as Requested,
    };
    use serde_json::Value;

    use super::*;

    fn vectors() -> Value {
        serde_json::from_str(include_str!("../../../protocol/vectors/command.json")).unwrap()
    }

    fn bytes(value: &Value) -> Vec<u8> {
        hex::decode(value.as_str().unwrap()).unwrap()
    }

    fn phone(key: &Value) -> Signer {
        Signer {
            device: [7; 65],
            command_key: bytes(key).try_into().unwrap(),
        }
    }

    /// Signatures as phones make them: `r || s`, by an uncompressed point, and about half
    /// of them with a high S. Some of the vectors have to fail.
    #[test]
    fn decides_like_the_vectors() {
        let vectors = vectors();
        let keeper = bytes(&vectors["keys"]["identity"]["public_key"]);
        let keeper = keeper.try_into().unwrap();
        let (mut good, mut bad) = (0, 0);
        for vector in vectors["signatures"].as_array().unwrap() {
            let signed = SignedCommand {
                payload: bytes(&vector["payload"]),
                signature: bytes(&vector["signature"]),
            };
            let phone = phone(&vector["public_key"]);
            let kind = vector["type"].as_str().unwrap().rsplit('.').next().unwrap();
            let read = match kind {
                "StartDeployment" => start,
                "ResumeDeployment" => resume,
                "ReleaseKillSwitch" => release,
                "CloseDeployment" => close,
                other => panic!("{other}"),
            };
            let name = &vector["name"];
            match read(&signed, Some(&phone), &keeper) {
                Ok(approved) => {
                    assert_eq!(vector["valid"], true, "{name}");
                    assert_eq!(approved.device, phone.device);
                    good += 1;
                }
                Err(rejected) => {
                    assert_eq!(vector["valid"], false, "{name}");
                    assert_eq!(rejected.reason(), Reason::InvalidSignature, "{name}");
                    bad += 1;
                }
            }
            let nobody = read(&signed, None, &keeper).unwrap_err();
            assert_eq!(nobody.reason(), Reason::InvalidSignature);
        }
        assert!(good >= 5 && bad >= 4, "{good} {bad}");
    }

    #[test]
    fn reads_the_requests_of_the_vectors() {
        let vectors = vectors();
        let keeper = bytes(&vectors["keys"]["identity"]["public_key"]);
        let keeper = keeper.try_into().unwrap();
        let phone = phone(&vectors["keys"]["command"]["public_key"]);
        let request = |name: &str| {
            let mut messages = vectors["messages"].as_array().unwrap().iter();
            let message = messages.find(|message| message["name"] == name).unwrap();
            let request = CommandRequest::decode(&*bytes(&message["encoded"])).unwrap();
            request.command.unwrap()
        };
        let Requested::StartDeployment(signed) = request("request-start-deployment") else {
            panic!("another command");
        };
        let approved = start(&signed, Some(&phone), &keeper).unwrap();
        assert_eq!(approved.expires_at - approved.issued_at, 300_000);
        let Loosening::Start {
            envelope, params, ..
        } = approved.what
        else {
            panic!("another command");
        };
        assert_eq!(
            envelope.params_hash,
            keeper_engine::Hash::of(params.as_bytes())
        );
        assert_eq!(envelope.allocated_usdc.to_string(), "1000");

        let Requested::ReleaseKillSwitch(signed) = request("request-release-kill-switch") else {
            panic!("another command");
        };
        let approved = release(&signed, Some(&phone), &keeper).unwrap();
        assert_eq!(approved.what, Loosening::ReleaseKillSwitch);
        assert!(approved.engagement.is_some());
        let other = release(&signed, Some(&phone), &[1; 32]).unwrap_err();
        assert_eq!(other.reason(), Reason::WrongKeeper);
    }
}
