//! What an object points at, and what points at it.

use super::{actions::Subject, client::explain, dynamic, kinds::Kind, watch::Update, watch::Watcher};
use crate::{
    store::{Cell, Health, Op, Row},
    yaml,
};
use kube::{Client, api::ListParams};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Where a relation leads: one object, or a list when `name` is empty.
/// Kept as JSON in `Row::target`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub group: String,
    pub kind: String,
    pub ns: String,
    pub name: String,
    pub labels: Option<String>,
    pub fields: Option<String>,
    pub owner_uid: Option<String>,
}

struct Found {
    relation: String,
    label: String,
    link: Option<Link>,
}

#[derive(Default)]
struct Relations(Vec<Found>);

impl Relations {
    fn object(&mut self, relation: &str, (group, kind): (&str, &str), ns: &str, name: &str) {
        if name.is_empty() {
            return;
        }
        let link =
            Link { group: group.into(), kind: kind.into(), ns: ns.into(), name: name.into(), ..Default::default() };
        // One line per object, however many ways it is used.
        if let Some(f) = self.0.iter_mut().find(|f| f.link.as_ref() == Some(&link)) {
            if !f.relation.split(", ").any(|r| r == relation) {
                f.relation = format!("{}, {relation}", f.relation);
            }
            return;
        }
        self.0.push(Found { relation: relation.into(), label: name.into(), link: Some(link) });
    }

    fn list(&mut self, relation: &str, label: &str, link: Link) {
        self.0.push(Found { relation: relation.into(), label: label.into(), link: Some(link) });
    }
}

pub async fn run(w: Watcher) {
    let name = w.scope.fields.clone().unwrap_or_default();
    let subject =
        Subject { kind: w.scope.source.unwrap_or(Kind::Pods), ns: w.scope.ns.clone().unwrap_or_default(), name };
    let update = match yaml::fetch(w.client.clone(), &subject).await {
        Err(e) => Update::Error(e),
        Ok(object) => {
            let mut found = Relations::default();
            direct(&object, &subject.ns, &mut found);
            reverse(&w.client, &object, &subject.ns, &mut found).await;
            Update::Ops([Op::Begin].into_iter().chain(found.0.iter().map(row)).chain([Op::Synced]).collect())
        }
    };
    let _ = w.tx.send((w.id, update)).await;
}

/// All relations of an object, as (relation, label, where it leads).
/// Without a link, the relation says why a list could not be read.
pub async fn find(client: &Client, subject: &Subject) -> Result<Vec<(String, String, Option<Link>)>, String> {
    let object = yaml::fetch(client.clone(), subject).await?;
    let mut found = Relations::default();
    direct(&object, &subject.ns, &mut found);
    reverse(client, &object, &subject.ns, &mut found).await;
    Ok(found.0.into_iter().map(|f| (f.relation, f.label, f.link)).collect())
}

/// Kind and name of everything a pod uses.
pub fn pod_uses(pod: &Value) -> Vec<(&'static str, &str)> {
    pod.pointer("/spec").map_or(vec![], |s| uses(s).into_iter().map(|(_, (_, kind), name)| (kind, name)).collect())
}

fn row(f: &Found) -> Op {
    let text = |s: &str| Cell::Text(s.into());
    let link = f.link.clone().unwrap_or_default();
    Op::Put(Row {
        // Never shown; keeps a Pod and a Service of the same name apart, and groups kinds.
        ns: format!("{}/{}/{}/{}", link.kind, link.group, link.ns, f.relation).into(),
        name: f.label.as_str().into(),
        created: 0,
        cells: Box::new([text(&f.relation), text(&link.kind), text(&link.ns)]),
        health: if f.link.is_some() { Health::Normal } else { Health::Bad },
        labels: None,
        target: f.link.as_ref().and_then(|l| serde_json::to_string(l).ok()).map(Into::into),
    })
}

fn str<'a>(v: &'a Value, path: &str) -> &'a str {
    v.pointer(path).and_then(Value::as_str).unwrap_or("")
}

fn items<'a>(v: &'a Value, path: &str) -> impl Iterator<Item = &'a Value> {
    v.pointer(path).and_then(Value::as_array).into_iter().flatten()
}

fn group_of(api_version: &str) -> &str {
    api_version.split_once('/').map_or("", |(g, _)| g)
}

const CONFIG: (&str, &str) = ("", "ConfigMap");
const SECRET: (&str, &str) = ("", "Secret");
const CLAIM: (&str, &str) = ("", "PersistentVolumeClaim");
const ACCOUNT: (&str, &str) = ("", "ServiceAccount");

/// The pod spec inside a pod or anything that creates pods.
fn pod_spec(v: &Value) -> Option<&Value> {
    match str(v, "/kind") {
        "Pod" => v.pointer("/spec"),
        "CronJob" => v.pointer("/spec/jobTemplate/spec/template/spec"),
        _ => v.pointer("/spec/template/spec"),
    }
}

/// Everything a pod spec uses, as (how, what, name).
fn uses(spec: &Value) -> Vec<(&'static str, (&'static str, &'static str), &str)> {
    let mut out = vec![("runs as", ACCOUNT, str(spec, "/serviceAccountName"))];
    out.extend(items(spec, "/imagePullSecrets").map(|s| ("pulls with", SECRET, str(s, "/name"))));
    for v in items(spec, "/volumes") {
        out.push(("mounts", CONFIG, str(v, "/configMap/name")));
        out.push(("mounts", SECRET, str(v, "/secret/secretName")));
        out.push(("mounts", CLAIM, str(v, "/persistentVolumeClaim/claimName")));
        for p in items(v, "/projected/sources") {
            out.push(("mounts", CONFIG, str(p, "/configMap/name")));
            out.push(("mounts", SECRET, str(p, "/secret/name")));
        }
    }
    for c in items(spec, "/containers").chain(items(spec, "/initContainers")) {
        for e in items(c, "/env") {
            out.push(("env from", CONFIG, str(e, "/valueFrom/configMapKeyRef/name")));
            out.push(("env from", SECRET, str(e, "/valueFrom/secretKeyRef/name")));
        }
        for e in items(c, "/envFrom") {
            out.push(("env from", CONFIG, str(e, "/configMapRef/name")));
            out.push(("env from", SECRET, str(e, "/secretRef/name")));
        }
    }
    // Every pod mounts this one, so it says nothing.
    out.retain(|(_, _, name)| !name.is_empty() && *name != "kube-root-ca.crt");
    out
}

/// Services named by an ingress.
fn backends(v: &Value) -> impl Iterator<Item = &str> {
    let paths = items(v, "/spec/rules").flat_map(|r| items(r, "/http/paths"));
    let names = paths.map(|p| str(p, "/backend/service/name"));
    names.chain([str(v, "/spec/defaultBackend/service/name")]).filter(|n| !n.is_empty())
}

/// Relations written in the object itself.
fn direct(v: &Value, ns: &str, out: &mut Relations) {
    for o in items(v, "/metadata/ownerReferences") {
        out.object("owned by", (group_of(str(o, "/apiVersion")), str(o, "/kind")), ns, str(o, "/name"));
    }
    if let Some(spec) = pod_spec(v) {
        out.object("runs on", ("", "Node"), "", str(spec, "/nodeName"));
        for (how, what, name) in uses(spec) {
            out.object(how, what, ns, name);
        }
    }
    let pods = |labels: String| Link { kind: "Pod".into(), ns: ns.into(), labels: Some(labels), ..Default::default() };
    let children = |group: &str, kind: &str| Link {
        group: group.into(),
        kind: kind.into(),
        ns: ns.into(),
        owner_uid: Some(str(v, "/metadata/uid").into()),
        ..Default::default()
    };
    match str(v, "/kind") {
        "Service" => {
            if let Some(l) = v.pointer("/spec/selector").and_then(Kind::plain_selector) {
                out.list("selects", "pods", pods(l));
            }
            let labels = Some(format!("kubernetes.io/service-name={}", str(v, "/metadata/name")));
            let link = Link { labels, owner_uid: None, ..children("discovery.k8s.io", "EndpointSlice") };
            out.list("endpoints", "endpointslices", link);
        }
        "Deployment" => out.list("manages", "replicasets", children("apps", "ReplicaSet")),
        "CronJob" => out.list("manages", "jobs", children("batch", "Job")),
        "Node" => {
            let fields = Some(format!("spec.nodeName={}", str(v, "/metadata/name")));
            out.list("runs", "pods", Link { kind: "Pod".into(), fields, ..Default::default() });
        }
        "Ingress" => {
            backends(v).for_each(|name| out.object("routes to", ("", "Service"), ns, name));
            items(v, "/spec/tls").for_each(|t| out.object("tls from", SECRET, ns, str(t, "/secretName")));
            out.object("class", ("networking.k8s.io", "IngressClass"), "", str(v, "/spec/ingressClassName"));
        }
        "HorizontalPodAutoscaler" => {
            let t = &v["spec"]["scaleTargetRef"];
            out.object("scales", (group_of(str(t, "/apiVersion")), str(t, "/kind")), ns, str(t, "/name"));
        }
        "PersistentVolumeClaim" => {
            out.object("bound to", ("", "PersistentVolume"), "", str(v, "/spec/volumeName"));
            out.object("class", ("storage.k8s.io", "StorageClass"), "", str(v, "/spec/storageClassName"));
        }
        "PersistentVolume" => {
            out.object("claimed by", CLAIM, str(v, "/spec/claimRef/namespace"), str(v, "/spec/claimRef/name"));
            out.object("class", ("storage.k8s.io", "StorageClass"), "", str(v, "/spec/storageClassName"));
        }
        "Event" => {
            let o = &v["involvedObject"];
            let what = (group_of(str(o, "/apiVersion")), str(o, "/kind"));
            out.object("about", what, str(o, "/namespace"), str(o, "/name"));
        }
        _ => {}
    }
    if let Some(l) = Kind::pod_selector(v).filter(|l| !l.is_empty()) {
        out.list("manages", "pods", pods(l));
    }
}

/// Relations only visible from the other side. Looks in the object's namespace only.
async fn reverse(client: &Client, v: &Value, ns: &str, out: &mut Relations) {
    let (kind, name) = (str(v, "/kind"), str(v, "/metadata/name"));
    let labels =
        if kind == "Pod" { v.pointer("/metadata/labels") } else { v.pointer("/spec/template/metadata/labels") };
    let api_kind = |k: &Kind| (k.info().group, k.info().api_kind);
    match kind {
        "ConfigMap" | "Secret" | "PersistentVolumeClaim" | "ServiceAccount" => {
            use Kind::*;
            let kinds = [Deployments, StatefulSets, DaemonSets, CronJobs, Jobs, Pods, Ingresses];
            let kinds = if kind == "Secret" { &kinds[..] } else { &kinds[..6] };
            for (k, list) in kinds.iter().zip(list_all(client, kinds, ns, out).await) {
                for o in &list {
                    // The owner is listed instead of each of its pods.
                    if matches!(k, Pods | Jobs) && items(o, "/metadata/ownerReferences").next().is_some() {
                        continue;
                    }
                    let who = str(o, "/metadata/name");
                    if *k == Ingresses {
                        if items(o, "/spec/tls").any(|t| str(t, "/secretName") == name) {
                            out.object("used by", api_kind(k), ns, who);
                        }
                    } else if let Some(spec) = pod_spec(o)
                        && uses(spec).iter().any(|(_, (_, what), n)| *what == kind && *n == name)
                    {
                        out.object("used by", api_kind(k), ns, who);
                    }
                }
            }
        }
        "Service" => {
            let kinds = [Kind::Ingresses];
            for o in list_all(client, &kinds, ns, out).await.iter().flatten() {
                if backends(o).any(|b| b == name) {
                    out.object("exposed by", api_kind(&kinds[0]), ns, str(o, "/metadata/name"));
                }
            }
        }
        _ if labels.is_some() => {
            let kinds = [Kind::Services, Kind::Hpas];
            let kinds = if kind == "Pod" { &kinds[..1] } else { &kinds[..] };
            let mut lists = list_all(client, kinds, ns, out).await.into_iter();
            for s in lists.next().iter().flatten() {
                let selector = s.pointer("/spec/selector").and_then(Value::as_object).filter(|s| !s.is_empty());
                if selector.is_some_and(|s| s.iter().all(|(k, want)| labels.and_then(|l| l.get(k)) == Some(want))) {
                    out.object("selected by", api_kind(&Kind::Services), ns, str(s, "/metadata/name"));
                }
            }
            for h in lists.next().iter().flatten() {
                let t = &h["spec"]["scaleTargetRef"];
                if str(t, "/kind") == kind && str(t, "/name") == name {
                    out.object("scaled by", api_kind(&Kind::Hpas), ns, str(h, "/metadata/name"));
                }
            }
        }
        _ => {}
    }
}

/// Lists several kinds at once. A denied list becomes a visible row, not a silent gap.
async fn list_all(client: &Client, kinds: &[Kind], ns: &str, out: &mut Relations) -> Vec<Vec<Value>> {
    let lists = futures::future::join_all(kinds.iter().map(|k| list(client, *k, ns))).await;
    let mut all = vec![];
    for (kind, result) in kinds.iter().zip(lists) {
        all.push(result.unwrap_or_else(|e| {
            out.0.push(Found { relation: e, label: kind.info().title.into(), link: None });
            vec![]
        }));
    }
    all
}

async fn list(client: &Client, kind: Kind, ns: &str) -> Result<Vec<Value>, String> {
    let api = dynamic(client.clone(), kind, ns);
    let mut params = ListParams::default().limit(500);
    let mut all = vec![];
    loop {
        let page = api.list(&params).await.map_err(|e| explain(&e))?;
        for o in page.items {
            // List items don't carry their kind.
            let mut v = serde_json::json!({"kind": kind.info().api_kind, "metadata": {
                "name": o.metadata.name, "ownerReferences": o.metadata.owner_references}});
            let mut data = o.data;
            v["spec"] = data["spec"].take();
            all.push(v);
        }
        match page.metadata.continue_.filter(|c| !c.is_empty()) {
            Some(token) => params = params.continue_token(&token),
            None => return Ok(all),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn found(v: Value) -> Vec<String> {
        let mut r = Relations::default();
        direct(&v, "shop", &mut r);
        r.0.iter().map(|f| format!("{}: {} {}", f.relation, f.link.as_ref().unwrap().kind, f.label)).collect()
    }

    #[test]
    fn pod_relations_are_merged() {
        let pod = json!({"kind": "Pod", "metadata": {"name": "web", "ownerReferences": [
                {"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "web-1"}]},
            "spec": {"nodeName": "n1", "serviceAccountName": "sa",
                "volumes": [{"configMap": {"name": "cfg"}}, {"persistentVolumeClaim": {"claimName": "data"}},
                    {"projected": {"sources": [{"configMap": {"name": "kube-root-ca.crt"}}]}}],
                "containers": [{"envFrom": [{"configMapRef": {"name": "cfg"}}],
                    "env": [{"valueFrom": {"secretKeyRef": {"name": "db"}}}]}]}});
        let want = [
            "owned by: ReplicaSet web-1",
            "runs on: Node n1",
            "runs as: ServiceAccount sa",
            "mounts, env from: ConfigMap cfg",
            "mounts: PersistentVolumeClaim data",
            "env from: Secret db",
        ];
        assert_eq!(found(pod), want);
    }

    #[test]
    fn ingress_and_autoscaler() {
        let ing = json!({"kind": "Ingress", "metadata": {}, "spec": {"tls": [{"secretName": "cert"}],
            "rules": [{"http": {"paths": [{"backend": {"service": {"name": "web"}}}]}}]}});
        assert_eq!(found(ing), ["routes to: Service web", "tls from: Secret cert"]);
        let hpa = json!({"kind": "HorizontalPodAutoscaler", "metadata": {}, "spec": {"scaleTargetRef":
            {"apiVersion": "apps/v1", "kind": "Deployment", "name": "web"}}});
        assert_eq!(found(hpa), ["scales: Deployment web"]);
    }
}
