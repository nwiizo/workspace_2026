#!/bin/sh
# Reopen every Herdr workspace as a Rex session with herdr-rex: on this Mac,
# and on each enabled Herdr machine whose SSH target is also a Rex host.
#
# Usage: scripts/sync-to-rex.sh [--dry-run] [--replace]
#   --dry-run  check each plan and print what would change, without changing anything
#   --replace  close the Rex session named like the workspace and create it again
#              (its programs end); by default such a workspace is skipped
#
# Each destination runs in parallel. Requires herdr, herdr-rex, jq, and Rex
# (REX_BIN, rex on PATH, or Rex.app). Exits 1 if any workspace failed.
set -u

dry_run='' replace=''
for arg do
    case $arg in
        --dry-run) dry_run=1 ;;
        --replace) replace=1 ;;
        -h | --help) sed -n 's/^# \{0,1\}//; 2,11p' "$0"; exit 0 ;;
        *) echo "unknown option: $arg (see --help)" >&2; exit 2 ;;
    esac
done

rex=${REX_BIN:-$(command -v rex || echo '/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex')}
for tool in herdr herdr-rex jq "$rex"; do
    command -v "$tool" >/dev/null || { echo "missing $tool" >&2; exit 1; }
done
tab=$(printf '\t')

# Each destination runs in its own background subshell with its own
# machine and host; both are empty for this Mac.
machine='' host=''
herdr_rex() {
    if [ -n "$machine" ]; then
        herdr-rex --machine "$machine" --rex-server "$host" "$@"
    else
        herdr-rex "$@"
    fi
}
rex_at() {
    if [ -n "$host" ]; then "$rex" -S "$host" "$@"; else "$rex" "$@"; fi
}

# sync LABEL: copy the workspaces of the selected Herdr server into its Rex.
sync() {
    where=$1
    if ! sessions=$(rex_at ls --json) || ! workspaces=$(herdr_rex list herdr); then
        echo "$where: cannot list Herdr workspaces or Rex sessions" >&2
        return 1
    fi
    status=0
    while IFS=$tab read -r id name; do
        [ -n "$id" ] || continue
        existing=$(printf '%s' "$sessions" |
            jq -r --arg n "$name" '.sessions[] | select(.label == $n) | .session_id')
        if [ -n "$existing" ] && [ -z "$replace" ]; then
            echo "$where: skipped $name (Rex session exists)"
        elif [ -n "$dry_run" ]; then
            if herdr_rex to-rex "$id" --dry-run >/dev/null; then
                echo "$where: would ${existing:+re}create $name"
            else
                echo "$where: failed $name" >&2
                status=1
            fi
        elif close "$existing" && created=$(herdr_rex to-rex "$id"); then
            echo "$where: ${existing:+re}created $name $created"
        else
            echo "$where: failed $name" >&2
            status=1
        fi
    done <<WORKSPACES
$workspaces
WORKSPACES
    return $status
}

# close IDS: end the newline-separated Rex sessions.
close() {
    while read -r session; do
        [ -z "$session" ] || rex_at kill "$session" >/dev/null || return 1
    done <<SESSIONS
$1
SESSIONS
}

# Herdr machine ID, Rex host label, and display label for each shared SSH target.
remotes=$(jq -nr \
    --argjson machines "$(herdr machine list --json)" \
    --argjson hosts "$("$rex" hosts list --json)" \
    '$machines[] | select(.enabled) | . as $m
     | first($hosts.hosts[].host | select(.endpoints | index($m.target)) | .label) as $host
     | [$m.id, $host, $m.label] | @tsv') || exit 1

sync local &
pids=$!
while IFS=$tab read -r machine host label; do
    [ -n "$machine" ] || continue
    sync "$label" &
    pids="$pids $!"
done <<REMOTES
$remotes
REMOTES

result=0
for pid in $pids; do
    wait "$pid" || result=1
done
exit $result
