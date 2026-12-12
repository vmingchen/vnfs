#!/usr/bin/env bash
# Keep one loopback daemon available across CI steps. The runner owns the export.
set -euo pipefail

if [[ $# -lt 3 || ! $1 =~ ^(start|restart|stop|logs)$ ]]; then
    echo "usage: $0 {start|restart|stop|logs} STATE_DIR EXPORT_DIR [FAULT_OPTION RULE ...]" >&2
    exit 2
fi
action=$1
state_dir=$2
export_dir=$3
shift 3
if (($#)) && [[ $action != start && $action != restart ]]; then
    echo "Fault options require start or restart" >&2
    exit 2
fi
fault_args=()
while (($#)); do
    case "$1" in
        --fail-on|--delay-on|--drop-reply-on|--drop-uncached-reply-on)
            if [[ $# -lt 2 || -z $2 || $2 == -* ]]; then
                echo "$1 requires a fault rule" >&2
                exit 2
            fi
            fault_args+=("$1" "$2")
            shift 2 ;;
        *)
            echo "Unknown fault option: $1" >&2
            exit 2 ;;
    esac
done
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"
binary="${CARGO_TARGET_DIR:-$root/target}/debug/vnfs-test-server"
pid_file="$state_dir/server.pid"
log="$state_dir/server.log"

process_start() {
    local stat
    [[ $1 =~ ^[1-9][0-9]*$ ]] || return 1
    IFS= read -r stat 2>/dev/null <"/proc/$1/stat" || return 1
    # The kernel command name can contain spaces and parentheses.
    awk '$1 != "Z" && $1 != "X" { print $20; found = 1 } END { exit !found }' <<<"${stat##*) }"
}

owns_process() {
    local started
    started=$(process_start "$1") && [[ $started == "$2" ]]
}

stop_server() {
    local pid started
    [[ -f $pid_file ]] || return 0
    read -r pid started <"$pid_file"
    if owns_process "$pid" "$started"; then
        if ! kill -TERM "$pid" && owns_process "$pid" "$started"; then
            return 1
        fi
        for _ in {1..100}; do
            owns_process "$pid" "$started" || break
            sleep 0.1
        done
        if owns_process "$pid" "$started"; then
            echo "Timed out waiting for vnfs-test-server to stop (PID $pid)" >&2
            return 1
        fi
    fi
    rm -f -- "$pid_file"
}

start_server() {
    local pid started
    if [[ -f $pid_file ]]; then
        read -r pid started <"$pid_file"
        if owns_process "$pid" "$started"; then
            echo "vnfs-test-server is already running (PID $pid)" >&2
            return 1
        fi
    fi
    if ! timeout 2 rpcinfo -p 127.0.0.1 >/dev/null; then
        echo "vnfs-test-server requires rpcbind on loopback" >&2
        return 1
    fi
    if [[ ! -d $export_dir/git || ! -x $binary ]]; then
        echo "Prepare $export_dir/git and build $binary before starting the fixture" >&2
        return 1
    fi
    mkdir -p -m 0700 -- "$state_dir"
    local offset
    offset=1
    if [[ -f $log ]]; then
        offset=$(( $(wc -l <"$log") + 1 ))
    fi
    nohup "$binary" --rw --rpcbind "${fault_args[@]}" "$export_dir" 127.0.0.1:2049 >>"$log" 2>&1 </dev/null &
    pid=$!
    if ! started=$(process_start "$pid"); then
        wait "$pid" || true
        cat "$log" >&2
        return 1
    fi
    printf '%s %s\n' "$pid" "$started" >"$pid_file"
    for _ in {1..100}; do
        owns_process "$pid" "$started" || break
        if tail -n +"$offset" "$log" | grep '^LISTEN ' >/dev/null &&
            timeout 1 rpcinfo -T tcp 127.0.0.1 100003 4 >/dev/null 2>&1; then
            return 0
        fi
        sleep 0.1
    done
    cat "$log" >&2
    stop_server
    return 1
}

case $action in
    start) start_server ;;
    restart) stop_server && start_server ;;
    stop) stop_server ;;
    logs) if [[ -f $log ]]; then cat "$log"; fi ;;
esac
