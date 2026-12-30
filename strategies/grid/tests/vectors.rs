//! The published examples must match the same calculation used on deployment.

use keeper_strategy_grid::estimate;
use serde_json::Value;

fn large_short_grid(stop_loss: &str) -> String {
    let vectors: Value = serde_json::from_str(include_str!("../vectors.json")).unwrap();
    let mut params = vectors["vectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["case"] == "capped_drawdown")
        .unwrap()["input"]
        .clone();
    params["lower"] = "0.000001".into();
    params["upper"] = "0.000003".into();
    params["market_size_decimals"] = 0.into();
    params["investment"] = "1000000000000".into();
    params["stop_loss"] = stop_loss.into();
    params.to_string()
}

#[test]
fn a_short_grid_rejects_an_unrepresentable_stop_value() {
    assert_eq!(
        estimate(&large_short_grid("1000000000000")).unwrap_err(),
        "The stop value is too large to calculate liquidation"
    );
}

#[test]
fn a_short_grid_rejects_an_unrepresentable_scaled_loss() {
    assert_eq!(
        estimate(&large_short_grid("10000000000")).unwrap_err(),
        "The stop value is too large to calculate liquidation"
    );
}

#[test]
fn both_directions_match_the_published_vectors() {
    let file: Value = serde_json::from_str(include_str!("../vectors.json")).unwrap();
    assert_eq!(file["version"], 1);
    for case in file["vectors"].as_array().unwrap() {
        let result = estimate(&case["input"].to_string());
        if let Some(error) = case["error"].as_str() {
            assert_eq!(result.unwrap_err(), error, "{}", case["case"]);
        } else {
            let estimate = result.unwrap_or_else(|reason| panic!("{}: {reason}", case["case"]));
            assert_eq!(
                serde_json::to_value(estimate).unwrap(),
                case["output"],
                "{}",
                case["case"]
            );
        }
    }
}

#[test]
fn a_preview_refuses_inexact_or_non_decimal_inputs() {
    let vectors: Value = serde_json::from_str(include_str!("../vectors.json")).unwrap();
    let mut params = vectors["vectors"][0]["input"].clone();
    for bad in [
        "1e2",
        "+100",
        "99.99999999999999999999999999999999999999999",
    ] {
        params["lower"] = Value::String(bad.to_owned());
        assert!(estimate(&params.to_string()).is_err(), "{bad}");
    }
}
