# Agents with kroak and with a general MCP server

Seventeen broken (or healthy) apps with a known cause, on a local kind cluster. An AI agent gets a symptom, such as "customers can't place orders", and only the tools of one server: `kroak mcp`, or [kubernetes-mcp-server](https://github.com/containers/kubernetes-mcp-server) 0.2.0 in read-only mode. Same questions, same model, same cluster. Measured on 2026-12-26.

## One broken app

| | kroak | general server |
|---|---:|---:|
| **Claude Sonnet 5.6**, 51 runs each | | |
| Right cause | 51 | 51 |
| Tool calls | 2.2 | 6.9 |
| Input tokens | 6,800 | 31,900 |
| Seconds | 6.4 | 10.3 |
| **Claude Haiku 5.5**, 34 runs each | | |
| Right cause | 34 | 34 |
| Tool calls | 2.2 | 5.3 |
| Input tokens | 6,800 | 28,400 |
| Seconds | 4.8 | 6.4 |

Both find the cause. kroak needs about a fifth to a quarter of the tokens.

## Every broken app at once

"Something is wrong with several applications. List every one." A run counts only if every one is in the list: 15 at first, 16 in the last round.

| | kroak | general server |
|---|---:|---:|
| First version | 0 of 5 | 3 of 5 |
| After adding a rule for network policies | 5 of 5 | 1 of 5 |
| After a review of all rules | 5 of 5 | 3 of 5 |

In the first round, kroak always missed the app that a network policy cut off, because `summary` did not look at policies. The rule was added after seeing that, so the later rows show that the gap is closed, not how kroak does on problems it has never seen. The general server did not change between the rounds; its results differ from run to run.

## What this doesn't show

- kroak's author wrote the scenarios. Six of them were held back until the code was done, but they are still typical Kubernetes faults, which is what kroak has rules for.
- Problems inside an application, or in resources kroak has no rules for, need a server that can read any object. Both can be used together.
- Small numbers of runs, one small cluster, two models of one vendor. Tokens include cached ones.
- The grader looks for facts by pattern. It wrongly rejected some right answers of both servers; every rejected answer was read, and the patterns were corrected.
- The first table is from the last round. By then, kroak's author had seen the results of the held-back scenarios.
- False alarms are not measured here, apart from one healthy app. Unit tests cover scaling, restarts and updates.

## Run it

```sh
kind create cluster && python3 scenarios.py apply      # wait about 3 minutes
export KUBECONFIG=~/.kube/config KROAK=$(which kroak) PLAIN=$(which kubernetes-mcp-server)
python3 evaluate.py check                               # no model
python3 evaluate.py agents --runs 3 --out results.json  # uses your Claude plan
```
