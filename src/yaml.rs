//! Fetching one object and preparing it for display.

use crate::k8s::{
    actions::Subject,
    dynamic,
    error::{ResourceError, ResourceResult},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use kube::Client;
use serde_json::Value;

/// Reads the live object; the table only has a summary of it.
pub async fn fetch(client: Client, s: &Subject) -> ResourceResult<Value> {
    let resource = s.kind.resource();
    let object = dynamic(client, s.kind, &s.ns).get(&s.name).await?;
    let mut value = serde_json::to_value(object)?;
    if value.get("kind").is_none_or(Value::is_null) {
        value["kind"] = resource.kind.into();
        value["apiVersion"] = resource.api_version.into();
    }
    Ok(value)
}

pub fn to_text(v: &Value) -> ResourceResult<String> {
    serde_saphyr::to_string(v).map_err(|e| ResourceError::RenderYaml(Box::new(e)))
}

pub fn parse(text: &str) -> ResourceResult<Value> {
    serde_saphyr::from_str(text).map_err(|e| ResourceError::ParseYaml(Box::new(e)))
}

pub fn render(object: &Value, managed_fields: bool, reveal: bool) -> Vec<String> {
    let mut v = object.clone();
    if !managed_fields && let Some(m) = v["metadata"].as_object_mut() {
        m.remove("managedFields");
    }
    if v["kind"] == "Secret" {
        prepare_secret(&mut v, reveal);
    }
    match to_text(&v) {
        Ok(text) => text.lines().map(|l| l.replace('\t', "    ")).collect(),
        Err(e) => vec![format!("# could not render as YAML: {e}")],
    }
}

fn prepare_secret(v: &mut Value, reveal: bool) {
    for value in v.get_mut("data").and_then(Value::as_object_mut).into_iter().flat_map(|d| d.values_mut()) {
        let bytes = BASE64_STANDARD.decode(value.as_str().unwrap_or("")).unwrap_or_default();
        *value = match String::from_utf8(bytes) {
            _ if !reveal => "<hidden>".into(),
            Ok(text) => text.into(),
            Err(e) => format!("<binary, {} bytes>", e.as_bytes().len()).into(),
        };
    }
    // `kubectl apply` keeps a full copy of the secret in this annotation.
    if !reveal && let Some(a) = v["metadata"]["annotations"].as_object_mut() {
        for (k, value) in a.iter_mut() {
            if k.ends_with("/last-applied-configuration") {
                *value = "<hidden>".into();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn secrets_are_hidden_until_revealed() {
        let s = json!({"apiVersion": "v1", "kind": "Secret", "data": {"pw": "aHVudGVyMg=="},
            "metadata": {"name": "s", "managedFields": [{"manager": "kubectl"}], "annotations": {
                "kubectl.kubernetes.io/last-applied-configuration": "{\"data\":\"aHVudGVyMg==\"}"}}});
        let hidden = render(&s, false, false).join("\n");
        assert!(!hidden.contains("aHVudGVyMg") && !hidden.contains("hunter2") && !hidden.contains("managedFields"));
        assert!(render(&s, true, true).join("\n").contains("pw: hunter2"));
    }
}
