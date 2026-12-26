//! A readable summary of any object: who it is, what it runs, its conditions
//! and recent events. Works for custom resources too.

use super::{actions::Subject, client::explain, dynamic, kinds::Kind};
use crate::{store::write_age, yaml};
use kube::{Client, api::ListParams};
use serde_json::Value;

pub async fn describe(client: Client, s: Subject) -> super::error::ResourceResult<Vec<String>> {
    let object = yaml::fetch(client.clone(), &s).await?;
    let uid = object["metadata"]["uid"].as_str().unwrap_or("");
    let params = ListParams::default().fields(&format!("involvedObject.uid={uid}")).limit(200);
    // Events about cluster-wide objects, such as nodes, live in any namespace.
    let events = dynamic(client, Kind::Events, &s.ns).list(&params).await;
    let events = events.map(|l| l.items.into_iter().map(|e| e.data).collect()).map_err(|e| explain(&e));
    Ok(render(&object, events, jiff::Timestamp::now().as_second()))
}

struct Doc {
    lines: Vec<String>,
    now: i64,
}

impl Doc {
    fn section(&mut self, title: &str) {
        self.lines.push(String::new());
        self.lines.push(format!("{title}:"));
    }

    fn field(&mut self, indent: usize, name: &str, value: impl AsRef<str>) {
        let value = value.as_ref();
        if !value.is_empty() {
            let width = 18usize.saturating_sub(indent);
            self.lines.push(format!("{:indent$}{:<width$} {value}", "", format!("{name}:")).replace('\n', " "));
        }
    }

    fn age(&self, time: &str) -> String {
        let mut out = String::new();
        let then = time.parse::<jiff::Timestamp>().map_or(0, |t| t.as_second());
        write_age(&mut out, then, self.now);
        out
    }

    fn since(&self, time: &str) -> String {
        if time.is_empty() { String::new() } else { format!("{time} ({} ago)", self.age(time)) }
    }

    fn yaml(&mut self, indent: usize, v: &Value) {
        let text = yaml::to_text(v).unwrap_or_default();
        self.lines.extend(text.lines().map(|l| format!("{:indent$}{}", "", l.replace('\t', "    "))));
    }
}

fn st<'a>(v: &'a Value, path: &str) -> &'a str {
    v.pointer(path).and_then(Value::as_str).unwrap_or("")
}

fn arr<'a>(v: &'a Value, path: &str) -> &'a [Value] {
    v.pointer(path).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// Any scalar as text.
fn text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        v => v.to_string(),
    }
}

/// `{a: 1, b: 2}` as `a=1, b=2`.
fn pairs(v: &Value) -> String {
    let all = v.as_object().into_iter().flatten().map(|(k, v)| format!("{k}={}", text(v)));
    all.collect::<Vec<_>>().join(", ")
}

fn render(o: &Value, events: Result<Vec<Value>, String>, now: i64) -> Vec<String> {
    let mut d = Doc { lines: vec![], now };
    let meta = &o["metadata"];
    let kind = st(o, "/kind");
    d.field(0, "Name", st(meta, "/name"));
    d.field(0, "Namespace", st(meta, "/namespace"));
    d.field(0, "Kind", format!("{kind} ({})", st(o, "/apiVersion")));
    d.field(0, "Created", d.since(st(meta, "/creationTimestamp")));
    d.field(0, "Deleting", d.since(st(meta, "/deletionTimestamp")));
    for owner in arr(meta, "/ownerReferences") {
        d.field(0, "Owned by", format!("{}/{}", st(owner, "/kind"), st(owner, "/name")));
    }
    for (title, map) in [("Labels", &meta["labels"]), ("Annotations", &meta["annotations"])] {
        for (i, (k, v)) in map.as_object().into_iter().flatten().enumerate() {
            // A copy of the whole object, secrets included.
            if k.ends_with("/last-applied-configuration") {
                continue;
            }
            let v: String = text(v).chars().take(200).collect();
            d.field(0, if i == 0 { title } else { "" }, format!("{k}={v}"));
        }
    }
    // Without a title, the padding still needs no colon.
    for l in &mut d.lines {
        if let Some(rest) = l.strip_prefix(':') {
            *l = format!(" {rest}");
        }
    }

    match kind {
        "Pod" => pod(&mut d, o),
        "Secret" | "ConfigMap" => {
            d.field(0, "Type", st(o, "/type"));
            d.section("Data");
            for (k, v) in ["data", "binaryData"].iter().flat_map(|f| o[*f].as_object().into_iter().flatten()) {
                let raw = v.as_str().unwrap_or("");
                // Secrets are base64: 4 characters hold 3 bytes.
                let encoded = kind == "Secret";
                let size = if encoded { raw.trim_end_matches('=').len() * 3 / 4 } else { raw.len() };
                d.lines.push(format!("  {k}: {size} bytes"));
            }
        }
        _ => {
            if !o["spec"].is_null() {
                d.section("Spec");
                d.yaml(2, &o["spec"]);
            }
            let mut status = o["status"].clone();
            if let Some(s) = status.as_object_mut() {
                s.remove("conditions");
                s.remove("images");
                if !s.is_empty() {
                    d.section("Status");
                    d.yaml(2, &status);
                }
            }
        }
    }

    let conditions = arr(o, "/status/conditions");
    if !conditions.is_empty() {
        d.section("Conditions");
        for c in conditions {
            let at = [st(c, "/lastTransitionTime"), st(c, "/lastUpdateTime")].into_iter().find(|t| !t.is_empty());
            let why = [st(c, "/reason"), st(c, "/message")].into_iter().filter(|s| !s.is_empty());
            let why = why.collect::<Vec<_>>().join(": ").replace('\n', " ");
            let age = d.age(at.unwrap_or(""));
            d.lines.push(format!("  {:<28} {:<8} {age:<7} {why}", st(c, "/type"), st(c, "/status")));
        }
    }

    d.section("Events");
    match events {
        Err(e) => d.lines.push(format!("  could not read events: {e}")),
        Ok(list) if list.is_empty() => d.lines.push("  none recorded recently".into()),
        Ok(mut list) => {
            let seen = |e: &Value| {
                let times = ["/series/lastObservedTime", "/lastTimestamp", "/eventTime"];
                times.iter().map(|p| st(e, p)).find(|t| !t.is_empty()).unwrap_or("").to_string()
            };
            list.sort_by_key(seen);
            for e in &list {
                let count = e.pointer("/series/count").unwrap_or(&e["count"]).as_i64().unwrap_or(1).max(1);
                let count = if count > 1 { format!(" (x{count})") } else { String::new() };
                let message = st(e, "/message").replace('\n', " ");
                let age = d.age(&seen(e));
                d.lines.push(format!("  {age:<7} {:<8} {:<22} {message}{count}", st(e, "/type"), st(e, "/reason")));
            }
        }
    }
    d.lines
}

fn state(d: &Doc, v: &Value) -> String {
    let Some((name, s)) = v.as_object().and_then(|o| o.iter().next()) else { return String::new() };
    let mut out = name.clone();
    if name == "terminated" {
        out += &format!(", exit code {}", s["exitCode"]);
    }
    for part in [st(s, "/reason").to_string(), st(s, "/message").trim().to_string()] {
        if !part.is_empty() {
            out += &format!(", {part}");
        }
    }
    let at = [st(s, "/finishedAt"), st(s, "/startedAt")].into_iter().find(|t| !t.is_empty());
    out + &at.map(|t| format!(", {} ago", d.age(t))).unwrap_or_default()
}

fn probe(p: &Value) -> String {
    let what = if let Some(h) = p.get("httpGet") {
        format!("http :{}{}", text(&h["port"]), st(h, "/path"))
    } else if let Some(t) = p.get("tcpSocket") {
        format!("tcp :{}", text(&t["port"]))
    } else if let Some(g) = p.get("grpc") {
        format!("grpc :{}", text(&g["port"]))
    } else if let Some(e) = p.get("exec") {
        format!("exec {}", arr(e, "/command").iter().map(text).collect::<Vec<_>>().join(" "))
    } else {
        return String::new();
    };
    let n = |k: &str| p[k].as_i64().unwrap_or(0);
    format!(
        "{what}, every {}s, timeout {}s, {} failures",
        n("periodSeconds"),
        n("timeoutSeconds"),
        n("failureThreshold")
    )
}

fn pod(d: &mut Doc, o: &Value) {
    let (spec, status) = (&o["spec"], &o["status"]);
    d.field(0, "Node", st(spec, "/nodeName"));
    d.field(0, "Status", st(status, "/phase"));
    d.field(0, "Reason", st(status, "/reason"));
    d.field(0, "Message", st(status, "/message"));
    d.field(0, "IP", st(status, "/podIP"));
    d.field(0, "Service account", st(spec, "/serviceAccountName"));
    d.field(0, "QoS class", st(status, "/qosClass"));
    d.field(0, "Priority class", st(spec, "/priorityClassName"));
    d.field(0, "Node selector", pairs(&spec["nodeSelector"]));

    for (title, list, statuses) in [
        ("Init containers", "/initContainers", "/initContainerStatuses"),
        ("Containers", "/containers", "/containerStatuses"),
    ] {
        if arr(spec, list).is_empty() {
            continue;
        }
        d.section(title);
        for c in arr(spec, list) {
            let status = arr(status, statuses).iter().find(|s| s["name"] == c["name"]).unwrap_or(&Value::Null);
            d.lines.push(format!("  {}:", st(c, "/name")));
            d.field(4, "Image", st(c, "/image"));
            d.field(4, "State", state(d, &status["state"]));
            d.field(4, "Last state", state(d, &status["lastState"]));
            d.field(4, "Ready", text(&status["ready"]));
            d.field(4, "Restarts", text(&status["restartCount"]));
            let ports = arr(c, "/ports").iter().map(|p| format!("{}/{}", p["containerPort"], st(p, "/protocol")));
            d.field(4, "Ports", ports.collect::<Vec<_>>().join(", "));
            for (name, path) in [("Command", "/command"), ("Args", "/args")] {
                d.field(4, name, arr(c, path).iter().map(text).collect::<Vec<_>>().join(" "));
            }
            d.field(4, "Requests", pairs(&c["resources"]["requests"]));
            d.field(4, "Limits", pairs(&c["resources"]["limits"]));
            for (name, key) in
                [("Liveness", "livenessProbe"), ("Readiness", "readinessProbe"), ("Startup", "startupProbe")]
            {
                d.field(4, name, probe(&c[key]));
            }
            for (i, e) in arr(c, "/env").iter().enumerate() {
                let value = match &e["valueFrom"] {
                    Value::Null => text(&e["value"]),
                    from => from.as_object().and_then(|f| f.iter().next()).map_or(String::new(), |(k, v)| {
                        let name = [st(v, "/name"), st(v, "/fieldPath"), st(v, "/resource")].concat();
                        let key = if st(v, "/key").is_empty() { "" } else { "/" };
                        format!("<{} {name}{key}{}>", k.trim_end_matches("Ref"), st(v, "/key"))
                    }),
                };
                if i == 0 {
                    d.lines.push("    Environment:".into());
                }
                d.lines.push(format!("      {}={}", st(e, "/name"), value.replace('\n', "\\n")));
            }
            for e in arr(c, "/envFrom") {
                let name = [st(e, "/configMapRef/name"), st(e, "/secretRef/name")].concat();
                let what = if e.get("secretRef").is_some() { "secret" } else { "configmap" };
                d.field(4, "Env from", format!("{what} {name}"));
            }
            for m in arr(c, "/volumeMounts") {
                let ro = if m["readOnly"] == true { " (read only)" } else { "" };
                d.field(4, "Mount", format!("{} from {}{ro}", st(m, "/mountPath"), st(m, "/name")));
            }
        }
    }

    let volumes = arr(spec, "/volumes");
    if !volumes.is_empty() {
        d.section("Volumes");
        for v in volumes {
            let source = v.as_object().into_iter().flatten().find(|(k, _)| *k != "name");
            let (kind, v2) = source.map_or(("", &Value::Null), |(k, v)| (k.as_str(), v));
            let names = ["/name", "/secretName", "/claimName", "/path", "/driver"];
            let name = names.iter().map(|p| st(v2, p)).find(|n| !n.is_empty()).unwrap_or("");
            d.lines.push(format!("  {}: {kind} {name}", st(v, "/name")).trim_end().into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn crashing_pod() {
        let pod = json!({"apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web", "namespace": "shop", "labels": {"app": "web", "tier": "fe"},
                "creationTimestamp": "1970-01-01T00:00:00Z"},
            "spec": {"nodeName": "n1", "containers": [{"name": "main", "image": "web:1",
                "resources": {"limits": {"memory": "64Mi"}},
                "env": [{"name": "PW", "valueFrom": {"secretKeyRef": {"name": "db", "key": "pw"}}}]}]},
            "status": {"phase": "Running", "containerStatuses": [{"name": "main", "restartCount": 4,
                "state": {"waiting": {"reason": "CrashLoopBackOff"}},
                "lastState": {"terminated": {"exitCode": 137, "reason": "OOMKilled"}}}]}});
        let events = vec![json!({"type": "Warning", "reason": "BackOff", "message": "Back-off", "count": 3,
            "lastTimestamp": "1970-01-01T00:01:00Z"})];
        let text = render(&pod, Ok(events), 120).join("\n");
        for want in [
            "waiting, CrashLoopBackOff",
            "terminated, exit code 137, OOMKilled",
            "PW=<secretKey db/pw>",
            "memory=64Mi",
            "60s     Warning  BackOff                Back-off (x3)",
        ] {
            assert!(text.contains(want), "{want:?} missing in\n{text}");
        }
        assert!(text.contains("Labels:            app=web\n                   tier=fe"), "{text}");
    }

    #[test]
    fn secret_values_never_appear() {
        let s = json!({"kind": "Secret", "metadata": {"name": "s", "annotations":
            {"kubectl.kubernetes.io/last-applied-configuration": "aHVudGVyMg=="}}, "data": {"pw": "aHVudGVyMg=="}});
        let text = render(&s, Ok(vec![]), 0).join("\n");
        assert!(text.contains("pw: 7 bytes") && !text.contains("aHVud"), "{text}");
    }
}
