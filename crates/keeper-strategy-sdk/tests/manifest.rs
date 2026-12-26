//! Checks the manifest schema, every manifest in `strategies/`, and that the
//! schema and the documentation keep up with the WIT interface.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use rust_decimal::Decimal;
use serde_json::{Value, json};
use wit_parser::{Resolve, TypeDefKind};

const SCHEMA: &str = "protocol/manifest/strategy-manifest.schema.json";

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: impl AsRef<Path>) -> String {
    let path = repository().join(path);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn read_json(path: impl AsRef<Path>) -> Value {
    serde_json::from_str(&read(path)).expect("valid JSON")
}

fn dca() -> Value {
    read_json("strategies/dca/manifest.json")
}

fn schema_errors(manifest: &Value) -> Vec<String> {
    jsonschema::validator_for(&read_json(SCHEMA))
        .expect("the schema is valid")
        .iter_errors(manifest)
        .map(|error| format!("{}: {error}", error.instance_path()))
        .collect()
}

fn array<'a>(value: &'a Value, member: &str) -> &'a Vec<Value> {
    value[member].as_array().expect("the schema requires it")
}

/// The value of a `min`, `max` or `default` that can be compared.
fn number(param: &Value, member: &str) -> Option<Decimal> {
    match param.get(member)? {
        Value::String(text) if param["type"] == "decimal" => {
            Some(Decimal::from_str_exact(text).expect("the schema requires it"))
        }
        Value::Number(integer) => Some(integer.as_i64().expect("the schema requires it").into()),
        _ => None,
    }
}

/// The rules from protocol/manifest/README.md that a schema cannot express.
fn rule_errors(manifest: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    let mut types = HashMap::new();
    for param in array(manifest, "params") {
        if types.insert(&param["name"], &param["type"]).is_some() {
            errors.push(format!("parameter {} is declared twice", param["name"]));
        }
        let bounds = ["min", "default", "max"].map(|member| number(param, member));
        if !bounds.iter().flatten().is_sorted() {
            errors.push(format!("the bounds of {} contradict", param["name"]));
        }
        if let (Some(options), Some(default)) = (param.get("options"), param.get("default")) {
            let options = options.as_array().expect("the schema requires it");
            if !options.iter().any(|option| option["value"] == *default) {
                errors.push(format!("{default} is not an option of {}", param["name"]));
            }
        }
    }
    for entry in array(manifest, "markets") {
        if let Some(param) = entry["market"].get("param")
            && types.get(param).is_none_or(|kind| **kind != "market")
        {
            errors.push(format!("{param} is not a market parameter"));
        }
    }
    errors
}

/// The case names of a variant in the WIT interface.
fn wit_cases(resolve: &Resolve, variant: &str) -> BTreeSet<String> {
    let (_, ty) = resolve
        .types
        .iter()
        .find(|(_, ty)| ty.name.as_deref() == Some(variant))
        .expect("the type exists");
    let TypeDefKind::Variant(variant) = &ty.kind else {
        panic!("{variant} is not a variant");
    };
    variant.cases.iter().map(|case| case.name.clone()).collect()
}

fn wit() -> (Resolve, String) {
    let mut resolve = Resolve::default();
    let (package, _) = resolve
        .push_dir(repository().join("protocol/wit"))
        .expect("the WIT package is valid");
    let name = resolve.packages[package].name.to_string();
    (resolve, name)
}

#[test]
fn the_schema_is_valid_and_has_no_floats() {
    fn number_types(value: &Value) -> usize {
        match value {
            Value::Object(members) => {
                usize::from(members.get("type").is_some_and(|ty| *ty == "number"))
                    + members.values().map(number_types).sum::<usize>()
            }
            Value::Array(items) => items.iter().map(number_types).sum(),
            _ => 0,
        }
    }

    let schema = read_json(SCHEMA);
    jsonschema::meta::validate(&schema).expect("follows JSON Schema 2020-12");
    assert_eq!(
        number_types(&schema),
        0,
        "use a decimal string or an integer"
    );
}

#[test]
fn every_strategy_has_a_valid_manifest() {
    let (_, interface) = wit();
    for entry in std::fs::read_dir(repository().join("strategies")).expect("the directory exists") {
        let path = entry.expect("readable").path();
        if !path.is_dir() {
            continue;
        }
        let path = path.join("manifest.json");
        let manifest = read_json(&path);
        assert_eq!(schema_errors(&manifest), [""; 0], "{}", path.display());
        assert_eq!(rule_errors(&manifest), [""; 0], "{}", path.display());
        assert_eq!(manifest["interface"], interface, "{}", path.display());
    }
}

#[test]
fn broken_manifests_are_refused() {
    assert_eq!(schema_errors(&dca()), [""; 0]);
    let broken = [
        ("/params/1/min", json!(11)),
        ("/params/1/min", json!("1e3")),
        ("/params/1/type", json!("number")),
        ("/intents/0", json!("withdraw")),
        ("/markets", json!([])),
        ("/markets/0/channels/0/interval", json!("2m")),
        ("/backtest", json!({ "fidelity": "candles" })),
        ("/builder_fee/tier", json!("5 bps")),
        ("/manifest_version", json!(2)),
    ];
    for (pointer, value) in broken {
        let mut manifest = dca();
        *manifest.pointer_mut(pointer).expect("the member exists") = value.clone();
        assert_ne!(schema_errors(&manifest), [""; 0], "{pointer} = {value}");
    }

    for (pointer, value) in [
        ("/markets/0/market/param", json!("total_amount")),
        ("/params/1/name", json!("market")),
        ("/params/3/default", json!(59)),
        ("/params/4/max", json!("0.4")),
    ] {
        let mut manifest = dca();
        *manifest.pointer_mut(pointer).expect("the member exists") = value.clone();
        assert_eq!(schema_errors(&manifest), [""; 0], "{pointer} = {value}");
        assert_ne!(rule_errors(&manifest), [""; 0], "{pointer} = {value}");
    }
}

#[test]
fn the_schema_and_the_documentation_follow_the_wit() {
    let (resolve, _) = wit();
    let intents = wit_cases(&resolve, "intent");
    let events = wit_cases(&resolve, "event-payload");

    let schema = read_json(SCHEMA);
    let declared: BTreeSet<_> = array(&schema["properties"]["intents"]["items"], "enum")
        .iter()
        .map(|name| name.as_str().expect("a string").to_owned())
        .collect();
    assert_eq!(declared, intents, "{SCHEMA} lists the intents of the WIT");

    let documented: BTreeSet<_> = read("protocol/wit/README.md")
        .lines()
        .filter_map(|line| line.strip_prefix("### `")?.strip_suffix('`'))
        .map(str::to_owned)
        .collect();
    let expected: BTreeSet<_> = intents.union(&events).cloned().collect();
    assert_eq!(
        documented, expected,
        "one `###` heading per event and intent"
    );
}
