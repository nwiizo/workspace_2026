#!/bin/sh
set -eu
output=$(mktemp)
trap 'rm -f "$output"' EXIT

expect_failure() {
    label=$1
    expected=$2
    shift 2

    if "$@" >"$output" 2>&1; then
        cat "$output"
        echo "expected failure but succeeded: $label" >&2
        exit 1
    fi
    cat "$output"
    if ! grep -F -- "$expected" "$output" >/dev/null; then
        echo "missing expected diagnostic for $label: $expected" >&2
        exit 1
    fi
}

cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets
expect_failure generated-overflow 'Test failed: attempt to multiply with overflow' \
    cargo test --features failing generated_inputs_find_intermediate_overflow -- --ignored
cargo kani -p kani-discount-verification --exact \
    --harness verification::valid_rate_round_trips \
    --harness verification::invalid_rate_is_rejected \
    --harness verification::discounted_price_never_increases
# A successful Kani run can still report an unreachable cover.
if ! cargo kani -p kani-discount-verification --exact \
    --harness verification::rounding_rules_can_disagree >"$output" 2>&1; then
    cat "$output" >&2
    exit 1
fi
cat "$output"
grep -F -- '- Status: SATISFIED' "$output" >/dev/null

expect_failure off-by-one 'Failed Checks: assertion failed: intentionally_wrong::new_discount_rate(raw).is_none()' \
    cargo kani --harness detects_off_by_one_constructor
expect_failure intermediate-overflow 'Failed Checks: attempt to multiply with overflow' \
    cargo kani --harness detects_intermediate_overflow
