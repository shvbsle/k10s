# Local GPU-ish test cluster

No GPUs needed. `setup.sh` creates a kind cluster, advertises fake
`nvidia.com/gpu` capacity on two workers, deploys GPU-requesting workloads
(busy, idle, crashlooping) and a **fake kitty** DaemonSet that serves
kitty-shaped metrics on `:9100/metrics` so the fleet view has telemetry.

```bash
hack/kind/setup.sh            # create + seed (idempotent)
cargo run -p tui -- --context kind-k10s
kind delete cluster --name k10s
```

Set `KUBECONFIG` first if you don't want kind touching `~/.kube/config`.
