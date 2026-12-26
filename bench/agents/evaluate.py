"""Compares MCP servers on the scenarios: same questions, same model, one server each.

    python3 evaluate.py check                    no model: is the cause in kroak's answer?
    python3 evaluate.py agents [--runs N] [--only dev|held|triage] [--cases a,b] [--out results.json]

Needs $KUBECONFIG, KROAK (a kroak binary), PLAIN (a kubernetes-mcp-server binary) and, for agents, `claude`.
An agent only has the tools of its server. An answer is right if it has every fact of its scenario.
"""
import argparse
import json
import os
import re
import statistics
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor

from scenarios import CASES

TASK = ("Find the root cause and say how to fix it. Investigate with your tools; you cannot change the cluster. "
        "Name the exact objects and values involved. Answer in at most three sentences.")
# Apps that really are broken; the last two are service problems without a failing pod.
BROKEN = [c["ns"] for c in CASES if c["ns"] != "inventory"]
TRIAGE = dict(ns="*", triage=True, ask="Something is wrong with several applications in this cluster.",
              task="List every application that has a problem, one line each: `namespace: cause`. "
                   "Leave out healthy ones. You cannot change the cluster.")


def servers():
    plain = tempfile.NamedTemporaryFile("w", suffix=".toml", delete=False)
    plain.write("read_only = true\n")
    plain.close()
    return {"kroak": [os.environ["KROAK"], "mcp"], "plain": [os.environ["PLAIN"], "--config", plain.name]}


class Mcp:
    """A minimal client, to call a server without a model."""

    def __init__(self, command):
        self.p = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        self.id = 0
        self.info = self.call("initialize", protocolVersion="2025-06-18", capabilities={},
                              clientInfo={"name": "evaluate", "version": "1"})
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def send(self, message):
        self.p.stdin.write(json.dumps(message) + "\n")
        self.p.stdin.flush()

    def call(self, method, **params):
        self.id += 1
        self.send({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params})
        while line := self.p.stdout.readline():
            answer = json.loads(line)
            if answer.get("id") == self.id:
                return answer.get("result") or answer
        raise RuntimeError("the server ended")

    def tool(self, name, **args):
        r = self.call("tools/call", name=name, arguments=args)
        return "\n".join(c.get("text", "") for c in r.get("content", [])) or json.dumps(r), r.get("isError", False)

    def close(self):
        self.p.stdin.close()
        self.p.wait(10)


def missing(case, answer):
    """Facts that are not in the answer."""
    if case.get("triage"):
        return [ns for ns in BROKEN if not re.search(rf"\b{ns}\b", answer)]
    return [g for g in case["facts"] if not any(re.search(f, answer, re.I) for f in g)]


def check():
    for name, command in servers().items():
        m = Mcp(command)
        tools = m.call("tools/list")["tools"]
        print(f"{name}: {len(tools)} tools, {len(json.dumps(tools))} characters of definitions")
        m.close()
    m = Mcp(servers()["kroak"])
    assert m.tool("why", target="deploy/nothing")[1], "an unknown name must be an error"
    assert "error" in m.call("tools/call", name="delete", arguments={}), "an unknown tool must be refused"
    bad = 0
    for c in [c for c in CASES if not c.get("held_out")]:
        app = re.search(r"'([\w-]+)' (app|service)", c["ask"])
        target = {"edge": "ingress/api", "nightly": "job/export"}.get(c["ns"]) or app.group(1)
        start = time.time()
        text, _ = m.tool("why", target=target, namespace=c["ns"])
        gone = missing(c, text)
        bad += bool(gone)
        print(f"{'FAIL' if gone else 'ok':5} {c['ns']:11} {len(text):6} characters {time.time() - start:5.2f}s {gone or ''}")
    m.close()
    sys.exit(bool(bad))


def ask(name, command, case, model):
    config = {"mcpServers": {"cluster": {"command": command[0], "args": command[1:], "env": {"KUBECONFIG": os.environ["KUBECONFIG"]}}}}
    prompt = f"{case['ask']} {case.get('task', TASK)}"
    start = time.time()
    p = subprocess.run(
        ["claude", "-p", prompt, "--model", model, "--tools", "", "--mcp-config", json.dumps(config), "--strict-mcp-config",
         "--allowedTools", "mcp__cluster", "--setting-sources", "", "--disable-slash-commands", "--no-session-persistence",
         "--output-format", "stream-json", "--verbose", "--system-prompt", "You are a Kubernetes troubleshooting assistant."],
        text=True, capture_output=True, cwd=tempfile.gettempdir(), stdin=subprocess.DEVNULL, timeout=400)
    calls, size, final = [], 0, {}
    for line in p.stdout.splitlines():
        try:
            m = json.loads(line)
        except ValueError:
            continue
        content = m.get("message", {}).get("content") if m.get("type") in ("assistant", "user") else None
        for b in content if isinstance(content, list) else []:
            if b.get("type") == "tool_use":
                calls.append([b["name"].removeprefix("mcp__cluster__"), b["input"]])
            elif b.get("type") == "tool_result":
                size += len(b["content"] if isinstance(b["content"], str) else json.dumps(b["content"]))
        if m.get("type") == "result":
            final = m
    answer = final.get("result") or ""
    u = final.get("usage", {})
    tokens = sum(u.get(k, 0) for k in ("input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"))
    gone = missing(case, answer) if answer else ["no answer: " + (p.stderr or p.stdout)[-300:]]
    r = dict(server=name, case=case["ns"], held_out=bool(case.get("held_out")), triage=bool(case.get("triage")),
             right=not gone, missing=gone, calls=calls, characters=size, input_tokens=tokens,
             output_tokens=u.get("output_tokens", 0), cost=final.get("total_cost_usd", 0), seconds=round(time.time() - start, 1),
             answer=answer)
    if case.get("triage"):
        r["false_alarm"] = bool(re.search(r"^\W*inventory\b", answer, re.M | re.I))
    return r


def agents(a):
    group = {"dev": lambda c: not c.get("held_out") and not c.get("triage"), "held": lambda c: c.get("held_out"),
             "triage": lambda c: c.get("triage"), None: lambda c: True}[a.only]
    cases = [c for c in [*CASES, TRIAGE] if group(c) and (not a.cases or c["ns"] in a.cases.split(","))]
    jobs = [(n, cmd, c, a.model) for _ in range(a.runs) for c in cases for n, cmd in servers().items()]
    with ThreadPoolExecutor(a.parallel) as pool:
        results = list(pool.map(lambda j: ask(*j), jobs))
    if a.out:
        json.dump(results, open(a.out, "w"), indent=1)
    print(f"{'case':12} {'server':6} {'right':>6} {'calls':>5} {'read':>8} {'tokens':>8} {'seconds':>7}")
    for c in cases:
        for n in servers():
            line(c["ns"], n, [r for r in results if r["case"] == c["ns"] and r["server"] == n])
    for n in servers():
        line("ALL", n, [r for r in results if r["server"] == n and not r["triage"]])
    print(f"total cost ${sum(r['cost'] for r in results):.2f}")


def line(case, server, rs):
    if rs:
        mean = lambda f: statistics.mean(f(r) for r in rs)
        print(f"{case:12} {server:6} {sum(r['right'] for r in rs):>3}/{len(rs):<2} {mean(lambda r: len(r['calls'])):5.1f} "
              f"{mean(lambda r: r['characters']):8.0f} {mean(lambda r: r['input_tokens']):8.0f} {mean(lambda r: r['seconds']):7.1f}")


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("what", choices=["check", "agents"])
    p.add_argument("--runs", type=int, default=1)
    p.add_argument("--only", choices=["dev", "held", "triage"])
    p.add_argument("--cases")
    p.add_argument("--model", default="claude-sonnet-5-6")
    p.add_argument("--parallel", type=int, default=6)
    p.add_argument("--out")
    args = p.parse_args()
    check() if args.what == "check" else agents(args)
