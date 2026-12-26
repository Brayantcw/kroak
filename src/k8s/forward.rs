//! Port-forwards: a local port that leads to a port of a pod.
//!
//! The pod is looked up again for each connection when the last one is gone, so
//! a forward to a service or workload survives restarts and rollouts.

use super::{actions::Subject, client::explain, kinds::Kind};
use crate::{app::Msg, yaml};
use k8s_openapi::api::core::v1::Pod;
use kube::{Api, Client, api::ListParams};
use serde_json::Value;
use std::{
    io::ErrorKind,
    net::{Ipv4Addr, Ipv6Addr, TcpListener as StdListener},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc::Sender,
    task::{JoinHandle, JoinSet},
    time::timeout,
};

const CONNECT: Duration = Duration::from_secs(20);
/// How long an answer may pause once the client has finished sending.
const LINGER: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Remote {
    Number(u16),
    /// Looked up in the pod, since each version of it can use another number.
    Name(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Port {
    /// As the user sees it: a service's own port, or a container's.
    pub number: u16,
    pub name: String,
    pub remote: Remote,
}

/// What can be forwarded, and where its pods are.
#[derive(Clone, Debug)]
pub struct Offer {
    pub subject: Subject,
    pub ports: Vec<Port>,
    pod: Option<String>,
    labels: Option<String>,
}

impl Offer {
    /// Reads `local:remote`, `:remote` for any free local port, or one number for both.
    pub fn parse(&self, text: &str) -> Result<(u16, Port), String> {
        let number = |s: &str| s.parse::<u16>().ok().filter(|n| *n > 0);
        let (local, remote) = match text.split_once(':') {
            Some(("", r)) => (Some(0), number(r)),
            Some((l, r)) => (number(l), number(r)),
            None => (number(text), number(text)),
        };
        let (Some(local), Some(remote)) = (local, remote) else {
            return Err("write it as local:remote, like 8080:80".into());
        };
        match self.ports.iter().find(|p| p.number == remote) {
            Some(p) => Ok((local, p.clone())),
            None if self.subject.kind == Kind::Services => Err(format!("the service has no port {remote}")),
            // Containers don't have to declare the ports they use.
            None => Ok((local, Port { number: remote, name: String::new(), remote: Remote::Number(remote) })),
        }
    }
}

/// Looks up which ports `subject` has. `container` limits it to one container of a pod.
pub async fn offer(client: Client, subject: Subject, container: Option<String>) -> super::error::ResourceResult<Offer> {
    let object = yaml::fetch(client, &subject).await?;
    read_offer(subject, &object, container.as_deref())
}

pub fn read_offer(subject: Subject, o: &Value, container: Option<&str>) -> super::error::ResourceResult<Offer> {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let number = |v: &Value| v.as_u64().and_then(|n| u16::try_from(n).ok());
    let text = |v: &Value| v.as_str().unwrap_or("").to_string();
    let tcp = |p: &Value| matches!(p["protocol"].as_str(), None | Some("TCP"));
    let (mut pod, mut labels) = (None, None);
    let mut ports = vec![];
    if subject.kind == Kind::Services {
        labels = Kind::plain_selector(&o["spec"]["selector"]);
        for p in list(&o["spec"]["ports"]).iter().filter(|p| tcp(p)) {
            let Some(own) = number(&p["port"]) else { continue };
            let remote = match &p["targetPort"] {
                Value::String(name) => Remote::Name(name.clone()),
                v => Remote::Number(number(v).filter(|n| *n > 0).unwrap_or(own)),
            };
            ports.push(Port { number: own, name: text(&p["name"]), remote });
        }
    } else {
        let spec = if subject.kind == Kind::Pods { &o["spec"] } else { &o["spec"]["template"]["spec"] };
        match subject.kind {
            Kind::Pods => pod = Some(subject.name.clone()),
            _ => labels = Kind::pod_selector(o),
        }
        for c in list(&spec["containers"]).iter().filter(|c| container.is_none_or(|n| c["name"] == n)) {
            for p in list(&c["ports"]).iter().filter(|p| tcp(p)) {
                let Some(n) = number(&p["containerPort"]) else { continue };
                ports.push(Port { number: n, name: text(&p["name"]), remote: Remote::Number(n) });
            }
        }
    }
    if pod.is_none() && labels.as_ref().is_none_or(String::is_empty) {
        return Err(super::error::ResourceError::MissingSelector(subject.name));
    }
    Ok(Offer { subject, ports, pod, labels })
}

/// A local port near `port` that is free now. The low ones need root, so 80 becomes 8080.
pub fn suggest(port: u16) -> u16 {
    let first = if port < 1024 { port + 8000 } else { port };
    (first..=first.saturating_add(50)).find(|p| bind(*p).is_ok()).unwrap_or(first)
}

type Listeners = (StdListener, Option<StdListener>);

/// Only this computer can connect. Browsers may try IPv6 first, so both are needed.
fn bind(port: u16) -> std::io::Result<Listeners> {
    let v4 = StdListener::bind((Ipv4Addr::LOCALHOST, port))?;
    let v6 = match StdListener::bind((Ipv6Addr::LOCALHOST, v4.local_addr()?.port())) {
        Ok(l) => Some(l),
        Err(e) if e.kind() == ErrorKind::AddrInUse => return Err(e),
        Err(_) => None,
    };
    for l in [Some(&v4), v6.as_ref()].into_iter().flatten() {
        l.set_nonblocking(true)?;
    }
    Ok((v4, v6))
}

#[derive(Default)]
pub struct Stats {
    pub open: AtomicUsize,
    pub total: AtomicUsize,
    /// Why the latest connection failed; cleared by the next one that works.
    pub error: Mutex<Option<String>>,
}

/// Runs until dropped.
pub struct Forward {
    pub id: u64,
    pub title: String,
    pub context: String,
    pub local: u16,
    pub remote: Port,
    pub stats: Arc<Stats>,
    task: JoinHandle<()>,
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Forward {
    pub fn start(
        client: Client,
        id: u64,
        context: String,
        offer: &Offer,
        (local, port): (u16, Port),
        tx: Sender<Msg>,
    ) -> Result<Forward, String> {
        let (v4, v6) = bind(local).map_err(|e| match e.kind() {
            ErrorKind::AddrInUse => format!("port {local} is already in use on this computer"),
            ErrorKind::PermissionDenied => format!("port {local} needs root; pick one above 1023"),
            _ => format!("can't open port {local}: {e}"),
        })?;
        let local = v4.local_addr().map_err(|e| e.to_string())?.port();
        let listen = |l| TcpListener::from_std(l).map_err(|e| e.to_string());
        let listeners = (listen(v4)?, v6.map(listen).transpose()?);
        let stats = Arc::new(Stats::default());
        let title = offer.subject.to_string();
        let route = Arc::new(Route {
            pods: Api::namespaced(client, &offer.subject.ns),
            pod: offer.pod.clone(),
            labels: offer.labels.clone(),
            port: port.remote.clone(),
            last: Mutex::new(None),
            title: title.clone(),
            stats: stats.clone(),
            tx,
        });
        let task = tokio::spawn(serve(listeners, route));
        Ok(Forward { id, title, context, local, remote: port, stats, task })
    }
}

struct Route {
    pods: Api<Pod>,
    pod: Option<String>,
    labels: Option<String>,
    port: Remote,
    /// The pod and port that worked last.
    last: Mutex<Option<(String, u16)>>,
    title: String,
    stats: Arc<Stats>,
    tx: Sender<Msg>,
}

async fn serve((v4, v6): (TcpListener, Option<TcpListener>), route: Arc<Route>) {
    // Dropped with this task, which ends every connection.
    let mut open = JoinSet::new();
    loop {
        let v6 = async {
            match &v6 {
                Some(l) => l.accept().await,
                None => std::future::pending().await,
            }
        };
        let accepted = tokio::select! {
            a = v4.accept() => a,
            a = v6 => a,
            Some(_) = open.join_next() => continue,
        };
        match accepted {
            Ok((stream, _)) => drop(open.spawn(route.clone().carry(stream))),
            // Out of file handles, most likely. Trying again at once would spin.
            Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
}

/// Counts a connection for as long as it exists, however it ends.
struct Counted<'a>(&'a Stats);

impl<'a> Counted<'a> {
    fn new(stats: &'a Stats) -> Self {
        stats.open.fetch_add(1, Relaxed);
        stats.total.fetch_add(1, Relaxed);
        Counted(stats)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Relaxed);
    }
}

impl Route {
    async fn carry(self: Arc<Self>, stream: TcpStream) {
        let result = {
            let _counted = Counted::new(&self.stats);
            self.connect(stream).await
        };
        let new = {
            let mut error = self.stats.error.lock().unwrap();
            let new = result.as_ref().err().filter(|e| error.as_ref() != Some(*e)).cloned();
            *error = result.err();
            new
        };
        // Browsers retry a lot, so the same problem is reported once.
        if let Some(e) = new {
            let _ = self.tx.send(Msg::ForwardError(format!("port-forward to {}: {e}", self.title))).await;
        }
    }

    async fn connect(&self, stream: TcpStream) -> Result<(), String> {
        let last = self.last.lock().unwrap().clone();
        let mut target = match last {
            Some(t) => t,
            None => self.find().await?,
        };
        let mut opened = self.open(&target).await;
        if opened.is_err() {
            // The pod is probably gone; there may be a new one.
            target = self.find().await?;
            opened = self.open(&target).await;
        }
        let mut pf = opened?;
        *self.last.lock().unwrap() = Some(target.clone());
        let (pod, port) = target;
        let (Some(remote), Some(error)) = (pf.take_stream(port), pf.take_error(port)) else {
            return Err("no stream".into());
        };
        // Resolves only when there is a message.
        let failed = async {
            match error.await {
                Some(e) => e,
                None => std::future::pending().await,
            }
        };
        let result = tokio::select! {
            biased;
            e = failed => Err(describe(&e, &pod, port)),
            () = relay(stream, remote) => Ok(()),
        };
        if result.is_err() {
            *self.last.lock().unwrap() = None;
        }
        // The stream is closed now, which ends the library's task. If the server
        // never answers that, don't let the task live forever.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            pf.abort();
        });
        result
    }

    async fn open(&self, (pod, port): &(String, u16)) -> Result<kube::api::Portforwarder, String> {
        match timeout(CONNECT, self.pods.portforward(pod, &[*port])).await {
            Ok(r) => r.map_err(|e| explain(&e)),
            Err(_) => Err("the cluster did not answer".into()),
        }
    }

    async fn find(&self) -> Result<(String, u16), String> {
        let find = async {
            match (&self.pod, &self.labels) {
                (Some(name), _) => Ok(Some(self.pods.get(name).await?)),
                (None, labels) => {
                    let mut params = ListParams::default();
                    params.label_selector.clone_from(labels);
                    let pods = self.pods.list(&params).await?.items;
                    Ok::<_, kube::Error>(pods.into_iter().filter(usable).max_by_key(is_ready))
                }
            }
        };
        let found = timeout(CONNECT, find).await.map_err(|_| "the cluster did not answer".to_string())?;
        let pod = found.map_err(|e| explain(&e))?.ok_or("no running pod")?;
        let port = match &self.port {
            Remote::Number(n) => *n,
            Remote::Name(name) => named_port(&pod, name).ok_or(format!("the pod has no port named '{name}'"))?,
        };
        Ok((pod.metadata.name.unwrap_or_default(), port))
    }
}

fn usable(p: &Pod) -> bool {
    let running = p.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Running");
    running && p.metadata.deletion_timestamp.is_none()
}

fn is_ready(p: &Pod) -> bool {
    let conditions = p.status.iter().flat_map(|s| s.conditions.iter().flatten());
    crate::domain::health::ready(
        conditions.map(|c| (c.type_.as_str(), c.status.as_str())),
        p.metadata.deletion_timestamp.is_some(),
    )
}

fn named_port(p: &Pod, name: &str) -> Option<u16> {
    let spec = p.spec.as_ref()?;
    // A sidecar is an init container that can have ports too.
    let containers = spec.containers.iter().chain(spec.init_containers.iter().flatten());
    let port = containers.flat_map(|c| c.ports.iter().flatten()).find(|p| p.name.as_deref() == Some(name))?;
    u16::try_from(port.container_port).ok()
}

fn describe(error: &str, pod: &str, port: u16) -> String {
    match error.to_lowercase().contains("refused") {
        true => format!("nothing listens on port {port} in {pod}"),
        false => error.trim().into(),
    }
}

/// Copies both ways until either side is done.
///
/// The connection to the pod can't be closed one way only: closing it cuts off
/// the answer too. So when the client is done sending, wait for the answer.
async fn relay(client: TcpStream, pod: impl AsyncRead + AsyncWrite) {
    let _ = client.set_nodelay(true);
    let (mut from_client, mut to_client) = client.into_split();
    let (mut from_pod, mut to_pod) = tokio::io::split(pod);
    let up = tokio::io::copy(&mut from_client, &mut to_pod);
    tokio::pin!(up);
    let mut sending = true;
    let mut buf = vec![0; 32 * 1024];
    loop {
        let read = async {
            match sending {
                true => from_pod.read(&mut buf).await.ok(),
                false => timeout(LINGER, from_pod.read(&mut buf)).await.ok()?.ok(),
            }
        };
        tokio::select! {
            r = &mut up, if sending => match r {
                Ok(_) => sending = false,
                Err(_) => return,
            },
            n = read => match n {
                None | Some(0) => break,
                Some(n) => if to_client.write_all(&buf[..n]).await.is_err() { return },
            },
        }
    }
    let _ = to_client.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn subject(kind: Kind) -> Subject {
        Subject { kind, ns: "shop".into(), name: "web".into() }
    }

    #[test]
    fn service_ports() {
        let svc = json!({"spec": {"selector": {"app": "web"}, "ports": [
            {"port": 80, "targetPort": "http", "name": "web"}, {"port": 53, "protocol": "UDP"},
            {"port": 443, "targetPort": 8443}, {"port": 9000}]}});
        let o = read_offer(subject(Kind::Services), &svc, None).unwrap();
        let remotes: Vec<_> = o.ports.iter().map(|p| (p.number, p.remote.clone())).collect();
        let want = [(80, Remote::Name("http".into())), (443, Remote::Number(8443)), (9000, Remote::Number(9000))];
        assert_eq!(remotes, want);
        assert_eq!(o.parse("8080:80").unwrap(), (8080, o.ports[0].clone()));
        assert_eq!(o.parse(":443").unwrap(), (0, o.ports[1].clone()));
        assert_eq!(o.parse("9000").unwrap().0, 9000);
        for bad in ["", ":", "80:", "a:80", "0:80", "99999:80", "8080:81", "1:2:3"] {
            assert!(o.parse(bad).is_err(), "{bad}");
        }
        assert!(read_offer(subject(Kind::Services), &json!({"spec": {"ports": [{"port": 80}]}}), None).is_err());
    }

    #[test]
    fn workload_and_container_ports() {
        let containers =
            json!([{"name": "a", "ports": [{"containerPort": 80}]}, {"name": "b", "ports": [{"containerPort": 90}]}]);
        let deploy = json!({"kind": "Deployment", "spec": {"selector": {"matchLabels": {"app": "web"}},
            "template": {"spec": {"containers": containers}}}});
        let o = read_offer(subject(Kind::Deployments), &deploy, None).unwrap();
        assert_eq!((o.ports.len(), o.labels.as_deref()), (2, Some("app=web")));
        let o = read_offer(subject(Kind::Pods), &json!({"spec": {"containers": containers}}), Some("b")).unwrap();
        assert_eq!((o.ports[0].number, o.pod.as_deref()), (90, Some("web")));
        assert_eq!(o.parse("1234:5678").unwrap().1.remote, Remote::Number(5678), "undeclared ports work");
    }

    /// A client that stops sending still gets the whole answer.
    #[tokio::test]
    async fn half_closed_clients_get_their_answer() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let (near, mut pod) = tokio::io::duplex(1024);
        tokio::spawn(relay(server, near));
        client.write_all(b"question").await.unwrap();
        client.shutdown().await.unwrap();
        let mut got = [0; 8];
        pod.read_exact(&mut got).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let answer = vec![7; 100_000];
        pod.write_all(&answer).await.unwrap();
        drop(pod);
        let mut all = vec![];
        client.read_to_end(&mut all).await.unwrap();
        assert_eq!(all, answer);
    }

    #[tokio::test]
    async fn a_taken_port_is_noticed() {
        let (v4, _v6) = bind(0).unwrap();
        let port = v4.local_addr().unwrap().port();
        assert_eq!(bind(port).unwrap_err().kind(), ErrorKind::AddrInUse);
        assert_ne!(suggest(port), port);
    }
}
