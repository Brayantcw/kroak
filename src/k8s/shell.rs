//! Shells in containers and on nodes, over the same connection as everything else.

use super::client::explain;
use futures::SinkExt;
use k8s_openapi::api::core::v1::Pod;
use kube::{
    Api, Client,
    api::{AttachParams, DeleteParams, PostParams, TerminalSize},
};
use serde_json::json;
use std::{future::pending, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};

/// Room for a burst of output while the screen is being drawn. When it is
/// full, the program in the shell waits, as on any slow terminal.
const BUFFER: usize = 64 << 10;
const BEST_SHELL: &str = "export TERM=xterm-256color; command -v bash >/dev/null 2>&1 && exec bash || exec sh";
/// Set in our shells, and so in everything started from them, to find it again.
const MARK: &str = "KROAK_SHELL";
const HOST_SHELL: &str =
    "export TERM=xterm-256color; cd /root 2>/dev/null; command -v bash >/dev/null 2>&1 && exec bash -l || exec sh -l";
/// The longest a shell on a node can be open.
const NODE_POD_SECONDS: u32 = 8 * 3600;
/// Tells a node pod that we are still here.
const ALIVE: &str = ": > /tmp/kroak-alive";
const ALIVE_EVERY: Duration = Duration::from_secs(20);
/// A node pod gives root on its node to anyone who may open shells in it, so it must not
/// outlive us. This is all it runs: it ends when we have been silent for two minutes.
/// It needs nothing but a shell, `rm` and `sleep`, as any image can be set.
const NODE_POD: &str = "n=0; while [ $n -lt 12 ]; do \
    if [ -e /tmp/kroak-alive ]; then rm -f /tmp/kroak-alive; n=0; else n=$((n+1)); fi; sleep 10; done";

pub enum Place {
    Container { ns: String, pod: String, container: Option<String> },
    Node { name: String, ns: String, image: String },
}

pub enum ShellEvent {
    /// What we are waiting for.
    Status(String),
    Output(Vec<u8>),
    Ended(Result<(), String>),
}

/// Our end of a shell. Dropping it closes the shell.
pub struct Handle {
    pub input: mpsc::UnboundedSender<Vec<u8>>,
    /// Rows and columns. The shell starts once they are known.
    pub size: watch::Sender<(u16, u16)>,
}

type Events = mpsc::Sender<(u64, ShellEvent)>;

/// Starts a shell. The task also cleans up, so wait for it before exiting.
pub fn open(client: Client, place: Place, id: u64, tx: Events) -> (Handle, JoinHandle<()>) {
    let (input, input_rx) = mpsc::unbounded_channel();
    let (size, size_rx) = watch::channel((0, 0));
    let task = tokio::spawn(async move {
        let result = match place {
            Place::Container { ns, pod, container } => {
                let api = Api::namespaced(client, &ns);
                let mut closed = size_rx.clone();
                let container = match container {
                    Some(c) => Ok(c),
                    None => default_container(&api, &pod).await,
                };
                match container {
                    Err(e) => Err(e),
                    Ok(container) => {
                        let mark = format!("{MARK}={:x}", jiff::Timestamp::now().as_nanosecond() as u64);
                        let command = format!("export {mark}; {BEST_SHELL}");
                        let command = ["sh", "-c", &command];
                        let run = session(&api, &pod, &container, &command, input_rx, size_rx, id, &tx);
                        tokio::select! {
                            r = run => r,
                            _ = dropped(&mut closed) => return hang_up(&api, &pod, &container, &mark).await,
                        }
                    }
                }
            }
            Place::Node { name, ns, image } => {
                on_node(Api::namespaced(client, &ns), &name, &image, input_rx, size_rx, id, &tx).await
            }
        };
        let _ = tx.send((id, ShellEvent::Ended(result))).await;
    });
    (Handle { input, size }, task)
}

/// Tells everything that was started in a shell that its terminal is gone.
/// Containers don't do that by themselves, so it would run on unseen.
async fn hang_up(api: &Api<Pod>, pod: &str, container: &str, mark: &str) {
    let script = format!("for p in /proc/[0-9]*; do grep -qs {mark} $p/environ && kill -HUP ${{p#/proc/}}; done");
    let params = AttachParams::default().container(container).stdin(false).stdout(true).stderr(false);
    let run = async {
        if let Ok(process) = api.exec(pod, ["sh", "-c", &script], &params).await {
            let _ = process.join().await;
        }
    };
    let _ = timeout(Duration::from_secs(3), run).await;
}

async fn dropped(size: &mut watch::Receiver<(u16, u16)>) {
    while size.changed().await.is_ok() {}
}

async fn default_container(api: &Api<Pod>, pod: &str) -> Result<String, String> {
    let pod = api.get(pod).await.map_err(|e| explain(&e))?;
    let chosen = pod.metadata.annotations.and_then(|mut a| a.remove("kubectl.kubernetes.io/default-container"));
    let first = || pod.spec.and_then(|s| s.containers.into_iter().next()).map(|c| c.name);
    chosen.or_else(first).ok_or_else(|| "the pod has no containers".into())
}

/// Runs a command on a terminal until it ends.
#[allow(clippy::too_many_arguments)]
async fn session(
    api: &Api<Pod>,
    pod: &str,
    container: &str,
    command: &[&str],
    mut input: mpsc::UnboundedReceiver<Vec<u8>>,
    mut size: watch::Receiver<(u16, u16)>,
    id: u64,
    tx: &Events,
) -> Result<(), String> {
    let _ = size.wait_for(|s| s.0 > 0).await;
    let params =
        AttachParams::interactive_tty().container(container).max_stdin_buf_size(BUFFER).max_stdout_buf_size(BUFFER);
    let mut process = api.exec(pod, command.iter().copied(), &params).await.map_err(|e| explain(&e))?;
    let (Some(mut stdin), Some(mut stdout), Some(mut sizes), Some(status)) =
        (process.stdin(), process.stdout(), process.terminal_size(), process.take_status())
    else {
        return Err("the cluster offered no terminal".into());
    };

    // Reading and writing are separate, or a large paste could block both ends.
    let write = async {
        while let Some(bytes) = input.recv().await {
            if stdin.write_all(&bytes).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
        pending::<()>().await
    };
    let resize = async {
        loop {
            let (height, width) = *size.borrow_and_update();
            if sizes.send(TerminalSize { height, width }).await.is_err() || size.changed().await.is_err() {
                break;
            }
        }
        pending::<()>().await
    };
    let read = async {
        let mut buf = vec![0; 16 << 10];
        while let Ok(n @ 1..) = stdout.read(&mut buf).await {
            if tx.send((id, ShellEvent::Output(buf[..n].to_vec()))).await.is_err() {
                break;
            }
        }
    };
    tokio::select! { _ = read => {}, _ = write => {}, _ = resize => {} }

    let Ok(Some(status)) = timeout(Duration::from_secs(3), status).await else {
        return Err("the connection to the shell was lost".into());
    };
    // Shells end with the status of the last command, which is not our problem.
    if status.status.as_deref() == Some("Success") || status.reason.as_deref() == Some("NonZeroExitCode") {
        return Ok(());
    }
    let why = status.message.unwrap_or_default();
    match why.contains("not found") || why.contains("no such file") {
        true => Err(format!("container {container} has no shell in it")),
        false => Err(why),
    }
}

/// Starts a privileged pod on the node, enters the host from it, and deletes it afterwards.
async fn on_node(
    api: Api<Pod>,
    node: &str,
    image: &str,
    input: mpsc::UnboundedReceiver<Vec<u8>>,
    size: watch::Receiver<(u16, u16)>,
    id: u64,
    tx: &Events,
) -> Result<(), String> {
    let name = format!("kroak-node-shell-{:x}", jiff::Timestamp::now().as_nanosecond() as u64);
    let pod = serde_json::from_value(node_pod(&name, node, image)).map_err(|e| e.to_string())?;
    let _ = tx.send((id, ShellEvent::Status(format!("Starting a pod on {node}…")))).await;
    let mut closed = size.clone();
    // Not cut short when the shell is closed: we would not know if the pod exists.
    let params = PostParams::default();
    let result = match timeout(Duration::from_secs(20), api.create(&params, &pod)).await {
        Ok(Err(e)) => return Err(explain(&e)),
        Err(_) => Err("the API server did not answer within 20s".into()),
        Ok(Ok(_)) => {
            let run = async {
                wait_until_running(&api, &name, id, tx).await?;
                let enter = ["nsenter", "-t", "1", "-m", "-u", "-i", "-n", "-p", "--", "sh", "-c", HOST_SHELL];
                tokio::select! {
                    r = session(&api, &name, "shell", &enter, input, size, id, tx) => r,
                    _ = stay_alive(&api, &name) => unreachable!(),
                }
            };
            tokio::select! { r = run => r, _ = dropped(&mut closed) => Ok(()) }
        }
    };
    let now = DeleteParams::default().grace_period(0);
    for attempt in 0..3 {
        match timeout(Duration::from_secs(5), api.delete(&name, &now)).await {
            Ok(Ok(_)) => return result,
            Ok(Err(kube::Error::Api(s))) if s.code == 404 => return result,
            _ => sleep(Duration::from_millis(300 << attempt)).await,
        }
    }
    Err(format!("could not delete the pod {name}; please delete it yourself"))
}

/// Keeps a node pod from ending by itself. Never returns.
async fn stay_alive(api: &Api<Pod>, name: &str) {
    let params = AttachParams::default().container("shell").stdin(false).stdout(true).stderr(false);
    loop {
        let beat = async {
            if let Ok(process) = api.exec(name, ["sh", "-c", ALIVE], &params).await {
                let _ = process.join().await;
            }
        };
        // One that fails or hangs is made up for by the next.
        let _ = timeout(Duration::from_secs(10), beat).await;
        sleep(ALIVE_EVERY).await;
    }
}

fn node_pod(name: &str, node: &str, image: &str) -> serde_json::Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": name, "labels": {"app.kubernetes.io/managed-by": "kroak"}},
        "spec": {
            // Directly, so that it also works on full and cordoned nodes.
            "nodeName": node,
            "tolerations": [{"operator": "Exists"}],
            "hostPID": true, "hostIPC": true, "hostNetwork": true,
            "restartPolicy": "Never",
            "terminationGracePeriodSeconds": 0,
            "activeDeadlineSeconds": NODE_POD_SECONDS,
            "automountServiceAccountToken": false,
            "containers": [{
                "name": "shell",
                "image": image,
                "command": ["sh", "-c", NODE_POD],
                "securityContext": {"privileged": true},
            }],
        },
    })
}

async fn wait_until_running(api: &Api<Pod>, name: &str, id: u64, tx: &Events) -> Result<(), String> {
    let mut said = String::new();
    for _ in 0..150 {
        let pod = api.get(name).await.map_err(|e| explain(&e))?;
        let status = pod.status.unwrap_or_default();
        match status.phase.as_deref() {
            Some("Running") => return Ok(()),
            Some("Failed" | "Succeeded") => {
                let why = status.message.or(status.reason).unwrap_or_else(|| "it ended right away".into());
                return Err(format!("the pod did not start: {why}"));
            }
            _ => {}
        }
        let waiting = (status.container_statuses.into_iter().flatten().next())
            .and_then(|c| c.state?.waiting)
            .and_then(|w| Some((w.reason?, w.message.unwrap_or_default())));
        if let Some((reason, message)) = waiting {
            if matches!(reason.as_str(), "ErrImagePull" | "ImagePullBackOff" | "InvalidImageName") {
                return Err(format!("the image can't be pulled, set another in the config file: {message}"));
            }
            if reason != said {
                let _ = tx.send((id, ShellEvent::Status(format!("Starting a pod: {reason}…")))).await;
                said = reason;
            }
        }
        sleep(Duration::from_millis(400)).await;
    }
    Err("the pod did not start within a minute".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_pods_are_valid_and_end_by_themselves() {
        let pod: Pod = serde_json::from_value(node_pod("p", "n1", "busybox")).unwrap();
        let spec = pod.spec.unwrap();
        assert_eq!(spec.node_name.as_deref(), Some("n1"));
        assert_eq!(spec.active_deadline_seconds, Some(NODE_POD_SECONDS as i64));
        assert_eq!(spec.host_pid, Some(true));
    }

    /// The script itself, with short sleeps and a file of its own.
    #[test]
    fn a_node_pod_ends_when_nobody_is_there() {
        use std::process::Command;
        let file = std::env::temp_dir().join(format!("kroak-alive-{}", std::process::id()));
        let here =
            |script: &str| script.replace("/tmp/kroak-alive", file.to_str().unwrap()).replace("sleep 10", "sleep 0.1");
        let mut pod = Command::new("sh").args(["-c", &here(NODE_POD)]).spawn().unwrap();
        // Twice as long as it would last alone.
        for _ in 0..12 {
            assert!(Command::new("sh").args(["-c", &here(ALIVE)]).status().unwrap().success());
            std::thread::sleep(Duration::from_millis(200));
            assert!(pod.try_wait().unwrap().is_none(), "it ended while we were there");
        }
        let alone = std::time::Instant::now();
        assert!(pod.wait().unwrap().success());
        assert!(alone.elapsed() > Duration::from_millis(800));
        assert!(!file.exists());
    }
}
