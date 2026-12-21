//! CPU and memory in use, from metrics-server.
//!
//! Metrics can't be watched, so each table that shows them polls for its own
//! scope while it is alive.

use super::{kinds::Kind, watch::Update, watch::Watcher};
use crate::store::{Key, Used};
use kube::{
    Client,
    api::{GetParams, ListParams},
    core::Request,
};
use serde::Deserialize;
use std::{collections::HashMap, time::Duration};
use tokio::time::Instant;

/// metrics-server itself measures every 15 seconds by default.
const EVERY: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_secs(60);

#[derive(Deserialize)]
struct List {
    #[serde(default)]
    items: Vec<Item>,
}

/// A node has `usage`, a pod has `containers`.
#[derive(Deserialize)]
struct Item {
    metadata: Meta,
    usage: Option<Amount>,
    #[serde(default)]
    containers: Vec<Container>,
}

#[derive(Deserialize)]
struct Meta {
    name: String,
    #[serde(default)]
    namespace: String,
}

#[derive(Deserialize)]
struct Container {
    name: String,
    usage: Amount,
}

#[derive(Deserialize)]
struct Amount {
    #[serde(default)]
    cpu: String,
    #[serde(default)]
    memory: String,
}

impl Amount {
    fn exact(&self) -> (f64, f64) {
        (quantity(&self.cpu), quantity(&self.memory))
    }
}

pub fn has_usage(kind: Kind) -> bool {
    matches!(kind, Kind::Pods | Kind::Nodes | Kind::Containers)
}

pub async fn poll(w: Watcher) {
    loop {
        let start = Instant::now();
        let result = fetch(&w).await;
        // On a cluster so big that an answer takes seconds, ask less often.
        let wait = if result.is_ok() { EVERY.max(start.elapsed() * 20) } else { RETRY };
        if w.tx.send((w.id, Update::Usage(result))).await.is_err() {
            return;
        }
        tokio::time::sleep(wait).await;
    }
}

async fn fetch(w: &Watcher) -> Result<HashMap<Key, Used>, String> {
    const API: &str = "/apis/metrics.k8s.io/v1beta1";
    let scope = &w.scope;
    let url = match (&scope.kind, &scope.ns) {
        (Kind::Nodes, _) => format!("{API}/nodes"),
        (_, Some(ns)) => format!("{API}/namespaces/{ns}/pods"),
        (_, None) => format!("{API}/pods"),
    };
    let name = scope.fields.as_deref().and_then(|f| f.strip_prefix("metadata.name="));
    let items = match name {
        Some(name) => vec![one(&w.client, &url, name).await?],
        None => {
            let params = ListParams { label_selector: scope.labels.clone(), ..Default::default() };
            let request = Request::new(url).list(&params).map_err(|e| e.to_string())?;
            w.client.request::<List>(request).await.map_err(|e| explain(&e))?.items
        }
    };
    let mut out = HashMap::with_capacity(items.len());
    for i in items {
        let ns = i.metadata.namespace.as_str();
        if scope.kind == Kind::Containers {
            out.extend(i.containers.iter().map(|c| ((ns.into(), c.name.as_str().into()), used([&c.usage]))));
        } else {
            let sum = used(i.usage.iter().chain(i.containers.iter().map(|c| &c.usage)));
            out.insert((ns.into(), i.metadata.name.into()), sum);
        }
    }
    Ok(out)
}

async fn one(client: &Client, url: &str, name: &str) -> Result<Item, String> {
    let request = Request::new(url).get(name, &GetParams::default()).map_err(|e| e.to_string())?;
    client.request(request).await.map_err(|e| explain(&e))
}

fn explain(e: &kube::Error) -> String {
    match e {
        kube::Error::Api(s) if s.code == 403 => "no access to metrics".into(),
        kube::Error::Api(s) if matches!(s.code, 404 | 503) => "no metrics".into(),
        e => format!("no metrics: {}", super::client::explain(e)),
    }
}

/// Adds up before rounding, so many small containers don't inflate the total.
fn used<'a>(amounts: impl IntoIterator<Item = &'a Amount>) -> Used {
    let (cpu, mem) = amounts.into_iter().map(Amount::exact).fold((0.0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1));
    Used { cpu: to_milli(cpu), mem: to_mib(mem) }
}

fn to_milli(cores: f64) -> u32 {
    // Rounded up like `kubectl top`. The nudge absorbs floating point noise.
    (cores * 1000.0 - 1e-6).ceil().max(0.0) as u32
}

fn to_mib(bytes: f64) -> u32 {
    (bytes / 1048576.0) as u32
}

pub fn cpu(q: &str) -> u32 {
    to_milli(quantity(q))
}

pub fn memory(q: &str) -> u32 {
    to_mib(quantity(q))
}

/// A Kubernetes quantity such as `250m`, `1.5Gi` or `1e3`. Unreadable ones count as 0.
fn quantity(q: &str) -> f64 {
    const UNITS: [(&str, f64); 16] = [
        ("Ki", 1024.0),
        ("Mi", 1048576.0),
        ("Gi", 1073741824.0),
        ("Ti", 1099511627776.0),
        ("Pi", 1125899906842624.0),
        ("Ei", 1152921504606846976.0),
        ("n", 1e-9),
        ("u", 1e-6),
        ("m", 1e-3),
        ("k", 1e3),
        ("M", 1e6),
        ("G", 1e9),
        ("T", 1e12),
        ("P", 1e15),
        ("E", 1e18),
        ("", 1.0),
    ];
    let hit = UNITS.iter().find_map(|(unit, by)| Some(q.strip_suffix(unit)?.parse::<f64>().ok()? * by));
    hit.unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantities() {
        for (q, want) in [("250m", 250), ("2", 2000), ("1.5", 1500), ("123456789n", 124), ("1u", 1), ("0", 0), ("", 0)]
        {
            assert_eq!(cpu(q), want, "{q}");
        }
        for (q, want) in [("128Mi", 128), ("1048576Ki", 1024), ("1.5Gi", 1536), ("1e9", 953), ("1G", 953), ("x", 0)] {
            assert_eq!(memory(q), want, "{q}");
        }
    }

    #[test]
    fn containers_add_up_before_rounding() {
        let a = |cpu: &str| Amount { cpu: cpu.into(), memory: "600Ki".into() };
        assert_eq!(used(&[a("400000n"), a("400000n")]), Used { cpu: 1, mem: 1 });
    }
}
