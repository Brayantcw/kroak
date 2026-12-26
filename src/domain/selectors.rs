use serde_json::Value;
use std::collections::BTreeMap;

pub fn query(labels: &BTreeMap<String, String>) -> String {
    labels.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",")
}

/// An empty Service selector does not select pods.
pub fn matches(selector: Option<&Value>, labels: Option<&Value>) -> bool {
    let Some(want) = selector.and_then(Value::as_object).filter(|s| !s.is_empty()) else { return false };
    want.iter().all(|(k, v)| labels.and_then(|l| l.get(k)) == Some(v))
}

/// Compact watch rows store equality selectors as comma-separated pairs.
pub fn matches_pairs(selector: &str, labels: &str) -> bool {
    !selector.is_empty() && selector.split(',').all(|pair| labels.split(',').any(|label| label == pair))
}

/// An empty LabelSelector selects everything in scope.
pub fn selects(selector: &Value, labels: Option<&Value>) -> bool {
    let label = |k: &str| labels.and_then(|l| l.get(k)).and_then(Value::as_str);
    let plain = selector["matchLabels"].as_object().into_iter().flatten().all(|(k, v)| label(k) == v.as_str());
    plain
        && selector["matchExpressions"].as_array().into_iter().flatten().all(|e| {
            let Some(key) = e["key"].as_str() else { return false };
            let have = label(key);
            let listed = have.is_some_and(|h| e["values"].as_array().is_some_and(|vs| vs.iter().any(|v| v == h)));
            match e["operator"].as_str() {
                Some("In") => listed,
                Some("NotIn") => !listed,
                Some("Exists") => have.is_some(),
                Some("DoesNotExist") => have.is_none(),
                _ => false,
            }
        })
}
