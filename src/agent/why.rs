//! Everything needed to understand one object, gathered in one go.

use super::{
    Place, UNTRUSTED, age,
    findings::{self, Finding, Trouble},
    redact::{self, cut},
    resolve,
    snapshot::{Ref, Scope, Snapshot, arr, at, matches, num, seen, selects, st, time, used_by_pod},
    subject_ref,
};
use crate::{k8s::kinds::Kind, yaml};
use k8s_openapi::api::core::v1::Pod;
use kube::{Api, Client, api::LogParams};
use regex_lite::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

const MAX_EVENTS: usize = 8;
const MAX_LOG_LINES: usize = 12;
const MAX_LOG_PODS: usize = 3;
const MAX_CHANGES: usize = 12;

#[derive(Serialize)]
pub struct Why {
    untrusted: &'static str,
    object: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    status: String,
    /// Problems of the object and of everything it is connected to.
    problems: Vec<Finding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_change: Option<Change>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    containers: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    connected: Vec<String>,
    /// Who may talk to its pods, where that is limited.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    network_policies: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    logs: Vec<Source>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    other_problems_in_namespace: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    could_not_check: Vec<String>,
}

#[derive(Serialize)]
struct Change {
    when: String,
    /// What differs from the version before.
    changed: Vec<String>,
}

#[derive(Serialize)]
struct Source {
    pod: String,
    container: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    run: Option<&'static str>,
    lines: Vec<String>,
}

pub async fn why(client: &Client, target: &str, place: Place<'_>) -> Result<Why, String> {
    let subject = resolve(client, target, place).await?;
    let me = subject_ref(&subject);
    let mut object = yaml::fetch(client.clone(), &subject).await?;
    object["kind"] = me.kind.as_str().into();
    // A node has pods of every namespace.
    let s = match (subject.ns.as_str(), subject.kind) {
        ("", Kind::Nodes) => Snapshot::read(client, None, Scope::Problems).await,
        ("", _) => Snapshot::empty(),
        (ns, _) => Snapshot::read(client, Some(ns), Scope::Object).await,
    };
    let connected = connect(&s, &me, &object);
    let mut why = explain(&s, &me, &object, &connected);
    why.logs = logs(client, &s, &connected).await;
    Ok(why)
}

/// What the object is connected to, itself included.
pub struct Connected<'a> {
    refs: BTreeSet<Ref>,
    pods: Vec<&'a Value>,
}

fn connect<'a>(s: &'a Snapshot, me: &Ref, object: &Value) -> Connected<'a> {
    let here = |kind: &str| s.here(kind, &me.ns).iter();
    let behind = |name: &str| {
        let service = s.get(&Ref::new("Service", &me.ns, name));
        service.into_iter().flat_map(|svc| findings::behind(s, svc))
    };
    let mut refs = BTreeSet::from([me.clone()]);
    let mut pods: Vec<&Value> = match me.kind.as_str() {
        "Pod" => s.get(me).into_iter().collect(),
        "Service" => behind(&me.name).collect(),
        "Ingress" => {
            let names: BTreeSet<&str> = findings::backends(object).map(|b| st(b, "/name")).collect();
            refs.extend(names.iter().map(|n| Ref::new("Service", &me.ns, n)));
            names.into_iter().flat_map(behind).collect()
        }
        "Node" => {
            let mine = s.all("Pod").iter().filter(|p| st(p, "/spec/nodeName") == me.name);
            mine.filter(|p| findings::pod_trouble(s, p).is_some()).collect()
        }
        "PersistentVolumeClaim" | "ConfigMap" | "Secret" | "ServiceAccount" => {
            here("Pod").filter(|p| used_by_pod(p, &me.kind).contains(&me.name.as_str())).collect()
        }
        "HorizontalPodAutoscaler" => {
            let t = &object["spec"]["scaleTargetRef"];
            refs.insert(Ref::new(st(t, "/kind"), &me.ns, st(t, "/name")));
            here("Pod").filter(|p| refs.contains(&s.owner(p))).collect()
        }
        _ => here("Pod")
            .filter(|p| {
                let owns = |kind: &str| {
                    arr(p, "/metadata/ownerReferences")
                        .iter()
                        .any(|o| st(o, "/kind") == kind && st(o, "/name") == me.name)
                };
                s.owner(p) == *me || owns(&me.kind)
            })
            .collect(),
    };
    // Two services of an ingress can lead to the same pods.
    let mut once = BTreeSet::new();
    pods.retain(|p| once.insert(Ref::of(p)));
    refs.extend(pods.iter().map(|p| s.owner(p)));
    if me.kind == "Node" {
        return Connected { refs, pods };
    }
    // The way in, also when the pods are missing or a selector is wrong.
    let templates: Vec<&Value> =
        refs.iter().filter_map(|r| s.get(r)?.pointer("/spec/template/metadata/labels")).collect();
    let mut services = BTreeSet::new();
    for svc in here("Service") {
        let selector = svc.pointer("/spec/selector");
        let labels = pods.iter().filter_map(|p| p.pointer("/metadata/labels")).chain(templates.iter().copied());
        let name = st(svc, "/metadata/name");
        if labels.into_iter().any(|l| matches(selector, Some(l))) || (name == me.name && me.kind != "Ingress") {
            services.insert(name);
        }
    }
    // A service without pods is probably meant for the workload of the same name.
    if me.kind == "Service" && pods.is_empty() {
        for kind in ["Deployment", "StatefulSet", "DaemonSet"] {
            refs.extend(here(kind).map(Ref::of).filter(|r| r.name == me.name));
        }
        pods.extend(here("Pod").filter(|p| refs.contains(&s.owner(p))));
    }
    for ing in here("Ingress") {
        if findings::backends(ing).any(|b| services.contains(st(b, "/name"))) {
            refs.insert(Ref::of(ing));
        }
    }
    refs.extend(guards(s, &pods).map(Ref::of));
    refs.extend(services.into_iter().map(|n| Ref::new("Service", &me.ns, n)));
    for h in here("HorizontalPodAutoscaler") {
        let t = &h["spec"]["scaleTargetRef"];
        if refs.contains(&Ref::new(st(t, "/kind"), &me.ns, st(t, "/name"))) {
            refs.insert(Ref::of(h));
        }
    }
    for p in &pods {
        refs.extend(
            used_by_pod(p, "PersistentVolumeClaim").into_iter().map(|n| Ref::new("PersistentVolumeClaim", &me.ns, n)),
        );
        refs.insert(Ref::new("Node", "", st(p, "/spec/nodeName")));
    }
    Connected { refs, pods }
}

fn explain(s: &Snapshot, me: &Ref, object: &Value, c: &Connected) -> Why {
    let (mut problems, other): (Vec<_>, Vec<_>) =
        findings::find(s).into_iter().partition(|f| c.refs.contains(&f.subject));
    // The object asked about comes first among equals.
    problems.sort_by_key(|f| (f.severity, f.subject != *me));
    if problems.is_empty() {
        problems.extend(bad_conditions(me, object));
    }
    let workload =
        [me].into_iter().chain(&c.refs).find_map(|r| s.get(r).filter(|o| at(o, "/spec/template/spec").is_some()));
    // Of the many workloads on a node, none stands for it.
    let workload = workload.filter(|_| me.kind != "Node");
    let spec = workload.and_then(|w| w.pointer("/spec/template/spec"));
    let spec = spec.or_else(|| c.pods.first().map(|p| &p["spec"])).filter(|_| me.kind != "Node");
    let shown = c.refs.iter().filter(|r| *r != me && r.kind != "Node" && !r.name.is_empty());
    Why {
        untrusted: UNTRUSTED,
        object: me.to_string(),
        status: status(s, object, c),
        note: problems.is_empty().then_some(
            "No problems found in the object or what it is connected to. This looks at Kubernetes objects and recent \
             error logs, not inside applications",
        ),
        problems,
        last_change: workload.filter(|w| st(w, "/kind") == "Deployment").and_then(|w| last_change(s, w)),
        containers: spec.map_or(vec![], containers),
        connected: shown.map(|r| r.to_string()).collect(),
        network_policies: if me.kind == "Node" { vec![] } else { policies(s, c) },
        warnings: warnings(s, c),
        logs: vec![],
        other_problems_in_namespace: if me.ns.is_empty() {
            vec![]
        } else {
            other
                .iter()
                .filter(|f| !f.subject.ns.is_empty())
                .take(5)
                .map(|f| format!("{} {}", f.object, f.problem))
                .collect()
        },
        could_not_check: s.missing.clone(),
    }
}

/// For kinds without rules of their own, such as custom resources.
fn bad_conditions(me: &Ref, o: &Value) -> Vec<Finding> {
    let good = ["Ready", "Available", "Healthy", "Synced", "Established", "Reconciled"];
    let bad = |c: &&Value| good.contains(&st(c, "/type")) && st(c, "/status") == "False";
    let found = arr(o, "/status/conditions").iter().filter(bad);
    found.map(|c| findings::condition_finding(me.clone(), c)).collect()
}

fn status(s: &Snapshot, o: &Value, c: &Connected) -> String {
    let count = |pods: &[&Value]| {
        let ready = pods.iter().filter(|p| findings::is_ready(p)).count();
        format!("{ready} of {} pods ready", pods.len())
    };
    match st(o, "/kind") {
        "Deployment" | "StatefulSet" | "DaemonSet" => {
            let (want, ready) = findings::replicas(o);
            format!("{ready} of {want} pods ready")
        }
        "Service" => {
            let ports = arr(o, "/spec/ports").iter().map(|p| {
                let target = p.get("targetPort").unwrap_or(&p["port"]);
                format!("{} to {}", p["port"], target.as_str().map_or_else(|| target.to_string(), Into::into))
            });
            let selector = o.pointer("/spec/selector").and_then(Kind::plain_selector).unwrap_or("none".into());
            let ports = ports.collect::<Vec<_>>().join(", ");
            // Not the connected pods: those may only be meant for it.
            let pods = match findings::behind(s, o).collect::<Vec<_>>() {
                p if p.is_empty() => "selects no pods".into(),
                p => count(&p),
            };
            format!("{}, selector {selector}, port {ports}, {}", st(o, "/spec/type"), pods)
        }
        "Ingress" => count(&c.pods),
        _ => {
            let phase = st(o, "/status/phase").to_string();
            let conditions = arr(o, "/status/conditions").iter().filter(|c| st(c, "/status") == "True");
            let conditions = conditions.map(|c| st(c, "/type")).collect::<Vec<_>>().join(", ");
            [phase, conditions].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("; ")
        }
    }
}

/// What a container runs, short enough to read. Credentials in variables are hidden.
fn containers(spec: &Value) -> Vec<Value> {
    let init = arr(spec, "/initContainers").iter().map(|c| (c, true));
    let all = init.chain(arr(spec, "/containers").iter().map(|c| (c, false)));
    let one = |(c, init): (&Value, bool)| {
        let mut out = Map::new();
        let name = st(c, "/name");
        out.insert("name".into(), if init { format!("{name} (init)") } else { name.into() }.into());
        out.insert("image".into(), c["image"].clone());
        for key in ["command", "args"] {
            let words: Vec<_> = arr(c, &format!("/{key}")).iter().filter_map(Value::as_str).collect();
            if !words.is_empty() {
                out.insert(key.into(), redact::short(&words.join(" ")).into());
            }
        }
        let ports = findings::declared_ports(&json!({"containers": [c]}));
        if !ports.is_empty() {
            out.insert("ports".into(), ports.into_iter().collect::<Vec<_>>().into());
        }
        for key in ["requests", "limits"] {
            if let Some(v) = c["resources"].get(key) {
                out.insert(key.into(), v.clone());
            }
        }
        for (key, field) in
            [("startup", "startupProbe"), ("readiness", "readinessProbe"), ("liveness", "livenessProbe")]
        {
            if let Some(p) = findings::probe(&c[field]) {
                out.insert(format!("{key}_probe"), redact::short(&p).into());
            }
        }
        let env = env(c);
        if !env.is_empty() {
            out.insert(
                "env".into(),
                env.into_iter().take(20).map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().into(),
            );
        }
        Value::Object(out)
    };
    all.map(one).collect()
}

fn env(container: &Value) -> BTreeMap<String, String> {
    let one = arr(container, "/env").iter().map(|e| {
        let name = st(e, "/name");
        let value = match e["valueFrom"].as_object().and_then(|f| f.iter().next()) {
            None => cut(&redact::value(name, st(e, "/value"))),
            Some((how, from)) => {
                let what = [st(from, "/name"), st(from, "/fieldPath"), st(from, "/resource")].concat();
                format!("<{} {what} {}>", how.trim_end_matches("Ref"), st(from, "/key")).replace(" >", ">")
            }
        };
        (name.to_string(), value)
    });
    let from = arr(container, "/envFrom").iter().map(|e| {
        let map = st(e, "/configMapRef/name");
        let what = if map.is_empty() {
            format!("<secret {}>", st(e, "/secretRef/name"))
        } else {
            format!("<configmap {map}>")
        };
        (format!("all of {what}"), what)
    });
    one.chain(from).collect()
}

/// A pod template as flat `path: value` pairs, so two of them can be compared.
fn flat(template: &Value) -> BTreeMap<String, String> {
    fn walk(path: &str, v: &Value, out: &mut BTreeMap<String, String>) {
        match v {
            Value::Object(o) => o.iter().for_each(|(k, v)| walk(&format!("{path}.{k}"), v, out)),
            Value::Array(a) if a.iter().any(|v| v.get("name").is_some()) => {
                a.iter().for_each(|v| walk(&format!("{path}.{}", st(v, "/name")), v, out))
            }
            v => {
                let words = || v.as_array()?.iter().map(Value::as_str).collect::<Option<Vec<_>>>();
                let text = v.as_str().map(Into::into).or_else(|| Some(words()?.join(" ")));
                // Before anything shortens it, or half a credential would be left.
                let text = redact::line(&text.unwrap_or_else(|| v.to_string()));
                out.insert(path.trim_start_matches('.').into(), text);
            }
        }
    }
    let mut out = BTreeMap::new();
    let mut spec = template["spec"].clone();
    for list in ["containers", "initContainers"] {
        for c in spec[list].as_array_mut().into_iter().flatten() {
            let name = st(c, "/name").to_string();
            for (k, v) in env(c) {
                out.insert(format!("{name} env {k}"), v);
            }
            if let Some(o) = c.as_object_mut() {
                ["env", "envFrom", "name"].iter().for_each(|k| drop(o.remove(*k)));
            }
            walk(&name, c, &mut out);
        }
        if let Some(o) = spec.as_object_mut() {
            o.remove(list);
        }
    }
    walk("pod", &spec, &mut out);
    for (k, v) in template["metadata"]["labels"].as_object().into_iter().flatten() {
        if k != "pod-template-hash" {
            walk(&format!("label {k}"), v, &mut out);
        }
    }
    out
}

fn last_change(s: &Snapshot, deployment: &Value) -> Option<Change> {
    let revision = |o: &Value| {
        st(&o["metadata"]["annotations"]["deployment.kubernetes.io/revision"], "").parse::<i64>().unwrap_or(0)
    };
    let uid = st(deployment, "/metadata/uid");
    let mine = |r: &&Value| arr(r, "/metadata/ownerReferences").iter().any(|o| st(o, "/uid") == uid);
    let mut sets: Vec<&Value> = s.all("ReplicaSet").iter().filter(mine).collect();
    sets.sort_by_key(|r| std::cmp::Reverse(revision(r)));
    let [new, old, ..] = sets[..] else { return None };
    let (a, b) = (flat(&old["spec"]["template"]), flat(&new["spec"]["template"]));
    let mut changed = vec![];
    for k in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
        let line = match (a.get(k), b.get(k)) {
            (Some(x), Some(y)) if x != y => format!("{k}: {} -> {}", cut(x), cut(y)),
            (None, Some(y)) => format!("{k}: added, {}", cut(y)),
            (Some(x), None) => format!("{k}: removed, was {}", cut(x)),
            _ => continue,
        };
        changed.push(redact::line(&line));
    }
    let more = changed.len().saturating_sub(MAX_CHANGES);
    changed.truncate(MAX_CHANGES);
    if more > 0 {
        changed.push(format!("and {more} more"));
    }
    let when =
        format!("version {}, first made {} ago", revision(new), age(time(new, "/metadata/creationTimestamp"), s.now));
    Some(Change { when, changed })
}

/// Network policies that apply to any of these pods.
fn guards<'a>(s: &'a Snapshot, pods: &'a [&Value]) -> impl Iterator<Item = &'a Value> {
    s.all("NetworkPolicy").iter().filter(|p| {
        let mut here = pods.iter().filter(|pod| pod["metadata"]["namespace"] == p["metadata"]["namespace"]);
        here.any(|pod| selects(&p["spec"]["podSelector"], at(pod, "/metadata/labels")))
    })
}

fn policies(s: &Snapshot, c: &Connected) -> Vec<String> {
    let peers = |rules: &[Value], side: &str| {
        let text = |r: &Value| {
            let who: Vec<String> = arr(r, &format!("/{side}")).iter().map(peer).collect();
            let ports: Vec<String> = arr(r, "/ports").iter().map(|p| p["port"].to_string()).collect();
            let who = if who.is_empty() { "anyone".into() } else { who.join(" or ") };
            if ports.is_empty() { who } else { format!("{who} on port {}", ports.join(", ")) }
        };
        let all: Vec<_> = rules.iter().map(text).collect();
        if all.is_empty() { "nothing".into() } else { all.join("; ") }
    };
    let line = |p: &Value| {
        let has = |t: &str| arr(p, "/spec/policyTypes").iter().any(|v| v == t);
        let mut text = format!("{}:", st(p, "/metadata/name"));
        if has("Ingress") {
            text += &format!(" allows traffic in only from {}.", peers(arr(p, "/spec/ingress"), "from"));
        }
        if has("Egress") {
            text += &format!(" allows traffic out only to {}.", peers(arr(p, "/spec/egress"), "to"));
        }
        text
    };
    guards(s, &c.pods).take(10).map(line).collect()
}

fn peer(p: &Value) -> String {
    let labels = |s: &Value| {
        let plain = s["matchLabels"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or("")));
        let exprs = arr(s, "/matchExpressions")
            .iter()
            .map(|e| format!("{} {} {}", st(e, "/key"), st(e, "/operator"), e["values"]));
        plain.chain(exprs).collect::<Vec<_>>().join(",")
    };
    if let Some(b) = p.get("ipBlock") {
        return format!("addresses {}", st(b, "/cidr"));
    }
    let part = |key: &str, what: &str| {
        p.get(key)
            .map(|s| if labels(s).is_empty() { format!("all {what}") } else { format!("{what} with {}", labels(s)) })
    };
    [part("podSelector", "pods"), part("namespaceSelector", "namespaces")]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" in ")
}

/// `_namespace(uid)` after a pod name.
static POD_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"_[a-z0-9-]+\([0-9a-f-]{36}\)").unwrap());

/// Warning events of everything connected, the same ones once.
fn warnings(s: &Snapshot, c: &Connected) -> Vec<String> {
    let pods: BTreeSet<Ref> = c.pods.iter().map(|p| Ref::of(p)).collect();
    let mut groups: BTreeMap<(String, String, String), (i64, i64)> = BTreeMap::new();
    for e in s.all("Event") {
        let about =
            Ref::new(st(e, "/involvedObject/kind"), st(e, "/involvedObject/namespace"), st(e, "/involvedObject/name"));
        let mine = match about.kind.as_str() {
            "Pod" => pods.contains(&about),
            "ReplicaSet" => {
                about.name.rsplit_once('-').is_some_and(|(n, _)| c.refs.contains(&Ref::new("Deployment", &about.ns, n)))
            }
            _ => c.refs.contains(&about),
        };
        if mine {
            let who = if about.kind == "Pod" { s.pod_owner(&about) } else { about.to_string() };
            let count = num(e, "/series/count").max(num(e, "/count")).max(1);
            // Names of pods and hashes differ between copies of the same event.
            let text = st(e, "/message").replace(&about.name, "<name>");
            let text = POD_ID.replace_all(&text, "").into_owned();
            let g = groups.entry((who, st(e, "/reason").into(), text)).or_insert((0, 0));
            g.0 += count;
            g.1 = g.1.max(seen(e));
        }
    }
    let mut all: Vec<_> = groups.into_iter().collect();
    all.sort_by_key(|(_, g)| std::cmp::Reverse(g.1));
    let line = |((who, reason, message), (n, last)): ((String, String, String), (i64, i64))| {
        let times = if n > 1 { format!(", {n} times") } else { String::new() };
        format!("{who}: {reason}: {} ({} ago{times})", redact::short(&message), age(last, s.now))
    };
    all.into_iter().take(MAX_EVENTS).map(line).collect()
}

/// The end of what crashed containers said, and error lines of the others.
async fn logs(client: &Client, s: &Snapshot, c: &Connected<'_>) -> Vec<Source> {
    let mut wanted: Vec<(&Value, Option<Trouble>)> = c.pods.iter().map(|p| (*p, findings::pod_trouble(s, p))).collect();
    // One pod for each different problem, then healthy ones.
    wanted.sort_by_key(|(_, t)| t.as_ref().is_none_or(|t| t.container.is_none()));
    let mut kinds = BTreeSet::new();
    wanted.retain(|(p, t)| match t {
        Some(t) => t.container.is_some() && kinds.insert((s.owner(p), t.problem.clone())),
        None => true,
    });
    wanted.truncate(MAX_LOG_PODS);
    let reads = wanted.into_iter().map(|(pod, trouble)| async move {
        let api: Api<Pod> = Api::namespaced(client.clone(), st(pod, "/metadata/namespace"));
        let name = st(pod, "/metadata/name");
        let container = match &trouble {
            Some(t) => t.container.clone()?,
            None => st(arr(pod, "/spec/containers").first()?, "/name").into(),
        };
        let read = async |previous| {
            let params = LogParams {
                container: Some(container.clone()),
                previous,
                tail_lines: Some(300),
                limit_bytes: Some(512 * 1024),
                ..Default::default()
            };
            let text = api.logs(name, &params).await.ok()?;
            // The kubelet answers with this once it has removed an old container.
            let gone = text.starts_with("unable to retrieve container logs");
            (!gone && !text.trim().is_empty()).then_some(text)
        };
        let crashed = trouble.as_ref().is_some_and(|t| t.problem.contains("crash") || t.problem.contains("memory"));
        let mut run = None;
        let mut text = None;
        if crashed {
            text = read(true).await;
            run = text.is_some().then_some("previous, before the last restart");
        }
        if text.is_none() {
            text = read(false).await;
        }
        let lines = pick(&text?, trouble.is_some());
        (!lines.is_empty()).then(|| Source { pod: name.into(), container, run, lines })
    });
    futures::future::join_all(reads).await.into_iter().flatten().collect()
}

fn is_error(line: &str) -> bool {
    const WORDS: [&str; 15] = [
        "error",
        "fatal",
        "panic",
        "exception",
        "fail",
        "refused",
        "timeout",
        "timed out",
        "denied",
        "unable",
        "cannot",
        "can't",
        "critical",
        "traceback",
        "unreachable",
    ];
    let line = line.to_lowercase();
    WORDS.iter().any(|w| line.contains(w))
}

/// The lines worth reading: errors, and for a broken container also the end. The same line counts once.
fn pick(text: &str, broken: bool) -> Vec<String> {
    // First as a whole, since a private key takes many lines.
    let text = redact::line(text);
    let all: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let mut seen: Vec<(String, usize, usize)> = vec![];
    for (i, l) in all.iter().enumerate() {
        if !(is_error(l) || broken && i + MAX_LOG_LINES / 2 >= all.len()) {
            continue;
        }
        // Times and counters make repeated lines look different.
        let shape: String = l.chars().map(|c| if c.is_ascii_digit() { '0' } else { c }).collect();
        match seen.iter_mut().find(|(s, ..)| *s == shape) {
            Some((_, last, n)) => (*last, *n) = (i, *n + 1),
            None => seen.push((shape, i, 1)),
        }
    }
    seen.sort_by_key(|(_, i, _)| *i);
    let skip = seen.len().saturating_sub(MAX_LOG_LINES);
    let line = |(_, i, n): &(String, usize, usize)| {
        let times = if *n > 1 { format!(" ({n} times)") } else { String::new() };
        cut(all[*i]) + &times
    };
    seen.iter().skip(skip).map(line).collect()
}

#[cfg(test)]
pub mod test {
    use super::{super::snapshot::condition, *};

    pub fn offline(s: &Snapshot, me: &Ref) -> Value {
        let object = s.get(me).unwrap().clone();
        let c = connect(s, me, &object);
        serde_json::to_value(explain(s, me, &object, &c)).unwrap()
    }

    #[test]
    fn log_lines_are_picked_and_merged() {
        let text = "start\n2026 ok 1\n2026 ERROR timeout 12\n2026 ERROR timeout 57\nok\npassword=x failed\n";
        assert_eq!(pick(text, false), ["2026 ERROR timeout 57 (2 times)", "password=<hidden> failed"]);
        assert_eq!(pick("a\nb\n", true), ["a", "b"]);
        assert!(pick("a\nb\n", false).is_empty());
    }

    #[test]
    fn condition_helpers() {
        let o =
            json!({"status": {"conditions": [{"type": "Ready", "status": "False", "reason": "X", "message": "m"}]}});
        assert_eq!(condition(&o, "Ready"), Some(("False", "X", "m")));
        assert_eq!(bad_conditions(&Ref::new("Thing", "", "a"), &o)[0].detail, "X: m");
    }
}
