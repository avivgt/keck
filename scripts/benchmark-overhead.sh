#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Measure Keck agent overhead and optional Keck vs Kepler accuracy.
#
# Requires oc/kubectl against a cluster with Keck installed.
# Prints CPU/memory for agent/controller pods and a power snapshot.
#
# Usage:
#   ./scripts/benchmark-overhead.sh
#   ./scripts/benchmark-overhead.sh --samples 6 --interval 10

set -euo pipefail

OC="${OC:-oc}"
NAMESPACE="${KECK_NAMESPACE:-keck-system}"
SAMPLES=3
INTERVAL=10

while [[ $# -gt 0 ]]; do
  case "$1" in
    --samples) SAMPLES="$2"; shift 2 ;;
    --interval) INTERVAL="$2"; shift 2 ;;
    --namespace) NAMESPACE="$2"; shift 2 ;;
    -h|--help)
      echo "Usage: $0 [--samples N] [--interval SECS] [--namespace NS]"
      exit 0
      ;;
    *) echo "unknown arg: $1" >&2; exit 1 ;;
  esac
done

if ! command -v "$OC" >/dev/null 2>&1; then
  echo "error: oc/kubectl not found (set OC=kubectl if needed)" >&2
  exit 1
fi

echo "== Keck overhead benchmark =="
echo "namespace=$NAMESPACE samples=$SAMPLES interval=${INTERVAL}s"
echo

echo "-- pods --"
"$OC" get pods -n "$NAMESPACE" -o wide
echo

echo "-- resource usage (metrics-server) --"
if "$OC" adm top pods -n "$NAMESPACE" 2>/dev/null; then
  :
else
  echo "(oc adm top not available — install metrics-server or OpenShift monitoring)"
fi
echo

pf() {
  "$OC" -n "$NAMESPACE" port-forward svc/keck-controller 18080:8080 >/tmp/keck-bench-pf.log 2>&1 &
  echo $!
}

PF_PID=$(pf)
trap 'kill "$PF_PID" 2>/dev/null || true' EXIT
sleep 2

echo "-- controller /healthz --"
curl -fsS http://127.0.0.1:18080/healthz || echo "healthz failed"
echo

echo "-- sampling cluster power --"
for i in $(seq 1 "$SAMPLES"); do
  echo "sample $i"
  curl -fsS "http://127.0.0.1:18080/api/v1/cluster" | python3 -c '
import json,sys
d=json.load(sys.stdin)
print("  keck attributed={:.1f}W platform={:.1f}W nodes={} pods={}".format(
    d.get("total_attributed_watts", 0),
    d.get("platform_watts", 0) or 0,
    d.get("node_count", "?"),
    d.get("pod_count", "?")))
' 2>/dev/null || curl -fsS "http://127.0.0.1:18080/api/v1/cluster"
  curl -fsS "http://127.0.0.1:18080/api/v1/cluster?method=kepler" | python3 -c '
import json,sys
d=json.load(sys.stdin)
print("  kepler attributed={:.1f}W platform={:.1f}W".format(
    d.get("total_attributed_watts", 0),
    d.get("platform_watts", 0) or 0))
' 2>/dev/null || echo "  kepler comparison unavailable"
  if [[ "$i" -lt "$SAMPLES" ]]; then
    sleep "$INTERVAL"
  fi
done

echo
echo "-- prometheus metrics (controller) --"
curl -fsS http://127.0.0.1:18080/metrics | grep -E '^keck_' | head -40
echo
echo "Done. Agent /metrics is on each agent pod :9100 (ServiceMonitor keck-agent)."
echo "Compare agent CPU from 'oc adm top' against the Standard profile budget (10-100m CPU, 30-60Mi)."
