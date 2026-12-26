<p align="center">
  <img src="assets/banner.png" alt="kroak, a friendly Rust CLI for Kubernetes. A pixel art frog sits on a lily pad." width="100%">
</p>

<h1 align="center">kroak: a fast Kubernetes TUI</h1>

<p align="center">
  <a href="https://github.com/Brayantcw/kroak/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/Brayantcw/kroak/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://github.com/Brayantcw/kroak/releases"><img alt="Release" src="https://img.shields.io/github/v/release/Brayantcw/kroak?include_prereleases&color=6CCB5F&labelColor=10271D"></a>
  <img alt="Built with Rust" src="https://img.shields.io/badge/built%20with-Rust-FF8A75?labelColor=10271D">
</p>

**kroak** is a fast terminal UI (TUI) for Kubernetes and an alternative to [k9s](https://github.com/derailed/k9s), written in Rust to stay quick on big clusters. Browse live resources, follow merged logs, and jump from any object to everything connected to it. If you know k9s, you [already know most of the keys](#coming-from-k9s).

> [!WARNING]
> **kroak can edit and delete resources.** It has been tested on Amazon EKS, Rancher and local clusters, but it is still a young project, so start with `kroak --read-only` on any cluster you care about.

<p align="center"><img src="assets/demo.gif" alt="Filtering pods, opening a service's pods, following merged logs, listing relations, and the service map" width="900"></p>

## Quick on big clusters

Measured with 500 nodes and 10,000 pods, while 1,100 to 1,450 pods changed every second:

| | kroak | k9s 0.50.15 |
|---|---:|---:|
| Memory | **under 40 MB** | about 900 MB |
| CPU, quiet cluster | **under 1%** | about 25% |
| CPU, pods changing | **about 15%** | about 50% |

kroak shows its first rows in 20 to 45 ms and all 10,000 pods in about half a second. While pods are changing, a key press takes about 3 ms to show, 11 ms at worst. The maps use up to 50 MB.

<details>
<summary>How this was measured, and what it doesn't show</summary>

- Apple M4 Pro, a local [kind](https://kind.sigs.k8s.io) cluster with nodes and pods simulated by [KWOK](https://kwok.sigs.k8s.io), and a 180×50 terminal showing pods in all namespaces. CPU is a share of one core.
- These are a few short runs of each tool, with the default k9s settings. k9s is mature and does more in the background, so this is not a like-for-like comparison of features.
- kroak was measured with CPU and memory data for every pod and node, k9s before that data was added to the cluster.
- There is no network delay on a local cluster. On a remote one, loading times depend mostly on your connection.
- To repeat it, use [`bench/load.py`](bench/load.py) and [`bench/measure.py`](bench/measure.py) on a throwaway cluster.

</details>

## Coming from k9s

These work as you expect: `:` to go to a resource, `/` to filter, `l` logs, `d` describe, `y` YAML, `e` edit, `s` shell, `Shift-F` port-forward and `Ctrl-D` delete. You can [change the keys](#choose-your-own-keys).

- **Try kroak if** k9s feels slow or heavy on a big cluster, or you want a [map of your nodes](#see-the-whole-cluster), a view of how traffic reaches your pods, or a diff before an edit is saved.
- **Stay with k9s if** you depend on its plugins or skins. kroak has neither yet, and it is a much younger project.

Both use your kubeconfig, so you can have them side by side.

## What it does

### See the whole cluster

`:map` shows every node at once, coloured by how full it is. Switch between CPU, memory and failing pods, or between what is used and what is requested. Press `Enter` on a node to see its pods.

<p align="center"><img src="assets/map.png" alt="A map of 501 nodes, with the busiest ones in yellow and red" width="820"></p>

`:svcmap` follows traffic from ingress to service to workload to pods, and points out what is broken on the way: services without ready pods, selectors that match nothing, ingresses that lead nowhere.

<p align="center"><img src="assets/svcmap.png" alt="Ingresses, services, workloads and pods, with two services that have no ready pods" width="820"></p>

`:usage` lists every node with what its pods request and what they use, its instance type, zone, and whether it is spot or on-demand, like [eks-node-viewer](https://github.com/awslabs/eks-node-viewer) without the prices. It works on any cluster.

<p align="center"><img src="assets/usage.gif" alt="Sorting 501 nodes by CPU and memory in use, showing only spot nodes, and opening the pods of one" width="900"></p>

Some things to try there:

| To find | Press |
|---|---|
| The busiest nodes | `c` or `m`, then `r` to switch from requested to used |
| Only spot nodes | `/spot` |
| One instance type or zone | `/m6i.8xlarge` or `/eu-west-1a` |
| Spot nodes outside a zone | `/spot !eu-west-1a` |
| What is running on a node | `Enter` |

### Reach your services

Press `Shift-F` on a pod, service or workload to open a port to it on your computer. The forward stays up while you do other things, and moves to a new pod when the old one is replaced. `:pf` lists them all, and shows why one isn't working.

<p align="center"><img src="assets/portforward.gif" alt="Forwarding a port of a service, then listing the port-forwards" width="900"></p>

### Follow the connections

Press `Enter` to go deeper: service → pods → containers → logs. Press `Shift-J` on anything to see what it uses and what uses it: owners, services, ingresses, autoscalers, config maps, secrets, volumes and nodes.

<p align="center"><img src="assets/relations.png" alt="Everything connected to the checkout deployment" width="820"></p>

### Read logs from every pod at once

Press `l` on a deployment, service or job to merge the logs of all its pods in time order. New pods and restarts join by themselves. Filter as you type, and pause without losing your place.

Live logs retry temporary connection failures with increasing delays. Before reconnecting, kroak checks that the pod and container run are still the same. Older lines keep their labels even after a pod is replaced.

<p align="center"><img src="assets/logs.png" alt="Merged logs from three checkout pods" width="820"></p>

### Edit with a safety net

Press `e` to edit in your own `$EDITOR`. You see a diff, and the API server validates it, before anything is saved. If someone else changed the object in the meantime, kroak refuses to overwrite their work.

<p align="center"><img src="assets/edit.png" alt="A diff that the server has validated, waiting for confirmation" width="820"></p>

### Open shells without leaving

Press `s` for a shell in a pod or container, or on a node. It opens inside kroak, with colours, `vim` and `top` working as usual, and you are back where you were when it ends.

<p align="center"><img src="assets/shell.gif" alt="Opening a shell on a node, looking around, and returning to the list of nodes" width="900"></p>

### Answer scripts and AI agents

The same knowledge without the UI, as short YAML, or JSON with `--json`:

| Command | Answer |
|---|---|
| `kroak summary` | What is wrong in the cluster, worst first. Hundreds of pods with one cause are one entry |
| `kroak why deploy/checkout` | Its problems and those of everything connected, the last change, warnings and error logs |
| `kroak relations svc/web` | What it uses and what uses it |
| `kroak capacity` | Room on the nodes, oversized workloads, and containers close to their memory limit |

They look in all namespaces unless you add `-n`. `kroak mcp` serves the same answers to AI agents over the [Model Context Protocol](https://modelcontextprotocol.io). For Claude Code:

```sh
claude mcp add kroak -- kroak mcp
```

To show an agent only one namespace, use `kroak mcp -n shop`. It then sees nothing of other namespaces but the total room on the nodes. For a hard limit, give kroak an account that may read no more than that.

These commands only read. Values of secrets are never included, and what looks like a credential in logs or settings is hidden, but that can't catch everything. The answers go to the AI you connect, so check that it may see your cluster's logs. Applications decide what their logs and messages say, so an agent that can also change things should ask you first.

[How it compares](bench/agents/README.md) with a general Kubernetes MCP server.

### Show which keys work

The two rows at the bottom list the keys you can use right now: what you can do with the selected object, and how to change the view. With `--read-only`, keys that change something disappear. Change any of them with `:keys`.

### Tell you what went wrong

Every status has a symbol as well as a colour, so it reads without colour too. When something fails, kroak says why and what to try next.

<p align="center"><img src="assets/unreachable.png" alt="A crashed frog explaining that the cluster can't be reached" width="820"></p>

**Also included:** describe with recent events, custom resources, scale, restart, delete, contexts and namespaces, server-side label filters, CPU and memory for nodes, pods and containers.

CPU and memory in use need [metrics-server](https://github.com/kubernetes-sigs/metrics-server). Without it, `:map` and `:usage` show what pods request.

## Install

With [Homebrew](https://brew.sh), on macOS or Linux:

```sh
brew install brayantcw/tap/kroak
```

Or with the install script, which picks the right build and checks it:

```sh
curl -fsSL https://raw.githubusercontent.com/Brayantcw/kroak/main/install.sh | sh
```

Builds from versions after 1.0.0 are signed by the GitHub workflow that made them. To check that a downloaded file really comes from this repository, use the [GitHub CLI](https://cli.github.com):

```sh
gh attestation verify kroak-*.tar.gz --repo Brayantcw/kroak
```

The install script compares checksums, but doesn't check this signature.

It installs to `/usr/local/bin` if you can write there, otherwise to `~/.local/bin`. Set `KROAK_DIR` or `KROAK_VERSION` (put them before `sh`) to choose the folder or the version.

There are builds for Apple silicon, Intel and ARM. Linux needs glibc 2.34 or newer, such as Ubuntu 22.04 or Debian 12.

<details>
<summary>Other ways: download it yourself, or build it</summary>

Take a build from the [releases page](https://github.com/Brayantcw/kroak/releases). If you download it with a browser on macOS, clear the quarantine flag first, since the builds are not signed yet: `xattr -d com.apple.quarantine kroak`.

Or build it with Rust 1.95 or newer:

```sh
cargo install --locked --git https://github.com/Brayantcw/kroak
```

</details>

## Upgrade

| Installed with | Run |
|---|---|
| Homebrew | `brew update && brew upgrade brayantcw/tap/kroak` |
| Install script or a download | The install script again. It replaces the kroak you have, where it is |
| Cargo | The `cargo install` command again |

Your settings in `~/.config/kroak/config.yaml` are kept. `kroak --version` shows what you have.

## Usage

Start it from your terminal:

```sh
kroak                      # pods in your current context and namespace
kroak deploy -n shop       # another resource and namespace
kroak usage                # straight to a view: usage, map or svcmap
kroak -A --read-only       # every namespace, with all changes disabled
kroak --context staging    # another context; your kubeconfig is never modified
```

The two rows at the bottom always show the keys that work where you are, and `?` shows all of them.

### Go somewhere

Type `:` and a name. `Tab` completes it.

| To see | Type |
|---|---|
| Pods, services, deployments, nodes… | `:pods` `:svc` `:deploy` `:no` |
| The same in another namespace, or in all | `:pods shop` `:pods all` |
| Custom resources | `:` and their name, like `:certificates` |
| Another cluster or namespace | `:ctx` `:ns` |
| Which nodes are full | `:usage` |
| The whole cluster at a glance | `:map` |
| How traffic reaches your pods, and where it breaks | `:svcmap` |
| Your port-forwards | `:pf` |
| Your keys | `:keys` |

### Look into something

Select it with the arrows or a click, then press:

| To | Press |
|---|---|
| Open it: service → pods → containers → logs | `Enter`, and `Esc` to go back |
| Read its logs, or those of the previous run | `l` / `p` |
| See its details and recent events | `d` |
| See its YAML | `y` |
| See everything connected to it | `Shift-J` |

### Do something

| To | Press |
|---|---|
| Edit it, with a diff before saving | `e` |
| Open a shell in a pod or container | `s` |
| Open a root shell on a node | `s` on a node |
| Reach it from your computer | `Shift-F` |
| Scale / restart a workload | `s` / `r` |
| Delete it | `Ctrl-D` |

### Find something

| To | Type |
|---|---|
| Show only what matches | `/web` |
| Leave something out | `/web !test` |
| Show only what isn't running | `:pods all`, then `/!running` |
| Filter by label | `/-l app=web` |
| Put the biggest users of CPU or memory first | `Shift-C` / `Shift-M` |

### Work in a shell

Shells open inside kroak and don't need `kubectl`. `exit` or `Ctrl-Q` closes one, and closing it also ends what was running in it. Scroll back with the mouse wheel or `Shift-PgUp`.

A shell on a node starts a small privileged pod there, enters the host, and deletes the pod when you leave. kroak asks first. You need permission to create privileged pods, and the node needs a shell of its own, which Bottlerocket and Talos don't have.

### Copy text

Drag over any text to copy it, or double-click a word. The screen holds still while you select. Over SSH the text goes through your terminal, which may need to allow it (in iTerm2: *Settings → General → Selection → Applications in terminal may access clipboard*).

To select the way your terminal does, hold `Shift` while dragging (`Option` in iTerm2, `Fn` in macOS Terminal), or set `copy-on-select: false`.

### Choose your own keys

Open `:keys`, select an action, press `Enter`, and press the new key. `Ctrl-D` goes back to the default.

They are kept in `~/.config/kroak/config.yaml`, which you can also edit yourself. Press `e` in `:keys` to open it:

```yaml
keys:
  shell: x
  delete: ctrl+x
  down: [j, ctrl+n]      # more than one
  restart: []            # none

copy-on-select: true

# The temporary pod for shells on nodes
node-shell:
  image: busybox:1.37
  namespace: default
```

If a key is already taken or misspelled, kroak says so and keeps the default. `Enter`, `Esc`, the arrows and `Ctrl-C` can't be changed.

## How it stays quick

- **Watches, not polling.** One paged listing, then only changes. The first page is on screen while the rest loads.
- **Small rows, not whole objects.** Only the fields on screen are decoded. Full objects are fetched when you open one.
- **The server does the filtering.** Opening a service asks only for that service's pods.
- **Drawing is capped.** Bursts of changes are merged, only visible rows are formatted, and keys always go first.
- **Logs have a budget.** 200,000 lines or 64 MB per view. When older lines are dropped, the title says so.

## Safety

- `--read-only` disables everything that changes the cluster, including shells and port-forwards.
- A shell on a node asks first, since you are root there. Its pod is deleted when you leave, and ends by itself about two minutes after kroak is killed or loses its connection. What is left then is a finished pod that nobody can enter. While it runs, anyone who may open shells in pods of its namespace could use it to become root on the node, so set `node-shell: namespace` to one that few people can use. No shell on a node stays open for more than 8 hours.
- Port-forwards accept connections from your own computer only.
- Deleting asks first, and names the context. Namespaces and custom resource definitions need their name typed out.
- Delete, restart and scale requests include the selected object's UID. From a relation, kroak reads the target's metadata before asking for confirmation, which requires `get` access.
- Secret values stay hidden in the YAML view until you press `x`. Editing a secret does show its encoded values.
- If the API server stops answering, kroak says the data may be old instead of showing it as live.

## Roadmap

- [x] Live tables, YAML, contexts, namespaces
- [x] Logs, describe, edit, scale, restart, delete, relations, custom resources, shell
- [x] Cluster map, service map, CPU and memory
- [x] Port-forward, node usage
- [x] Shells inside kroak, shells on nodes, copy on select, your own keys
- [ ] Themes
- [ ] Traces

## Develop

```sh
cargo test
cargo clippy --all-targets
```

CI runs both on Linux. The benchmark scripts are in [`bench/`](bench).

Keep Kubernetes accounting, readiness, ownership and selector rules in `src/domain/`, independent of the UI and API clients.
`src/k8s/` adapts compact watch objects and `src/agent/` adapts snapshots to these rules.
`src/app/` coordinates input, navigation, watches, sessions and actions; `src/ui/` renders them.
Use `ResourceResult` for object reads, edits and mutations. Keep the original error until the UI or agent needs a message.
Agent snapshots discard unused fields page by page. When adding a diagnostic, keep its inputs in the matching projection in `src/agent/snapshot.rs`.

## License

Copyright 2026 Brayan Torres. kroak is open source under the [Apache License 2.0](LICENSE): you may use, change and share it, also at work, as long as you keep the license and copyright notices.
