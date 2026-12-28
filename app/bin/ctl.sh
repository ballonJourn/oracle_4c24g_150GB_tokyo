#!/usr/bin/env bash
# Operator commands. Run as root.
#   ctl.sh check       read-only preflight: permissions, settings, OCI auth, duplicate guard
#   ctl.sh discover    read-only: print OCIDs for conf/catcher.env (Tokyo, Ubuntu aarch64)
#   ctl.sh start       enable + start the service (begins launching!)
#   ctl.sh stop        stop + disable the service
#   ctl.sh status      service state, DONE/STOPPED, last log lines
#   ctl.sh logs        follow the log
#   ctl.sh reset       remove DONE / STOPPED markers (after fixing a problem)
#   ctl.sh fix-perms   owner + chmod 700/600 on everything under the base dir
set -u
source "$(dirname "$(readlink -f "$0")")/../lib/common.sh"

UNIT="oci-a1-catcher.service"
SVC_USER="$(stat -c %U "$BASE" 2>/dev/null || echo root)"

# Target shape for this repo. check refuses anything else.
WANT_REGION="ap-tokyo-1"; WANT_OCPUS=4; WANT_MEM=24; WANT_BOOT=150; WANT_INTERVAL=300

as_svc() { if [[ "$(id -un)" == "$SVC_USER" ]]; then "$@"; else runuser -u "$SVC_USER" -- "$@"; fi; }
ok()   { printf '  \033[32mOK\033[0m    %s\n' "$*"; }
bad()  { printf '  \033[31mFAIL\033[0m  %s\n' "$*"; FAILS=$((FAILS + 1)); }
warn() { printf '  \033[33mWARN\033[0m  %s\n' "$*"; }

perm_is() { [[ "$(stat -c %a "$1" 2>/dev/null)" == "$2" ]]; }

fix_perms() {
    chown -R "$SVC_USER:$SVC_USER" "$BASE"
    chmod 700 "$BASE" "$CONF_DIR" "$CONF_DIR/oci" "$STATE_DIR" "$LOG_DIR" 2>/dev/null
    find "$CONF_DIR" -type f -exec chmod 600 {} +
    chmod 755 "$BASE/bin" "$BASE/app" "$BASE/app/bin" "$BASE/app/lib"
    chmod 755 "$CATCHER_BIN" "$BASE"/app/bin/*.sh; chmod 644 "$BASE"/app/lib/*.sh
    echo "permissions fixed (owner $SVC_USER, conf 600, dirs 700)"
}

check() {
    FAILS=0
    echo "== files and permissions (chmod 600)"
    local key; key="$(oci_key_file 2>/dev/null)"
    for f in "$ENV_FILE" "$OCI_CONFIG" "$key"; do
        if [[ ! -f "$f" ]]; then bad "missing: ${f:-<key_file not set in OCI config>}"
        elif perm_is "$f" 600; then ok "$f is 600"
        else bad "$f is $(stat -c %a "$f"), must be 600 (run: ctl.sh fix-perms)"; fi
    done
    [[ -f "$NOTIFY_ENV" ]] && { perm_is "$NOTIFY_ENV" 600 && ok "notify.env is 600" || bad "notify.env must be 600"; }
    perm_is "$CONF_DIR" 700 && ok "conf dir is 700" || bad "$CONF_DIR must be 700"
    if [[ -f "$key" ]]; then
        if grep -q 'ENCRYPTED' "$key"; then bad "API key is passphrase-protected; the catcher needs an unencrypted copy"
        elif openssl pkey -in "$key" -noout 2>/dev/null; then ok "API key parses"
        else bad "API key does not parse as a PEM private key"; fi
        # the key must never sit inside a git checkout
        if git -C "$(dirname "$key")" rev-parse --show-toplevel >/dev/null 2>&1; then
            bad "API key is inside a git repository: $(git -C "$(dirname "$key")" rev-parse --show-toplevel)"
        fi
    fi

    echo "== OCI config [$OCI_PROFILE]"
    local region; region="$(oci_conf region 2>/dev/null)"
    [[ "$region" == "$WANT_REGION" ]] && ok "region=$region" || bad "region=${region:-<unset>}, expected $WANT_REGION"
    for k in user tenancy fingerprint key_file; do
        [[ -n "$(oci_conf "$k" 2>/dev/null)" ]] && ok "$k set" || bad "$k missing"
    done

    echo "== catcher settings ($ENV_FILE)"
    local v
    for pair in "OCPUS:$WANT_OCPUS" "MEMORY_GB:$WANT_MEM" "BOOT_VOLUME_GB:$WANT_BOOT" "RETRY_INTERVAL:$WANT_INTERVAL"; do
        v="$(env_get "$ENV_FILE" "${pair%%:*}" 2>/dev/null)"
        [[ "$v" == "${pair#*:}" ]] && ok "${pair%%:*}=$v" || bad "${pair%%:*}=${v:-<unset>}, expected ${pair#*:}"
    done
    for k in COMPARTMENT_ID SUBNET_ID IMAGE_ID SSH_KEY_FILE; do
        v="$(env_get "$ENV_FILE" "$k" 2>/dev/null)"
        if [[ -z "$v" || "$v" == *REPLACE* || "$v" == *xxxx* ]]; then bad "$k not filled in"; else ok "$k set"; fi
    done
    v="$(env_get "$ENV_FILE" AVAILABILITY_DOMAIN 2>/dev/null)$(env_get "$ENV_FILE" AVAILABILITY_DOMAINS 2>/dev/null)"
    [[ "$v" == *AP-TOKYO-1-AD-* ]] && ok "availability domain is Tokyo" || bad "AVAILABILITY_DOMAIN(S) not a Tokyo AD: ${v:-<unset>}"
    for k in SUBNET_ID IMAGE_ID; do
        v="$(env_get "$ENV_FILE" "$k" 2>/dev/null)"
        [[ "$v" == *".$WANT_REGION."* ]] && ok "$k is in $WANT_REGION" || bad "$k is not an $WANT_REGION OCID"
    done
    v="$(env_get "$ENV_FILE" SSH_KEY_FILE 2>/dev/null)"
    if [[ -n "$v" ]]; then
        if [[ ! -r "$v" ]]; then bad "SSH_KEY_FILE not readable: $v"
        elif grep -q 'PRIVATE KEY' "$v"; then bad "SSH_KEY_FILE is a PRIVATE key; point it at the .pub file"
        else ok "SSH public key readable"; fi
    fi

    echo "== OCI API (read-only)"
    if [[ $FAILS -gt 0 ]]; then
        warn "skipped: fix the $FAILS problem(s) above first"
    else
        if as_svc env OCI_CONFIG_FILE="$OCI_CONFIG" OCI_CLI_PROFILE="$OCI_PROFILE" \
            OCI_ARM_CATCHER_ENV="$ENV_FILE" OCI_ARM_CATCHER_NO_UPDATE_CHECK=1 NO_COLOR=1 \
            "$CATCHER_BIN" check; then ok "catcher check passed"; else bad "catcher check failed"; fi
        local out rc
        out="$(as_svc env OCI_A1_BASE="$BASE" "$BASE/app/bin/oci-guard.sh")"; rc=$?
        case $rc in
            0)  ok "no live A1 instance yet (a launch would be the first)" ;;
            10) warn "an A1 instance already exists: $out -> the service will NOT launch another" ;;
            *)  bad "duplicate guard failed (exit $rc)" ;;
        esac
    fi

    echo "== state"
    [[ -f "$DONE_FILE" ]] && warn "DONE present: $(head -n1 "$DONE_FILE")"
    [[ -f "$STOPPED_FILE" ]] && warn "STOPPED present: $(tail -n1 "$STOPPED_FILE" | cut -c1-200)"
    [[ -f "$DONE_FILE" || -f "$STOPPED_FILE" ]] || ok "clean (no DONE / STOPPED)"

    echo
    if [[ $FAILS -eq 0 ]]; then echo "preflight passed. Nothing was created. Start with: ctl.sh start"
    else echo "preflight: $FAILS problem(s)"; return 1; fi
}

discover() {
    as_svc env OCI_CONFIG_FILE="$OCI_CONFIG" OCI_CLI_PROFILE="$OCI_PROFILE" \
        OCI_ARM_CATCHER_NO_UPDATE_CHECK=1 NO_COLOR=1 \
        "$CATCHER_BIN" discover --os "Canonical Ubuntu"
    echo "# ^ read-only output. Copy the OCID lines into $ENV_FILE (keep OCPUS/MEMORY_GB/BOOT_VOLUME_GB/RETRY_INTERVAL as they are)." >&2
}

status() {
    systemctl --no-pager status "$UNIT" 2>/dev/null | head -n 12
    echo "---"
    [[ -f "$DONE_FILE" ]] && echo "DONE:    $(tr '\n' ' ' <"$DONE_FILE")"
    [[ -f "$STOPPED_FILE" ]] && echo "STOPPED: $(tr '\n' ' ' <"$STOPPED_FILE" | cut -c1-400)"
    [[ -f "$DONE_FILE" || -f "$STOPPED_FILE" ]] || echo "hunting (or not started)"
    echo "attempts logged: $(grep -c -i 'capacity' "$LOG_FILE" 2>/dev/null || echo 0) capacity answers"
    echo "--- last log lines"; tail -n 15 "$LOG_FILE" 2>/dev/null
}

[[ $EUID -eq 0 ]] || die "run as root"
case "${1:-}" in
    check)     check ;;
    discover)  discover ;;
    start)     check && systemctl enable --now "$UNIT" && echo "started; follow with: ctl.sh logs" ;;
    stop)      systemctl disable --now "$UNIT" ;;
    status)    status ;;
    logs)      tail -n 50 -F "$LOG_FILE" ;;
    reset)     rm -f "$DONE_FILE" "$STOPPED_FILE"; echo "markers removed" ;;
    fix-perms) fix_perms ;;
    *)         sed -n '2,11p' "$0"; exit 2 ;;
esac
