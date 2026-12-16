# k10s: GPU-Aware Kubernetes Toolkit

> **Alpha.** APIs will change rapidly. Consider [becoming a contributor](https://discord.gg/rngaJustFD) to shape the beta.

[![License](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](LICENSE)
[![Kubernetes](https://img.shields.io/badge/kubernetes-1.25%2B-326ce5.svg)](https://kubernetes.io/)
[![Discord](https://img.shields.io/badge/Discord-Join%20Us-5865F2?logo=discord&logoColor=white)](https://discord.gg/rngaJustFD)


**k10s** is two things:
- **kitty** - a Daemonset that lives on your kubernetes cluster that collects node-level GPU + Network telemetry
- **k10s** - (kittens) a tui/cli that shows the ML training jobs in your cluster and surfaces ranks that are misbehaving.

The outcomes will be:
1. Your idle / misbehaving GPUs are LOUD so you know if you are burning $$
2. You know exactly WHY your training job is messed up (straggler ranks, oom issues, network chokes etc)
3. You see a performance profile of your custom CUDA Kernels
3. You don't have to leave your terminal

These are the problems that I have and thats the main reason to build this. If you also have these problems join our discord and consider becoming a contributor and shaping this tool: [![Discord](https://img.shields.io/badge/Discord-Join%20Us-5865F2?logo=discord&logoColor=white)](https://discord.gg/rngaJustFD)

## Installation

### Helm (recommended)

```bash
helm repo add k10s https://shvbsle.github.io/k10s
helm repo update
helm install kitty k10s/kitty
```

This creates the `k10s` namespace and deploys the kitty daemonset with GPU node tolerations out of the box. See all available values: `helm show values k10s/kitty`

Add one env var to your training pods and these metrics appear at `:9100/metrics`, labeled by rank:

```yaml
env:
  - name: KITTY_WATCH
    value: "1"
```

## Straggler Detection

### Network

| Status | Problem | Metric | What you'll see |
|:------:|---------|--------|-----------------|
| ✅ | Network latency | `net.tcp_rtt_us` | Jumps from ~2ms to 50ms+ on the affected rank |
| ✅ | Packet loss | `net.tcp_retransmits` | Counter climbs on the affected rank |
| ✅ | Bandwidth throttle | `net.tcp_out_segs` + `net.tcp_tx_queue_bytes` | Segment rate drops to zero (stall), tx_queue spikes on recovery |
| planned | NCCL transport downgrade | | |
| planned | Cross-rack routing | | |

### GPU / Compute

| Status | Problem |
|:------:|---------|
| planned | Power throttling (SW cap) |
| planned | Memory fragmentation |
| planned | Thermal throttling |
| planned | ECC errors |

### CPU / Data Pipeline

| Status | Problem |
|:------:|---------|
| planned | DataLoader starvation |
| planned | CPU contention |
| planned | Memory pressure |


See [Metrics Reference](docs/node-gpu-metrics.md) for the full list and how each metric works under the hood.

---

## Verify

```bash
kubectl get pods -n k10s
kubectl port-forward -n k10s daemonset/kitty 9100:9100
curl -s http://localhost:9100/metrics | grep net.tcp_rtt_us
```

If your training pods have `KITTY_WATCH=1` set, you should see per-rank RTT values. If not, you'll still see GPU metrics (`gpu.sm_utilization`, `gpu.power_draw_watts`, etc.) for all GPUs on the node.

## k10s (the TUI)

```bash
cargo install --git https://github.com/shvbsle/k10s tui   # installs the `k10s` binary
k10s                        # current kubeconfig context, all namespaces
k10s --context prod -n ml   # pick context / namespace
k10s -c "jobs ml"           # start on any view
```

It lands on the **fleet**: every node with its GPU allocation, and if kitty is installed, live SM utilisation, memory, temperature and power per node. Allocated-but-idle GPUs show up as `IDLE n`, unallocated ones as `FREE n`, and a training rank whose RTT is 3× its job's median gets called out at the top. `⏎` on a node shows per-GPU history, its ranks and its pods.

Without kitty it still works as a fast, k9s-style cluster browser: pods, containers, deployments, statefulsets, daemonsets, jobs (`l` streams every rank's logs interleaved), services, events, configmaps, secrets (values masked), and any CRD by name (`:pytorchjobs`, `:nodepools`).

| Key | What |
|-----|------|
| `:` | command palette, `⇥` completes (`:ns ml`, `:ctx`, `:pods kube-system`, `:ns ml; jobs`) |
| `⏎` / `esc` | drill in / back |
| `/` | filter (tables) or search (yaml, describe, logs) |
| `<` `>` `!` | sort column / reverse |
| `l` `s` | logs / shell |
| `d` `y` `e` | describe / yaml / edit |
| `ctrl-d` | delete (asks first) |
| `?` | every key for the current view |

No GPUs handy? `hack/kind/setup.sh` builds a kind cluster with fake GPUs, GPU workloads (busy, idle, crashlooping) and a fake kitty, so every view has something to show.

## Project Structure

```
src/crates/
├── kitty/         # daemonset agent (GPU, network, eBPF collectors)
├── kitty-ebpf/    # BPF kernel program (tcp_rtt_estimator kprobe)
├── tui/           # the k10s TUI (binary: k10s)
└── e2e/           # End-to-end tests
charts/
└── kitty/         # Helm chart
hack/kind/         # local fake-GPU test cluster
```

## Documentation

- [Metrics Reference](docs/node-gpu-metrics.md) — full list of metrics emitted by kitty and the roadmap

## License

Apache 2.0. See [LICENSE](LICENSE) for details.

---

### What happened to the Go version?

There was a vibe-coded go-version of the TUI. Still available for use here:
https://github.com/shvbsle/k10s/tree/archive/go-v0.4.0

It became unmaintainable so I've archived that branch and rewrote the TUI from scratch in Rust, this time with the architecture decided up front (see [STEERING.md](STEERING.md)): views are types, rows are typed structs, background tasks only send messages, rendering is pure.
I speak more about it here: [Blog: I'm going back to writing code by hand](https://blog.k10s.dev/im-going-back-to-writing-code-by-hand/)
