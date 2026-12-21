//! One task per watched list. It pages through the initial list, then follows
//! changes, sending batches of compact rows to the UI.

use super::{client::explain, kinds::Kind};
use crate::store::{Interner, Key, Op, Row, Used};
use futures::StreamExt;
use kube::{
    Api, Client, Resource,
    core::{ApiResource, DynamicResourceScope},
    runtime::{WatchStreamExt, watcher},
};
use serde::de::DeserializeOwned;
use std::{collections::HashMap, fmt::Debug};
use tokio::sync::mpsc::Sender;

/// What to list. Selectors are evaluated by the API server, so drilling into
/// a service only transfers that service's pods.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Scope {
    pub kind: Kind,
    pub ns: Option<String>,
    pub labels: Option<String>,
    pub fields: Option<String>,
    pub owner_uid: Option<String>,
    /// For `Kind::Relations`: the kind of the object being inspected.
    pub source: Option<Kind>,
}

impl Scope {
    pub fn new(kind: Kind, ns: Option<String>) -> Self {
        let ns = ns.filter(|_| kind.info().namespaced);
        Scope { kind, ns, labels: None, fields: None, owner_uid: None, source: None }
    }
}

#[derive(Debug)]
pub enum Update {
    Ops(Vec<Op>),
    Error(String),
    /// CPU and memory for the rows, or why there is none.
    Usage(Result<HashMap<Key, Used>, String>),
}

pub struct Watcher {
    pub client: Client,
    pub scope: Scope,
    pub id: u64,
    pub tx: Sender<(u64, Update)>,
}

impl Watcher {
    /// Watches a kind where each object is one row.
    pub async fn run<K>(self, project: fn(&K, &mut Interner) -> Row)
    where
        K: Resource<DynamicType = ApiResource, Scope = DynamicResourceScope>
            + Clone
            + DeserializeOwned
            + Debug
            + Send
            + 'static,
    {
        self.run_many(move |k, s| [project(k, s)]).await
    }

    pub async fn run_many<K, R: IntoIterator<Item = Row>>(self, project: impl Fn(&K, &mut Interner) -> R)
    where
        K: Resource<DynamicType = ApiResource, Scope = DynamicResourceScope>
            + Clone
            + DeserializeOwned
            + Debug
            + Send
            + 'static,
    {
        let resource = self.scope.kind.resource();
        let api: Api<K> = match &self.scope.ns {
            Some(ns) => Api::namespaced_with(self.client, ns, &resource),
            None => Api::all_with(self.client, &resource),
        };
        let mut config = watcher::Config::default().page_size(500);
        if let Some(l) = &self.scope.labels {
            config = config.labels(l);
        }
        if let Some(f) = &self.scope.fields {
            config = config.fields(f);
        }
        let owner = self.scope.owner_uid.as_deref();
        let mut strings = Interner::default();
        let stream = watcher(api, config).default_backoff().ready_chunks(500);
        let mut stream = std::pin::pin!(stream);
        while let Some(chunk) = stream.next().await {
            let mut ops = Vec::with_capacity(chunk.len());
            let mut error = None;
            for event in chunk {
                let owned = |k: &K| match owner {
                    None => true,
                    Some(uid) => k.meta().owner_references.iter().flatten().any(|o| o.uid == uid),
                };
                match event {
                    Ok(watcher::Event::Init) => ops.push(Op::Begin),
                    Ok(watcher::Event::InitApply(k) | watcher::Event::Apply(k)) => {
                        if owned(&k) {
                            ops.extend(project(&k, &mut strings).into_iter().map(Op::Put));
                        }
                    }
                    Ok(watcher::Event::Delete(k)) => {
                        ops.extend(project(&k, &mut strings).into_iter().map(|r| Op::Delete(r.key())))
                    }
                    Ok(watcher::Event::InitDone) => ops.push(Op::Synced),
                    Err(e) => error = Some(explain(&e)),
                }
            }
            if !ops.is_empty() && self.tx.send((self.id, Update::Ops(ops))).await.is_err() {
                return;
            }
            if let Some(e) = error
                && self.tx.send((self.id, Update::Error(e))).await.is_err()
            {
                return;
            }
        }
    }
}
