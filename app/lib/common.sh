# shellcheck shell=bash
# shellcheck disable=SC2034,SC2088  # vars are used by the scripts that source this; "~/" is matched literally on purpose
# Shared paths, logging, config parsing and notifications.
# Sourced by every script under app/bin. Never prints secrets.

set -o pipefail

# ── Layout ───────────────────────────────────────────────────────────────────
# deploy.sh copies app/ to $BASE/app, so BASE is two levels up from this file.
: "${OCI_A1_BASE:=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)}"
BASE="$OCI_A1_BASE"
CATCHER_BIN="${CATCHER_BIN:-$BASE/bin/oci-arm-catcher}"
CONF_DIR="$BASE/conf"
ENV_FILE="${OCI_ARM_CATCHER_ENV:-$CONF_DIR/catcher.env}"
OCI_CONFIG="${OCI_CONFIG_FILE:-$CONF_DIR/oci/config}"
OCI_PROFILE="${OCI_CLI_PROFILE:-DEFAULT}"
NOTIFY_ENV="$CONF_DIR/notify.env"
STATE_DIR="$BASE/state"
LOG_DIR="$BASE/logs"
DONE_FILE="$STATE_DIR/DONE"          # instance exists -> never launch again
STOPPED_FILE="$STATE_DIR/STOPPED"    # permanent error -> needs a human
LOCK_FILE="$STATE_DIR/run.lock"
LOG_FILE="$LOG_DIR/catcher.log"

# Exit codes of run.sh. systemd: RestartPreventExitStatus=3, Restart=on-failure.
readonly EXIT_OK=0          # launched, or already exists
readonly EXIT_PERMANENT=3   # config/auth/limit problem: do not restart

# ── Logging ──────────────────────────────────────────────────────────────────
log() {
    local line
    line="[$(date -u '+%Y-%m-%d %H:%M:%S') UTC] [$(basename "$0")] $*"
    echo "$line" >&2
    if [[ -d "$LOG_DIR" && -w "$LOG_DIR" ]]; then echo "$line" >>"$LOG_FILE"; fi
}
die() { log "ERROR: $*"; exit 1; }

# ── KEY=value file reader (no eval: values are never executed) ──────────────
# env_get FILE KEY -> prints value with surrounding quotes stripped
env_get() {
    local file="$1" key="$2" line val
    [[ -r "$file" ]] || return 1
    line="$(grep -E "^[[:space:]]*(export[[:space:]]+)?${key}=" "$file" | tail -n1)" || return 1
    val="${line#*=}"
    val="${val%%[[:space:]]#*}"                 # trailing comment
    val="${val#\"}"; val="${val%\"}"; val="${val#\'}"; val="${val%\'}"
    val="${val//\$HOME/$HOME}"; [[ "$val" == "~/"* ]] && val="$HOME/${val#\~/}"
    printf '%s' "$val"
}

# ── ~/.oci/config reader ─────────────────────────────────────────────────────
# oci_conf KEY -> value from [$OCI_PROFILE] section
oci_conf() {
    local key="$1"
    awk -v want="[$OCI_PROFILE]" -v key="$key" '
        /^[[:space:]]*\[/ { gsub(/[[:space:]]/, ""); insec = ($0 == want); next }
        insec {
            line = $0; sub(/^[[:space:]]+/, "", line)
            n = index(line, "=")
            if (n > 0) {
                k = substr(line, 1, n - 1); v = substr(line, n + 1)
                gsub(/[[:space:]]+$/, "", k); gsub(/^[[:space:]]+|[[:space:]]+$/, "", v)
                if (k == key) { print v; exit }
            }
        }' "$OCI_CONFIG"
}

oci_key_file() {
    local k; k="$(oci_conf key_file)"
    [[ "$k" == "~/"* ]] && k="$HOME/${k#\~/}"
    # relative paths are relative to the config file, like the OCI SDKs
    [[ -n "$k" && "$k" != /* ]] && k="$(dirname "$OCI_CONFIG")/$k"
    printf '%s' "$k"
}

# ── Notifications (best effort, never fatal) ─────────────────────────────────
# conf/notify.env (chmod 600) may set:
#   TELEGRAM_BOT_TOKEN, TELEGRAM_CHAT_ID   -> Telegram message
#   WEBHOOK_URL                            -> POST {"text": "...", "content": "..."} (Slack / Discord)
#   NOTIFY_CMD                             -> any command; message on stdin
notify() {
    local msg host
    host="$(hostname -s 2>/dev/null)"; msg="[oci-a1 $host] $*"
    log "notify: $*"
    [[ -r "$NOTIFY_ENV" ]] || return 0
    local tg_token tg_chat hook cmd json
    tg_token="$(env_get "$NOTIFY_ENV" TELEGRAM_BOT_TOKEN || true)"
    tg_chat="$(env_get "$NOTIFY_ENV" TELEGRAM_CHAT_ID || true)"
    hook="$(env_get "$NOTIFY_ENV" WEBHOOK_URL || true)"
    cmd="$(env_get "$NOTIFY_ENV" NOTIFY_CMD || true)"
    if [[ -n "$tg_token" && -n "$tg_chat" ]]; then
        # token goes in a curl config on stdin so it never shows up in `ps`
        printf 'url = "https://api.telegram.org/bot%s/sendMessage"\n' "$tg_token" |
            curl -sS -m 20 -o /dev/null -K - --data-urlencode "chat_id=$tg_chat" \
                --data-urlencode "text=$msg" || log "telegram notify failed"
    fi
    if [[ -n "$hook" ]]; then
        # "text" for Slack/Mattermost, "content" for Discord; other services: use NOTIFY_CMD
        json="$(jq -cn --arg t "$msg" '{text: $t, content: $t}')"
        printf 'url = "%s"\n' "$hook" |
            curl -sS -m 20 -o /dev/null -K - -H 'content-type: application/json' -d "$json" \
            || log "webhook notify failed"
    fi
    if [[ -n "$cmd" ]]; then printf '%s\n' "$msg" | timeout 30 sh -c "$cmd" || log "NOTIFY_CMD failed"; fi
    return 0
}
