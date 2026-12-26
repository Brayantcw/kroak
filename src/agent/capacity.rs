//! How full the cluster is, and who asks for too much or too little.

use super::{
    findings::{is_done, is_ready},
    snapshot::{Ref, Scope, Snapshot, arr, check_namespace, list, st},
};
use crate::k8s::usage;
use kube::Client;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

const MAX: usize = 10;

/// Millicores and MiB.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Amount {
    cpu: u64,
    mem: u64,
}

impl Amount {
    fn read(v: &Value) -> Self {
        Amount { cpu: usage::cpu(st(v, "/cpu")).into(), mem: usage::memory(st(v, "/memory")).into() }
    }

    fn add(&mut self, o: Amount) {
        self.cpu += o.cpu;
        self.mem += o.mem;
    }

    fn max(self, o: Amount) -> Self {
        Amount { cpu: self.cpu.max(o.cpu), mem: self.mem.max(o.mem) }
    }
}

fn percent(part: u64, of: u64) -> u64 {
    (part * 100).checked_div(of).unwrap_or(0)
}

fn cores(milli: u64) -> String {
    format!("{:.1}", milli as f64 / 1000.0)
}

fn gib(mib: u64) -> String {
    format!("{:.1}Gi", mib as f64 / 1024.0)
}

#[derive(Serialize)]
pub struct Capacity {
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<Room>,
    /// The fullest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    nodes: Vec<Node>,
    #[serde(skip_serializing_if = "Option::is_none")]
    more_nodes: Option<usize>,
    /// They ask for much more than they use right now.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    oversized: Vec<String>,
    /// They use most of their limit and may be killed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    near_memory_limit: Vec<String>,
    /// The scheduler can't plan for them, and they are the first to be evicted.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    without_requests: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    waiting_for_room: Vec<String>,
    notes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    could_not_check: Vec<String>,
}

#[derive(Serialize)]
struct Room {
    cpu: String,
    memory: String,
}

#[derive(Serialize)]
struct Node {
    name: String,
    cpu: String,
    memory: String,
    pods: usize,
}

fn room(have: Amount, asked: Amount, used: Option<Amount>) -> Room {
    let used_cpu = used.map_or(String::new(), |u| format!(", {}% used", percent(u.cpu, have.cpu)));
    let used_mem = used.map_or(String::new(), |u| format!(", {}% used", percent(u.mem, have.mem)));
    Room {
        cpu: format!("{} cores, {}% requested{used_cpu}", cores(have.cpu), percent(asked.cpu, have.cpu)),
        memory: format!("{}, {}% requested{used_mem}", gib(have.mem), percent(asked.mem, have.mem)),
    }
}

/// What the scheduler reserves. Sidecars start in order with the init containers, and stay.
fn requested(pod: &Value) -> Amount {
    let read = |c: &Value| Amount::read(&c["resources"]["requests"]);
    let mut stay = Amount::default();
    let mut peak = Amount::default();
    for c in arr(pod, "/spec/initContainers") {
        let mut now = stay;
        now.add(read(c));
        peak = peak.max(now);
        if st(c, "/restartPolicy") == "Always" {
            stay = now;
        }
    }
    arr(pod, "/spec/containers").iter().for_each(|c| stay.add(read(c)));
    let mut all = stay.max(peak);
    // A request for the whole pod replaces those of its containers.
    let whole = read(&pod["spec"]);
    if whole.cpu > 0 {
        all.cpu = whole.cpu;
    }
    if whole.mem > 0 {
        all.mem = whole.mem;
    }
    all.add(Amount::read(&pod["spec"]["overhead"]));
    all
}

type Usage = HashMap<(String, String), Vec<(String, Amount)>>;

async fn metrics(client: &Client, kind: &str, plural: &str, ns: Option<&str>) -> Result<Usage, String> {
    let items = list(client, kind, "/apis/metrics.k8s.io/v1beta1", plural, ns, None, |_| {}).await?;
    let one = |i: &Value| {
        let mut all: Vec<_> =
            arr(i, "/containers").iter().map(|c| (st(c, "/name").into(), Amount::read(&c["usage"]))).collect();
        if let Some(u) = i.get("usage") {
            all.push((String::new(), Amount::read(u)));
        }
        ((st(i, "/metadata/namespace").into(), st(i, "/metadata/name").into()), all)
    };
    Ok(items.iter().map(one).collect())
}

pub async fn capacity(client: &Client, ns: Option<&str>) -> Result<Capacity, String> {
    if let Some(ns) = ns {
        check_namespace(ns)?;
    }
    // Nodes are shared, so their pods are read everywhere even if one namespace is asked for.
    let reads = futures::join!(
        Snapshot::read(client, None, Scope::Room),
        metrics(client, "NodeMetrics", "nodes", None),
        metrics(client, "PodMetrics", "pods", ns)
    );
    let (mut s, node_usage, pod_usage) = reads;
    let everywhere = s.knows("Pod");
    if !everywhere {
        let Some(ns) = ns else { return Err(super::no_pods(&s)) };
        s = Snapshot::read(client, Some(ns), Scope::Room).await;
        if !s.knows("Pod") {
            return Err(super::no_pods(&s));
        }
    }
    let mut c = build(&s, node_usage.as_ref().ok(), pod_usage.as_ref().ok(), ns);
    if !everywhere {
        // Pods of others are out of sight, so nodes would look emptier than they are.
        (c.total, c.nodes, c.more_nodes) = (None, vec![], None);
        c.notes.push("You may not see pods of other namespaces, so the room on nodes is unknown".into());
    }
    if node_usage.is_err() || pod_usage.is_err() {
        c.notes.push("metrics-server gives no usage here, so this only knows what pods request".into());
    }
    Ok(c)
}

fn build(s: &Snapshot, node_usage: Option<&Usage>, pod_usage: Option<&Usage>, ns: Option<&str>) -> Capacity {
    let mut by_node: HashMap<&str, (Amount, usize)> = HashMap::new();
    // Requested, used, pods with usage.
    let mut work: BTreeMap<Ref, (Amount, Amount, u64)> = BTreeMap::new();
    let (mut near, mut bare, mut waiting) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    for p in s.all("Pod").iter().filter(|p| !is_done(p) && st(p, "/status/phase") != "Failed") {
        let asked = requested(p);
        let node = by_node.entry(st(p, "/spec/nodeName")).or_default();
        node.0.add(asked);
        node.1 += 1;
        if ns.is_some_and(|ns| ns != st(p, "/metadata/namespace")) {
            continue;
        }
        let owner = s.owner(p);
        if st(p, "/spec/nodeName").is_empty() {
            *waiting.entry(owner.clone()).or_insert(0) += 1;
        }
        if asked == Amount::default() {
            *bare.entry(owner.clone()).or_insert(0) += 1;
        }
        let key = (st(p, "/metadata/namespace").to_string(), st(p, "/metadata/name").to_string());
        let Some(containers) = pod_usage.and_then(|u| u.get(&key)).filter(|_| is_ready(p)) else { continue };
        let w = work.entry(owner.clone()).or_default();
        w.0.add(asked);
        w.2 += 1;
        for (name, used) in containers {
            w.1.add(*used);
            let spec = arr(p, "/spec/containers").iter().find(|c| st(c, "/name") == name);
            let limit = spec.map_or(0, |c| Amount::read(&c["resources"]["limits"]).mem);
            if limit > 0 && percent(used.mem, limit) >= 85 {
                let worst: &mut (u64, u64) = near.entry((owner.clone(), name.clone())).or_insert((0, limit));
                worst.0 = worst.0.max(percent(used.mem, limit));
            }
        }
    }

    let (mut total, mut asked, mut used) = (Amount::default(), Amount::default(), Amount::default());
    let mut nodes = vec![];
    for n in s.all("Node") {
        let name = st(n, "/metadata/name");
        let have = Amount::read(&n["status"]["allocatable"]);
        let (want, pods) = by_node.get(name).copied().unwrap_or_default();
        let now = node_usage.and_then(|u| u.get(&(String::new(), name.into()))).map(|v| v[0].1);
        total.add(have);
        asked.add(want);
        used.add(now.unwrap_or_default());
        let full = percent(want.cpu, have.cpu).max(percent(want.mem, have.mem));
        let Room { cpu, memory } = room(have, want, now);
        nodes.push((full, Node { name: name.into(), cpu, memory, pods }));
    }
    nodes.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
    let more = nodes.len().saturating_sub(MAX);

    // Worth mentioning from half a core or 512 MiB, when at least 70% of it is unused.
    let spare = |asked: u64, used: u64, least: u64| {
        let free = asked.saturating_sub(used);
        if free >= least && percent(free, asked) >= 70 { free } else { 0 }
    };
    let mut fat: Vec<_> = work
        .iter()
        .map(|(o, (a, u, n))| (spare(a.cpu, u.cpu, 500), spare(a.mem, u.mem, 512), o, a, u, n))
        .filter(|f| f.0 + f.1 > 0)
        .collect();
    // A core costs about as much as 8 GiB.
    fat.sort_by_key(|f| std::cmp::Reverse(f.0 * 8 + f.1));
    let oversized = fat.iter().take(MAX).map(|(cpu, mem, owner, a, u, pods)| {
        let mut parts = vec![];
        if *cpu > 0 {
            parts.push(format!("requests {} cores, uses {}", cores(a.cpu), cores(u.cpu)));
        }
        if *mem > 0 {
            parts.push(format!("requests {} memory, uses {}", gib(a.mem), gib(u.mem)));
        }
        format!("{owner} ({}): {}", super::pods(**pods as usize), parts.join("; "))
    });
    let mut near: Vec<_> = near.into_iter().collect();
    near.sort_by_key(|(_, (p, _))| std::cmp::Reverse(*p));
    let near = near.into_iter().map(|((o, c), (p, limit))| format!("{o}, container '{c}': {p}% of {limit}Mi"));
    let count = |m: BTreeMap<Ref, usize>| {
        let more = m.len().saturating_sub(MAX);
        let mut all: Vec<String> = m.into_iter().take(MAX).map(|(o, n)| format!("{o} ({})", super::pods(n))).collect();
        if more > 0 {
            all.push(format!("and {more} more"));
        }
        all
    };
    let Room { cpu, memory } = room(total, asked, node_usage.map(|_| used));
    Capacity {
        total: (!s.all("Node").is_empty()).then_some(Room { cpu, memory }),
        nodes: nodes.into_iter().take(MAX).map(|(_, n)| n).collect(),
        more_nodes: (more > 0).then_some(more),
        notes: if fat.is_empty() {
            vec![]
        } else {
            vec!["Usage is from this moment only. Check peaks before lowering any request".into()]
        },
        oversized: oversized.collect(),
        near_memory_limit: near.take(MAX).collect(),
        without_requests: count(bare),
        waiting_for_room: count(waiting),
        could_not_check: s.missing.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn waste_and_pressure() {
        let pod = |name: &str, cpu: &str, limit: &str| {
            json!({"kind": "Pod", "metadata": {"name": name, "namespace": "a"}, "spec": {"nodeName": "n1", "containers":
                [{"name": "c", "resources": {"requests": {"cpu": cpu, "memory": "100Mi"}, "limits": {"memory": limit}}}]},
                "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}]}})
        };
        let node = json!({"kind": "Node", "metadata": {"name": "n1"}, "status": {"allocatable": {"cpu": "4", "memory": "4Gi"}}});
        let bare = json!({"kind": "Pod", "metadata": {"name": "bare", "namespace": "a"}, "spec": {"containers": [{}]}});
        let s = Snapshot::from_objects(vec![node, pod("fat", "2", "1Gi"), pod("tight", "100m", "100Mi"), bare], 0);
        let used = |cpu, mem| vec![("c".to_string(), Amount { cpu, mem })];
        let key = |n: &str| ("a".to_string(), n.to_string());
        let usage = HashMap::from([(key("fat"), used(100, 90)), (key("tight"), used(90, 95))]);
        let c = build(&s, None, Some(&usage), None);
        assert_eq!(c.total.unwrap().cpu, "4.0 cores, 52% requested");
        assert_eq!(c.oversized, ["Pod a/fat (1 pod): requests 2.0 cores, uses 0.1"]);
        assert_eq!(c.near_memory_limit, ["Pod a/tight, container 'c': 95% of 100Mi"]);
        assert_eq!(c.without_requests, ["Pod a/bare (1 pod)"]);
        assert_eq!(c.waiting_for_room, ["Pod a/bare (1 pod)"]);
    }

    #[test]
    fn init_containers_count_as_the_scheduler_does() {
        let c = |cpu: &str| json!({"resources": {"requests": {"cpu": cpu}}});
        let mut sidecar = c("100m");
        sidecar["restartPolicy"] = "Always".into();
        let pod = json!({"spec": {"containers": [c("1"), c("500m")], "initContainers": [c("4"), sidecar.clone()]}});
        assert_eq!(requested(&pod).cpu, 4000);
        // A sidecar that starts first is still there when the init container runs.
        let mut pod = json!({"spec": {"containers": [c("1")], "initContainers": [sidecar, c("4")]}});
        assert_eq!(requested(&pod).cpu, 4100);
        pod["spec"]["resources"] = json!({"requests": {"cpu": "2"}});
        pod["spec"]["overhead"] = json!({"cpu": "250m"});
        assert_eq!(requested(&pod).cpu, 2250);
    }
}
