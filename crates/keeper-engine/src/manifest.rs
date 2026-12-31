//! The strategy manifest: what a strategy declares about itself before it runs.
//!
//! The format is `protocol/manifest/strategy-manifest.schema.json`; the rules a
//! schema cannot express are in the README next to it. Reading a [`Manifest`]
//! checks everything the engine relies on.

use std::collections::{BTreeSet, HashSet};
use std::fmt;

use keeper_events::{CandleInterval, Decimal, IntentKind, decimal};
use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serializer, ser::SerializeMap};
use serde_json::{Map, Value};

/// The interface this engine implements.
const INTERFACE: &str = "sigla:strategy@0.2.0";
const MANIFEST_VERSION: u32 = 1;
/// JavaScript has all integers up to here.
const LARGEST_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidManifest(String);

impl InvalidManifest {
    pub(crate) fn new(reason: impl fmt::Display) -> Self {
        Self(reason.to_string())
    }
}

impl fmt::Display for InvalidManifest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid manifest: {}", self.0)
    }
}

impl std::error::Error for InvalidManifest {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidParams(String);

impl fmt::Display for InvalidParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid parameters: {}", self.0)
    }
}

impl std::error::Error for InvalidParams {}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    manifest_version: u32,
    pub id: String,
    pub version: String,
    pub publisher: String,
    pub title: String,
    pub description: String,
    interface: String,
    markets: Vec<Market>,
    intents: BTreeSet<IntentKind>,
    params: Vec<Param>,
    pub backtest: Backtest,
    pub builder_fee: BuilderFee,
    /// May the user accept a position change and resume?
    #[serde(default = "allow_recovery")]
    pub resume_after_position_change: bool,
    /// Deliver a filled opening IOC's terminal report after its fills.
    #[serde(default)]
    pub wait_for_ioc_fills: bool,
    /// The component exports the independent recovery interface.
    #[serde(default)]
    pub recovery: bool,
}

const fn allow_recovery() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Market {
    market: MarketRef,
    channels: Vec<Channel>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MarketRef {
    Coin(String),
    Param(String),
}

/// A kind of market data a strategy wants.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Channel {
    /// Wants `CandleClosed`.
    Candle { interval: CandleInterval },
    /// Wants `Quote`, at most once per this many milliseconds.
    Quote { min_interval_ms: u64 },
}

/// How faithful a backtest can be.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "fidelity", rename_all = "snake_case", deny_unknown_fields)]
pub enum Backtest {
    Candles { interval: CandleInterval },
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuilderFee {
    pub tier: FeeTier,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeeTier {
    Standard,
    Reduced,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "ParamJson")]
struct Param {
    name: String,
    kind: ParamKind,
    default: Option<Value>,
}

#[derive(Clone, Debug)]
enum ParamKind {
    Market,
    Decimal {
        min: Option<Decimal>,
        max: Option<Decimal>,
    },
    /// A count, or a time in seconds.
    Integer {
        min: Option<i64>,
        max: Option<i64>,
    },
    Boolean,
    Choice {
        options: Vec<String>,
    },
}

/// All members a parameter can have, whatever its type.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ParamJson {
    name: String,
    #[serde(rename = "type")]
    kind: ParamType,
    #[serde(default, deserialize_with = "present")]
    min: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    max: Option<Value>,
    options: Option<Vec<ChoiceOption>>,
    #[serde(default, deserialize_with = "present")]
    default: Option<Value>,
    // For the forms of the app.
    #[serde(rename = "title")]
    _title: String,
    #[serde(rename = "description")]
    _description: Option<String>,
    #[serde(rename = "unit")]
    _unit: Option<String>,
}

/// Keeps a `null`, which would otherwise pass for a member that was left out.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ParamType {
    Market,
    Decimal,
    Integer,
    Duration,
    Boolean,
    Choice,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChoiceOption {
    value: String,
    #[serde(rename = "title")]
    _title: String,
}

impl TryFrom<ParamJson> for Param {
    type Error = String;

    fn try_from(json: ParamJson) -> Result<Self, String> {
        fn bound<T>(
            value: Option<&Value>,
            read: impl Fn(&Value) -> Option<T>,
        ) -> Result<Option<T>, String> {
            value
                .map(|value| read(value).ok_or_else(|| format!("{value} is not a bound")))
                .transpose()
        }
        let decimal = |value: &Value| decimal::parse(value.as_str()?).ok();

        let kind = match json.kind {
            ParamType::Market => ParamKind::Market,
            ParamType::Decimal => ParamKind::Decimal {
                min: bound(json.min.as_ref(), decimal)?,
                max: bound(json.max.as_ref(), decimal)?,
            },
            ParamType::Integer => ParamKind::Integer {
                min: bound(json.min.as_ref(), Value::as_i64)?,
                max: bound(json.max.as_ref(), Value::as_i64)?,
            },
            ParamType::Duration => ParamKind::Integer {
                min: match bound(json.min.as_ref(), Value::as_i64)? {
                    Some(min) if min < 1 => return Err(format!("{min} seconds is no duration")),
                    min => min.or(Some(1)),
                },
                max: bound(json.max.as_ref(), Value::as_i64)?,
            },
            ParamType::Boolean => ParamKind::Boolean,
            ParamType::Choice => ParamKind::Choice {
                options: json
                    .options
                    .ok_or("a choice needs options")?
                    .into_iter()
                    .map(|option| option.value)
                    .collect(),
            },
        };
        Ok(Self {
            name: json.name,
            kind,
            default: json.default,
        })
    }
}

/// What a deployment may do, with the markets its parameters name filled in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declared {
    pub markets: Vec<DeclaredMarket>,
    pub intents: BTreeSet<IntentKind>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclaredMarket {
    pub market: String,
    pub channels: Vec<Channel>,
}

impl Declared {
    #[must_use]
    pub fn wants_candles(&self, market: &str, interval: CandleInterval) -> bool {
        self.wants(market, |channel| *channel == Channel::Candle { interval })
    }

    pub(crate) fn wants_quotes(&self, market: &str) -> bool {
        self.wants(market, |channel| matches!(channel, Channel::Quote { .. }))
    }

    fn wants(&self, market: &str, channel: impl Fn(&Channel) -> bool) -> bool {
        self.markets
            .iter()
            .any(|entry| entry.market == market && entry.channels.iter().any(&channel))
    }
}

impl Manifest {
    pub fn read(json: &str) -> Result<Self, InvalidManifest> {
        let manifest: Self = serde_json::from_str(json).map_err(InvalidManifest::new)?;
        manifest.check().map_err(InvalidManifest)?;
        Ok(manifest)
    }

    fn check(&self) -> Result<(), String> {
        if self.manifest_version != MANIFEST_VERSION {
            return Err(format!("unknown version {}", self.manifest_version));
        }
        if self.interface != INTERFACE {
            return Err(format!(
                "the strategy needs {}, this engine has {INTERFACE}",
                self.interface
            ));
        }
        if self.markets.is_empty() {
            return Err("no markets".into());
        }

        let mut names = HashSet::new();
        for param in &self.params {
            let name = &param.name;
            if !names.insert(name) {
                return Err(format!("parameter {name} is declared twice"));
            }
            let contradict = match &param.kind {
                ParamKind::Decimal { min, max } => min.zip(*max).is_some_and(|(a, b)| a > b),
                ParamKind::Integer { min, max } => min.zip(*max).is_some_and(|(a, b)| a > b),
                ParamKind::Market | ParamKind::Boolean | ParamKind::Choice { .. } => false,
            };
            if contradict {
                return Err(format!("the bounds of {name} contradict"));
            }
            if let Some(default) = &param.default {
                param
                    .check(default)
                    .map_err(|reason| format!("the default of {name} {reason}"))?;
            }
        }
        for entry in &self.markets {
            for channel in &entry.channels {
                if let Channel::Quote { min_interval_ms } = channel
                    && !(100..=3_600_000).contains(min_interval_ms)
                {
                    return Err(format!("quotes every {min_interval_ms} ms"));
                }
            }
            if let MarketRef::Coin(coin) = &entry.market
                && !is_market(coin)
            {
                return Err(format!("{coin:?} is not a market"));
            }
            if let MarketRef::Param(name) = &entry.market
                && !self
                    .params
                    .iter()
                    .any(|param| param.name == *name && matches!(param.kind, ParamKind::Market))
            {
                return Err(format!("{name} is not a market parameter"));
            }
        }
        Ok(())
    }

    /// Fills in the defaults and gives the text that goes to the strategy.
    ///
    /// The text is what the user approves by its hash, so it is made in one
    /// place only and never rewritten afterwards.
    pub fn complete_params(&self, json: &str) -> Result<String, InvalidParams> {
        let mut values = object(json)?;
        for param in &self.params {
            if let (None, Some(default)) = (values.get(&param.name), &param.default) {
                values.insert(param.name.clone(), default.clone());
            }
        }
        self.check_params(&values)?;

        // In the order of the manifest. The order of a `serde_json::Map`
        // depends on how the library was compiled.
        let mut text = Vec::new();
        let mut serializer = serde_json::Serializer::new(&mut text);
        let mut write = || {
            let mut map = serializer.serialize_map(Some(self.params.len()))?;
            for param in &self.params {
                map.serialize_entry(&param.name, &values[&param.name])?;
            }
            map.end()
        };
        write().map_err(|error| InvalidParams(error.to_string()))?;
        String::from_utf8(text).map_err(|error| InvalidParams(error.to_string()))
    }

    /// What a deployment with these parameters may do. The parameters have to be
    /// complete.
    pub fn declared(&self, params: &str) -> Result<Declared, InvalidParams> {
        let values = object(params)?;
        self.check_params(&values)?;
        let markets = self
            .markets
            .iter()
            .map(|entry| DeclaredMarket {
                market: match &entry.market {
                    MarketRef::Coin(coin) => coin.clone(),
                    // Checked above to be a text.
                    MarketRef::Param(name) => values[name].as_str().unwrap_or_default().to_owned(),
                },
                channels: entry.channels.clone(),
            })
            .collect();
        Ok(Declared {
            markets,
            intents: self.intents.clone(),
        })
    }

    fn check_params(&self, values: &Map<String, Value>) -> Result<(), InvalidParams> {
        for param in &self.params {
            let name = &param.name;
            let value = values
                .get(name)
                .ok_or_else(|| InvalidParams(format!("{name} is missing")))?;
            param
                .check(value)
                .map_err(|reason| InvalidParams(format!("{name} {reason}")))?;
        }
        match values
            .keys()
            .find(|key| self.params.iter().all(|param| param.name != **key))
        {
            Some(unknown) => Err(InvalidParams(format!("there is no {unknown}"))),
            None => Ok(()),
        }
    }
}

impl Param {
    fn check(&self, value: &Value) -> Result<(), String> {
        fn within<T: PartialOrd + fmt::Display>(
            value: &T,
            min: Option<&T>,
            max: Option<&T>,
        ) -> Result<(), String> {
            if let Some(min) = min.filter(|min| value < *min) {
                return Err(format!("is below {min}"));
            }
            if let Some(max) = max.filter(|max| value > *max) {
                return Err(format!("is above {max}"));
            }
            Ok(())
        }

        match &self.kind {
            ParamKind::Market => match value.as_str() {
                Some(market) if is_market(market) => Ok(()),
                _ => Err("is not a market".into()),
            },
            ParamKind::Decimal { min, max } => {
                let text = value.as_str().ok_or("is not a text")?;
                let value = decimal::parse(text).map_err(|error| format!("is wrong: {error}"))?;
                within(&value, min.as_ref(), max.as_ref())
            }
            ParamKind::Integer { min, max } => {
                let value = value.as_i64().ok_or("is not a whole number")?;
                if value.unsigned_abs() > LARGEST_INTEGER {
                    return Err("is too large".into());
                }
                within(&value, min.as_ref(), max.as_ref())
            }
            ParamKind::Boolean if value.is_boolean() => Ok(()),
            ParamKind::Boolean => Err("is not true or false".into()),
            ParamKind::Choice { options } => {
                if options.iter().any(|option| value == option) {
                    Ok(())
                } else {
                    Err("is not one of the options".into())
                }
            }
        }
    }
}

fn is_market(text: &str) -> bool {
    (1..=64).contains(&text.chars().count())
}

fn object(json: &str) -> Result<Map<String, Value>, InvalidParams> {
    serde_json::from_str::<Object>(json)
        .map(|Object(members)| members)
        .map_err(|error| InvalidParams(error.to_string()))
}

/// Without a name that appears twice. Other programs could take the other value.
struct Object(Map<String, Value>);

impl<'de> Deserialize<'de> for Object {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Members;

        impl<'de> Visitor<'de> for Members {
            type Value = Object;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Object, A::Error> {
                let mut members = Map::new();
                while let Some((name, value)) = access.next_entry::<String, Value>()? {
                    if members.contains_key(&name) {
                        return Err(A::Error::custom(format!("{name} is there twice")));
                    }
                    members.insert(name, value);
                }
                Ok(Object(members))
            }
        }

        deserializer.deserialize_map(Members)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const DCA: &str = include_str!("../../../strategies/dca/manifest.json");

    fn dca() -> Manifest {
        Manifest::read(DCA).unwrap()
    }

    /// The same mistakes that the schema and its rules refuse in
    /// `keeper-strategy-sdk/tests/manifest.rs`.
    #[test]
    fn refuses_a_broken_manifest() {
        for (pointer, value) in [
            ("/params/1/min", json!(11)),
            ("/params/1/min", json!("1e3")),
            ("/params/1/min", json!(null)),
            ("/params/3/min", json!(0)),
            ("/markets/0/market", json!({ "coin": "" })),
            (
                "/markets/0/channels/0",
                json!({ "type": "quote", "min_interval_ms": 0 }),
            ),
            ("/params/1/type", json!("number")),
            ("/intents/0", json!("withdraw")),
            ("/markets", json!([])),
            ("/markets/0/channels/0/interval", json!("2m")),
            ("/backtest", json!({ "fidelity": "candles" })),
            ("/builder_fee/tier", json!("5 bps")),
            ("/manifest_version", json!(2)),
            ("/interface", json!("sigla:strategy@0.1.0")),
            ("/markets/0/market/param", json!("total_amount")),
            ("/params/1/name", json!("market")),
            ("/params/3/default", json!(59)),
            ("/params/4/max", json!("0.4")),
        ] {
            let mut manifest: Value = serde_json::from_str(DCA).unwrap();
            *manifest.pointer_mut(pointer).unwrap() = value.clone();
            assert!(
                Manifest::read(&manifest.to_string()).is_err(),
                "{pointer} = {value}"
            );
        }
    }

    #[test]
    fn completes_the_parameters_in_the_order_of_the_manifest() {
        let params = r#"{ "total_amount": "100", "amount_per_purchase": "25.0", "market": "BTC" }"#;
        let complete = dca().complete_params(params).unwrap();
        assert_eq!(
            complete,
            r#"{"market":"BTC","amount_per_purchase":"25.0","total_amount":"100","interval":86400,"max_slippage":"0.5"}"#
        );

        let declared = dca().declared(&complete).unwrap();
        assert_eq!(declared.markets.len(), 1);
        assert!(declared.wants_candles("BTC", CandleInterval::M1));
        assert!(!declared.wants_candles("BTC", CandleInterval::H1));
        assert!(!declared.wants_quotes("BTC"));
    }

    #[test]
    fn refuses_wrong_parameters() {
        let good = json!({ "market": "BTC", "amount_per_purchase": "25", "total_amount": "100" });
        dca().complete_params(&good.to_string()).unwrap();
        for (name, value) in [
            ("market", json!("")),
            ("market", json!(null)),
            ("amount_per_purchase", json!("10.99")),
            ("amount_per_purchase", json!(25)),
            ("total_amount", json!("1e3")),
            ("interval", json!(59)),
            ("interval", json!("60")),
            ("max_slippage", json!("5.01")),
            ("surprise", json!(1)),
        ] {
            let mut bad = good.clone();
            bad[name] = value.clone();
            assert!(
                dca().complete_params(&bad.to_string()).is_err(),
                "{name} = {value}"
            );
        }
        // Without its defaults, a set of parameters is not complete.
        assert!(dca().declared(&good.to_string()).is_err());
    }
}
