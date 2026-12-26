//! Rules that turn a snapshot into a short list of what is wrong.

use super::{
    age, redact,
    snapshot::{Ref, Snapshot, arr, at, condition, matches, num, seen, selects, st, time, used_by_pod},
};
use crate::k8s::kinds::Kind;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Not a fault: someone asked for it.
const HELD: &str = "is held back from scheduling";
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
            detail: redact::short(&detail.into()),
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

fn is_sidecar(container: &Value) -> bool {
    st(container, "/restartPolicy") == "Always"
}

/// Ports of the containers that keep running.
fn ports(pod_spec: &Value) -> impl Iterator<Item = &Value> {
    let sidecars = arr(pod_spec, "/initContainers").iter().filter(|c| is_sidecar(c));
    arr(pod_spec, "/containers").iter().chain(sidecars).flat_map(|c| arr(c, "/ports"))
}

pub fn declared_ports(pod_spec: &Value) -> BTreeSet<i64> {
    ports(pod_spec).map(|p| num(p, "/containerPort")).collect()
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
        let limit = match st(spec_of(pod, name), "/resources/limits/memory") {
            "" => st(pod, "/spec/resources/limits/memory"),
            limit => limit,
        };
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
    if let Some(("False", reason, message)) = condition(pod, "PodScheduled") {
        if reason == "SchedulingGated" {
            return trouble(HELD, "something has to remove its scheduling gates first".into(), None);
        }
        return trouble("cannot be scheduled", message.into(), None);
    }

    let statuses = |path: &str, init: bool| arr(pod, path).iter().map(move |c| (c, init)).collect::<Vec<_>>();
    let mut all = statuses("/status/initContainerStatuses", true);
    all.extend(statuses("/status/containerStatuses", false));
    for (c, init) in &all {
        let name = st(c, "/name");
        let last = &c["lastState"]["terminated"];
        if let Some(w) = at(c, "/state/waiting") {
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
        if let Some(t) = at(c, "/state/terminated")
            && num(t, "/exitCode") != 0
        {
            return Some(crash(pod, c, t, *init));
        }
        if last.is_object() && num(last, "/exitCode") != 0 && s.now - time(last, "/finishedAt") < RECENT {
            return Some(crash(pod, c, last, *init));
        }
        let started = time(c, "/state/running/startedAt");
        if *init && !is_sidecar(spec_of(pod, name)) && started > 0 && s.now - started > GRACE {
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
        let stays = |c: &Value, init: bool| !init || is_sidecar(spec_of(pod, st(c, "/name")));
        // A helper that finished its work is not ready either.
        let finished = |c: &Value| at(c, "/state/terminated").is_some_and(|t| num(t, "/exitCode") == 0);
        let waiting = all.iter().find(|(c, init)| stays(c, *init) && c["ready"] == false && !finished(c));
        let Some((waiting, _)) = waiting else {
            // Set by something outside the pod, such as a load balancer.
            let mut gates = arr(pod, "/spec/readinessGates").iter().map(|g| st(g, "/conditionType"));
            let gate = gates.find(|g| condition(pod, g).is_none_or(|c| c.0 != "True"))?;
            let why = condition(pod, gate).map_or(String::new(), |c| format!(": {} {}", c.1, c.2));
            let detail = format!("its containers are ready, but readiness gate '{gate}' is not met{why}");
            return Some(Trouble { problem: "is not ready".into(), detail, container: None, since });
        };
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
        if at(n, "/spec/unschedulable") == Some(&Value::Bool(true)) {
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
        let failed = st(p, "/status/phase") == "Failed";
        // Evicted pods stay behind after they are replaced.
        if failed && owner.kind != "Pod" && s.get(&owner).map(replicas).is_some_and(|(want, ready)| ready >= want) {
            continue;
        }
        if !is_done(p) && !failed {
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
        let severity = match serving {
            _ if problem == HELD => Info,
            0 => Critical,
            _ => Warning,
        };
        let mut f = Finding::new(severity, owner.clone(), problem, t.detail);
        if serving > 0 && owner.kind == "Deployment" {
            let d = s.get(&owner).unwrap_or(&Value::Null);
            if num(d, "/status/replicas") > num(d, "/status/updatedReplicas") {
                f.detail += ". The new version is not rolled out: pods of the old version still serve";
            }
        }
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

/// Workloads that miss pods or can't be updated, when no pod explains it.
fn workloads(s: &Snapshot, out: &mut Vec<Finding>) {
    let explained: BTreeSet<Ref> = out.iter().map(|f| f.subject.clone()).collect();
    for kind in ["Deployment", "StatefulSet", "DaemonSet"] {
        for w in s.all(kind) {
            let (want, ready) = replicas(w);
            let refused = condition(w, "ReplicaFailure").filter(|c| c.0 == "True").map(|c| c.2);
            let stalled = condition(w, "Progressing").filter(|c| c.0 == "False").map(|c| c.2);
            if want == 0 || ready >= want && refused.is_none() && stalled.is_none() {
                continue;
            }
            let me = Ref::of(w);
            if explained.contains(&me) {
                continue;
            }
            if ready >= want {
                let why = refused.or(stalled).unwrap_or_default();
                let mut f = Finding::new(Warning, me, "cannot roll out its new version", why);
                f.detail += ". Pods of the old version still serve";
                out.push(f);
                continue;
            }
            let severity = if ready == 0 { Critical } else { Warning };
            let event = || s.event(&me, &["FailedCreate"]).filter(|e| s.now - seen(e) < RECENT);
            if let Some(why) = refused {
                out.push(Finding::new(severity, me, "cannot create its pods", why));
            } else if is_settling(s, w, &me) {
            } else if let Some(e) = event() {
                out.push(Finding::new(severity, me, "cannot create its pods", st(e, "/message")));
            } else {
                let problem = format!("has {ready} of {want} pods ready");
                out.push(Finding::new(severity, me, problem, stalled.unwrap_or_default()));
            }
        }
    }
}

/// Whether missing pods are normal: it was just made, scaled, updated or restarted.
fn is_settling(s: &Snapshot, w: &Value, me: &Ref) -> bool {
    let recent = |t: i64| s.now - t < GRACE;
    let changed = |o: &Value, name: &str| {
        let c = arr(o, "/status/conditions").iter().find(|c| st(c, "/type") == name && st(c, "/status") == "False");
        c.is_some_and(|c| recent(time(c, "/lastTransitionTime")))
    };
    recent(time(w, "/metadata/creationTimestamp"))
        || num(w, "/status/observedGeneration") < num(w, "/metadata/generation")
        || changed(w, "Available")
        || s.here("Pod", &me.ns).iter().any(|p| {
            let young = || {
                recent(time(p, "/metadata/creationTimestamp"))
                    || recent(time(p, "/metadata/deletionTimestamp"))
                    || changed(p, "Ready")
            };
            !is_ready(p) && s.owner(p) == *me && young()
        })
}

/// Wanted and ready pods.
pub fn replicas(w: &Value) -> (i64, i64) {
    match st(w, "/kind") {
        "DaemonSet" => (num(w, "/status/desiredNumberScheduled"), num(w, "/status/numberReady")),
        _ => (at(w, "/spec/replicas").and_then(Value::as_i64).unwrap_or(1), num(w, "/status/readyReplicas")),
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
        let mut mine =
            s.here("Pod", st(j, "/metadata/namespace")).iter().filter(|p| st(p, "/metadata/labels/job-name") == name);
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
    let selector = at(service, "/spec/selector");
    let here = s.here("Pod", st(service, "/metadata/namespace")).iter();
    here.filter(move |p| matches(selector, at(p, "/metadata/labels")) && !is_done(p))
}

fn services(s: &Snapshot, out: &mut Vec<Finding>) {
    for svc in s.all("Service") {
        let me = Ref::of(svc);
        let Some(selector) = at(svc, "/spec/selector").and_then(Value::as_object).filter(|o| !o.is_empty()) else {
            continue;
        };
        if st(svc, "/spec/type") == "ExternalName" || !s.knows("Pod") {
            continue;
        }
        let pods: Vec<&Value> = behind(s, svc).collect();
        if pods.is_empty() {
            let wanted = |w: &&Value| matches(at(svc, "/spec/selector"), at(w, "/spec/template/metadata/labels"));
            let mut kinds = ["Deployment", "StatefulSet", "DaemonSet"].iter();
            let maker = kinds.find_map(|k| s.here(k, &me.ns).iter().find(wanted));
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
                let near = s.here("Pod", &me.ns).iter();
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
            if svc["spec"]["publishNotReadyAddresses"] == true {
                continue;
            }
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
            // During an update, pods may differ. One that has the port is enough.
            if let Some(name) = target.as_str() {
                if !ready.iter().any(|p| ports(&p["spec"]).any(|p| st(p, "/name") == name)) {
                    let detail = format!("its target port '{name}' is not a port name of its pods");
                    out.push(Finding::new(Critical, me.clone(), "sends traffic to a port that isn't there", detail));
                }
            } else if let Some(port) = target.as_i64() {
                let fits = |declared: BTreeSet<i64>| declared.is_empty() || declared.contains(&port);
                if ready.iter().any(|p| fits(declared_ports(&p["spec"]))) {
                    continue;
                }
                // Declaring ports is optional, so this is a strong hint and not proof.
                let declared = join(declared_ports(&ready[0]["spec"]));
                let detail = format!("target port {port}, but its pods declare only port {declared}");
                out.push(Finding::new(Warning, me.clone(), "probably sends traffic to the wrong port", detail));
            }
        }
    }
}

/// Service name and port of every backend of an ingress.
pub fn backends(ingress: &Value) -> impl Iterator<Item = &Value> {
    let paths = arr(ingress, "/spec/rules").iter().flat_map(|r| arr(r, "/http/paths"));
    paths.filter_map(|p| at(p, "/backend/service")).chain(at(ingress, "/spec/defaultBackend/service"))
}

fn ingresses(s: &Snapshot, out: &mut Vec<Finding>) {
    if !s.knows("Service") {
        return;
    }
    for ing in s.all("Ingress") {
        let me = Ref::of(ing);
        let mut said = BTreeSet::new();
        for b in backends(ing) {
            // The AWS load balancer controller's word for an action, such as a redirect.
            if st(b, "/port/name") == "use-annotation" {
                continue;
            }
            let service = Ref::new("Service", &me.ns, st(b, "/name"));
            let Some(svc) = s.get(&service) else {
                if said.insert(service.clone()) {
                    let there = join(s.here("Service", &me.ns).iter().take(8).map(|o| st(o, "/metadata/name")));
                    let detail = format!("it routes to {service}, which does not exist. Services there: {there}");
                    out.push(Finding::new(Critical, me.clone(), "routes to a missing service", detail));
                }
                continue;
            };
            let has = |p: &Value| match at(b, "/port/number") {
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
        let found = s.get(&Ref::new("StorageClass", "", class));
        let users = || {
            let uses = |p: &Value| used_by_pod(p, "PersistentVolumeClaim").contains(&me.name.as_str());
            s.here("Pod", &me.ns).iter().any(uses)
        };
        if !class.is_empty() && s.knows("StorageClass") && found.is_none() {
            let names = join(s.all("StorageClass").iter().map(|o| st(o, "/metadata/name")));
            let detail = format!("its storage class '{class}' does not exist. Available: {names}");
            out.push(Finding::new(Critical, me, "gets no volume", detail));
        } else if phase == "Lost" || users() {
            let event = s.event(&me, &["ProvisioningFailed", "FailedBinding"]);
            // It waits for its pod to get a node, so the pod has the problem.
            let waits = found.is_some_and(|c| c["volumeBindingMode"] == "WaitForFirstConsumer");
            if waits && event.is_none() && phase != "Lost" {
                continue;
            }
            out.push(Finding::new(Critical, me, "gets no volume", event.map_or(phase, |e| st(e, "/message"))));
        }
    }
}

/// Policies that let in only pods that don't exist, so nobody gets through.
fn policies(s: &Snapshot, out: &mut Vec<Finding>) {
    let inward = |p: &&Value| {
        let types = arr(p, "/spec/policyTypes");
        types.is_empty() || types.iter().any(|t| t == "Ingress")
    };
    let guards = |p: &Value, pod: &Value| selects(&p["spec"]["podSelector"], at(pod, "/metadata/labels"));
    for p in s.all("NetworkPolicy").iter().filter(inward) {
        let me = Ref::of(p);
        // A policy without rules denies on purpose.
        if arr(p, "/spec/ingress").is_empty() || !lets_nobody_in(s, p) {
            continue;
        }
        let here = s.here("Pod", &me.ns).iter().filter(|o| !is_done(o));
        // Policies add up, so another one may still let traffic in.
        let others: Vec<&Value> = s.here("NetworkPolicy", &me.ns).iter().filter(inward).collect();
        let others: Vec<&Value> = others.into_iter().filter(|q| !lets_nobody_in(s, q)).collect();
        let cut_off = here.filter(|pod| guards(p, pod) && !others.iter().any(|q| guards(q, pod))).count();
        if cut_off == 0 {
            continue;
        }
        let peers = arr(p, "/spec/ingress").iter().flat_map(|r| arr(r, "/from"));
        let want =
            join(peers.map(|peer| Kind::plain_selector(&peer["podSelector"]["matchLabels"]).unwrap_or_default()));
        let detail = format!(
            "it guards {} and lets in only pods with {want}, but no such pod exists. All other traffic to them is dropped",
            super::pods(cut_off)
        );
        out.push(Finding::new(Warning, me, "lets nobody in", detail));
    }
}

/// Only what can be judged from the policy's own namespace: plain pod selectors.
fn lets_nobody_in(s: &Snapshot, policy: &Value) -> bool {
    let ns = st(policy, "/metadata/namespace");
    let fits = |selector: &Value, labels: Option<&Value>| labels.is_some() && selects(selector, labels);
    let exists = |peer: &Value| {
        let wanted = &peer["podSelector"];
        // A workload counts too, since its pods may come and go.
        s.here("Pod", ns).iter().any(|o| !is_done(o) && fits(wanted, at(o, "/metadata/labels")))
            || ["Deployment", "StatefulSet", "DaemonSet", "Job", "CronJob"].iter().any(|kind| {
                let path = match *kind {
                    "CronJob" => "/spec/jobTemplate/spec/template/metadata/labels",
                    _ => "/spec/template/metadata/labels",
                };
                s.here(kind, ns).iter().any(|w| fits(wanted, at(w, path)))
            })
    };
    arr(policy, "/spec/ingress").iter().all(|rule| {
        let from = arr(rule, "/from");
        let local = |p: &Value| p.get("podSelector").is_some() && p.get("namespaceSelector").is_none();
        !from.is_empty() && from.iter().all(|peer| local(peer) && !exists(peer))
    })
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
