use super::{
    findings::{Severity, find},
    snapshot::{Ref, Snapshot},
    why::test::offline,
};
use serde_json::{Value, json};

const NOW: i64 = 10_000;
const OLD: &str = "1970-01-01T00:00:00Z";
/// 60 seconds before `NOW`.
const JUST: &str = "1970-01-01T02:45:40Z";

fn deployment(name: &str, want: i64, ready: i64) -> Value {
    json!({"kind": "Deployment", "metadata": {"name": name, "namespace": "a", "uid": name, "creationTimestamp": OLD},
        "spec": {"replicas": want, "template": {"metadata": {"labels": {"app": name}},
            "spec": {"containers": [{"name": "c", "image": "i:1"}]}}},
        "status": {"readyReplicas": ready, "replicas": want, "updatedReplicas": want}})
}

fn pod(app: &str, n: i64, ready: bool, status: Value) -> Value {
    json!({"kind": "Pod", "metadata": {"name": format!("{app}-h1-{n}"), "namespace": "a", "creationTimestamp": OLD,
            "labels": {"app": app, "pod-template-hash": "h1"},
            "ownerReferences": [{"kind": "ReplicaSet", "name": format!("{app}-h1")}]},
        "spec": {"nodeName": "n1", "containers": [{"name": "c", "image": "i:1", "ports": [{"containerPort": 8080}],
            "resources": {"limits": {"memory": "24Mi"}},
            "readinessProbe": {"httpGet": {"path": "/ok", "port": 9090}}}]},
        "status": {"phase": "Running", "containerStatuses": [status],
            "conditions": [{"type": "Ready", "status": if ready { "True" } else { "False" }, "lastTransitionTime": OLD}]}})
}

fn service(name: &str, app: &str, target: i64) -> Value {
    json!({"kind": "Service", "metadata": {"name": name, "namespace": "a"},
        "spec": {"selector": {"app": app}, "ports": [{"port": 80, "targetPort": target}]}})
}

fn running() -> Value {
    json!({"name": "c", "ready": true, "restartCount": 0, "state": {"running": {"startedAt": OLD}}})
}

fn crashed(reason: &str) -> Value {
    json!({"name": "c", "ready": false, "restartCount": 4, "state": {"waiting": {"reason": "CrashLoopBackOff"}},
        "lastState": {"terminated": {"exitCode": 137, "reason": reason, "finishedAt": JUST}}})
}

/// `Kind ns/name problem`, for every finding.
fn found(objects: Vec<Value>) -> Vec<String> {
    find(&Snapshot::from_objects(objects, NOW)).iter().map(|f| format!("{} {}", f.object, f.problem)).collect()
}

#[test]
fn many_pods_with_one_cause_are_one_finding() {
    let mut all = vec![deployment("web", 3, 0), service("web", "web", 8080)];
    all.extend((0..3).map(|n| pod("web", n, false, crashed("Error"))));
    let f = find(&Snapshot::from_objects(all, NOW));
    assert_eq!(f.len(), 1);
    assert_eq!((f[0].severity, f[0].pods.as_deref()), (Severity::Critical, Some("3 of 3")));
    assert_eq!(f[0].takes_down, ["Service a/web"]);
}

#[test]
fn a_crash_counts_while_the_container_is_back_up() {
    let mut status = crashed("OOMKilled");
    status["state"] = json!({"running": {"startedAt": JUST}});
    let f = find(&Snapshot::from_objects(vec![pod("web", 1, true, status)], NOW));
    assert_eq!(f[0].problem, "runs out of memory (OOMKilled)");
    assert!(f[0].detail.contains("24Mi") && f[0].severity == Severity::Warning, "{f:?}");
}

#[test]
fn healthy_things_are_silent() {
    let mut done = pod("job", 1, false, json!({"name": "c", "state": {"terminated": {"exitCode": 0}}}));
    done["status"]["phase"] = "Succeeded".into();
    let idle = deployment("idle", 0, 0);
    let ok = vec![deployment("web", 1, 1), pod("web", 1, true, running()), service("web", "web", 8080), done, idle];
    assert_eq!(found(ok), Vec::<String>::new());
}

#[test]
fn unready_pod_names_the_probe_and_the_port() {
    let mut status = running();
    status["ready"] = false.into();
    let f = find(&Snapshot::from_objects(vec![pod("web", 1, false, status)], NOW));
    assert!(f[0].detail.contains("http :9090/ok") && f[0].detail.contains("declares port 8080"), "{f:?}");
}

#[test]
fn services_and_ingresses() {
    let ingress = json!({"kind": "Ingress", "metadata": {"name": "in", "namespace": "a"}, "spec": {"rules": [
        {"http": {"paths": [{"backend": {"service": {"name": "gone", "port": {"number": 80}}}}]}},
        {"http": {"paths": [{"backend": {"service": {"name": "ok", "port": {"number": 81}}}}]}}]}});
    let all = vec![
        pod("web", 1, true, running()),
        service("ok", "web", 8080),
        service("typo", "wep", 8080),
        service("port", "web", 1),
        ingress,
    ];
    let want = [
        "Ingress a/in routes to a missing service",
        "Ingress a/in routes to a missing port",
        "Service a/typo selects no pods",
        "Service a/port probably sends traffic to the wrong port",
    ];
    assert_eq!(found(all), want);
}

#[test]
fn static_pods_stand_for_themselves() {
    let mut p = pod("etcd", 1, false, crashed("Error"));
    p["metadata"]["ownerReferences"] = json!([{"kind": "Node", "name": "n1"}]);
    assert_eq!(found(vec![p]), ["Pod a/etcd-h1-1 keeps crashing"]);
}

#[test]
fn a_policy_that_lets_nobody_in() {
    let policy = |name: &str, from: Value| {
        json!({"kind": "NetworkPolicy", "metadata": {"name": name, "namespace": "a"},
        "spec": {"podSelector": {"matchLabels": {"app": "api"}}, "ingress": [{"from": from}]}})
    };
    let pods = |app: &str| json!([{"podSelector": {"matchLabels": {"app": app}}}]);
    let mut all = vec![pod("api", 1, true, running()), pod("web", 1, true, running())];
    all.push(policy("fine", pods("web")));
    all.push(policy("elsewhere", json!([{"podSelector": {"matchLabels": {"app": "x"}}, "namespaceSelector": {}}])));
    all.push(policy("closed", pods("gone")));
    assert_eq!(found(all), ["NetworkPolicy a/closed lets nobody in"]);
}

#[test]
fn refused_pods_and_missing_storage_class() {
    let mut d = deployment("web", 2, 0);
    d["status"]["conditions"] = json!([{"type": "ReplicaFailure", "status": "True", "message": "exceeded quota: q"}]);
    let claim = json!({"kind": "PersistentVolumeClaim", "metadata": {"name": "data", "namespace": "a", "creationTimestamp": OLD},
        "spec": {"storageClassName": "ssd"}, "status": {"phase": "Pending"}});
    let class = json!({"kind": "StorageClass", "metadata": {"name": "standard"}});
    let f = find(&Snapshot::from_objects(vec![d, claim, class], NOW));
    assert_eq!((f[0].problem.as_str(), f[0].detail.as_str()), ("cannot create its pods", "exceeded quota: q"));
    assert!(f[1].detail.contains("'ssd' does not exist. Available: standard"), "{f:?}");
}

#[test]
fn why_shows_the_change_and_hides_credentials() {
    let set = |rev: &str, host: &str, password: &str| {
        json!({"kind": "ReplicaSet", "metadata": {"name": format!("web-{rev}"), "namespace": "a", "creationTimestamp": JUST,
                "annotations": {"deployment.kubernetes.io/revision": rev}, "ownerReferences": [{"uid": "web"}]},
            "spec": {"template": {"spec": {"containers": [{"name": "c", "image": "i:1", "env": [
                {"name": "HOST", "value": host}, {"name": "DB_PASSWORD", "value": password}]}]}}}})
    };
    let policy = json!({"kind": "NetworkPolicy", "metadata": {"name": "deny", "namespace": "a"}, "spec":
        {"podSelector": {}, "policyTypes": ["Ingress"], "ingress": [{"from": [{"podSelector": {"matchLabels": {"x": "y"}}}]}]}});
    let objects = vec![
        deployment("web", 1, 0),
        pod("web", 1, false, crashed("Error")),
        set("9", "old", "hunter1"),
        set("10", "new", "hunter2"),
        policy,
    ];
    let answer = offline(&Snapshot::from_objects(objects, NOW), &Ref::new("Deployment", "a", "web"));
    assert_eq!(answer["last_change"]["changed"], json!(["c env HOST: old -> new"]));
    assert_eq!(answer["network_policies"], json!(["deny: allows traffic in only from pods with x=y."]));
    assert_eq!(answer["problems"][0]["problem"], "keeps crashing");
    assert!(!answer.to_string().contains("hunter"));
}
