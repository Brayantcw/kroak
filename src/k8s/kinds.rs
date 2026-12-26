//! The built-in kinds: how to find them, which columns they show, and how an
//! API object becomes a `Row`.
//!
//! The structs here list only the fields we display. Serde skips the rest
//! (env, volumes, managedFields, image lists) without allocating it.

use super::watch::Watcher;
use crate::domain::{health, ownership, quantities, scheduling, selectors::query as labels_to_selector};
use crate::store::{Cell, Health, Interner, Row};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference, Time};
use kube::{
    Resource,
    core::{ApiResource, DynamicResourceScope},
};
use serde::{Deserialize, Deserializer, de::IgnoredAny};
use std::{borrow::Cow, collections::BTreeMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Contexts,
    Namespaces,
    Nodes,
    Pods,
    Deployments,
    ReplicaSets,
    StatefulSets,
    DaemonSets,
    Jobs,
    CronJobs,
    Services,
    Ingresses,
    ConfigMaps,
    Secrets,
    Pvcs,
    Pvs,
    Hpas,
    ServiceAccounts,
    Events,
    /// Port-forwards of this session.
    Forwards,
    /// What our own keys do.
    Keys,
    /// The containers of one pod.
    Containers,
    /// What an object is connected to.
    Relations,
    /// Anything else the cluster serves, found by discovery.
    Custom(&'static Info),
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Info {
    pub title: &'static str,
    /// The name in API URLs.
    pub plural: &'static str,
    /// Names accepted after `:`; the title always works too.
    pub aliases: &'static [&'static str],
    pub group: &'static str,
    pub version: &'static str,
    pub api_kind: &'static str,
    pub namespaced: bool,
    /// Columns between NAME and AGE. A leading `+` means wide mode only.
    pub columns: &'static [&'static str],
}

const fn info(
    title: &'static str,
    aliases: &'static [&'static str],
    group: &'static str,
    version: &'static str,
    api_kind: &'static str,
    namespaced: bool,
    columns: &'static [&'static str],
) -> Info {
    Info { title, plural: title, aliases, group, version, api_kind, namespaced, columns }
}

impl Kind {
    /// Built-in kinds that can be opened by name.
    pub const ALL: [Kind; 21] = {
        use Kind::*;
        [
            Contexts,
            Namespaces,
            Nodes,
            Pods,
            Deployments,
            ReplicaSets,
            StatefulSets,
            DaemonSets,
            Jobs,
            CronJobs,
            Services,
            Ingresses,
            ConfigMaps,
            Secrets,
            Pvcs,
            Pvs,
            Hpas,
            ServiceAccounts,
            Events,
            Forwards,
            Keys,
        ]
    };

    pub fn info(self) -> &'static Info {
        macro_rules! i { ($($a:expr),* $(,)?) => {{ static I: Info = info($($a),*); &I }}; }
        const RBS: &[&str] = &["READY", "UP-TO-DATE", "AVAILABLE", "+SELECTOR"];
        match self {
            Kind::Custom(info) => info,
            Kind::Relations => i!("relations", &[], "", "", "", false, &["RELATION", "KIND", "NAMESPACE"]),
            Kind::Keys => {
                i!("keys", &["config", "keybindings", "settings"], "", "", "", false, &["KEY", "DEFAULT", "DOES"])
            }
            Kind::Forwards => {
                const COLUMNS: &[&str] = &["STATUS", "LOCAL", "PORT", "OPEN", "TOTAL", "CONTEXT"];
                i!("portforwards", &["pf", "portforward", "forwards"], "", "", "", false, COLUMNS)
            }
            Kind::Containers => {
                const COLUMNS: &[&str] = &["ROLE", "READY", "STATE", "RESTARTS", "CPU", "MEM", "PORTS", "IMAGE"];
                i!("containers", &[], "", "v1", "Pod", true, COLUMNS)
            }
            Kind::Contexts => i!("contexts", &["ctx", "context"], "", "", "", false, &["CLUSTER", "NAMESPACE"]),
            Kind::Namespaces => i!("namespaces", &["ns", "namespace"], "", "v1", "Namespace", false, &["STATUS"]),
            Kind::Nodes => i!(
                "nodes",
                &["no", "node"],
                "",
                "v1",
                "Node",
                false,
                &[
                    "STATUS",
                    "ROLES",
                    "TAINTS",
                    "VERSION",
                    "INTERNAL-IP",
                    "CPU",
                    "%CPU",
                    "MEM",
                    "%MEM",
                    "+CPU/A",
                    "+MEM/A",
                    "+TYPE",
                    "+CAPACITY",
                    "+ZONE",
                    "+PODS/A",
                    "+KERNEL"
                ]
            ),
            Kind::Pods => {
                const COLUMNS: &[&str] = &[
                    "READY", "STATUS", "RESTARTS", "CPU", "MEM", "IP", "NODE", "+CPU/R", "+MEM/R", "+MEM/L", "+OWNER",
                ];
                i!("pods", &["po", "pod"], "", "v1", "Pod", true, COLUMNS)
            }
            Kind::Deployments => {
                i!("deployments", &["dp", "deploy", "deployment"], "apps", "v1", "Deployment", true, RBS)
            }
            Kind::ReplicaSets => i!(
                "replicasets",
                &["rs", "replicaset"],
                "apps",
                "v1",
                "ReplicaSet",
                true,
                &["READY", "AVAILABLE", "+SELECTOR"]
            ),
            Kind::StatefulSets => i!(
                "statefulsets",
                &["sts", "statefulset"],
                "apps",
                "v1",
                "StatefulSet",
                true,
                &["READY", "SERVICE", "+SELECTOR"]
            ),
            Kind::DaemonSets => i!("daemonsets", &["ds", "daemonset"], "apps", "v1", "DaemonSet", true, RBS),
            Kind::Jobs => i!("jobs", &["job"], "batch", "v1", "Job", true, &["COMPLETIONS", "STATUS", "FINISHED"]),
            Kind::CronJobs => i!(
                "cronjobs",
                &["cj", "cronjob"],
                "batch",
                "v1",
                "CronJob",
                true,
                &["SCHEDULE", "SUSPEND", "ACTIVE", "LAST SCHEDULE"]
            ),
            Kind::Services => i!(
                "services",
                &["svc", "service"],
                "",
                "v1",
                "Service",
                true,
                &["TYPE", "CLUSTER-IP", "EXTERNAL-IP", "PORTS", "+SELECTOR"]
            ),
            Kind::Ingresses => i!(
                "ingresses",
                &["ing", "ingress"],
                "networking.k8s.io",
                "v1",
                "Ingress",
                true,
                &["CLASS", "HOSTS", "ADDRESS"]
            ),
            Kind::ConfigMaps => i!("configmaps", &["cm", "configmap"], "", "v1", "ConfigMap", true, &[]),
            Kind::Secrets => i!("secrets", &["sec", "secret"], "", "v1", "Secret", true, &[]),
            Kind::Pvcs => i!(
                "persistentvolumeclaims",
                &["pvc", "pvcs"],
                "",
                "v1",
                "PersistentVolumeClaim",
                true,
                &["STATUS", "VOLUME", "CAPACITY", "ACCESS", "CLASS"]
            ),
            Kind::Pvs => i!(
                "persistentvolumes",
                &["pv", "pvs"],
                "",
                "v1",
                "PersistentVolume",
                false,
                &["CAPACITY", "ACCESS", "RECLAIM", "STATUS", "CLAIM", "CLASS"]
            ),
            Kind::Hpas => i!(
                "horizontalpodautoscalers",
                &["hpa", "hpas"],
                "autoscaling",
                "v2",
                "HorizontalPodAutoscaler",
                true,
                &["REFERENCE", "MIN", "MAX", "REPLICAS"]
            ),
            Kind::ServiceAccounts => {
                i!("serviceaccounts", &["sa", "serviceaccount"], "", "v1", "ServiceAccount", true, &[])
            }
            Kind::Events => i!(
                "events",
                &["ev", "event"],
                "",
                "v1",
                "Event",
                true,
                &["LAST SEEN", "TYPE", "REASON", "OBJECT", "COUNT", "MESSAGE"]
            ),
        }
    }

    /// Lists something of our own, not of the cluster.
    pub fn is_local(self) -> bool {
        matches!(self, Kind::Contexts | Kind::Forwards | Kind::Keys)
    }

    /// Where a column is in a row's cells.
    pub fn column(self, name: &str) -> Option<usize> {
        self.info().columns.iter().position(|c| c.trim_start_matches('+') == name)
    }

    pub fn parse(name: &str) -> Option<Kind> {
        let name = name.to_lowercase();
        Kind::ALL.into_iter().find(|k| k.info().title == name || k.info().aliases.contains(&name.as_str()))
    }

    /// The built-in kind for an API group and kind, as written in references.
    pub fn from_api(group: &str, api_kind: &str) -> Option<Kind> {
        let mut all = Kind::ALL.into_iter().filter(|k| !k.is_local());
        all.find(|k| k.info().api_kind == api_kind && k.info().group == group)
    }

    /// `a=b,c=d` from a plain label map; `None` if it is empty.
    pub fn plain_selector(labels: &serde_json::Value) -> Option<String> {
        let labels = Labels::deserialize(labels).ok()?;
        (!labels.is_empty()).then(|| labels_to_selector(&labels))
    }

    /// The pod selector of a workload object.
    pub fn pod_selector(object: &serde_json::Value) -> Option<String> {
        let kind = object["kind"].as_str()?;
        if !matches!(kind, "Deployment" | "ReplicaSet" | "StatefulSet" | "DaemonSet" | "Job") {
            return None;
        }
        Some(Selector::deserialize(&object["spec"]["selector"]).ok()?.query())
    }

    pub fn resource(self) -> ApiResource {
        let i = self.info();
        let api_version = if i.group.is_empty() { i.version.into() } else { format!("{}/{}", i.group, i.version) };
        ApiResource {
            group: i.group.into(),
            version: i.version.into(),
            api_version,
            kind: i.api_kind.into(),
            plural: if self == Kind::Containers { "pods" } else { i.plural }.into(),
        }
    }

    pub async fn watch(self, w: Watcher) {
        match self {
            Kind::Contexts | Kind::Forwards | Kind::Keys => {}
            Kind::Relations => super::relations::run(w).await,
            Kind::Containers => w.run_many(containers).await,
            Kind::Custom(_) => w.run(metadata_only).await,
            Kind::Namespaces => w.run(namespace).await,
            Kind::Nodes => w.run(node).await,
            Kind::Pods => w.run(pod).await,
            Kind::Deployments => w.run(deployment).await,
            Kind::ReplicaSets => w.run(replica_set).await,
            Kind::StatefulSets => w.run(stateful_set).await,
            Kind::DaemonSets => w.run(daemon_set).await,
            Kind::Jobs => w.run(job).await,
            Kind::CronJobs => w.run(cron_job).await,
            Kind::Services => w.run(service).await,
            Kind::Ingresses => w.run(ingress).await,
            Kind::ConfigMaps | Kind::Secrets | Kind::ServiceAccounts => w.run(metadata_only).await,
            Kind::Pvcs => w.run(pvc).await,
            Kind::Pvs => w.run(pv).await,
            Kind::Hpas => w.run(hpa).await,
            Kind::Events => w.run(event).await,
        }
    }
}

// ---- Decoding ----

/// Go servers send `null` for some empty lists, which serde's `default` rejects.
fn nullable<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

macro_rules! part {
    ($($name:ident { $($(#[$a:meta])* $f:ident: $t:ty),* $(,)? })*) => {$(
        #[derive(Clone, Debug, Default, Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct $name { $($(#[$a])* #[serde(default, deserialize_with = "nullable")] $f: $t),* }
    )*};
}

macro_rules! object {
    ($($name:ident meta_only=$m:literal { $($(#[$a:meta])* $f:ident: $t:ty),* $(,)? })*) => {$(
        #[derive(Clone, Debug, Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub(super) struct $name {
            #[serde(deserialize_with = "lean_meta")]
            metadata: ObjectMeta,
            $($(#[$a])* #[serde(default, deserialize_with = "nullable")] $f: $t),*
        }
        impl Resource for $name {
            type DynamicType = ApiResource;
            type Scope = DynamicResourceScope;
            fn kind(d: &ApiResource) -> Cow<'_, str> { d.kind.as_str().into() }
            fn group(d: &ApiResource) -> Cow<'_, str> { d.group.as_str().into() }
            fn version(d: &ApiResource) -> Cow<'_, str> { d.version.as_str().into() }
            fn plural(d: &ApiResource) -> Cow<'_, str> { d.plural.as_str().into() }
            fn metadata_api() -> bool { $m }
            fn meta(&self) -> &ObjectMeta { &self.metadata }
            fn meta_mut(&mut self) -> &mut ObjectMeta { &mut self.metadata }
        }
    )*};
}

/// `ObjectMeta` without managedFields and annotations, often the largest part of an object.
fn lean_meta<'de, D: Deserializer<'de>>(d: D) -> Result<ObjectMeta, D::Error> {
    let m = Meta::deserialize(d)?;
    Ok(ObjectMeta {
        name: m.name,
        namespace: m.namespace,
        uid: m.uid,
        resource_version: m.resource_version,
        creation_timestamp: m.creation_timestamp,
        deletion_timestamp: m.deletion_timestamp,
        labels: m.labels,
        owner_references: m.owner_references,
        ..Default::default()
    })
}

type Labels = BTreeMap<String, String>;

part! {
    Meta {
        name: Option<String>, namespace: Option<String>, uid: Option<String>, resource_version: Option<String>,
        creation_timestamp: Option<Time>, deletion_timestamp: Option<Time>,
        labels: Option<Labels>, owner_references: Option<Vec<OwnerReference>>,
    }
    Selector { match_labels: Labels, match_expressions: Vec<Requirement> }
    Requirement { key: String, operator: String, values: Vec<String> }
    Condition { r#type: String, status: String }
    PodSpec {
        node_name: String, containers: Vec<ContainerSpec>, init_containers: Vec<InitContainer>,
        resources: Resources, overhead: Capacity,
    }
    ContainerSpec { name: String, image: String, ports: Vec<ContainerPort>, resources: Resources }
    Resources { requests: Capacity, limits: Capacity }
    ContainerPort { container_port: u32, protocol: String }
    InitContainer { name: String, image: String, restart_policy: String, resources: Resources }
    PodStatus {
        phase: String, reason: String, #[serde(rename = "podIP")] pod_ip: String, conditions: Vec<Condition>,
        container_statuses: Vec<ContainerStatus>, init_container_statuses: Vec<ContainerStatus>,
    }
    ContainerStatus { name: String, ready: bool, started: bool, restart_count: i64, state: State }
    State { waiting: Option<Waiting>, running: Option<Running>, terminated: Option<Terminated> }
    Running { started_at: Option<Time> }
    Waiting { reason: String }
    Terminated { reason: String, exit_code: i32, signal: i32, started_at: Option<Time> }
    WorkloadSpec { replicas: Option<u32>, selector: Selector, service_name: String }
    WorkloadStatus {
        ready_replicas: u32, updated_replicas: i64, available_replicas: i64,
        desired_number_scheduled: u32, number_ready: u32, updated_number_scheduled: i64, number_available: i64,
    }
    JobSpec { completions: Option<u32>, selector: Selector, suspend: bool }
    JobStatus { succeeded: u32, active: u32, completion_time: Option<Time>, conditions: Vec<Condition> }
    CronJobSpec { schedule: String, suspend: bool }
    CronJobStatus { active: Vec<IgnoredAny>, last_schedule_time: Option<Time> }
    ServiceSpec {
        r#type: String, #[serde(rename = "clusterIP")] cluster_ip: String, external_name: String,
        #[serde(rename = "externalIPs")] external_ips: Vec<String>, ports: Vec<ServicePort>, selector: Labels,
    }
    ServicePort { port: u32, node_port: u32, protocol: String }
    BalancerStatus { load_balancer: Balancer }
    Balancer { ingress: Vec<Address> }
    Address { r#type: String, address: String, ip: String, hostname: String }
    IngressSpec { ingress_class_name: String, rules: Vec<IngressRule>, default_backend: Backend }
    IngressRule { host: String, http: Paths }
    Paths { paths: Vec<RoutePath> }
    RoutePath { path: String, backend: Backend }
    Backend { service: BackendService }
    BackendService { name: String }
    NodeSpec { unschedulable: bool, taints: Vec<IgnoredAny> }
    NodeStatus { conditions: Vec<Condition>, addresses: Vec<Address>, node_info: NodeInfo, allocatable: Capacity }
    NodeInfo { kubelet_version: String, kernel_version: String }
    Capacity { cpu: String, memory: String, storage: String, pods: String }
    PhaseStatus { phase: String, capacity: Capacity }
    PvcSpec { volume_name: String, storage_class_name: String, access_modes: Vec<String> }
    PvSpec {
        storage_class_name: String, access_modes: Vec<String>, capacity: Capacity,
        persistent_volume_reclaim_policy: String, claim_ref: Option<Reference>,
    }
    Reference { kind: String, namespace: String, name: String }
    HpaSpec { scale_target_ref: Reference, min_replicas: Option<i64>, max_replicas: i64 }
    HpaStatus { current_replicas: i64 }
    Series { count: i64, last_observed_time: Option<Time> }
}

object! {
    Bare meta_only=true {}
    Namespace meta_only=false { status: PhaseStatus }
    Node meta_only=false { spec: NodeSpec, status: NodeStatus }
    Pod meta_only=false { spec: PodSpec, status: PodStatus }
    Workload meta_only=false { spec: WorkloadSpec, status: WorkloadStatus }
    Job meta_only=false { spec: JobSpec, status: JobStatus }
    CronJob meta_only=false { spec: CronJobSpec, status: CronJobStatus }
    Service meta_only=false { spec: ServiceSpec, status: BalancerStatus }
    Ingress meta_only=false { spec: IngressSpec, status: BalancerStatus }
    Pvc meta_only=false { spec: PvcSpec, status: PhaseStatus }
    Pv meta_only=false { spec: PvSpec, status: PhaseStatus }
    Hpa meta_only=false { spec: HpaSpec, status: HpaStatus }
    Event meta_only=false {
        r#type: String, reason: String, message: String, count: i64, involved_object: Reference,
        last_timestamp: Option<Time>, event_time: Option<Time>, series: Option<Series>,
    }
}

// ---- Projections ----

fn secs(t: &Option<Time>) -> i64 {
    t.as_ref().map_or(0, |t| t.0.as_second())
}

fn t(s: &mut Interner, v: &str) -> Cell {
    Cell::Text(s.get(v))
}

// The interner comes last so the cells can borrow it first.
fn row(m: &ObjectMeta, health: Health, target: Option<String>, cells: Vec<Cell>, s: &mut Interner) -> Row {
    Row {
        uid: m.uid.as_deref().map(Into::into),
        terminal: false,
        ns: s.get(m.namespace.as_deref().unwrap_or("")),
        name: m.name.as_deref().unwrap_or("").into(),
        created: secs(&m.creation_timestamp),
        cells: cells.into(),
        health: if m.deletion_timestamp.is_some() { Health::Warn } else { health },
        target: target.filter(|t| !t.is_empty()).map(Into::into),
        labels: None,
    }
}

fn join<'a>(items: impl IntoIterator<Item = &'a str>) -> String {
    items.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(",")
}

fn is_ready(conditions: &[Condition], metadata: &ObjectMeta) -> bool {
    health::ready(
        conditions.iter().map(|c| (c.r#type.as_str(), c.status.as_str())),
        metadata.deletion_timestamp.is_some(),
    )
}

impl Selector {
    /// The form the API server accepts in `labelSelector`.
    fn query(&self) -> String {
        let exprs = self.match_expressions.iter().map(|r| {
            let v = r.values.join(",");
            match r.operator.as_str() {
                "In" => format!("{} in ({v})", r.key),
                "NotIn" => format!("{} notin ({v})", r.key),
                "DoesNotExist" => format!("!{}", r.key),
                _ => r.key.clone(),
            }
        });
        let labels = self.match_labels.iter().map(|(k, v)| format!("{k}={v}"));
        labels.chain(exprs).collect::<Vec<_>>().join(",")
    }
}

fn ready_health(ready: u32, want: u32) -> Health {
    match (ready, want) {
        (_, 0) => Health::Done,
        (r, w) if r >= w => Health::Good,
        (0, _) => Health::Bad,
        _ => Health::Warn,
    }
}

fn metadata_only(o: &Bare, s: &mut Interner) -> Row {
    row(&o.metadata, Health::Normal, None, vec![], s)
}

fn namespace(o: &Namespace, s: &mut Interner) -> Row {
    let phase = &o.status.phase;
    let health = if phase == "Active" { Health::Good } else { Health::Warn };
    row(&o.metadata, health, None, vec![t(s, phase)], s)
}

fn node(o: &Node, s: &mut Interner) -> Row {
    let ready = is_ready(&o.status.conditions, &o.metadata);
    let mut status = String::from(if ready { "Ready" } else { "NotReady" });
    if o.spec.unschedulable {
        status += ",SchedulingDisabled";
    }
    // Out of memory, disk or processes: still Ready, but already evicting pods.
    let mut trouble = o.spec.unschedulable;
    for c in o.status.conditions.iter().filter(|c| c.r#type.ends_with("Pressure") && c.status == "True") {
        status = format!("{status},{}", c.r#type);
        trouble = true;
    }
    let health = match (ready, trouble) {
        (false, _) => Health::Bad,
        (true, true) => Health::Warn,
        _ => Health::Good,
    };
    let labels = o.metadata.labels.iter().flatten();
    let roles = join(labels.filter_map(|(k, _)| k.strip_prefix("node-role.kubernetes.io/")));
    let ip = o.status.addresses.iter().find(|a| a.r#type == "InternalIP").map_or("", |a| &a.address);
    let info = &o.status.node_info;
    let label = |names: &[&str]| {
        let labels = o.metadata.labels.as_ref();
        names.iter().find_map(|n| labels?.get(*n)).map_or("", String::as_str)
    };
    let (cpu, mem) = (quantities::cpu(&o.status.allocatable.cpu), quantities::memory(&o.status.allocatable.memory));
    let cells = vec![
        t(s, &status),
        t(s, &roles),
        Cell::Num(o.spec.taints.len() as i64),
        t(s, &info.kubelet_version),
        t(s, ip),
        Cell::CpuUsed(None),
        Cell::CpuShare(None, cpu),
        Cell::MemUsed(None),
        Cell::MemShare(None, mem),
        Cell::Cpu(cpu),
        Cell::Mem(mem),
        t(s, label(&["node.kubernetes.io/instance-type", "beta.kubernetes.io/instance-type"])),
        t(s, capacity_type(&label)),
        t(s, label(&["topology.kubernetes.io/zone", "failure-domain.beta.kubernetes.io/zone"])),
        Cell::Num(o.status.allocatable.pods.parse().unwrap_or(0)),
        t(s, &info.kernel_version),
    ];
    row(&o.metadata, health, None, cells, s)
}

/// `spot` or `on-demand`, or empty where the provider doesn't say.
fn capacity_type<'a>(label: &impl Fn(&[&str]) -> &'a str) -> &'static str {
    // Karpenter, EKS and AKS name the type. GKE only marks the cheap ones.
    const TYPES: [&str; 3] =
        ["karpenter.sh/capacity-type", "eks.amazonaws.com/capacityType", "kubernetes.azure.com/scalesetpriority"];
    match label(&TYPES).to_lowercase().replace('_', "-").as_str() {
        "spot" => "spot",
        "on-demand" | "regular" => "on-demand",
        "reserved" | "capacity-block" => "reserved",
        _ if label(&["cloud.google.com/gke-spot", "cloud.google.com/gke-preemptible"]) == "true" => "spot",
        _ => "",
    }
}

fn pod(o: &Pod, s: &mut Interner) -> Row {
    let (ready, total, status, restarts) = pod_summary(o);
    let health = match status.as_str() {
        "Running" if ready >= total && is_ready(&o.status.conditions, &o.metadata) => Health::Good,
        "Completed" | "Succeeded" => Health::Done,
        "Running" | "Pending" | "ContainerCreating" | "PodInitializing" | "Terminating" | "NotReady" => Health::Warn,
        // Init:0/2 is progress; Init:Error is not.
        st if st.starts_with("Init:") && st.contains('/') => Health::Warn,
        _ => Health::Bad,
    };
    let cells = vec![
        Cell::Ratio(ready, total),
        t(s, &status),
        Cell::Num(restarts),
        Cell::CpuUsed(None),
        Cell::MemUsed(None),
        Cell::Text(o.status.pod_ip.as_str().into()),
        t(s, &o.spec.node_name),
        Cell::Cpu(quantities::to_milli(o.reserved(|r| &r.requests.cpu, &o.spec.overhead.cpu))),
        Cell::Mem(quantities::to_mib(o.reserved(|r| &r.requests.memory, &o.spec.overhead.memory))),
        Cell::Mem(quantities::to_mib(o.reserved(|r| &r.limits.memory, ""))),
        t(s, &owner(&o.metadata)),
    ];
    let labels = o.metadata.labels.as_ref().map(|l| s.get(&labels_to_selector(l)));
    Row { labels, terminal: scheduling::terminal(&o.status.phase), ..row(&o.metadata, health, None, cells, s) }
}

/// The workload a pod belongs to, as `Deployment/web`. Skips the replica set in
/// between, whose name is the deployment's plus the hash in the pod's label.
fn owner(m: &ObjectMeta) -> String {
    let Some(o) = ownership::controller(m.owner_references.as_deref().unwrap_or_default(), |o| o.controller) else {
        return String::new();
    };
    let hash = m.labels.as_ref().and_then(|l| l.get("pod-template-hash"));
    let (kind, name) = ownership::workload(&o.kind, &o.name, hash.map_or("", String::as_str));
    format!("{kind}/{name}")
}

impl Pod {
    /// What the scheduler counts: everything that runs together, or the biggest init step.
    fn reserved(&self, amount: impl Fn(&Resources) -> &str, overhead: &str) -> f64 {
        let amount = |r: &Resources| quantities::quantity(amount(r));
        scheduling::reserved(
            self.spec.init_containers.iter().map(|c| (c.restart_policy == "Always", amount(&c.resources))),
            self.spec.containers.iter().map(|c| amount(&c.resources)),
            amount(&self.spec.resources),
            overhead,
        )
    }

    /// Each container's name, restart count, and whether it has ever started.
    pub(super) fn container_runs(&self) -> Vec<(String, i64, bool)> {
        let all = self.status.init_container_statuses.iter().chain(&self.status.container_statuses);
        all.map(|c| {
            let started = c.state.running.is_some() || c.state.terminated.is_some() || c.restart_count > 0;
            (c.name.clone(), c.restart_count, started)
        })
        .collect()
    }
}

fn containers(o: &Pod, s: &mut Interner) -> Vec<Row> {
    let ports = |p: &[ContainerPort]| {
        p.iter().map(|p| format!("{}/{}", p.container_port, p.protocol)).collect::<Vec<_>>().join(",")
    };
    let main = o.spec.containers.iter().map(|c| (&c.name, &c.image, "main", ports(&c.ports)));
    let init = (o.spec.init_containers.iter())
        .map(|c| (&c.name, &c.image, if c.restart_policy == "Always" { "sidecar" } else { "init" }, String::new()));
    let mut rows = vec![];
    for (name, image, role, ports) in main.chain(init) {
        let mut statuses = o.status.container_statuses.iter().chain(&o.status.init_container_statuses);
        let status = statuses.find(|c| c.name == *name).cloned().unwrap_or_default();
        let (state, since, health) = match &status.state {
            State { running: Some(r), .. } if status.ready => ("Running".into(), secs(&r.started_at), Health::Good),
            State { running: Some(r), .. } => ("Running".into(), secs(&r.started_at), Health::Warn),
            State { terminated: Some(t), .. } => {
                (t.describe(), secs(&t.started_at), if t.exit_code == 0 { Health::Done } else { Health::Bad })
            }
            State { waiting: Some(w), .. } => {
                let starting = matches!(w.reason.as_str(), "ContainerCreating" | "PodInitializing");
                (w.reason.clone(), 0, if starting { Health::Warn } else { Health::Bad })
            }
            _ => ("Waiting".into(), 0, Health::Warn),
        };
        let ready = t(s, if status.ready { "true" } else { "false" });
        let cells = vec![
            t(s, role),
            ready,
            t(s, &state),
            Cell::Num(status.restart_count),
            Cell::CpuUsed(None),
            Cell::MemUsed(None),
            t(s, &ports),
            t(s, image),
        ];
        rows.push(Row { name: name.as_str().into(), created: since, ..row(&o.metadata, health, None, cells, s) });
    }
    rows
}

/// Ready count, container count, status and restarts, by the rules `kubectl get pods` uses.
fn pod_summary(o: &Pod) -> (u32, u32, String, i64) {
    let st = &o.status;
    let cond = |name: &str| st.conditions.iter().any(|c| c.r#type == name && c.status == "True");
    let sidecar = |name: &str| o.spec.init_containers.iter().any(|c| c.name == name && c.restart_policy == "Always");
    let mut total = o.spec.containers.len() as u32;
    total += o.spec.init_containers.iter().filter(|c| c.restart_policy == "Always").count() as u32;

    let mut reason = if st.reason.is_empty() { st.phase.clone() } else { st.reason.clone() };
    let (mut ready, mut init_restarts, mut sidecar_restarts) = (0, 0, 0);
    let mut initializing = false;
    for (i, c) in st.init_container_statuses.iter().enumerate() {
        init_restarts += c.restart_count;
        if sidecar(&c.name) {
            sidecar_restarts += c.restart_count;
        }
        match &c.state {
            State { terminated: Some(x), .. } if x.exit_code == 0 => continue,
            _ if sidecar(&c.name) && c.started => {
                ready += c.ready as u32;
                continue;
            }
            State { terminated: Some(x), .. } => reason = format!("Init:{}", x.describe()),
            State { waiting: Some(w), .. } if !w.reason.is_empty() && w.reason != "PodInitializing" => {
                reason = format!("Init:{}", w.reason)
            }
            _ => reason = format!("Init:{i}/{}", o.spec.init_containers.len()),
        }
        initializing = true;
        break;
    }
    let mut restarts = init_restarts;
    if !initializing || cond("Initialized") {
        restarts = sidecar_restarts;
        let mut running = false;
        for c in st.container_statuses.iter().rev() {
            restarts += c.restart_count;
            match &c.state {
                State { waiting: Some(w), .. } if !w.reason.is_empty() => reason = w.reason.clone(),
                State { terminated: Some(x), .. } => reason = x.describe(),
                State { running: Some(_), .. } if c.ready => {
                    running = true;
                    ready += 1;
                }
                _ => {}
            }
        }
        if reason == "Completed" && running {
            reason = if cond("Ready") { "Running" } else { "NotReady" }.into();
        }
    }
    if o.metadata.deletion_timestamp.is_some() && !matches!(st.phase.as_str(), "Succeeded" | "Failed") {
        reason = if st.reason == "NodeLost" { "Unknown" } else { "Terminating" }.into();
    }
    (ready, total, reason, restarts)
}

impl Terminated {
    fn describe(&self) -> String {
        match (self.reason.as_str(), self.signal) {
            ("", 0) => format!("ExitCode:{}", self.exit_code),
            ("", sig) => format!("Signal:{sig}"),
            (r, _) => r.into(),
        }
    }
}

fn deployment(o: &Workload, s: &mut Interner) -> Row {
    let (want, st, sel) = (o.spec.replicas.unwrap_or(1), &o.status, o.spec.selector.query());
    let cells = vec![
        Cell::Ratio(st.ready_replicas, want),
        Cell::Num(st.updated_replicas),
        Cell::Num(st.available_replicas),
        t(s, &sel),
    ];
    row(&o.metadata, ready_health(st.ready_replicas, want), Some(sel), cells, s)
}

fn replica_set(o: &Workload, s: &mut Interner) -> Row {
    let (want, st, sel) = (o.spec.replicas.unwrap_or(1), &o.status, o.spec.selector.query());
    let cells = vec![Cell::Ratio(st.ready_replicas, want), Cell::Num(st.available_replicas), t(s, &sel)];
    row(&o.metadata, ready_health(st.ready_replicas, want), Some(sel), cells, s)
}

fn stateful_set(o: &Workload, s: &mut Interner) -> Row {
    let (want, st, sel) = (o.spec.replicas.unwrap_or(1), &o.status, o.spec.selector.query());
    let cells = vec![Cell::Ratio(st.ready_replicas, want), t(s, &o.spec.service_name), t(s, &sel)];
    row(&o.metadata, ready_health(st.ready_replicas, want), Some(sel), cells, s)
}

fn daemon_set(o: &Workload, s: &mut Interner) -> Row {
    let (st, sel) = (&o.status, o.spec.selector.query());
    let cells = vec![
        Cell::Ratio(st.number_ready, st.desired_number_scheduled),
        Cell::Num(st.updated_number_scheduled),
        Cell::Num(st.number_available),
        t(s, &sel),
    ];
    row(&o.metadata, ready_health(st.number_ready, st.desired_number_scheduled), Some(sel), cells, s)
}

fn job(o: &Job, s: &mut Interner) -> Row {
    let has = |name: &str| o.status.conditions.iter().any(|c| c.r#type == name && c.status == "True");
    let (status, health) = if has("Complete") {
        ("Complete", Health::Done)
    } else if has("Failed") {
        ("Failed", Health::Bad)
    } else if o.spec.suspend {
        ("Suspended", Health::Warn)
    } else if o.status.active > 0 {
        ("Running", Health::Good)
    } else {
        ("Pending", Health::Warn)
    };
    let cells = vec![
        Cell::Ratio(o.status.succeeded, o.spec.completions.unwrap_or(1)),
        t(s, status),
        Cell::Time(secs(&o.status.completion_time)),
    ];
    row(&o.metadata, health, Some(o.spec.selector.query()), cells, s)
}

fn cron_job(o: &CronJob, s: &mut Interner) -> Row {
    let cells = vec![
        t(s, &o.spec.schedule),
        t(s, if o.spec.suspend { "true" } else { "false" }),
        Cell::Num(o.status.active.len() as i64),
        Cell::Time(secs(&o.status.last_schedule_time)),
    ];
    let health = if o.spec.suspend { Health::Warn } else { Health::Normal };
    row(&o.metadata, health, o.metadata.uid.clone(), cells, s)
}

fn service(o: &Service, s: &mut Interner) -> Row {
    let (sp, lb) = (&o.spec, &o.status.load_balancer.ingress);
    let external = join(
        (sp.external_ips.iter().map(String::as_str))
            .chain([sp.external_name.as_str()])
            .chain(lb.iter().map(|a| if a.ip.is_empty() { a.hostname.as_str() } else { a.ip.as_str() })),
    );
    let waiting = sp.r#type == "LoadBalancer" && lb.is_empty();
    let ports: Vec<_> = (sp.ports.iter())
        .map(|p| match p.node_port {
            0 => format!("{}/{}", p.port, p.protocol),
            n => format!("{}:{n}/{}", p.port, p.protocol),
        })
        .collect();
    let sel = labels_to_selector(&sp.selector);
    let cells = vec![
        t(s, &sp.r#type),
        Cell::Text(sp.cluster_ip.as_str().into()),
        t(s, if external.is_empty() && waiting { "<pending>" } else { &external }),
        t(s, &ports.join(",")),
        t(s, &sel),
    ];
    row(&o.metadata, if waiting { Health::Warn } else { Health::Normal }, Some(sel), cells, s)
}

fn ingress(o: &Ingress, s: &mut Interner) -> Row {
    let addresses = o.status.load_balancer.ingress.iter();
    let address = join(addresses.map(|a| if a.ip.is_empty() { a.hostname.as_str() } else { a.ip.as_str() }));
    let hosts = join(o.spec.rules.iter().map(|r| if r.host.is_empty() { "*" } else { r.host.as_str() }));
    let cells = vec![t(s, &o.spec.ingress_class_name), t(s, &hosts), t(s, &address)];
    let mut routes = vec![format!("{}\t*", o.spec.default_backend.service.name)];
    for r in &o.spec.rules {
        let host = if r.host.is_empty() { "*" } else { r.host.as_str() };
        routes.extend(r.http.paths.iter().map(|p| format!("{}\t{host}{}", p.backend.service.name, p.path)));
    }
    // A backend can also be something other than a service.
    routes.retain(|r| !r.starts_with('\t'));
    row(&o.metadata, Health::Normal, Some(routes.join("\n")), cells, s)
}

fn access(modes: &[String]) -> String {
    join(modes.iter().map(|m| match m.as_str() {
        "ReadWriteOnce" => "RWO",
        "ReadOnlyMany" => "ROX",
        "ReadWriteMany" => "RWX",
        "ReadWriteOncePod" => "RWOP",
        m => m,
    }))
}

fn volume_health(phase: &str) -> Health {
    match phase {
        "Bound" | "Available" => Health::Good,
        "Lost" | "Failed" => Health::Bad,
        _ => Health::Warn,
    }
}

fn pvc(o: &Pvc, s: &mut Interner) -> Row {
    let phase = &o.status.phase;
    let cells = vec![
        t(s, phase),
        t(s, &o.spec.volume_name),
        t(s, &o.status.capacity.storage),
        t(s, &access(&o.spec.access_modes)),
        t(s, &o.spec.storage_class_name),
    ];
    row(&o.metadata, volume_health(phase), None, cells, s)
}

fn pv(o: &Pv, s: &mut Interner) -> Row {
    let (sp, phase) = (&o.spec, &o.status.phase);
    let claim = sp.claim_ref.as_ref().map(|c| format!("{}/{}", c.namespace, c.name)).unwrap_or_default();
    let cells = vec![
        t(s, &sp.capacity.storage),
        t(s, &access(&sp.access_modes)),
        t(s, &sp.persistent_volume_reclaim_policy),
        t(s, phase),
        t(s, &claim),
        t(s, &sp.storage_class_name),
    ];
    row(&o.metadata, volume_health(phase), None, cells, s)
}

fn hpa(o: &Hpa, s: &mut Interner) -> Row {
    let (sp, now) = (&o.spec, o.status.current_replicas);
    let target = format!("{}/{}", sp.scale_target_ref.kind, sp.scale_target_ref.name);
    let cells =
        vec![t(s, &target), Cell::Num(sp.min_replicas.unwrap_or(1)), Cell::Num(sp.max_replicas), Cell::Num(now)];
    let health = if now >= sp.max_replicas { Health::Warn } else { Health::Normal };
    row(&o.metadata, health, None, cells, s)
}

fn event(o: &Event, s: &mut Interner) -> Row {
    let series = o.series.as_ref();
    let seen = [secs(&o.last_timestamp), series.map_or(0, |x| secs(&x.last_observed_time)), secs(&o.event_time)];
    let object = format!("{}/{}", o.involved_object.kind.to_lowercase(), o.involved_object.name);
    let cells = vec![
        Cell::Time(seen.into_iter().max().unwrap_or(0)),
        t(s, &o.r#type),
        t(s, &o.reason),
        t(s, &object),
        Cell::Num(series.map_or(o.count, |x| x.count).max(1)),
        t(s, o.message.trim()),
    ];
    let health = if o.r#type == "Normal" { Health::Normal } else { Health::Warn };
    row(&o.metadata, health, None, cells, s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn pod_row(spec: Value, status: Value, deleted: bool) -> (u32, u32, String, i64) {
        let mut meta = json!({"name": "p", "namespace": "n", "managedFields": [{"manager": "x"}]});
        if deleted {
            meta["deletionTimestamp"] = json!("2026-01-01T00:00:00Z");
        }
        pod_summary(&serde_json::from_value(json!({"metadata": meta, "spec": spec, "status": status})).unwrap())
    }

    #[test]
    fn pod_status_follows_kubectl() {
        let one = json!({"containers": [{"name": "a"}]});
        let up = json!({"name": "a", "ready": true, "restartCount": 2, "state": {"running": {"startedAt": "2026-01-01T00:00:00Z"}}});
        let ok = json!({"phase": "Running", "containerStatuses": [up]});
        assert_eq!(pod_row(one.clone(), ok.clone(), false), (1, 1, "Running".into(), 2));
        assert_eq!(pod_row(one.clone(), ok, true).2, "Terminating");
        let crash = json!({"phase": "Running", "containerStatuses": [
            {"name": "a", "ready": false, "restartCount": 7, "state": {"waiting": {"reason": "CrashLoopBackOff"}}}]});
        assert_eq!(pod_row(one, crash, false), (0, 1, "CrashLoopBackOff".into(), 7));
    }

    #[test]
    fn init_containers_and_sidecars() {
        let spec = json!({"containers": [{}], "initContainers": [
            {"name": "mesh", "restartPolicy": "Always"}, {"name": "migrate"}]});
        let mesh = json!({"name": "mesh", "ready": true, "started": true, "restartCount": 1, "state": {"running": {}}});
        let wait = json!({"phase": "Pending", "initContainerStatuses": [mesh,
            {"name": "migrate", "state": {"running": {}}}]});
        assert_eq!(pod_row(spec.clone(), wait, false), (1, 2, "Init:1/2".into(), 1));
        let fail = json!({"phase": "Pending", "initContainerStatuses": [mesh,
            {"name": "migrate", "state": {"terminated": {"exitCode": 1, "reason": "Error"}}}]});
        assert_eq!(pod_row(spec, fail, false).2, "Init:Error");
    }

    #[test]
    fn service_decodes_acronym_fields_and_nulls() {
        let o: Service = serde_json::from_value(json!({
            "metadata": {"name": "web", "namespace": "n", "creationTimestamp": null},
            "spec": {"type": "NodePort", "clusterIP": "10.0.0.1", "externalIPs": null,
                     "ports": [{"port": 80, "nodePort": 30080, "protocol": "TCP"}],
                     "selector": {"app": "web", "tier": "fe"}},
            "status": {"loadBalancer": {}}}))
        .unwrap();
        let r = service(&o, &mut Interner::default());
        assert_eq!(r.target.as_deref(), Some("app=web,tier=fe"));
        assert_eq!(r.cells[1], Cell::Text("10.0.0.1".into()));
        assert_eq!(r.cells[3], Cell::Text("80:30080/TCP".into()));
    }

    #[test]
    fn pods_know_their_workload_and_requests() {
        let o: Pod = serde_json::from_value(json!({
            "metadata": {"name": "web-5d4f-x", "labels": {"app": "web", "pod-template-hash": "5d4f"},
                "ownerReferences": [{"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "web-5d4f", "uid": "u",
                    "controller": true}]},
            "spec": {"containers": [{"resources": {"requests": {"cpu": "100m", "memory": "64Mi"}}}, {}],
                "initContainers": [{"resources": {"requests": {"cpu": "1"}}},
                    {"restartPolicy": "Always", "resources": {"requests": {"memory": "36Mi"}}}]}}))
        .unwrap();
        let r = pod(&o, &mut Interner::default());
        let cell = |name| &r.cells[Kind::Pods.column(name).unwrap()];
        assert_eq!(*cell("OWNER"), Cell::Text("Deployment/web".into()));
        assert_eq!((cell("CPU/R"), cell("MEM/R")), (&Cell::Cpu(1000), &Cell::Mem(100)));
        assert_eq!(r.labels.as_deref(), Some("app=web,pod-template-hash=5d4f"));
    }

    #[test]
    fn running_containers_do_not_override_an_unmet_readiness_gate() {
        let mut object = json!({"metadata":{"name":"web"}, "spec":{"containers":[{"name":"main"}]},
            "status":{"phase":"Running","conditions":[{"type":"Ready","status":"False"}],
                "containerStatuses":[{"name":"main","ready":true,"state":{"running":{}}}]}});
        let health = |value| pod(&serde_json::from_value(value).unwrap(), &mut Interner::default()).health;
        assert_eq!(health(object.clone()), Health::Warn);
        object["status"]["conditions"][0]["status"] = json!("True");
        assert_eq!(health(object), Health::Good);
    }

    #[test]
    fn reservations_include_running_sidecars_and_pod_overhead() {
        let o: Pod = serde_json::from_value(json!({
            "metadata": {"name": "web", "uid": "pod-1"},
            "status": {"phase": "Failed"},
            "spec": {
                "initContainers": [
                    {"restartPolicy":"Always", "resources":{"requests":{"cpu":"500m"}}},
                    {"resources":{"requests":{"cpu":"1"}}}
                ],
                "containers": [{"resources":{"requests":{"cpu":"200m","memory":"16Mi"}}}],
                "resources":{"requests":{"memory":"32Mi"}},
                "overhead":{"cpu":"50m","memory":"2Mi"}
            }
        }))
        .unwrap();
        let r = pod(&o, &mut Interner::default());
        assert!(r.terminal);
        assert_eq!(r.uid.as_deref(), Some("pod-1"));
        assert_eq!(r.cells[Kind::Pods.column("CPU/R").unwrap()], Cell::Cpu(1550));
        assert_eq!(r.cells[Kind::Pods.column("MEM/R").unwrap()], Cell::Mem(34));
    }

    #[test]
    fn node_types_of_each_provider() {
        for (key, value, want) in [
            ("eks.amazonaws.com/capacityType", "ON_DEMAND", "on-demand"),
            ("karpenter.sh/capacity-type", "spot", "spot"),
            ("cloud.google.com/gke-spot", "true", "spot"),
            ("other", "spot", ""),
        ] {
            let o: Node = serde_json::from_value(json!({"metadata": {"name": "n", "labels": {key: value}}})).unwrap();
            let r = node(&o, &mut Interner::default());
            assert_eq!(r.cells[Kind::Nodes.column("CAPACITY").unwrap()], Cell::Text(want.into()), "{key}");
        }
    }

    #[test]
    fn ingress_routes() {
        let o: Ingress = serde_json::from_value(json!({"metadata": {"name": "x"}, "spec": {
            "defaultBackend": {"resource": {"kind": "Bucket", "name": "b"}},
            "rules": [{"host": "a.io", "http": {"paths": [{"path": "/x", "backend": {"service": {"name": "web"}}}]}}]}}))
        .unwrap();
        assert_eq!(ingress(&o, &mut Interner::default()).target.as_deref(), Some("web\ta.io/x"));
    }

    #[test]
    fn selector_expressions() {
        let s: Selector = serde_json::from_value(json!({"matchLabels": {"a": "b"}, "matchExpressions": [
            {"key": "x", "operator": "In", "values": ["1", "2"]}, {"key": "y", "operator": "DoesNotExist"}]}))
        .unwrap();
        assert_eq!(s.query(), "a=b,x in (1,2),!y");
    }

    #[test]
    fn names_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for k in Kind::ALL {
            for n in std::iter::once(&k.info().title).chain(k.info().aliases) {
                assert!(seen.insert(*n), "{n} is used twice");
            }
        }
    }

    #[test]
    fn empty_objects_decode_and_fill_every_column() {
        fn cells<K: serde::de::DeserializeOwned>(f: fn(&K, &mut Interner) -> Row) -> usize {
            let bare = json!({"metadata": {"name": "x"}});
            f(&serde_json::from_value(bare).unwrap(), &mut Interner::default()).cells.len()
        }
        for (kind, n) in [
            (Kind::Namespaces, cells(namespace)),
            (Kind::Nodes, cells(node)),
            (Kind::Pods, cells(pod)),
            (Kind::Deployments, cells(deployment)),
            (Kind::ReplicaSets, cells(replica_set)),
            (Kind::StatefulSets, cells(stateful_set)),
            (Kind::DaemonSets, cells(daemon_set)),
            (Kind::Jobs, cells(job)),
            (Kind::CronJobs, cells(cron_job)),
            (Kind::Services, cells(service)),
            (Kind::Ingresses, cells(ingress)),
            (Kind::ConfigMaps, cells(metadata_only)),
            (Kind::Pvcs, cells(pvc)),
            (Kind::Pvs, cells(pv)),
            (Kind::Hpas, cells(hpa)),
            (Kind::Events, cells(event)),
        ] {
            assert_eq!(n, kind.info().columns.len(), "{kind:?}");
        }
    }
}
