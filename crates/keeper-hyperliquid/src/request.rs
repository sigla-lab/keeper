use crate::{
    Action, Address, ExchangeError, Network, Signer, Status, UserAction,
    response::read_response,
    sign::{
        Signature, Word, address_word, eip712_digest, integer_word, keccak, l1_digest, l1_hash,
    },
};
use serde::Serialize;
use serde_json::{Value, json};

/// The chain id named in user-signed actions. The key signs directly, without a
/// wallet connected to some chain, so any id works. This is the one the official
/// SDK uses on both networks.
const SIGNATURE_CHAIN_ID: u64 = 0x66eee;

/// A trading action and what is signed along with it.
#[derive(Clone, Debug)]
pub struct L1Request {
    pub action: Action,
    /// Milliseconds since the epoch, never used before by this signer. See
    /// <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/nonces-and-api-wallets>.
    pub nonce: u64,
    /// The vault or sub-account to act for.
    pub vault_address: Option<Address>,
    /// Milliseconds since the epoch. After this time Hyperliquid refuses the
    /// action.
    pub expires_after: Option<u64>,
}

impl L1Request {
    pub fn new(action: Action, nonce: u64) -> Self {
        Self {
            action,
            nonce,
            vault_address: None,
            expires_after: None,
        }
    }

    pub fn sign(&self, signer: &Signer, network: Network) -> SignedRequest {
        let hash = l1_hash(
            &self.action,
            self.nonce,
            self.vault_address,
            self.expires_after,
        );
        let body = Body {
            action: &self.action,
            nonce: self.nonce,
            signature: signer.sign(&l1_digest(hash, network)),
            vault_address: self.vault_address,
            expires_after: self.expires_after,
        };
        SignedRequest {
            body: body.to_json(),
            signer: signer.address(),
            kind: Kind::L1,
            len: self.action.len(),
        }
    }
}

/// An action that moves funds or grants rights.
#[derive(Clone, Debug)]
pub struct UserRequest {
    pub action: UserAction,
    /// See [`L1Request::nonce`].
    pub nonce: u64,
}

impl UserRequest {
    pub fn sign(&self, signer: &Signer, network: Network) -> SignedRequest {
        let (action, digest) = self.encode(network);
        let body = Body {
            action,
            nonce: self.nonce,
            signature: signer.sign(&digest),
            vault_address: None,
            expires_after: None,
        };
        SignedRequest {
            body: body.to_json(),
            signer: signer.address(),
            kind: Kind::User,
            len: 1,
        }
    }

    fn encode(&self, network: Network) -> (Value, Word) {
        let nonce = self.nonce;
        let chain = match network {
            Network::Mainnet => "Mainnet",
            Network::Testnet => "Testnet",
        };
        let text = |value: &str| keccak(value.as_bytes());
        let (mut action, type_string, fields) = match &self.action {
            UserAction::ApproveAgent { agent, name } => {
                let name = name.as_deref().unwrap_or_default();
                (
                    json!({ "type": "approveAgent", "agentAddress": agent, "agentName": name, "nonce": nonce }),
                    "HyperliquidTransaction:ApproveAgent(string hyperliquidChain,address agentAddress,string agentName,uint64 nonce)",
                    [address_word(*agent), text(name), integer_word(nonce)],
                )
            }
            UserAction::ApproveBuilderFee {
                builder,
                max_fee_percent,
            } => {
                let rate = format!("{max_fee_percent}%");
                (
                    json!({ "type": "approveBuilderFee", "maxFeeRate": rate, "builder": builder, "nonce": nonce }),
                    "HyperliquidTransaction:ApproveBuilderFee(string hyperliquidChain,string maxFeeRate,address builder,uint64 nonce)",
                    [text(&rate), address_word(*builder), integer_word(nonce)],
                )
            }
            UserAction::UsdSend {
                destination,
                amount,
            } => (
                json!({ "type": "usdSend", "destination": destination, "amount": amount, "time": nonce }),
                "HyperliquidTransaction:UsdSend(string hyperliquidChain,string destination,string amount,uint64 time)",
                [
                    text(&destination.to_string()),
                    text(&amount.to_string()),
                    integer_word(nonce),
                ],
            ),
            UserAction::UsdClassTransfer { amount, to_perp } => (
                json!({ "type": "usdClassTransfer", "amount": amount, "toPerp": to_perp, "nonce": nonce }),
                "HyperliquidTransaction:UsdClassTransfer(string hyperliquidChain,string amount,bool toPerp,uint64 nonce)",
                [
                    text(&amount.to_string()),
                    integer_word((*to_perp).into()),
                    integer_word(nonce),
                ],
            ),
        };
        action["hyperliquidChain"] = chain.into();
        action["signatureChainId"] = format!("{SIGNATURE_CHAIN_ID:#x}").into();
        let digest = eip712_digest(
            "HyperliquidSignTransaction",
            SIGNATURE_CHAIN_ID,
            type_string,
            &[&[text(chain)], &fields[..]].concat(),
        );
        (action, digest)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Body<A> {
    action: A,
    nonce: u64,
    signature: Signature,
    #[serde(skip_serializing_if = "Option::is_none")]
    vault_address: Option<Address>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_after: Option<u64>,
}

impl<A: Serialize> Body<A> {
    fn to_json(&self) -> String {
        serde_json::to_string(self).expect("actions hold only encodable types")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    L1,
    User,
}

/// A request ready to be sent. It holds no key.
#[derive(Clone, Debug)]
pub struct SignedRequest {
    body: String,
    pub(crate) signer: Address,
    pub(crate) kind: Kind,
    /// Items in the action, each of which gets its own status.
    pub(crate) len: usize,
}

impl SignedRequest {
    /// The JSON to POST to `/exchange`. Send it unchanged.
    pub fn body(&self) -> &str {
        &self.body
    }

    /// Reads the answer to this request.
    ///
    /// `Ok` does not mean that every order was accepted: a batch succeeds as a
    /// whole and carries an error per item, so look for [`Status::Error`]. There
    /// is one status per order or cancel, in the order they were sent. Actions
    /// that are only acknowledged, such as a modify or a leverage change, return
    /// no status.
    pub fn read_response(
        &self,
        http_status: u16,
        body: &str,
    ) -> Result<Vec<Status>, ExchangeError> {
        read_response(self, http_status, body)
    }
}
