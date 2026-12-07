#!/usr/bin/env bash
# Copy Oura's decrypted desktop models (*.pt / *.bin) into the open-health-models PVC.
#
#   deploy/k8s/load-models.sh [MODELS_DIR] [NAMESPACE]
#     MODELS_DIR  default: notes/models (or $OURA_MODELS_DIR)
#     NAMESPACE   default: open-health
#
# The PVC is ReadWriteOnce and the dashboard mounts it read-only, so the dashboard is
# scaled to 0 while a short-lived, restricted-PSS loader pod mounts it read-write.
# The dashboard is scaled back to 1 on exit, even if a copy fails.
set -euo pipefail

src=${1:-${OURA_MODELS_DIR:-notes/models}}
ns=${2:-open-health}
pod=open-health-models-loader

shopt -s nullglob
files=("$src"/*.pt "$src"/*.bin)
if ((${#files[@]} == 0)); then
  echo "no *.pt / *.bin files in $src" >&2
  exit 1
fi

restore() {
  kubectl -n "$ns" delete pod "$pod" --ignore-not-found --wait=false >/dev/null
  kubectl -n "$ns" scale deploy/open-health-dashboard --replicas=1 >/dev/null
  echo "dashboard scaled back to 1"
}
trap restore EXIT

kubectl -n "$ns" scale deploy/open-health-dashboard --replicas=0
kubectl -n "$ns" wait pod -l app.kubernetes.io/name=open-health-dashboard \
  --for=delete --timeout=120s 2>/dev/null || true

kubectl -n "$ns" apply -f - <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: $pod
spec:
  restartPolicy: Never
  automountServiceAccountToken: false
  securityContext:
    runAsNonRoot: true
    runAsUser: 10001
    runAsGroup: 10001
    fsGroup: 10001
    seccompProfile: { type: RuntimeDefault }
  containers:
    - name: loader
      image: busybox:1.37
      command: [sleep, "3600"]
      securityContext:
        allowPrivilegeEscalation: false
        readOnlyRootFilesystem: true
        capabilities: { drop: [ALL] }
      volumeMounts:
        - { name: models, mountPath: /models }
  volumes:
    - name: models
      persistentVolumeClaim: { claimName: open-health-models }
EOF
kubectl -n "$ns" wait pod/"$pod" --for=condition=Ready --timeout=180s

for f in "${files[@]}"; do
  echo "→ $(basename "$f")"
  kubectl -n "$ns" cp "$f" "$pod:/models/$(basename "$f")"
done
kubectl -n "$ns" exec "$pod" -- ls -l /models
