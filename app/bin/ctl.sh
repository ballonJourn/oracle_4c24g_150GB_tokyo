#!/usr/bin/env bash
# Operator commands for the Tokyo A1 catcher. Run as root; installed as /usr/local/bin/oci-a1.
#
#   oci-a1 install-key FILE   copy your OCI API private key in (owner ocia1, chmod 600)
#   oci-a1 fix-perms          owners + 700/600 under conf/ and state/
#   oci-a1 discover           read-only: OCIDs for conf/catcher.env
#   oci-a1 check              read-only: config, key, settings, region, duplicate guard
#   oci-a1 notify-test        send a test notification from inside the service's sandbox
#   oci-a1 start              check, then enable + start the service (begins launching!)
#   oci-a1 stop               stop + disable the service
#   oci-a1 status             service state and DONE / STOPPED
#   oci-a1 logs               follow the journal
#   oci-a1 reset              remove DONE / STOPPED (after fixing what stopped it)
#
# Security model: this script runs as root but never reads, writes or chmods anything inside
# the service user's directories (conf/, state/) as root. Those directories belong to the
# service user, who could plant symlinks; root acting there could be tricked into touching
# /etc/shadow & co. Everything in them is done as the service user, and the only root
# operation is `chown -h` (which never follows symlinks).
set -euo pipefail

BASE="$(cd "$(dirname "$(readlink -f "$0")")/../.." && pwd)"
UNIT="oci-a1-catcher.service"
BIN="$BASE/bin/oci-arm-catcher"
SVC_USER="$(stat -c %U "$BASE/conf")"
CONF="$BASE/conf"
STATE="$BASE/state"

die() { echo "error: $*" >&2; exit 1; }
[[ $EUID -eq 0 ]] || die "run as root"
[[ "$SVC_USER" != root ]] || die "$CONF must belong to the service user, not root (run deploy.sh)"
for d in "$CONF" "$CONF/oci" "$STATE"; do
    [[ -d "$d" && ! -L "$d" ]] || die "$d is missing or is a symlink - refusing (re-run deploy.sh)"
done

as_svc() { runuser -u "$SVC_USER" -- "$@"; }
SYSTEMD_VER="$(systemctl --version | awk 'NR==1 {print $2}')"
# The service's own lines (SyslogIdentifier) OR systemd's lines about the unit: on old systemd
# a process that exits instantly is not attributed to its unit, so -u alone can miss its output.
journal() { journalctl --no-pager SYSLOG_IDENTIFIER=oci-arm-catcher + UNIT="$UNIT" + _SYSTEMD_UNIT="$UNIT" "$@"; }
catcher() {
    as_svc env -i PATH=/usr/bin:/bin HOME="$BASE" NO_COLOR=1 "$BIN" "$@" \
        --oci-config "$CONF/oci/config"
}

case "${1:-}" in
    install-key)
        src="${2:?usage: oci-a1 install-key /path/to/oci_api_key.pem}"
        [[ -f "$src" ]] || die "$src not found"
        grep -q 'PRIVATE KEY-----' "$src" || die "$src is not a PEM private key"
        # root reads the source; the service user writes the destination (rename never follows
        # a planted symlink).
        as_svc sh -c 'umask 077; cat > "$1.tmp" && mv -f "$1.tmp" "$1"' _ "$CONF/oci/oci_api_key.pem" <"$src"
        echo "installed $CONF/oci/oci_api_key.pem (owner $SVC_USER, 600)."
        echo "You can now delete the copy you uploaded: shred -u '$src'"
        ;;
    fix-perms)
        chown -R -h "$SVC_USER:$SVC_USER" "$CONF" "$STATE"
        chown -h root:root "$BASE" "$BASE/bin" "$BIN"
        chmod 755 "$BASE" "$BASE/bin" "$BIN"
        as_svc find "$CONF" "$STATE" -type d -exec chmod 700 {} +
        as_svc find "$CONF" "$STATE" -type f -exec chmod 600 {} +
        echo "permissions fixed: conf/ and state/ owned by $SVC_USER (dirs 700, files 600); bin/ root 755"
        ;;
    discover)
        catcher discover --os "Canonical Ubuntu"
        echo "# ^ read-only. Copy the OCID lines into $CONF/catcher.env (keep the fixed values)." >&2
        ;;
    check)
        catcher check --env-file "$CONF/catcher.env" --state-dir "$STATE" --notify-file "$CONF/notify.env"
        echo "preflight passed - nothing was created."
        ;;
    notify-test)
        # Same user and the same sandbox properties as the real service, so a passing test
        # proves the alert will also get out when the instance is caught. systemd-run --pipe
        # and --collect need systemd >= 236; older hosts (CentOS 7) test as the service user.
        if (( SYSTEMD_VER >= 236 )); then
            unit_file="/etc/systemd/system/$UNIT"
            mapfile -t props < <(sed -n '/^\[Service\]/,/^\[Install\]/p' "$unit_file" |
                grep -E '^[A-Z][A-Za-z]+=' |
                grep -vE '^(Type|ExecStart|Restart|RestartSec|RestartPreventExitStatus|TimeoutStopSec|SyslogIdentifier|StartLimitInterval)=')
            args=(); for p in "${props[@]}"; do args+=(-p "$p"); done
            systemd-run --quiet --wait --pipe --collect "${args[@]}" \
                "$BIN" notify-test --notify-file "$CONF/notify.env"
        else
            as_svc env -i PATH=/usr/bin:/bin HOME="$BASE" NO_COLOR=1 \
                "$BIN" notify-test --notify-file "$CONF/notify.env"
        fi
        ;;
    start)
        "$0" check
        systemctl enable --now "$UNIT"
        echo "started; follow with: oci-a1 logs"
        ;;
    stop)
        systemctl disable --now "$UNIT"
        ;;
    status)
        systemctl --no-pager status "$UNIT" | head -n 12 || true
        echo "---"
        for m in DONE STOPPED; do
            if as_svc test -f "$STATE/$m"; then
                echo "$m: $(as_svc head -c 600 "$STATE/$m" | tr -d '\000-\010\013-\037\177' | tr '\n' ' ')"
            fi
        done
        echo "--- last attempts"
        journal -n 15 2>/dev/null || true
        ;;
    logs)
        journal -f -n 50
        ;;
    reset)
        as_svc rm -f "$STATE/DONE" "$STATE/STOPPED"
        echo "markers removed"
        ;;
    *)
        sed -n '2,14p' "$0"
        exit 2
        ;;
esac
