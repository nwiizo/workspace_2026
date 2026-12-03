#!/bin/sh
# Run against a built booking-api binary, using a fresh SQLite file and ephemeral ports.
set -eu
binary=${1:?usage: sh api/tests/http.sh /path/to/booking-api}
work=$(mktemp -d)
pid=
stop() {
    if [ -n "$pid" ]; then
        kill "$pid" 2>/dev/null || :
        wait "$pid" 2>/dev/null || :
        pid=
    fi
}
cleanup() {
    stop
    rm -f "$work"/*
    rmdir "$work"
}
trap cleanup EXIT
start() {
    : >"$work/address"
    BOOKING_PORT=0 BOOKING_DB="$work/$1.sqlite" "$binary" >"$work/address" 2>"$work/errors" &
    pid=$!
    n=0
    until base=$(cat "$work/address") && [ -n "$base" ]; do
        if ! kill -0 "$pid" || [ "$n" -ge 100 ]; then cat "$work/errors" >&2; exit 1; fi
        sleep 0.05
        n=$((n + 1))
    done
}
post() {
    curl -fsS -X POST "$base/orders/$1/events/$2"
}
check() {
    jq -es "length == 1 and (.[0] | $1)"
}
start booking
post A hold | check '.status == "held"' >/dev/null
post A expire | check '.status == "expired"' >/dev/null
post B hold | check '.status == "held"' >/dev/null
post A expire | check '.status == "expired"' >/dev/null
curl -fsS "$base/orders/B" | check '.status == "held"' >/dev/null
post A paid | check '.order == "A" and .status == "refund_pending" and .refund_jobs == 1' >/dev/null
curl -fsS "$base/orders/B" | check '.status == "held" and .refund_jobs == 0' >/dev/null
post A paid | check '.refund_jobs == 1' >/dev/null
post B paid | check '.status == "confirmed"' >/dev/null
stop
start booking
curl -fsS "$base/orders/A" | check '.status == "refund_pending" and .refund_jobs == 1' >/dev/null
post A refund-settled | check '.status == "refunded"' >/dev/null
post A paid | check '.status == "refunded" and .refund_jobs == 1' >/dev/null
curl -fsS "$base/orders/B" | check '.status == "confirmed"' >/dev/null
[ "$(curl -sS -o /dev/null -w '%{http_code}' "$base/orders/C")" = 404 ]
[ "$(curl -sS -o /dev/null -w '%{http_code}' -X POST "$base/orders/B/events/oops")" = 404 ]
stop
start race
for order in A B; do
    curl -sS -o "$work/body-$order" -w '%{http_code}\n' -X POST "$base/orders/$order/events/hold" >"$work/code-$order" &
    case "$order" in A) first=$! ;; B) second=$! ;; esac
done
wait "$first"
wait "$second"
[ "$(sort "$work/code-A" "$work/code-B" | paste -sd , -)" = "200,409" ]
jq -es 'map(.status) | sort == ["held","new"]' "$work/body-A" "$work/body-B" >/dev/null
echo "Passed: late payment, duplicate delivery, settlement, restart, unknown route, competing holds."
