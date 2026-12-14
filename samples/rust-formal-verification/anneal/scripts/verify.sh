#!/bin/sh
# Run ./scripts/verify.sh after cargo anneal setup.
set -eu
cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

cargo anneal verify --manifest-path Cargo.toml --proof-dir proof \
    --receipt-out "$work/valid.json"
jq -e '
    .status == "crate_verified" and .taint_reasons == [] and
    .audit.exactType == true and .audit.replay == true
' "$work/valid.json" >/dev/null

# Change only the upper bound. Keep the same specification and proof.
mkdir -p "$work/wrong/src"
cp Cargo.toml "$work/wrong/"
cp -R proof "$work/wrong/"
sed 's/rate <= 100/rate <= 101/' src/lib.rs > "$work/wrong/src/lib.rs"
if cmp -s src/lib.rs "$work/wrong/src/lib.rs"; then
    echo 'Could not change the discount limit to 101.' >&2
    exit 1
fi

status=0
cargo anneal verify --manifest-path "$work/wrong/Cargo.toml" --proof-dir "$work/wrong/proof" \
    --receipt-out "$work/wrong.json" || status=$?
if [ "$status" -ne 1 ] || ! jq -e '
    .status == "proof_failed" and .phase == "audit" and .reason == null and
    (.detail | contains("symRun Captured.body_0"))
' "$work/wrong.json" >/dev/null; then
    echo 'Expected the proof to fail at the symbolic comparison.' >&2
    exit 1
fi
echo 'Verified the 100% limit and rejected the change to 101%.'
