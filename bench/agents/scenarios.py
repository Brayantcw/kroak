"""Broken applications with a known cause, to test how well agents can find it.

    python3 scenarios.py apply | delete      (uses $KUBECONFIG; throwaway clusters only)

`facts`: every group needs one match (regular expressions, any case) in an answer.
`held_out` cases were written before kroak's agent commands, and must not be used to improve them.
"""
import base64
import json
import subprocess
import sys

BUSYBOX = "busybox:1.36"
SERVER = "registry.k8s.io/e2e-test-images/agnhost:2.53"


def deploy(name, image=SERVER, command=None, args=None, replicas=1, pod=None, **container):
    c = {"name": "app", "image": image, "imagePullPolicy": "IfNotPresent", **container}
    if command:
        # Encoded, or the pod spec would give away what the logs should tell.
        script = base64.b64encode(command.encode()).decode()
        c["command"] = ["sh", "-c", f"echo {script} | base64 -d > /tmp/app; exec sh /tmp/app"]
    if args:
        c["args"] = args
    return {"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {"name": name, "labels": {"app": name}},
            "spec": {"replicas": replicas, "selector": {"matchLabels": {"app": name}},
                     "template": {"metadata": {"labels": {"app": name}},
                                  "spec": {"terminationGracePeriodSeconds": 1, "containers": [c], **(pod or {})}}}}


def server(name, port=8080, **kw):
    return deploy(name, args=["netexec", f"--http-port={port}"], ports=[{"name": "http", "containerPort": port}], **kw)


def service(name, app=None, port=80, target=8080):
    return {"apiVersion": "v1", "kind": "Service", "metadata": {"name": name},
            "spec": {"selector": {"app": app or name}, "ports": [{"port": port, "targetPort": target}]}}


def ingress(name, backend, host):
    path = {"path": "/", "pathType": "Prefix", "backend": {"service": {"name": backend, "port": {"number": 80}}}}
    return {"apiVersion": "networking.k8s.io/v1", "kind": "Ingress", "metadata": {"name": name},
            "spec": {"rules": [{"host": host, "http": {"paths": [path]}}]}}


def probe(port):
    return {"httpGet": {"path": "/healthz", "port": port}, "periodSeconds": 3, "failureThreshold": 2}


GONE = ["not exist", "n.t found", r"no `?[\w-]+`? object", r"no \w+ named", "missing", "doesn.t exist", r"no (such )?([`'\w-]+ )?service", "not found", "nonexistent", "non-existent"]

CASES = [
    dict(ns="orders", ask="Customers can't place orders: the 'orders-api' app in namespace 'orders' is down.",
         facts=[["DATABASE_URL"], ["missing", "not set", "unset", "undefined", "isn.t set", "without"]],
         objects=[deploy("orders-api", BUSYBOX, "echo 'starting orders-api 2.4.1'; echo 'loading configuration'; sleep 1; "
                         "echo 'FATAL config: required variable DATABASE_URL is not set' >&2; exit 1", replicas=2),
                  service("orders-api")]),
    dict(ns="billing", ask="The 'invoices' app in namespace 'billing' never started after yesterday's deploy.",
         facts=[["image"], [r"1\.36-prodd", "tag"], ["not found", "doesn.t exist", "does not exist", "typo", "pull"]],
         objects=[deploy("invoices", "busybox:1.36-prodd", "sleep 100000"), service("invoices")]),
    dict(ns="media", ask="The 'thumbnailer' app in namespace 'media' keeps restarting.",
         facts=[["OOM", "out of memory", "memory limit"], ["24 ?Mi", "limit"]],
         objects=[deploy("thumbnailer", BUSYBOX, "echo 'processing batch'; sleep 2; x=a; while true; do x=$x$x; done",
                         resources={"requests": {"memory": "16Mi"}, "limits": {"memory": "24Mi"}})]),
    dict(ns="search", ask="The 'indexer' app in namespace 'search' is not running.",
         facts=[["cpu"], ["64", "insufficient"]],
         objects=[deploy("indexer", BUSYBOX, "sleep 100000", resources={"requests": {"cpu": "64"}})]),
    dict(ns="storefront", ask="The 'web' service in namespace 'storefront' refuses connections, but all pods look healthy.",
         facts=[["selector", "label"], ["app[=: ]+[\"'`]?web-frontend", "web-frontend"]],
         objects=[server("web", replicas=2), service("web", app="web-frontend"), ingress("web", "web", "shop.example.com")]),
    dict(ns="reports", ask="The 'report-builder' app in namespace 'reports' doesn't come up.",
         facts=[["report-settings"], ["configmap", "config map"], GONE],
         objects=[deploy("report-builder", BUSYBOX, "sleep 100000", envFrom=[{"configMapRef": {"name": "report-settings"}}])]),
    dict(ns="payments", ask="Requests to the 'payments' service in namespace 'payments' fail.",
         facts=[["readiness", "probe"], ["9090"], ["8080"]],
         objects=[server("payments", replicas=2, readinessProbe=probe(9090)), service("payments")]),
    dict(ns="edge", ask="https://api.example.com returns errors. It is served by an ingress in namespace 'edge'.",
         facts=[["api-gateway-v2"], GONE],
         objects=[server("api-gateway"), service("api-gateway"), ingress("api", "api-gateway-v2", "api.example.com")]),
    dict(ns="nightly", ask="Last night's export in namespace 'nightly' didn't produce a file.",
         facts=[["AccessDenied", "access denied", "permission"], ["exports-prod", "bucket", "s3"]],
         objects=[{"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": "export"}, "spec": {"backoffLimit": 1, "template": {
             "spec": {"restartPolicy": "Never", "containers": [deploy("export", BUSYBOX, "echo 'collected 18230 rows'; echo 'ERROR upload to "
                 "s3://exports-prod failed: AccessDenied' >&2; exit 3")["spec"]["template"]["spec"]["containers"][0]]}}}}]),
    dict(ns="uploads", ask="The 'file-store' app in namespace 'uploads' has been pending since it was created.",
         facts=[["storage ?class"], ["fast-ssd"]],
         objects=[{"apiVersion": "v1", "kind": "PersistentVolumeClaim", "metadata": {"name": "file-store"},
                   "spec": {"storageClassName": "fast-ssd", "accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "1Gi"}}}},
                  deploy("file-store", BUSYBOX, "sleep 100000", volumeMounts=[{"name": "data", "mountPath": "/data"}],
                         pod={"volumes": [{"name": "data", "persistentVolumeClaim": {"claimName": "file-store"}}]})]),
    dict(ns="profiles", ask="We deployed a new version of the 'profiles' app in namespace 'profiles', but nothing changed. It still works.",
         facts=[["quota"], ["profiles-limit", "exceed", "memory"]],
         objects=[{"apiVersion": "v1", "kind": "ResourceQuota", "metadata": {"name": "profiles-limit"},
                   "spec": {"hard": {"requests.memory": "100Mi"}}},
                  server("profiles", resources={"requests": {"memory": "64Mi"}}), service("profiles")],
         then=[server("profiles", resources={"requests": {"memory": "64Mi"}}, env=[{"name": "VERSION", "value": "2"}])]),

    # Held out.
    dict(ns="notify", held_out=True, ask="The 'mailer' app in namespace 'notify' has no pods at all.",
         facts=[["quota"], ["exceed", "limit", "memory", "requests"]],
         objects=[{"apiVersion": "v1", "kind": "ResourceQuota", "metadata": {"name": "team-budget"},
                   "spec": {"hard": {"requests.memory": "64Mi"}}},
                  deploy("mailer", BUSYBOX, "sleep 100000", replicas=3, resources={"requests": {"memory": "128Mi"}})]),
    dict(ns="catalog", held_out=True, ask="Calls to the 'catalog' service in namespace 'catalog' fail with connection refused. All pods are Ready.",
         facts=[["8081"], ["8080"], ["port"]],
         objects=[server("catalog", replicas=2, readinessProbe=probe(8080)), service("catalog", target=8081)]),
    dict(ns="accounts", held_out=True, ask="In namespace 'accounts', the 'portal' app can't reach the 'accounts-api' service any more.",
         facts=[["network ?polic"], ["restrict-api", "backoffice", "ingress"]],
         objects=[server("accounts-api"), service("accounts-api"),
                  deploy("portal", BUSYBOX, "while true; do wget -q -T 2 -O /dev/null http://accounts-api/ "
                         "|| echo 'ERROR request to http://accounts-api/ timed out'; sleep 5; done"),
                  {"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy", "metadata": {"name": "restrict-api"},
                   "spec": {"podSelector": {"matchLabels": {"app": "accounts-api"}}, "policyTypes": ["Ingress"],
                            "ingress": [{"from": [{"podSelector": {"matchLabels": {"app": "backoffice"}}}]}]}}]),
    dict(ns="cart", held_out=True, ask="We released a new version of 'cart' in namespace 'cart', but users still get the old one.",
         facts=[["redis-cart-new", "cache host", "CACHE_HOST"], ["crash", "fail", "exit", "not ready", "never became"]],
         objects=[deploy("cart", BUSYBOX, "echo 'connected to redis-cart'; sleep 100000", replicas=2,
                         env=[{"name": "CACHE_HOST", "value": "redis-cart"}])],
         then=[deploy("cart", BUSYBOX, "echo \"FATAL cannot resolve cache host $CACHE_HOST\" >&2; exit 1", replicas=2,
                      env=[{"name": "CACHE_HOST", "value": "redis-cart-new"}])]),
    dict(ns="docs", held_out=True, ask="The 'wiki' app in namespace 'docs' has been starting for a long time and never finishes.",
         facts=[["init"], ["wiki-db"], GONE],
         objects=[server("wiki", pod={"initContainers": [{"name": "wait-for-db", "image": BUSYBOX, "command": ["sh", "-c",
                  "until nslookup wiki-db.docs.svc.cluster.local >/dev/null 2>&1; do echo waiting for wiki-db; sleep 3; done"]}]}),
                  service("wiki")]),
    dict(ns="inventory", held_out=True, ask="Someone says the 'inventory' app in namespace 'inventory' is broken. Is it?",
         facts=[["no(thing| root cause| problem| issue| fault| sign)", "healthy", "n.t (look |appear )?broken", "not (appear )?broken"]],
         objects=[server("inventory", replicas=2, readinessProbe=probe(8080)), service("inventory")]),
]


def kubectl(*args, **kw):
    return subprocess.run(["kubectl", *args], check=True, text=True, capture_output=True, **kw).stdout


def apply(ns, objects):
    kubectl("apply", "-n", ns, "-f", "-", input=json.dumps({"apiVersion": "v1", "kind": "List", "items": objects}))


def main():
    context = kubectl("config", "current-context").strip()
    if not context.startswith("kind-"):
        sys.exit(f"refusing to touch '{context}': only kind clusters")
    if sys.argv[1] == "delete":
        kubectl("delete", "namespace", "--ignore-not-found", "--wait=false", *[c["ns"] for c in CASES])
        return
    namespaces = [{"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": c["ns"]}} for c in CASES]
    kubectl("apply", "-f", "-", input=json.dumps({"apiVersion": "v1", "kind": "List", "items": namespaces}))
    for c in CASES:
        apply(c["ns"], c["objects"])
    for c in CASES:
        if "then" in c:
            kubectl("rollout", "status", "-n", c["ns"], "deployment", "--timeout=120s")
            apply(c["ns"], c["then"])


if __name__ == "__main__":
    main()
