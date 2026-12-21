"""Fills a throwaway cluster with simulated nodes and pods.

Needs KWOK (https://kwok.sigs.k8s.io) in the cluster, and `kubectl proxy --port=18001`.
"""
import http.client, json, sys, threading, time
from concurrent.futures import ThreadPoolExecutor

NODES, PODS = 500, 10_000
local = threading.local()


def post(path, body):
    for _ in range(4):
        try:
            if not hasattr(local, "conn"):
                local.conn = http.client.HTTPConnection("127.0.0.1", 18001, timeout=20)
            local.conn.request("POST", path, json.dumps(body), {"Content-Type": "application/json"})
            r = local.conn.getresponse()
            r.read()
            if r.status in (201, 409):
                return True
        except OSError:
            local.__dict__.pop("conn", None)
        time.sleep(0.3)
    return False


def node(i):
    size = {"cpu": "32", "memory": "256Gi", "pods": "110"}
    return post("/api/v1/nodes", {
        "metadata": {"name": f"fake-{i:03}", "labels": {"type": "kwok"}, "annotations": {"kwok.x-k8s.io/node": "fake"}},
        "spec": {"taints": [{"key": "kwok", "value": "fake", "effect": "NoSchedule"}]},
        "status": {"allocatable": size, "capacity": size}})


def pod(i):
    app, ns = f"app-{i % 200:03}", f"team-{i % 20:02}"
    env = [{"name": f"VAR_{n}", "value": "some-config-value"} for n in range(20)]
    return post(f"/api/v1/namespaces/{ns}/pods", {
        "metadata": {"name": f"{app}-{i:05}", "labels": {"app": app}},
        "spec": {"nodeName": f"fake-{i % NODES:03}", "tolerations": [{"operator": "Exists"}],
                 "automountServiceAccountToken": False,
                 "containers": [{"name": "main", "image": "registry.example/app:1.2.3", "env": env}]}})


with ThreadPoolExecutor(12) as pool:
    for n in range(20):
        post("/api/v1/namespaces", {"metadata": {"name": f"team-{n:02}"}})
    ok = all(pool.map(node, range(NODES)))
    time.sleep(2)
    ok = all(pool.map(pod, range(PODS))) and ok
sys.exit(not ok)
