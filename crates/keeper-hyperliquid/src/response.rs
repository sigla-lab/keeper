use crate::{
    Address,
    request::{Kind, SignedRequest},
};
use rust_decimal::Decimal;
use serde_json::Value;
use std::fmt;

/// What happened to one order, cancel or TWAP.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Status {
    /// A cancel went through.
    Success,
    /// A stop attached to a resting parent.
    WaitingForFill,
    /// A stop that can trigger now.
    WaitingForTrigger,
    Resting {
        oid: u64,
    },
    Filled {
        oid: u64,
        total_size: Decimal,
        average_price: Decimal,
    },
    TwapRunning {
        twap_id: u64,
    },
    /// This item was refused. The others in the batch may have gone through.
    Error(String),
    /// A status this crate does not know, as JSON. It says nothing about whether
    /// an order was placed.
    Other(String),
}

/// The request as a whole did not succeed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExchangeError {
    /// An HTTP status other than 2xx. The body is often plain text: 422 means
    /// that the action could not be decoded, for example because of a trailing
    /// zero. After a 5xx the action may still have been executed.
    Http { status: u16, body: String },
    /// Not a known answer. The action may have been executed.
    Unreadable { body: String },
    /// Hyperliquid refused the action, for example because of an expired
    /// `expiresAfter` or a nonce that was used before.
    Rejected { message: String },
    /// The signature is right, but the signer is neither an account nor an
    /// approved agent. Approving an agent again helps.
    UnknownSigner { signer: Address },
    /// Hyperliquid read another signer out of the signature, so what it hashed is
    /// not what was signed. This is a bug in the encoding, or a request sent to
    /// the wrong network. Approving an agent again does not help.
    SignatureMismatch { signer: Address, recovered: Address },
}

impl fmt::Display for ExchangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http { status, body } => write!(f, "HTTP {status}: {body}"),
            Self::Unreadable { body } => write!(f, "unknown answer: {body}"),
            Self::Rejected { message } => write!(f, "rejected: {message}"),
            Self::UnknownSigner { signer } => {
                write!(f, "{signer} is neither an account nor an approved agent")
            }
            Self::SignatureMismatch { signer, recovered } => write!(
                f,
                "signed by {signer} but Hyperliquid recovered {recovered}: wrong encoding or network"
            ),
        }
    }
}

impl std::error::Error for ExchangeError {}

pub(crate) fn read_response(
    request: &SignedRequest,
    http_status: u16,
    body: &str,
) -> Result<Vec<Status>, ExchangeError> {
    let unreadable = || ExchangeError::Unreadable { body: body.into() };
    if !(200..300).contains(&http_status) {
        return Err(ExchangeError::Http {
            status: http_status,
            body: body.into(),
        });
    }
    let answer: Value = serde_json::from_str(body).map_err(|_| unreadable())?;
    let response = &answer["response"];
    match (answer["status"].as_str(), response.as_str()) {
        (Some("err"), Some(message)) => return Err(rejection(request, message)),
        (Some("ok"), None) => {}
        _ => return Err(unreadable()),
    }
    if response["type"] == "default" {
        return Ok(Vec::new());
    }
    let data = &response["data"];
    let statuses: Vec<Status> = match (&data["statuses"], &data["status"]) {
        (Value::Array(list), _) => list.iter().map(read_status).collect(),
        (_, Value::Null) => return Err(unreadable()),
        (_, single) => vec![read_status(single)],
    };
    match &statuses[..] {
        // Errors found before the batch is split up come back only once:
        // https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/error-responses
        [Status::Error(_)] => Ok(vec![statuses[0].clone(); request.len]),
        _ if statuses.len() == request.len => Ok(statuses),
        _ => Err(unreadable()),
    }
}

/// Hyperliquid has no error for a wrong signature. Any signature belongs to some
/// address, and all it can say is that this address does not exist. Only the
/// comparison with the real signer tells the two causes apart.
fn rejection(request: &SignedRequest, message: &str) -> ExchangeError {
    let signer = request.signer;
    if let Some(recovered) = address_after(message, "User or API Wallet ") {
        return if recovered == signer {
            ExchangeError::UnknownSigner { signer }
        } else {
            ExchangeError::SignatureMismatch { signer, recovered }
        };
    }
    // For an L1 action this may name the account behind the agent, so a different
    // address proves nothing there.
    if request.kind == Kind::User
        && let Some(recovered) =
            address_after(message, "Must deposit before performing actions. User: ")
        && recovered != signer
    {
        return ExchangeError::SignatureMismatch { signer, recovered };
    }
    ExchangeError::Rejected {
        message: message.into(),
    }
}

fn address_after(message: &str, prefix: &str) -> Option<Address> {
    message.split_once(prefix)?.1.get(..42)?.parse().ok()
}

fn read_status(value: &Value) -> Status {
    known_status(value).unwrap_or_else(|| Status::Other(value.to_string()))
}

fn known_status(value: &Value) -> Option<Status> {
    match value.as_str() {
        Some("success") => return Some(Status::Success),
        Some("waitingForFill") => return Some(Status::WaitingForFill),
        Some("waitingForTrigger") => return Some(Status::WaitingForTrigger),
        _ => {}
    }
    let (kind, detail) = value.as_object()?.iter().next()?;
    let decimal = |key: &str| Decimal::from_str_exact(detail[key].as_str()?).ok();
    Some(match kind.as_str() {
        "error" => Status::Error(detail.as_str()?.into()),
        "resting" => Status::Resting {
            oid: detail["oid"].as_u64()?,
        },
        "filled" => Status::Filled {
            oid: detail["oid"].as_u64()?,
            total_size: decimal("totalSz")?,
            average_price: decimal("avgPx")?,
        },
        "running" => Status::TwapRunning {
            twap_id: detail["twapId"].as_u64()?,
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    //! The answers are what testnet sent for real requests, apart from the signer
    //! address and where noted.
    use super::*;
    use crate::{Action, Cancel, L1Request, Network, Signer, UserAction, UserRequest, WireDecimal};

    fn signer() -> Signer {
        Signer::from_bytes(&[7; 32]).unwrap()
    }

    fn cancels(count: usize) -> SignedRequest {
        let action = Action::Cancel {
            cancels: vec![Cancel { asset: 3, oid: 1 }; count],
            fast: false,
        };
        L1Request::new(action, 1).sign(&signer(), Network::Testnet)
    }

    fn transfer() -> SignedRequest {
        let amount: WireDecimal = "1".parse().unwrap();
        let action = UserAction::UsdClassTransfer {
            amount,
            to_perp: true,
        };
        UserRequest { action, nonce: 1 }.sign(&signer(), Network::Testnet)
    }

    fn rejected(request: &SignedRequest, message: &str) -> ExchangeError {
        let body = serde_json::json!({ "status": "err", "response": message }).to_string();
        request.read_response(200, &body).unwrap_err()
    }

    fn statuses(count: usize, list: &str) -> Result<Vec<Status>, ExchangeError> {
        let body = format!(
            r#"{{"status":"ok","response":{{"type":"order","data":{{"statuses":{list}}}}}}}"#
        );
        cancels(count).read_response(200, &body)
    }

    #[test]
    fn unapproved_signer_and_wrong_encoding_are_told_apart_by_the_address() {
        let signer = signer().address();
        let recovered: Address = "0xec0edbec402e072298e509940064eb1f024600b9"
            .parse()
            .unwrap();
        let message = |address| format!("User or API Wallet {address} does not exist.");
        for request in [cancels(1), transfer()] {
            assert_eq!(
                rejected(&request, &message(signer)),
                ExchangeError::UnknownSigner { signer }
            );
            assert_eq!(
                rejected(&request, &message(recovered)),
                ExchangeError::SignatureMismatch { signer, recovered }
            );
        }
    }

    #[test]
    fn missing_deposit_proves_a_wrong_encoding_only_for_user_actions() {
        let signer = signer().address();
        let recovered = crate::HexBytes([0x22; 20]);
        let message = |address| format!("Must deposit before performing actions. User: {address}");
        assert_eq!(
            rejected(&transfer(), &message(recovered)),
            ExchangeError::SignatureMismatch { signer, recovered }
        );
        for (request, address) in [(transfer(), signer), (cancels(1), recovered)] {
            let message = message(address);
            assert_eq!(
                rejected(&request, &message),
                ExchangeError::Rejected { message }
            );
        }
    }

    #[test]
    fn http_422_has_a_plain_text_body() {
        let body = "Failed to deserialize the JSON body into the target type";
        assert_eq!(
            cancels(1).read_response(422, body),
            Err(ExchangeError::Http {
                status: 422,
                body: body.into()
            })
        );
    }

    #[test]
    fn outer_error_is_the_first_layer() {
        for message in [
            "Action already expired",
            "Invalid nonce: duplicate nonce 1798165778803",
            "Vault not registered: 0x1111111111111111111111111111111111111111",
        ] {
            assert_eq!(
                rejected(&cancels(1), message),
                ExchangeError::Rejected {
                    message: message.into()
                }
            );
        }
    }

    #[test]
    fn item_error_is_the_second_layer_under_an_outer_ok() {
        let message = "Insufficient margin to place order. asset=3";
        assert_eq!(
            statuses(
                2,
                &format!(r#"[{{"resting":{{"oid":67771812640}}}},{{"error":"{message}"}}]"#)
            ),
            Ok(vec![
                Status::Resting {
                    oid: 67_771_812_640
                },
                Status::Error(message.into())
            ])
        );
    }

    #[test]
    fn single_error_for_a_batch_applies_to_every_item() {
        assert_eq!(
            statuses(3, r#"[{"error":"no"}]"#),
            Ok(vec![Status::Error("no".into()); 3])
        );
    }

    #[test]
    fn answer_that_does_not_match_the_request_is_unreadable() {
        for body in [
            "",
            "ok",
            r#"{"status":"ok"}"#,
            r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
        ] {
            assert_eq!(
                cancels(2).read_response(200, body),
                Err(ExchangeError::Unreadable { body: body.into() }),
                "{body}"
            );
        }
    }

    /// Both shapes are from the exchange endpoint page of the documentation.
    #[test]
    fn reads_fills_cancels_and_twaps() {
        assert_eq!(
            statuses(
                3,
                r#"[{"filled":{"totalSz":"0.02","avgPx":"1891.4","oid":77747314}},"success","waitingForFill"]"#
            ),
            Ok(vec![
                Status::Filled {
                    oid: 77_747_314,
                    total_size: Decimal::new(2, 2),
                    average_price: Decimal::new(18914, 1),
                },
                Status::Success,
                Status::WaitingForFill,
            ])
        );
        assert_eq!(
            statuses(1, r#"["waitingForTrigger"]"#),
            Ok(vec![Status::WaitingForTrigger])
        );
        let twap = |status: &str| {
            let body = format!(
                r#"{{"status":"ok","response":{{"type":"twapOrder","data":{{"status":{status}}}}}}}"#
            );
            cancels(1).read_response(200, &body)
        };
        assert_eq!(
            twap(r#"{"running":{"twapId":77738308}}"#),
            Ok(vec![Status::TwapRunning {
                twap_id: 77_738_308
            }])
        );
        let message = "TWAP order value too small. Min is $100.";
        assert_eq!(
            twap(&format!(r#"{{"error":"{message}"}}"#)),
            Ok(vec![Status::Error(message.into())])
        );
    }

    #[test]
    fn plain_acknowledgement_has_no_status() {
        let body = r#"{"status":"ok","response":{"type":"default"}}"#;
        assert_eq!(transfer().read_response(200, body), Ok(Vec::new()));
    }
}
