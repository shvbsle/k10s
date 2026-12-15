#!/usr/bin/env bash
# Create a kind cluster that looks like a small GPU fleet. Idempotent.
set -euo pipefail
cd "$(dirname "$0")"
NAME=${CLUSTER_NAME:-k10s}

if ! kind get clusters 2>/dev/null | grep -qx "$NAME"; then
  kind create cluster --name "$NAME" --config cluster.yaml
fi
CTX="kind-$NAME"
k() { kubectl --context "$CTX" "$@"; }

# Advertise fake accelerators the way a device plugin would.
gpu_node() { # node count product instance
  k label node "$1" --overwrite nvidia.com/gpu.product="$3" node.kubernetes.io/instance-type="$4" \
    topology.kubernetes.io/zone=us-west-2a >/dev/null
  k patch node "$1" --subresource=status --type=json \
    -p "[{\"op\":\"add\",\"path\":\"/status/capacity/nvidia.com~1gpu\",\"value\":\"$2\"}]" >/dev/null
}
gpu_node "$NAME-worker" 8 NVIDIA-H100-80GB-HBM3 p5.48xlarge
gpu_node "$NAME-worker2" 4 NVIDIA-A100-SXM4-40GB p4d.24xlarge
k label node "$NAME-worker3" --overwrite node.kubernetes.io/instance-type=m7i.4xlarge \
  topology.kubernetes.io/zone=us-west-2b >/dev/null

k apply -f fake-kitty.yaml -f workloads.yaml
echo "ready: kubectl --context $CTX get pods -A"
