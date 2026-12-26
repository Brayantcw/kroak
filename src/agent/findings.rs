//! Rules that turn a snapshot into a short list of what is wrong.

use super::{
    age,
    snapshot::{Ref, Snapshot, arr, condition, matches, num, selects, st, time},
};
use crate::k8s::kinds::Kind;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Starting up is not a problem yet.
const GRACE: i64 = 60;
/// How long a crash counts after the container came back.
const RECENT: i64 = 900;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Critical,
    Warning,
    Info,
}
use Severity::*;

#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub severity: Severity,
    pub object: String,
    pub problem: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// How many pods have it, such as `2 of 3`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pods: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// Services that have no ready pod because of it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub takes_down: Vec<String>,
    #[serde(skip)]
    pub subject: Ref,
}

impl Finding {
    fn new(severity: Severity, subject: Ref, problem: impl Into<String>, detail: impl Into<String>) -> Self {
        Finding {
            severity,
            object: subject.to_string(),
            problem: problem.into(),
            detail: super::redact::line(&detail.into()),
            pods: None,
            since: None,
            takes_down: vec![],
            subject,
        }
    }
}

/// What is wrong with one pod.
#[derive(Clone, Debug, PartialEq)]
pub struct Trouble {
    pub problem: String,
    pub detail: String,
    /// The container to read logs from.
    pub container: Option<String>,
    /// Unix seconds.
    pub since: i64,
}

pub fn is_ready(pod: &Value) -> bool {
    condition(pod, "Ready").is_some_and(|c| c.0 == "True") && st(pod, "/metadata/deletionTimestamp").is_empty()
}

pub fn is_done(pod: &Value) -> bool {
    st(pod, "/status/phase") == "Succeeded"
}

fn spec_of<'a>(pod: &'a Value, name: &str) -> &'a Value {
    let mut all = arr(pod, "/spec/containers").iter().chain(arr(pod, "/spec/initContainers"));
    all.find(|c| st(c, "/name") == name).unwrap_or(&Value::Null)
}

pub fn declared_ports(pod_spec: &Value) -> BTreeSet<i64> {
    arr(pod_spec, "/containers").iter().flat_map(|c| arr(c, "/ports")).map(|p| num(p, "/containerPort")).collect()
}

/// `http GET :8080/healthz`
pub fn probe(p: &Value) -> Option<String> {
    let port = |v: &Value| v.as_str().map_or_else(|| v.to_string(), Into::into);
    Some(if let Some(h) = p.get("httpGet") {
        format!("http :{}{}", port(&h["port"]), st(h, "/path"))
    } else if let Some(t) = p.get("tcpSocket") {
        format!("tcp :{}", port(&t["port"]))
    } else if let Some(g) = p.get("grpc") {
        format!("grpc :{}", port(&g["port"]))
    } else {
        let command: Vec<_> = arr(p.get("exec")?, "/command").iter().filter_map(Value::as_str).collect();
        format!("exec {}", command.join(" "))
    })
}

/// A container that ended badly, whatever it is doing right now.
fn crash(pod: &Value, status: &Value, ended: &Value, init: bool) -> Trouble {
    let name = st(status, "/name");
    let restarts = num(status, "/restartCount");
    let code = num(ended, "/exitCode");
    let what = if init { "init container" } else { "container" };
    let mut detail = format!("{what} '{name}' ends with exit code {code}");
    let ran = time(ended, "/finishedAt") - time(ended, "/startedAt");
    if time(ended, "/startedAt") > 0 && ran >= 0 {
        detail += &format!(" after {ran}s");
    }
    if restarts > 0 {
        detail += &format!(", {restarts} restarts");
    }
    let message = st(ended, "/message").trim();
    if !message.is_empty() {
        detail += &format!(": {message}");
    }
    let mut problem = String::from("keeps crashing");
    if st(ended, "/reason") == "OOMKilled" {
        problem = "runs out of memory (OOMKilled)".into();
        let limit = st(spec_of(pod, name), "/resources/limits/memory");
        let limit = if limit.is_empty() {
            "no memory limit, so the node ran out".into()
        } else {
            format!("memory limit {limit}")
        };
        detail = format!("{what} '{name}', {limit}, {restarts} restarts");
    }
    Trouble { problem, detail, container: Some(name.into()), since: time(ended, "/finishedAt") }
}

pub fn pod_trouble(s: &Snapshot, pod: &Value) -> Option<Trouble> {
    let me = Ref::of(pod);
    let created = time(pod, "/metadata/creationTimestamp");
    let trouble = |problem: &str, detail: String, container: Option<&str>| {
        Some(Trouble { problem: problem.into(), detail, container: container.map(Into::into), since: created })
    };
    let deleted = time(pod, "/metadata/deletionTimestamp");
    if deleted > 0 {
        let stuck = s.now - deleted > 300;
        let held = arr(pod, "/metadata/finalizers").iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
        let detail = if held.is_empty() { "its node may be unreachable".into() } else { format!("finalizers: {held}") };
        return stuck.then(|| trouble("is stuck being deleted", detail, None)).flatten();
    }
    if is_done(pod) {
        return None;
    }
    if let Some(("False", _, message)) = condition(pod, "PodScheduled") {
        return trouble("cannot be scheduled", message.into(), None);
    }

    let statuses = |path: &str, init: bool| arr(pod, path).iter().map(move |c| (c, init)).collect::<Vec<_>>();
    let mut all = statuses("/status/initContainerStatuses", true);
    all.extend(statuses("/status/containerStatuses", false));
    for (c, init) in &all {
        let name = st(c, "/name");
        let last = &c["lastState"]["terminated"];
        if let Some(w) = c.pointer("/state/waiting") {
            let message = st(w, "/message");
            match st(w, "/reason") {
                "CrashLoopBackOff" => return Some(crash(pod, c, last, *init)),
                "ImagePullBackOff" | "ErrImagePull" | "InvalidImageName" | "ErrImageNeverPull" => {
                    // The back-off message says nothing; the event has the registry's answer.
                    let event = s.event(&me, &["Failed"]).map(|e| st(e, "/message")).filter(|m| m.contains("pull"));
                    let why = event.unwrap_or(message);
                    return trouble("cannot pull its image", format!("{}: {why}", st(c, "/image")), None);
                }
                "" | "ContainerCreating" | "PodInitializing" => {}
                reason => return trouble("cannot start a container", format!("'{name}' {reason}: {message}"), None),
            }
        }
        if let Some(t) = c.pointer("/state/terminated")
            && num(t, "/exitCode") != 0
        {
            return Some(crash(pod, c, t, *init));
        }
        if last.is_object() && num(last, "/exitCode") != 0 && s.now - time(last, "/finishedAt") < RECENT {
            return Some(crash(pod, c, last, *init));
        }
        let started = time(c, "/state/running/startedAt");
        let sidecar = st(spec_of(pod, name), "/restartPolicy") == "Always";
        if *init && !sidecar && started > 0 && s.now - started > GRACE {
            let detail = format!("init container '{name}' has not finished after {}", age(started, s.now));
            return trouble("is stuck starting", detail, Some(name));
        }
    }
    if st(pod, "/status/phase") == "Failed" {
        return trouble("failed", format!("{} {}", st(pod, "/status/reason"), st(pod, "/status/message")), None);
    }
    if st(pod, "/status/phase") == "Pending" && s.now - created > GRACE {
        let event = s.event(&me, &["FailedMount", "FailedAttachVolume", "FailedCreatePodSandBox"]);
        let detail = event.map_or("containers are still being created", |e| st(e, "/message"));
        return trouble("is stuck starting", detail.into(), None);
    }
    let since = arr(pod, "/status/conditions").iter().find(|c| st(c, "/type") == "Ready");
    let since = since.map_or(0, |c| time(c, "/lastTransitionTime"));
    if !is_ready(pod) && s.now - since > GRACE / 3 {
        let waiting = all.iter().find(|(c, init)| !init && c["ready"] == false)?.0;
        let name = st(waiting, "/name");
        let spec = spec_of(pod, name);
        let mut detail = format!("container '{name}' runs but is not ready");
        for (which, key) in [("startup", "startupProbe"), ("readiness", "readinessProbe")] {
            let Some(p) = probe(&spec[key]) else { continue };
            detail = format!("{which} probe ({p}) fails for container '{name}'");
            if let Some(e) = s.event(&me, &["Unhealthy"]) {
                detail += &format!(": {}", st(e, "/message"));
            }
            let port = ["httpGet", "tcpSocket"].iter().map(|k| num(&spec[key], &format!("/{k}/port"))).max();
            let declared = declared_ports(&pod["spec"]);
            if port.is_some_and(|p| p > 0 && !declared.is_empty() && !declared.contains(&p)) {
                detail += &format!(". The container declares port {}", join(&declared));
            }
            break;
        }
        return Some(Trouble { problem: "is not ready".into(), detail, container: Some(name.into()), since });
    }
    None
}

fn join<T: ToString>(items: impl IntoIterator<Item = T>) -> String {
    items.into_iter().map(|i| i.to_string()).collect::<Vec<_>>().join(", ")
}

/// A condition that isn't as it should be.
pub fn condition_finding(subject: Ref, c: &Value) -> Finding {
    let detail = format!("{}: {}", st(c, "/reason"), st(c, "/message"));
    Finding::new(Warning, subject, format!("is not {}", st(c, "/type")), detail)
}

pub fn find(s: &Snapshot) -> Vec<Finding> {
    let mut out = vec![];
    nodes(s, &mut out);
    pods(s, &mut out);
    workloads(s, &mut out);
    jobs(s, &mut out);
    services(s, &mut out);
    ingresses(s, &mut out);
    claims(s, &mut out);
    autoscalers(s, &mut out);
    policies(s, &mut out);
    // The worst first, and what takes a service down before what doesn't.
    out.sort_by(|a, b| {
        let key = |f: &Finding| (f.severity, f.takes_down.is_empty());
        key(a).cmp(&key(b)).then_with(|| a.subject.cmp(&b.subject))
    });
    out
}

fn nodes(s: &Snapshot, out: &mut Vec<Finding>) {
    for n in s.all("Node") {
        let me = Ref::of(n);
        match condition(n, "Ready") {
            Some(("True", ..)) => {}
            Some((_, reason, message)) => {
                out.push(Finding::new(Critical, me.clone(), "is not ready", format!("{reason}: {message}")))
            }
            None => out.push(Finding::new(Critical, me.clone(), "is not ready", "it never reported its state")),
        }
        for c in arr(n, "/status/conditions") {
            if st(c, "/type").ends_with("Pressure") && st(c, "/status") == "True" {
                out.push(Finding::new(Warning, me.clone(), format!("has {}", st(c, "/type")), st(c, "/message")));
            }
        }
        if n.pointer("/spec/unschedulable") == Some(&Value::Bool(true)) {
            out.push(Finding::new(Info, me, "is cordoned", "new pods are not placed here"));
        }
    }
}

fn pods(s: &Snapshot, out: &mut Vec<Finding>) {
    // Hundreds of pods with one cause become one line.
    let mut groups: BTreeMap<(Ref, String), (usize, Trouble)> = BTreeMap::new();
    let (mut total, mut ready) = (BTreeMap::new(), BTreeMap::new());
    for p in s.all("Pod") {
        // Finished jobs are judged as a whole.
        if arr(p, "/metadata/ownerReferences").iter().any(|o| st(o, "/kind") == "Job") && !is_running(p) {
            continue;
        }
        let owner = s.owner(p);
        if !is_done(p) {
            *total.entry(owner.clone()).or_insert(0) += 1;
            *ready.entry(owner.clone()).or_insert(0) += usize::from(is_ready(p));
        }
        if let Some(t) = pod_trouble(s, p) {
            let (n, first) = groups.entry((owner, t.problem.clone())).or_insert((0, t.clone()));
            *n += 1;
            if t.since > 0 && t.since < first.since {
                first.since = t.since;
            }
        }
    }
    for ((owner, problem), (n, t)) in groups {
        let serving = ready.get(&owner).copied().unwrap_or(0);
        let severity = if serving == 0 { Critical } else { Warning };
        let mut detail = t.detail;
        if serving > 0 && owner.kind == "Deployment" {
            let d = s.get(&owner).unwrap_or(&Value::Null);
            if num(d, "/status/replicas") > num(d, "/status/updatedReplicas") {
                detail += ". The new version is not rolled out: pods of the old version still serve";
            }
        }
        let mut f = Finding::new(severity, owner.clone(), problem, detail);
        if owner.kind != "Pod" {
            f.pods = Some(format!("{n} of {}", total.get(&owner).copied().unwrap_or(n).max(n)));
        }
        f.since = (t.since > 0).then(|| age(t.since, s.now));
        out.push(f);
    }
}

fn is_running(pod: &Value) -> bool {
    matches!(st(pod, "/status/phase"), "Running" | "Pending")
}

/// Workloads that miss pods, when no pod explains it.
fn workloads(s: &Snapshot, out: &mut Vec<Finding>) {
    for kind in ["Deployment", "StatefulSet", "DaemonSet"] {
        for w in s.all(kind) {
            let me = Ref::of(w);
            if out.iter().any(|f| f.subject == me) {
                continue;
            }
            let (want, ready) = replicas(w);
            if ready >= want {
                continue;
            }
            let severity = if ready == 0 { Critical } else { Warning };
            let refused = condition(w, "ReplicaFailure").filter(|c| c.0 == "True").map(|c| c.2);
            let refused = refused.or_else(|| s.event(&me, &["FailedCreate"]).map(|e| st(e, "/message")));
            if let Some(why) = refused {
                out.push(Finding::new(severity, me, "cannot create its pods", why));
            } else if s.now - time(w, "/metadata/creationTimestamp") > GRACE {
                let why = condition(w, "Progressing").filter(|c| c.0 == "False").map_or("", |c| c.2);
                out.push(Finding::new(severity, me, format!("has {ready} of {want} pods ready"), why));
            }
        }
    }
}

/// Wanted and ready pods.
pub fn replicas(w: &Value) -> (i64, i64) {
    match st(w, "/kind") {
        "DaemonSet" => (num(w, "/status/desiredNumberScheduled"), num(w, "/status/numberReady")),
        _ => (w.pointer("/spec/replicas").and_then(Value::as_i64).unwrap_or(1), num(w, "/status/readyReplicas")),
    }
}

fn jobs(s: &Snapshot, out: &mut Vec<Finding>) {
    // Of a CronJob, only the newest finished run counts.
    let mut newest: BTreeMap<Ref, &Value> = BTreeMap::new();
    for j in s.all("Job") {
        let finished = ["Complete", "Failed"].iter().any(|c| condition(j, c).is_some_and(|c| c.0 == "True"));
        if finished {
            let e = newest.entry(s.job_owner(j)).or_insert(j);
            if time(j, "/metadata/creationTimestamp") > time(e, "/metadata/creationTimestamp") {
                *e = j;
            }
        }
    }
    for (owner, j) in newest {
        let Some((_, reason, message)) = condition(j, "Failed").filter(|c| c.0 == "True") else { continue };
        let name = st(j, "/metadata/name");
        let mut mine = s.all("Pod").iter().filter(|p| st(p, "/metadata/labels/job-name") == name);
        let ended = mine.find_map(|p| {
            arr(p, "/status/containerStatuses").iter().find(|c| num(c, "/state/terminated/exitCode") != 0)
        });
        let mut detail = format!("{reason}: {message}");
        if let Some(c) = ended {
            let code = num(c, "/state/terminated/exitCode");
            detail = format!("container '{}' ended with exit code {code}. {detail}", st(c, "/name"));
        }
        let problem = if owner.kind == "CronJob" { format!("last run failed (Job {name})") } else { "failed".into() };
        let mut f = Finding::new(Warning, owner, problem, detail);
        f.since = Some(age(time(j, "/metadata/creationTimestamp"), s.now));
        out.push(f);
    }
}

/// Pods a service sends traffic to, ready or not.
pub fn behind<'a>(s: &'a Snapshot, service: &'a Value) -> impl Iterator<Item = &'a Value> {
    s.all("Pod").iter().filter(move |p| {
        p["metadata"]["namespace"] == service["metadata"]["namespace"]
            && !is_done(p)
            && matches(service.pointer("/spec/selector"), p.pointer("/metadata/labels"))
    })
}

fn services(s: &Snapshot, out: &mut Vec<Finding>) {
    for svc in s.all("Service") {
        let me = Ref::of(svc);
        let Some(selector) = svc.pointer("/spec/selector").and_then(Value::as_object).filter(|o| !o.is_empty()) else {
            continue;
        };
        if st(svc, "/spec/type") == "ExternalName" || !s.knows("Pod") {
            continue;
        }
        let pods: Vec<&Value> = behind(s, svc).collect();
        if pods.is_empty() {
            let wanted = |w: &&Value| {
                w["metadata"]["namespace"] == svc["metadata"]["namespace"]
                    && matches(svc.pointer("/spec/selector"), w.pointer("/spec/template/metadata/labels"))
            };
            let maker = ["Deployment", "StatefulSet", "DaemonSet"].iter().find_map(|k| s.all(k).iter().find(wanted));
            if let Some(w) = maker {
                let r = Ref::of(w);
                if let Some(f) = out.iter_mut().find(|f| f.subject == r) {
                    f.takes_down.push(me.to_string());
                } else if replicas(w).0 == 0 {
                    out.push(Finding::new(Warning, me, "has no pods", format!("{r} is scaled to zero")));
                }
                continue;
            }
            let text = join(selector.iter().map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or(""))));
            let mut detail = format!("no pod has its selector's labels ({text})");
            for key in selector.keys() {
                let near = s.all("Pod").iter().filter(|p| p["metadata"]["namespace"] == svc["metadata"]["namespace"]);
                let have: BTreeSet<&str> =
                    near.filter_map(|p| p["metadata"]["labels"].get(key)?.as_str()).take(200).collect();
                if !have.is_empty() {
                    let have = join(have.iter().take(8).map(|v| format!("{key}={v}")));
                    detail += &format!(". Pods in this namespace have {have}");
                }
            }
            out.push(Finding::new(Critical, me, "selects no pods", detail));
            continue;
        }
        let ready: Vec<&&Value> = pods.iter().filter(|p| is_ready(p)).collect();
        if ready.is_empty() {
            let owners: BTreeSet<Ref> = pods.iter().map(|p| s.owner(p)).collect();
            for f in out.iter_mut().filter(|f| owners.contains(&f.subject)) {
                f.takes_down.push(me.to_string());
            }
            continue;
        }
        if st(svc, "/spec/clusterIP") == "None" {
            continue;
        }
        for p in arr(svc, "/spec/ports") {
            let target = p.get("targetPort").unwrap_or(&p["port"]);
            let spec = &ready[0]["spec"];
            let declared = declared_ports(spec);
            if let Some(name) = target.as_str() {
                let mut ports = arr(spec, "/containers").iter().flat_map(|c| arr(c, "/ports"));
                if !ports.any(|p| st(p, "/name") == name) {
                    let detail = format!("its target port '{name}' is not a port name of its pods");
                    out.push(Finding::new(Critical, me.clone(), "sends traffic to a port that isn't there", detail));
                }
            } else if let Some(port) = target.as_i64()
                && !declared.is_empty()
                && !declared.contains(&port)
            {
                // Declaring ports is optional, so this is a strong hint and not proof.
                let detail = format!("target port {port}, but its pods declare only port {}", join(&declared));
                out.push(Finding::new(Warning, me.clone(), "probably sends traffic to the wrong port", detail));
            }
        }
    }
}

/// Service name and port of every backend of an ingress.
pub fn backends(ingress: &Value) -> impl Iterator<Item = &Value> {
    let paths = arr(ingress, "/spec/rules").iter().flat_map(|r| arr(r, "/http/paths"));
    paths.filter_map(|p| p.pointer("/backend/service")).chain(ingress.pointer("/spec/defaultBackend/service"))
}

fn ingresses(s: &Snapshot, out: &mut Vec<Finding>) {
    if !s.knows("Service") {
        return;
    }
    for ing in s.all("Ingress") {
        let me = Ref::of(ing);
        let mut said = BTreeSet::new();
        for b in backends(ing) {
            let service = Ref::new("Service", &me.ns, st(b, "/name"));
            let Some(svc) = s.get(&service) else {
                if said.insert(service.clone()) {
                    let there = s.all("Service").iter().filter(|o| st(o, "/metadata/namespace") == me.ns);
                    let there = join(there.take(8).map(|o| st(o, "/metadata/name")));
                    let detail = format!("it routes to {service}, which does not exist. Services there: {there}");
                    out.push(Finding::new(Critical, me.clone(), "routes to a missing service", detail));
                }
                continue;
            };
            let has = |p: &Value| match b.pointer("/port/number") {
                Some(n) => p["port"] == *n,
                None => p["name"] == b["port"]["name"],
            };
            if !arr(svc, "/spec/ports").iter().any(has) && said.insert(service.clone()) {
                let detail = format!("{service} has no port {}", b["port"]);
                out.push(Finding::new(Critical, me.clone(), "routes to a missing port", detail));
            }
        }
    }
}

fn claims(s: &Snapshot, out: &mut Vec<Finding>) {
    for c in s.all("PersistentVolumeClaim") {
        let me = Ref::of(c);
        let phase = st(c, "/status/phase");
        if phase == "Bound" || s.now - time(c, "/metadata/creationTimestamp") < GRACE / 3 {
            continue;
        }
        let class = st(c, "/spec/storageClassName");
        let known = |o: &Value| st(o, "/metadata/name") == class;
        let users = s.all("Pod").iter().any(|p| {
            st(p, "/metadata/namespace") == me.ns
                && super::snapshot::used_by_pod(p, "PersistentVolumeClaim").contains(&me.name.as_str())
        });
        if !class.is_empty() && s.knows("StorageClass") && !s.all("StorageClass").iter().any(known) {
            let names = join(s.all("StorageClass").iter().map(|o| st(o, "/metadata/name")));
            let detail = format!("its storage class '{class}' does not exist. Available: {names}");
            out.push(Finding::new(Critical, me, "gets no volume", detail));
        } else if users || phase == "Lost" {
            let event = s.event(&me, &["ProvisioningFailed", "FailedBinding"]);
            out.push(Finding::new(Critical, me, "gets no volume", event.map_or(phase, |e| st(e, "/message"))));
        }
    }
}

/// Policies that let in only pods that don't exist, so nobody gets through.
fn policies(s: &Snapshot, out: &mut Vec<Finding>) {
    for p in s.all("NetworkPolicy") {
        let me = Ref::of(p);
        let here = || s.all("Pod").iter().filter(|o| st(o, "/metadata/namespace") == me.ns && !is_done(o));
        let labels = |o: &Value| o.pointer("/metadata/labels").cloned();
        let guarded = here().filter(|o| selects(&p["spec"]["podSelector"], labels(o).as_ref())).count();
        let rules = arr(p, "/spec/ingress");
        // A policy without rules denies on purpose, and other policies can add to it.
        if guarded == 0 || rules.is_empty() {
            continue;
        }
        // Only what can be judged from this namespace: plain pod selectors.
        let peers: Vec<&Value> = rules.iter().flat_map(|r| arr(r, "/from")).collect();
        let open = rules.iter().any(|r| arr(r, "/from").is_empty());
        let local = |p: &&Value| p.get("podSelector").is_some() && p.get("namespaceSelector").is_none();
        if open || !peers.iter().all(local) {
            continue;
        }
        if !peers.iter().any(|peer| here().any(|o| selects(&peer["podSelector"], labels(o).as_ref()))) {
            let want = join(
                peers.iter().map(|peer| Kind::plain_selector(&peer["podSelector"]["matchLabels"]).unwrap_or_default()),
            );
            let detail = format!(
                "it guards {} and lets in only pods with {want}, but no such pod exists. All other traffic to them is dropped",
                super::pods(guarded)
            );
            out.push(Finding::new(Warning, me, "lets nobody in", detail));
        }
    }
}

fn autoscalers(s: &Snapshot, out: &mut Vec<Finding>) {
    for h in s.all("HorizontalPodAutoscaler") {
        let me = Ref::of(h);
        for name in ["AbleToScale", "ScalingActive"] {
            if let Some(("False", reason, message)) = condition(h, name)
                && reason != "ScalingDisabled"
            {
                out.push(Finding::new(Warning, me.clone(), "cannot scale", format!("{reason}: {message}")));
            }
        }
        if let Some(("True", "TooManyReplicas", _)) = condition(h, "ScalingLimited") {
            let detail = format!("it wants more than its maximum of {} pods", num(h, "/spec/maxReplicas"));
            out.push(Finding::new(Warning, me, "is at its limit", detail));
        }
    }
}
