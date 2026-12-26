//! The objects an answer is based on, read once.

use crate::k8s::{client::explain, relations};
use futures::StreamExt;
use kube::{Client, api::ListParams, core::Request};
use serde_json::{Value, json};
use std::{collections::HashMap, fmt};

/// Kind, API path, plural, and whether it lives in a namespace.
const LISTS: [(&str, &str, &str, bool); 15] = [
    ("Node", "/api/v1", "nodes", false),
    ("Pod", "/api/v1", "pods", true),
    ("Deployment", "/apis/apps/v1", "deployments", true),
    ("StatefulSet", "/apis/apps/v1", "statefulsets", true),
    ("DaemonSet", "/apis/apps/v1", "daemonsets", true),
    ("Job", "/apis/batch/v1", "jobs", true),
    ("CronJob", "/apis/batch/v1", "cronjobs", true),
    ("Service", "/api/v1", "services", true),
    ("Ingress", "/apis/networking.k8s.io/v1", "ingresses", true),
    ("PersistentVolumeClaim", "/api/v1", "persistentvolumeclaims", true),
    ("StorageClass", "/apis/storage.k8s.io/v1", "storageclasses", false),
    ("HorizontalPodAutoscaler", "/apis/autoscaling/v2", "horizontalpodautoscalers", true),
    ("Event", "/api/v1", "events", true),
    ("NetworkPolicy", "/apis/networking.k8s.io/v1", "networkpolicies", true),
    ("ReplicaSet", "/apis/apps/v1", "replicasets", true),
];

/// More at once would crowd out others on a busy API server.
const PARALLEL: usize = 6;

/// What an answer needs. A pod takes about 60 KB in memory, so nothing is read for no reason.
#[derive(Clone, Copy, PartialEq)]
pub enum Scope {
    /// Includes workload templates and pod references needed by `why`.
    Object,
    /// Only the fields that the rules look at.
    Problems,
    /// Only nodes and what runs on them.
    Room,
}

impl Scope {
    fn needs(self, kind: &str) -> bool {
        match self {
            Scope::Object => true,
            Scope::Problems => kind != "ReplicaSet",
            Scope::Room => ["Node", "Pod", "Job"].contains(&kind),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ref {
    pub kind: String,
    pub ns: String,
    pub name: String,
}

impl Ref {
    pub fn new(kind: &str, ns: &str, name: &str) -> Self {
        Ref { kind: kind.into(), ns: ns.into(), name: name.into() }
    }

    pub fn of(o: &Value) -> Self {
        Ref::new(st(o, "/kind"), st(o, "/metadata/namespace"), st(o, "/metadata/name"))
    }
}

impl fmt::Display for Ref {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.ns.as_str() {
            "" => write!(f, "{} {}", self.kind, self.name),
            ns => write!(f, "{} {ns}/{}", self.kind, self.name),
        }
    }
}

/// Like `Value::pointer`, which allocates for each step.
pub fn at<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('/').skip(1).try_fold(v, |v, key| v.get(key))
}

pub fn st<'a>(v: &'a Value, path: &str) -> &'a str {
    at(v, path).and_then(Value::as_str).unwrap_or("")
}

pub fn arr<'a>(v: &'a Value, path: &str) -> &'a [Value] {
    at(v, path).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

pub fn num(v: &Value, path: &str) -> i64 {
    at(v, path).and_then(Value::as_i64).unwrap_or(0)
}

/// Unix seconds, or 0.
pub fn time(v: &Value, path: &str) -> i64 {
    st(v, path).parse::<jiff::Timestamp>().map_or(0, |t| t.as_second())
}

/// The status of a condition, and its reason and message.
pub fn condition<'a>(o: &'a Value, name: &str) -> Option<(&'a str, &'a str, &'a str)> {
    let c = arr(o, "/status/conditions").iter().find(|c| st(c, "/type") == name)?;
    Some((st(c, "/status"), st(c, "/reason"), st(c, "/message")))
}

pub fn controller(object: &Value) -> Option<&Value> {
    crate::domain::ownership::controller(arr(object, "/metadata/ownerReferences"), |o| o["controller"].as_bool())
}

pub fn ready(object: &Value) -> bool {
    let conditions = arr(object, "/status/conditions").iter().map(|c| (st(c, "/type"), st(c, "/status")));
    crate::domain::health::ready(conditions, !st(object, "/metadata/deletionTimestamp").is_empty())
}

#[derive(Default)]
pub struct Snapshot {
    /// Sorted by namespace and name.
    lists: HashMap<&'static str, Vec<Value>>,
    /// What could not be read, and why. An answer must not look complete when it isn't.
    pub missing: Vec<String>,
    pub now: i64,
}

impl Snapshot {
    /// Reads a namespace, or everything.
    pub async fn read(client: &Client, ns: Option<&str>, scope: Scope) -> Self {
        let read = |(kind, api, plural, namespaced): (_, _, _, bool)| async move {
            let fields = match (kind, scope) {
                ("Event", _) => Some("type=Warning"),
                ("Pod", Scope::Room) => Some("status.phase!=Succeeded,status.phase!=Failed"),
                _ => None,
            };
            let items = list(client, api, plural, ns.filter(|_| namespaced), fields, |mut o| {
                o["kind"] = json!(kind);
                project(&mut o, scope);
                o
            })
            .await;
            (kind, plural, items)
        };
        // Collected first, or the compiler can't tell that the future may move between threads.
        let reads: Vec<_> = LISTS.into_iter().filter(|l| scope.needs(l.0)).map(read).collect();
        let results: Vec<_> = futures::stream::iter(reads).buffered(PARALLEL).collect().await;
        let mut s = Snapshot::empty();
        for (kind, plural, result) in results {
            match result {
                Ok(items) => s.insert(kind, items),
                Err(e) => s.missing.push(format!("{plural}: {e}")),
            }
        }
        s
    }

    fn insert(&mut self, kind: &'static str, mut items: Vec<Value>) {
        items.sort_by(|a, b| key(a).cmp(&key(b)));
        self.lists.insert(kind, items);
    }

    pub fn empty() -> Self {
        Snapshot { now: jiff::Timestamp::now().as_second(), ..Default::default() }
    }

    #[cfg(test)]
    pub fn from_objects(objects: Vec<Value>, now: i64) -> Self {
        let mut s = Snapshot { now, ..Default::default() };
        for (kind, ..) in LISTS {
            s.insert(kind, objects.iter().filter(|o| st(o, "/kind") == kind).cloned().collect());
        }
        s
    }

    pub fn all(&self, kind: &str) -> &[Value] {
        self.lists.get(kind).map_or(&[], Vec::as_slice)
    }

    /// Everything of a kind in one namespace.
    pub fn here(&self, kind: &str, ns: &str) -> &[Value] {
        let all = self.all(kind);
        let all = &all[all.partition_point(|o| st(o, "/metadata/namespace") < ns)..];
        &all[..all.partition_point(|o| st(o, "/metadata/namespace") == ns)]
    }

    pub fn get(&self, r: &Ref) -> Option<&Value> {
        let here = self.here(&r.kind, &r.ns);
        here.binary_search_by(|o| st(o, "/metadata/name").cmp(&r.name)).ok().map(|i| &here[i])
    }

    /// False if the list could not be read, so nothing may be concluded from what isn't there.
    pub fn knows(&self, kind: &str) -> bool {
        self.lists.contains_key(kind)
    }

    /// The workload a pod belongs to: a Deployment and not its ReplicaSet, a CronJob and not its Job.
    pub fn owner(&self, pod: &Value) -> Ref {
        let ns = st(pod, "/metadata/namespace");
        let Some(o) = controller(pod) else { return Ref::of(pod) };
        let (kind, name) = crate::domain::ownership::workload(
            st(o, "/kind"),
            st(o, "/name"),
            st(pod, "/metadata/labels/pod-template-hash"),
        );
        match kind {
            "Job" => {
                let job = Ref::new("Job", ns, name);
                self.get(&job).map_or(job, |j| self.job_owner(j))
            }
            // Static pods belong to their node, which says nothing about what they are.
            "Node" => Ref::of(pod),
            _ => Ref::new(kind, ns, name),
        }
    }

    /// The workload behind a pod name, for events that outlive their pod.
    pub fn pod_owner(&self, r: &Ref) -> String {
        self.get(r).map_or_else(|| r.to_string(), |p| self.owner(p).to_string())
    }

    pub fn job_owner(&self, job: &Value) -> Ref {
        match controller(job) {
            Some(o) if st(o, "/kind") == "CronJob" => {
                Ref::new("CronJob", st(job, "/metadata/namespace"), st(o, "/name"))
            }
            _ => Ref::of(job),
        }
    }

    /// The newest warning event about an object that lives in a namespace.
    pub fn event(&self, r: &Ref, reasons: &[&str]) -> Option<&Value> {
        let about = |e: &&Value| {
            st(e, "/involvedObject/name") == r.name
                && st(e, "/involvedObject/kind") == r.kind
                && reasons.contains(&st(e, "/reason"))
        };
        self.here("Event", &r.ns).iter().filter(about).max_by_key(|e| seen(e))
    }
}

/// When an event last happened.
pub fn seen(e: &Value) -> i64 {
    let times = ["/series/lastObservedTime", "/lastTimestamp", "/eventTime", "/metadata/creationTimestamp"];
    times.iter().map(|p| time(e, p)).find(|t| *t > 0).unwrap_or(0)
}

fn key(o: &Value) -> (&str, &str) {
    (st(o, "/metadata/namespace"), st(o, "/metadata/name"))
}

fn keep(v: &mut Value, fields: &[&str]) {
    if let Some(m) = v.as_object_mut() {
        m.retain(|key, _| fields.contains(&key.as_str()));
    }
}

fn room(o: &mut Value) {
    match st(o, "/kind") {
        "Node" => {
            keep(o, &["kind", "metadata", "status"]);
            keep(&mut o["metadata"], &["name"]);
            keep(&mut o["status"], &["allocatable"]);
        }
        "Job" => {
            keep(o, &["kind", "metadata"]);
            keep(&mut o["metadata"], &["name", "namespace", "ownerReferences"]);
        }
        "Pod" => {
            keep(&mut o["metadata"], &["name", "namespace", "ownerReferences", "labels", "deletionTimestamp"]);
            if let Some(labels) = o["metadata"].get_mut("labels") {
                keep(labels, &["pod-template-hash"]);
            }
            keep(&mut o["status"], &["phase", "conditions"]);
            if let Some(conditions) = o.pointer_mut("/status/conditions").and_then(Value::as_array_mut) {
                conditions.retain(|c| c["type"] == "Ready");
            }
            keep(&mut o["spec"], &["nodeName", "resources", "overhead", "containers", "initContainers"]);
            for path in ["/spec/containers", "/spec/initContainers"] {
                for c in o.pointer_mut(path).and_then(Value::as_array_mut).into_iter().flatten() {
                    keep(c, &["name", "resources", "restartPolicy"]);
                }
            }
        }
        _ => {}
    }
}

/// Project each item before requesting the next page.
pub(super) fn project(o: &mut Value, scope: Scope) {
    fn drop(v: Option<&mut Value>, keys: &[&str]) {
        if let Some(m) = v.and_then(Value::as_object_mut) {
            keys.iter().for_each(|k| std::mem::drop(m.remove(*k)));
        }
    }
    if scope == Scope::Room {
        return room(o);
    }
    if o["kind"] == "Node" {
        keep(&mut o["metadata"], &["name", "deletionTimestamp"]);
        keep(&mut o["spec"], &["unschedulable"]);
        keep(&mut o["status"], &["conditions"]);
        return;
    }
    drop(o.get_mut("metadata"), &["managedFields", "resourceVersion", "generateName"]);
    drop(o.get_mut("status"), &["images"]);
    if scope == Scope::Problems {
        drop(o.get_mut("metadata"), &["annotations", "uid"]);
        drop(o.pointer_mut("/spec/template"), &["spec"]);
        drop(o.pointer_mut("/spec/jobTemplate/spec/template"), &["spec"]);
    }
    if o["kind"] != "Pod" {
        return;
    }
    const SPEC: [&str; 9] = [
        "tolerations",
        "securityContext",
        "affinity",
        "topologySpreadConstraints",
        "schedulerName",
        "dnsPolicy",
        "serviceAccount",
        "enableServiceLinks",
        "preemptionPolicy",
    ];
    const CONTAINER: [&str; 11] = [
        "env",
        "envFrom",
        "command",
        "args",
        "volumeMounts",
        "securityContext",
        "livenessProbe",
        "lifecycle",
        "terminationMessagePath",
        "terminationMessagePolicy",
        "imagePullPolicy",
    ];
    drop(o.get_mut("spec"), &SPEC);
    drop(o.get_mut("status"), &["hostIPs", "podIPs", "hostIP", "podIP", "qosClass"]);
    if scope == Scope::Problems
        && let Some(v) = o.pointer_mut("/spec/volumes").and_then(Value::as_array_mut)
    {
        v.retain(|v| v.get("persistentVolumeClaim").is_some());
    }
    for path in ["/spec/containers", "/spec/initContainers"] {
        for c in o.pointer_mut(path).and_then(Value::as_array_mut).into_iter().flatten() {
            if scope == Scope::Problems {
                drop(Some(c), &CONTAINER);
            } else {
                drop(
                    Some(c),
                    &[
                        "volumeMounts",
                        "securityContext",
                        "lifecycle",
                        "terminationMessagePath",
                        "terminationMessagePolicy",
                        "imagePullPolicy",
                    ],
                );
            }
        }
    }
    for path in ["/status/containerStatuses", "/status/initContainerStatuses"] {
        for c in o.pointer_mut(path).and_then(Value::as_array_mut).into_iter().flatten() {
            drop(Some(c), &["containerID", "imageID", "volumeMounts", "allocatedResources", "resources", "user"]);
        }
    }
}

/// A namespace becomes part of a request's path, so anything else in it could lead elsewhere.
pub fn check_namespace(ns: &str) -> Result<(), String> {
    let plain = ns.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let ok = plain && (1..=63).contains(&ns.len()) && !ns.starts_with('-') && !ns.ends_with('-');
    ok.then_some(()).ok_or_else(|| "that is not the name of a namespace".into())
}

pub async fn list<T>(
    client: &Client,
    api: &str,
    plural: &str,
    ns: Option<&str>,
    fields: Option<&str>,
    project: impl Fn(Value) -> T,
) -> Result<Vec<T>, String> {
    let url = match ns {
        Some(ns) => {
            check_namespace(ns)?;
            format!("{api}/namespaces/{ns}/{plural}")
        }
        None => format!("{api}/{plural}"),
    };
    let first = ListParams { field_selector: fields.map(Into::into), ..Default::default() }.limit(500);
    let mut params = first.clone();
    let mut all = vec![];
    let mut restarted = false;
    loop {
        let request = Request::new(&url).list(&params).map_err(|e| e.to_string())?;
        let mut page: Value = match client.request(request).await {
            // The server forgets a list after some minutes. A new one is complete again.
            Err(kube::Error::Api(e)) if e.code == 410 && !restarted => {
                restarted = true;
                all.clear();
                params = first.clone();
                continue;
            }
            page => page.map_err(|e| explain(&e))?,
        };
        let items = page["items"].as_array_mut().map(std::mem::take).unwrap_or_default();
        all.extend(items.into_iter().map(&project));
        match st(&page, "/metadata/continue") {
            "" => return Ok(all),
            token => params = first.clone().continue_token(token),
        }
    }
}

/// The names of everything of some type a pod uses.
pub fn used_by_pod<'a>(pod: &'a Value, kind: &str) -> Vec<&'a str> {
    relations::pod_uses(pod).into_iter().filter(|(k, _)| *k == kind).map(|(_, name)| name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workload_follows_the_controller_not_the_first_reference() {
        let s = Snapshot::empty();
        let mut pod = json!({"kind":"Pod","metadata":{"namespace":"shop","name":"web-abc-x",
        "labels":{"pod-template-hash":"abc"},"ownerReferences":[
            {"kind":"Job","name":"other","controller":false},
            {"kind":"ReplicaSet","name":"web-abc","controller":true}
        ]}});
        assert_eq!(s.owner(&pod), Ref::new("Deployment", "shop", "web"));
        pod["metadata"]["ownerReferences"][1]["controller"] = json!(false);
        assert_eq!(s.owner(&pod), Ref::of(&pod));
    }

    #[test]
    fn missing_list_is_not_an_empty_list() {
        let mut snapshot = Snapshot::empty();
        snapshot.insert("Pod", vec![]);
        assert!(snapshot.knows("Pod"));
        assert!(!snapshot.knows("Service"));
    }

    #[test]
    fn a_namespace_cannot_change_the_path() {
        for ns in ["", "b/services/web:80/proxy/x?y=", "..", "a%2Fb", "A", "-a", "a b", &"a".repeat(64)] {
            assert!(check_namespace(ns).is_err(), "{ns}");
        }
        assert!(check_namespace("team-1").is_ok());
    }

    #[test]
    fn lookups_respect_the_namespace() {
        let pod = |ns: &str, name: &str| json!({"kind": "Pod", "metadata": {"namespace": ns, "name": name}});
        let all = vec![pod("b", "x"), pod("a-1", "y"), pod("a", "z"), pod("a", "x"), pod("c", "x")];
        let s = Snapshot::from_objects(all, 0);
        assert_eq!(s.here("Pod", "a").len(), 2);
        assert!(s.here("Pod", "aa").is_empty() && s.here("Service", "a").is_empty());
        assert!(s.get(&Ref::new("Pod", "a", "z")).is_some() && s.get(&Ref::new("Pod", "b", "z")).is_none());
    }
}
