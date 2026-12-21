<p align="center">
  <img src="assets/banner.png" alt="kroak, a friendly Rust CLI for Kubernetes. A pixel art frog sits on a lily pad." width="100%">
</p>

<p align="center">
  <a href="https://github.com/Brayantcw/kroak/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/Brayantcw/kroak/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://github.com/Brayantcw/kroak/releases"><img alt="Release" src="https://img.shields.io/github/v/release/Brayantcw/kroak?include_prereleases&color=6CCB5F&labelColor=10271D"></a>
  <img alt="Status: experimental" src="https://img.shields.io/badge/status-experimental-F2C94C?labelColor=10271D">
  <img alt="Built with Rust" src="https://img.shields.io/badge/built%20with-Rust-FF8A75?labelColor=10271D">
</p>

**kroak** is a terminal UI for Kubernetes that stays quick on big clusters. Browse live resources, follow merged logs, and jump from any object to everything connected to it. If you know k9s, you already know most of the keys.

> [!WARNING]
> **kroak is experimental.** It is an early alpha, tested on local clusters only. Expect rough edges and breaking changes. It can edit and delete resources, so start with `kroak --read-only` on any cluster you care about.

<p align="center"><img src="assets/demo.gif" alt="Filtering pods, opening a service's pods, following merged logs, and listing relations" width="900"></p>

## Quick on big clusters

Measured with 500 nodes and 10,000 pods, while about 1,100 pods changed every second:

| | kroak | k9s 0.50.15 |
|---|---:|---:|
| Memory | **under 30 MB** | about 900 MB |
| CPU, quiet cluster | **under 1%** | about 25% |
| CPU, pods changing | **about 18%** | about 50% |

kroak shows its first rows in 20 to 45 ms and all 10,000 pods in about half a second. While pods are changing, a key press takes about 5 ms to show, 10 ms at worst.

<details>
<summary>How this was measured, and what it doesn't show</summary>

- Apple M4 Pro, a local [kind](https://kind.sigs.k8s.io) cluster with nodes and pods simulated by [KWOK](https://kwok.sigs.k8s.io), and a 180×50 terminal showing pods in all namespaces. CPU is a share of one core.
- These are a few short runs of each tool, with the default k9s settings. k9s is mature and does more in the background, so this is not a like-for-like comparison of features.
- There is no network delay on a local cluster. On a remote one, loading times depend mostly on your connection.
- To repeat it, use [`bench/load.py`](bench/load.py) and [`bench/measure.py`](bench/measure.py) on a throwaway cluster.

</details>

## What it does

### Follow the connections

Press `Enter` to go deeper: service → pods → containers → logs. Press `Shift-J` on anything to see what it uses and what uses it: owners, services, ingresses, autoscalers, config maps, secrets, volumes and nodes.

<p align="center"><img src="assets/relations.png" alt="Everything connected to the checkout deployment" width="820"></p>

### Read logs from every pod at once

Press `l` on a deployment, service or job to merge the logs of all its pods in time order. New pods and restarts join by themselves. Filter as you type, and pause without losing your place.

<p align="center"><img src="assets/logs.png" alt="Merged logs from three checkout pods" width="820"></p>

### Edit with a safety net

Press `e` to edit in your own `$EDITOR`. You see a diff, and the API server validates it, before anything is saved. If someone else changed the object in the meantime, kroak refuses to overwrite their work.

<p align="center"><img src="assets/edit.png" alt="A diff that the server has validated, waiting for confirmation" width="820"></p>

### Tell you what went wrong

Every status has a symbol as well as a colour, so it reads without colour too. When something fails, kroak says why and what to try next.

<p align="center"><img src="assets/unreachable.png" alt="A crashed frog explaining that the cluster can't be reached" width="820"></p>

**Also included:** describe with recent events, custom resources, scale, restart, delete, shell into a pod, contexts and namespaces, server-side label filters.

## Install

Download a build for macOS or Linux (Apple silicon, Intel and ARM) from the [releases page](https://github.com/Brayantcw/kroak/releases), or in one go:

```sh
# Pick one: aarch64-apple-darwin, x86_64-apple-darwin,
#           x86_64-unknown-linux-gnu, aarch64-unknown-linux-gnu
TARGET=aarch64-apple-darwin
curl -L https://github.com/Brayantcw/kroak/releases/download/v0.1.0-alpha.1/kroak-$TARGET.tar.gz | tar -xz
./kroak --version
```

If you download it with a browser on macOS, clear the quarantine flag first, since the builds are not signed yet: `xattr -d com.apple.quarantine kroak`.

Or build it with Rust 1.95 or newer:

```sh
cargo install --locked --git https://github.com/Brayantcw/kroak
```

## Use

```sh
kroak                      # pods in your current context and namespace
kroak deploy -n shop       # another resource and namespace
kroak -A --read-only       # every namespace, with all changes disabled
kroak --context staging    # another context; your kubeconfig is never modified
```

| Key | Action |
|---|---|
| `:pods` `:svc shop` `:ctx` | Open a resource, optionally in a namespace |
| `/text !not` | Filter: all words must match, `!` excludes |
| `/-l app=web` | Filter by label on the server |
| `Enter` / `Esc` | Go deeper / go back |
| `Shift-J` | Everything related to this object |
| `l` / `p` | Logs / logs of the previous run |
| `d` / `y` / `e` | Describe / YAML / edit |
| `s` | Scale a workload, or open a shell in a pod (needs `kubectl`) |
| `r` / `Ctrl-d` | Restart / delete, after you confirm |
| `0` | All namespaces |
| `?` | All keys |

## How it stays quick

- **Watches, not polling.** One paged listing, then only changes. The first page is on screen while the rest loads.
- **Small rows, not whole objects.** Only the fields on screen are decoded. Full objects are fetched when you open one.
- **The server does the filtering.** Opening a service asks only for that service's pods.
- **Drawing is capped.** Bursts of changes are merged, only visible rows are formatted, and keys always go first.
- **Logs have a budget.** 200,000 lines or 64 MB per view. When older lines are dropped, the title says so.

## Safety

- `--read-only` disables everything that changes the cluster, including shells.
- Deleting asks first, and names the context. Namespaces and custom resource definitions need their name typed out.
- Secret values stay hidden in the YAML view until you press `x`. Editing a secret does show its encoded values.
- If the API server stops answering, kroak says the data may be old instead of showing it as live.

## Roadmap

- [x] Live tables, YAML, contexts, namespaces
- [x] Logs, describe, edit, scale, restart, delete, relations, custom resources, shell
- [ ] Cluster map, service map, CPU and memory
- [ ] Port-forward, themes, key configuration
- [ ] Traces

## Develop

```sh
cargo test
cargo clippy --all-targets
```

CI runs both on Linux and macOS. The benchmark scripts are in [`bench/`](bench).

## License

No license has been chosen yet. You are welcome to read the code and try the builds, but it is not open source for now: all rights are reserved.
