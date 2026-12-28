#!/usr/bin/env bash
# One supervised hunt. Started by systemd (oci-a1-catcher.service).
#
#   DONE present          -> exit 0, nothing to do
#   guard finds an A1     -> write DONE, notify, exit 0
#   catcher exit 0        -> instance launched: write DONE, notify, exit 0
#   catcher exit 1/2      -> permanent (auth, bad OCID, LimitExceeded, bad settings):
#                            write STOPPED, notify, exit 3 (systemd will NOT restart)
#   killed / crashed      -> non-zero, systemd restarts after RestartSec
#
# The catcher itself retries every RETRY_INTERVAL (300 s) on "Out of host
# capacity", 429, 5xx and network errors, and reuses its opc-retry-token after a
# network error so a lost response cannot create a second instance.
set -u
source "$(dirname "$(readlink -f "$0")")/../lib/common.sh"

mkdir -p "$STATE_DIR" "$LOG_DIR"

if [[ -f "$DONE_FILE" ]]; then
    log "DONE exists ($(head -c 200 "$DONE_FILE" | tr '\n' ' ')) - nothing to do"
    exit "$EXIT_OK"
fi
if [[ -f "$STOPPED_FILE" ]]; then
    log "STOPPED exists: $(head -c 300 "$STOPPED_FILE" | tr '\n' ' ')"
    log "fix the cause, then: ctl.sh reset && ctl.sh start"
    exit "$EXIT_PERMANENT"
fi

# Never two hunters at once (manual run while the service is up, etc.)
exec 9>"$LOCK_FILE"
if ! flock -n 9; then
    log "another run holds $LOCK_FILE - exiting"
    exit "$EXIT_PERMANENT"
fi

stop_for_good() {
    printf '%s\n%s\n' "$(date -u '+%F %T UTC')" "$*" >"$STOPPED_FILE"
    notify "STOPPED, needs attention: $*"
    exit "$EXIT_PERMANENT"
}

mark_done() {
    printf '%s\n%s\n' "$1" "$(date -u '+%F %T UTC')" >"$DONE_FILE"
}

# ── Duplicate guard ──────────────────────────────────────────────────────────
for try in 1 2 3; do
    out="$("$BASE/app/bin/oci-guard.sh")"; rc=$?
    case $rc in
        0)  log "guard: no live A1 instance in the compartment"; break ;;
        10) mark_done "$out"
            notify "A1 instance already exists, not launching: $out"
            exit "$EXIT_OK" ;;
        3)  stop_for_good "guard: OCI refused ListInstances (key/fingerprint/OCID?). See $LOG_FILE" ;;
        *)  log "guard: transient failure ($try/3)"; sleep $((try * 20)) ;;
    esac
done
# If the guard stayed unreachable, still hunt: LaunchInstance is retried
# politely by the catcher, and the guard runs again on every restart.

# ── Hunt ─────────────────────────────────────────────────────────────────────
log "starting $(basename "$CATCHER_BIN") ($("$CATCHER_BIN" --version 2>/dev/null))"
export OCI_ARM_CATCHER_ENV="$ENV_FILE" OCI_CONFIG_FILE="$OCI_CONFIG" OCI_CLI_PROFILE="$OCI_PROFILE"
export OCI_ARM_CATCHER_NO_UPDATE_CHECK=1 NO_COLOR=1

child=0 stopping=0
forward() { stopping=1; [[ $child -gt 0 ]] && kill -TERM "$child" 2>/dev/null; }
trap forward TERM INT HUP

session_log="$(mktemp)"
"$CATCHER_BIN" run > >(tee -a "$LOG_FILE" "$session_log") 2>&1 &
child=$!
wait "$child"; rc=$?
# wait returns >128 when interrupted by a trapped signal; wait again for the real code
while kill -0 "$child" 2>/dev/null; do wait "$child"; rc=$?; done
sleep 1   # let tee flush

if [[ $stopping -eq 1 && $rc -ne 0 ]]; then
    log "stopped by signal (systemctl stop / shutdown); state unchanged"
    rm -f "$session_log"
    exit 143
fi

case $rc in
    0)
        ocid="$(grep -o 'ocid1\.instance\.[A-Za-z0-9._-]*' "$session_log" | tail -n1)"
        mark_done "${ocid:-unknown-ocid (see $LOG_FILE)}"
        notify "SUCCESS: A1 4 OCPU / 24 GB / 150 GB launched in Tokyo: ${ocid:-see log}"
        rm -f "$session_log"
        exit "$EXIT_OK" ;;
    1|2)
        reason="$(grep -v '^\s*$' "$session_log" | tail -n 5 | tr '\n' ' ' | cut -c1-600)"
        rm -f "$session_log"
        stop_for_good "catcher exit $rc: $reason" ;;
    *)
        log "catcher ended with $rc (signal/crash) - systemd will restart it"
        rm -f "$session_log"
        exit "$rc" ;;
esac
