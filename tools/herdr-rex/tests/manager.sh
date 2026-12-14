#!/bin/sh
# Deterministic CLI contract fixture. All invocations stay inside the test directory.
set -eu
uuid=11111111-1111-4111-8111-111111111111
cwd=${FIXTURE_CWD:-/tmp}
# Record and drop a remote target so the command contract below stays the same.
# FIXTURE_REMOTE requires every call to carry a target.
case "$1" in
    --machine | -S)
        printf '%s %s %s\n' "$(basename "$0")" "$1" "$2" >> "$HOME/targets"
        shift 2 ;;
    *) [ -z "${FIXTURE_REMOTE:-}" ] || exit 2 ;;
esac
case "$(basename "$0"):$1:$2" in
    osascript:*)
        for session_id do :; done
        printf '%s\n' "$session_id" >> "$HOME/opened" ;;
    herdr:api:snapshot)
        # FIXTURE_UNREPORTED leaves only Codex's terminal title to identify the conversation.
        session=$(printf ',"agent_session":{"agent":"codex","kind":"id","value":"%s"}' "$uuid")
        [ -z "${FIXTURE_UNREPORTED:-}" ] || session=
        pane=$(printf '{"tab_id":"t1","pane_id":"p1","agent":"codex","cwd":"%s","terminal_title_stripped":"Write | project"%s}' "$cwd" "$session")
        # FIXTURE_LAYOUT adds two shell panes split beside the first.
        if [ -n "${FIXTURE_LAYOUT:-}" ]; then
            for id in p2 p3; do
                pane=$(printf '%s,{"tab_id":"t1","pane_id":"%s","agent":null,"cwd":"%s"}' "$pane" "$id" "$cwd")
            done
        fi
        printf '{"result":{"snapshot":{"workspaces":[{"workspace_id":"w1","label":"project"}],"tabs":[{"workspace_id":"w1","tab_id":"t1","label":"code"}],"panes":[%s]}}}\n' "$pane" ;;
    herdr:pane:layout)
        # p1 | p2 over p3, with p1 keeping 60 percent of the width.
        [ "$3" = --pane ] && [ "$4" = p1 ] || exit 2
        printf '{"result":{"layout":{"area":{"x":0,"y":0,"width":100,"height":24},"panes":[{"pane_id":"p1","rect":{"x":0,"y":0,"width":60,"height":24}},{"pane_id":"p2","rect":{"x":60,"y":0,"width":40,"height":12}},{"pane_id":"p3","rect":{"x":60,"y":12,"width":40,"height":12}}],"splits":[{"direction":"right","ratio":0.6,"rect":{"x":0,"y":0,"width":100,"height":24}},{"direction":"down","ratio":0.5,"rect":{"x":60,"y":0,"width":40,"height":24}}]}}}\n' ;;
    rex:ls:--json)
        # FIXTURE_EXISTING keeps a session named like the source until it is killed.
        if [ -n "${FIXTURE_EXISTING:-}" ] && [ ! -e "$HOME/killed" ]; then
            printf '{"sessions":[{"session_id":"s1","label":"project"}]}\n'
        elif [ -f "$HOME/created" ]; then
            printf '{"sessions":[{"session_id":"s2","label":"renamed by user"}]}\n'
        else
            printf '{"sessions":[]}\n'
        fi ;;
    rex:new:project)
        [ "$3" = --window ] && [ "$4" = code ] && [ "$7" = "$cwd" ] &&
        [ "$9" = -- ] && [ "${10}" = codex ] || exit 2
        # FIXTURE_NEW_CONVERSATION expects Codex without a conversation to resume.
        if [ -n "${FIXTURE_NEW_CONVERSATION:-}" ]; then
            [ "$#" -eq 10 ] || exit 2
        else
            [ "$#" -eq 12 ] && [ "${11}" = resume ] && [ "${12}" = "$uuid" ] || exit 2
        fi
        if [ "${FIXTURE_TUI:-0}" = 1 ]; then printf 'new\n' >> "$HOME/created"; fi
        printf 'new\n' >> "$HOME/new-calls"
        printf '{"session_id":"s2","initial_windows":[{"block_ids":["b2"]}]}\n' ;;
    rex:split:-s)
        printf '%s\n' "$*" >> "$HOME/splits"
        printf '{"block_ids":["b%s"]}\n' "$(($(wc -l < "$HOME/splits") + 2))" ;;
    rex:session:inspect)
        if [ "$3" = picker ]; then
            : > "$HOME/picker"
        fi
        printf '{"label":"project","windows":[{"label":"code","layers":[{"blocks":[{"block_id":"b1","creator_name":"com.superlogical.terminal"}]}]}]}\n' ;;
    rex:block:call)
        case "$5" in
            program_resume_records)
                if [ -e "$HOME/picker" ]; then
                    printf '{"records":[]}\n'
                    exit 0
                fi
                printf '{"records":[{"chosen":true,"trusted":%s,"program":"claude","command":["claude","--resume","%s"],"env":["CLAUDE_CONFIG_DIR=/tmp/profile","IGNORED=unused"]}]}\n' "${FIXTURE_TRUSTED:-true}" "$uuid" ;;
            process) printf '{"foreground":{"name":"claude","cwd":"/tmp"}}\n' ;;
            program_status) printf '{"records":[]}\n' ;;
            *) exit 2 ;;
        esac ;;
    herdr:workspace:list)
        # FIXTURE_SYNC lists the source workspace for scripts/sync-to-rex.sh.
        if [ -n "${FIXTURE_SYNC:-}" ]; then
            printf '{"result":{"workspaces":[{"workspace_id":"w1","label":"project"}]}}\n'
        else
            printf '{"result":{"workspaces":[]}}\n'
        fi ;;
    herdr:machine:list)
        # FIXTURE_MACHINE adds an enabled machine that is a Rex host and a disabled one.
        if [ -n "${FIXTURE_MACHINE:-}" ]; then
            printf '[{"id":"m1","label":"remote","target":"ssh://u@h:22","enabled":true},{"id":"m2","label":"off","target":"ssh://u@h:22","enabled":false}]\n'
        else
            printf '[]\n'
        fi ;;
    rex:hosts:list) printf '{"hosts":[{"host":{"label":"studio","endpoints":["ssh://u@h:22"]}}]}\n' ;;
    rex:kill:*) printf '%s\n' "$2" >> "$HOME/killed" ;;
    herdr:workspace:create)
        [ -e "$HOME/picker" ] || [ "$9" = CLAUDE_CONFIG_DIR=/tmp/profile ] || exit 2
        printf '{"result":{"workspace":{"workspace_id":"w2"},"tab":{"tab_id":"t2"},"root_pane":{"pane_id":"w2:p1"}}}\n' ;;
    herdr:tab:rename) printf '{"result":{}}\n' ;;
    herdr:agent:start)
        [ "$5" = claude ] && [ "$7" = w2:p1 ] || exit 2
        # Without a known conversation the agent starts a new one.
        if [ "$#" -eq 7 ]; then
            [ -e "$HOME/picker" ] || exit 2
        else
            [ "$8" = -- ] && [ "$9" = --resume ] && [ "${10}" = "$uuid" ] || exit 2
        fi
        printf '{"result":{}}\n' ;;
    *) exit 2 ;;
esac
