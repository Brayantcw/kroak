//! The objects an answer is based on, read once.

use crate::k8s::{client::explain, relations};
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
    // Only for questions about one object.
    ("ReplicaSet", "/apis/apps/v1", "replicasets", true),
];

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

pub fn st<'a>(v: &'a Value, path: &str) -> &'a str {
    v.pointer(path).and_then(Value::as_str).unwrap_or("")
}

pub fn arr<'a>(v: &'a Value, path: &str) -> &'a [Value] {
    v.pointer(path).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

pub fn num(v: &Value, path: &str) -> i64 {
    v.pointer(path).and_then(Value::as_i64).unwrap_or(0)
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

/// Whether plain labels contain everything a plain selector asks for.
pub fn matches(selector: Option<&Value>, labels: Option<&Value>) -> bool {
    let Some(want) = selector.and_then(Value::as_object).filter(|s| !s.is_empty()) else { return false };
    want.iter().all(|(k, v)| labels.and_then(|l| l.get(k)) == Some(v))
}

/// Like `matches`, for `matchLabels` and `matchExpressions`. Empty selects everything.
pub fn selects(selector: &Value, labels: Option<&Value>) -> bool {
    let label = |k: &str| labels.and_then(|l| l.get(k)).and_then(Value::as_str);
    let plain = selector["matchLabels"].as_object().into_iter().flatten().all(|(k, v)| label(k) == v.as_str());
    plain
        && arr(selector, "/matchExpressions").iter().all(|e| {
            let have = label(st(e, "/key"));
            let listed = have.is_some_and(|h| arr(e, "/values").iter().any(|v| v == h));
            match st(e, "/operator") {
                "In" => listed,
                "NotIn" => !listed,
                "Exists" => have.is_some(),
                _ => have.is_none(),
            }
        })
}

#[derive(Default)]
pub struct Snapshot {
    lists: HashMap<&'static str, Vec<Value>>,
    /// What could not be read, and why. An answer must not look complete when it isn't.
    pub missing: Vec<String>,
    pub now: i64,
}

impl Snapshot {
    /// Reads a namespace, or everything. `full` adds what only matters for a single object.
    pub async fn read(client: &Client, ns: Option<&str>, full: bool) -> Self {
        let lists = &LISTS[..if full { LISTS.len() } else { LISTS.len() - 1 }];
        let results = futures::future::join_all(lists.iter().map(|&(kind, api, plural, namespaced)| async move {
            let fields = (kind == "Event").then_some("type=Warning");
            (kind, plural, list(client, kind, api, plural, ns.filter(|_| namespaced), fields).await)
        }))
        .await;
        let mut s = Snapshot { now: jiff::Timestamp::now().as_second(), ..Default::default() };
        for (kind, plural, result) in results {
            match result {
                Ok(items) => drop(s.lists.insert(kind, items)),
                Err(e) => s.missing.push(format!("{plural}: {e}")),
            }
        }
        s
    }

    pub fn empty() -> Self {
        Snapshot { now: jiff::Timestamp::now().as_second(), ..Default::default() }
    }

    #[cfg(test)]
    pub fn from_objects(objects: Vec<Value>, now: i64) -> Self {
        let mut s = Snapshot { now, ..Default::default() };
        for o in objects {
            let (kind, ..) = LISTS.iter().find(|l| l.0 == st(&o, "/kind")).expect("a kind we read");
            s.lists.entry(kind).or_default().push(o);
        }
        s
    }

    pub fn all(&self, kind: &str) -> &[Value] {
        self.lists.get(kind).map_or(&[], Vec::as_slice)
    }

    pub fn get(&self, r: &Ref) -> Option<&Value> {
        self.all(&r.kind).iter().find(|o| st(o, "/metadata/name") == r.name && st(o, "/metadata/namespace") == r.ns)
    }

    /// False if the list could not be read, so nothing may be concluded from what isn't there.
    pub fn knows(&self, kind: &str) -> bool {
        cfg!(test) || self.lists.contains_key(kind)
    }

    /// The workload a pod belongs to: a Deployment and not its ReplicaSet, a CronJob and not its Job.
    pub fn owner(&self, pod: &Value) -> Ref {
        let ns = st(pod, "/metadata/namespace");
        let Some(o) = arr(pod, "/metadata/ownerReferences").first() else { return Ref::of(pod) };
        let (kind, name) = (st(o, "/kind"), st(o, "/name"));
        match kind {
            "ReplicaSet" => {
                let hash = st(pod, "/metadata/labels/pod-template-hash");
                match name.strip_suffix(hash).and_then(|n| n.strip_suffix('-')) {
                    Some(deployment) if !hash.is_empty() => Ref::new("Deployment", ns, deployment),
                    _ => Ref::new(kind, ns, name),
                }
            }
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
        match arr(job, "/metadata/ownerReferences").first() {
            Some(o) if st(o, "/kind") == "CronJob" => {
                Ref::new("CronJob", st(job, "/metadata/namespace"), st(o, "/name"))
            }
            _ => Ref::of(job),
        }
    }

    /// The newest warning event about an object.
    pub fn event(&self, r: &Ref, reasons: &[&str]) -> Option<&Value> {
        let about = |e: &&Value| {
            st(e, "/involvedObject/name") == r.name
                && st(e, "/involvedObject/kind") == r.kind
                && st(e, "/involvedObject/namespace") == r.ns
                && reasons.contains(&st(e, "/reason"))
        };
        self.all("Event").iter().filter(about).max_by_key(|e| seen(e))
    }
}

/// When an event last happened.
pub fn seen(e: &Value) -> i64 {
    let times = ["/series/lastObservedTime", "/lastTimestamp", "/eventTime", "/metadata/creationTimestamp"];
    times.iter().map(|p| time(e, p)).find(|t| *t > 0).unwrap_or(0)
}

pub async fn list(
    client: &Client,
    kind: &str,
    api: &str,
    plural: &str,
    ns: Option<&str>,
    fields: Option<&str>,
) -> Result<Vec<Value>, String> {
    let url = match ns {
        Some(ns) => format!("{api}/namespaces/{ns}/{plural}"),
        None => format!("{api}/{plural}"),
    };
    let mut params = ListParams { field_selector: fields.map(Into::into), ..Default::default() }.limit(500);
    let mut all = vec![];
    loop {
        let request = Request::new(&url).list(&params).map_err(|e| e.to_string())?;
        let mut page: Value = client.request(request).await.map_err(|e| explain(&e))?;
        for mut o in page["items"].as_array_mut().map(std::mem::take).unwrap_or_default() {
            // List items don't carry their kind.
            o["kind"] = json!(kind);
            if let Some(m) = o["metadata"].as_object_mut() {
                m.remove("managedFields");
            }
            if let Some(s) = o["status"].as_object_mut() {
                s.remove("images");
            }
            all.push(o);
        }
        match st(&page, "/metadata/continue") {
            "" => return Ok(all),
            token => params = params.continue_token(token),
        }
    }
}

/// The names of everything of some type a pod uses.
pub fn used_by_pod<'a>(pod: &'a Value, kind: &str) -> Vec<&'a str> {
    relations::pod_uses(pod).into_iter().filter(|(k, _)| *k == kind).map(|(_, name)| name).collect()
}
