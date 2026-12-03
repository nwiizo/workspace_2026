#!/bin/sh
# Deploys one step of the bookstore to the kind cluster and measures it three
# times under the same load: 300 requests/s for 15 s, random seeds 1 to 3.
#
#   KUBECONFIG=~/.kube/kind-bookstore.yaml crates/bookstore/deploy/measure.sh 2a
#   KUBECONFIG=~/.kube/kind-bookstore.yaml crates/bookstore/deploy/measure.sh 3 --rate 100
#
# The first argument names an overlay in k8s/steps/; the rest go to loadgen.
# The namespace is deleted and created again, so every step starts from fresh
# databases. CONTEXT selects the kubectl context (default kind-bookstore).
set -eu
step=$1
shift
here=$(cd "$(dirname "$0")" && pwd)
context=${CONTEXT:-kind-bookstore}
k() { kubectl --context "$context" -n bookstore "$@"; }

kubectl --context "$context" delete namespace bookstore --ignore-not-found --wait=true
kubectl --context "$context" apply -k "$here/k8s/steps/$step"
k wait --for=condition=Available deployment --all --timeout=900s
k run measure --image=bookstore:dev --restart=Never --command -- sh -c \
  "for seed in 1 2 3; do loadgen --url http://customer-link:8080 --rate 300 --duration-s 15 --seed \$seed --label ms-$step-r\$seed $*; done"
k wait --for=jsonpath='{.status.phase}'=Succeeded pod/measure --timeout=900s
k logs measure
