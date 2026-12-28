#!/usr/bin/env bash
# Build this repo's engine/ (hardened fork of deeplabua/oci-arm-catcher) and install it as a
# systemd service. Idempotent. Creates NO instance and touches NO key. Run as root:
#
#   ./deploy.sh                       # persistent dir /home/dylan/oci-a1
#   ./deploy.sh --base /srv/oci-a1    # another persistent dir
#   ./deploy.sh --skip-tests          # don't run cargo test before installing
#
# Layout under BASE:
#   (root 755)   bin/oci-arm-catcher   app/bin/ctl.sh   -> the service user cannot replace them
#   (ocia1 700)  conf/catcher.env  conf/notify.env  conf/ssh.pub
#                conf/oci/config   conf/oci/oci_api_key.pem   (600, you provide the last two)
#   (ocia1 700)  state/DONE | state/STOPPED | state/lock
set -euo pipefail

REPO_DIR="$(cd "$(dirname "$(readlink -f "$0")")" && pwd)"
BASE="/home/dylan/oci-a1"
SVC_USER="ocia1"
RUN_TESTS=1
BUILD_ROOT="/opt/oci-a1-build"
MIN_RUST="1.92"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --base) BASE="$2"; shift 2 ;;
        --user) SVC_USER="$2"; shift 2 ;;
        --skip-tests) RUN_TESTS=0; shift ;;
        -h|--help) sed -n '2,15p' "$0"; exit 0 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
die() { printf '\033[1;31mERROR:\033[0m %s\n' "$*" >&2; exit 1; }

[[ $EUID -eq 0 ]] || die "run as root"
[[ -d /run/systemd/system ]] || die "systemd is not running on this host"
[[ "$BASE" == /* && "$BASE" != "/" ]] || die "--base must be an absolute path"
[[ "$SVC_USER" =~ ^[a-z_][a-z0-9_-]{0,30}$ && "$SVC_USER" != root ]] || die "bad --user"

say "host: $(. /etc/os-release; echo "$PRETTY_NAME"), $(uname -m)"

# ── 1. packages ──────────────────────────────────────────────────────────────
missing=()
for c in curl git tar cc runuser; do command -v "$c" >/dev/null || missing+=("$c"); done
if [[ ${#missing[@]} -gt 0 ]]; then
    say "installing build tools (${missing[*]})"
    if command -v dnf >/dev/null; then dnf -y install curl git tar gcc util-linux
    elif command -v yum >/dev/null; then yum -y install curl git tar gcc util-linux
    elif command -v apt-get >/dev/null; then apt-get update -qq && apt-get install -y -qq curl git tar gcc libc6-dev util-linux
    else die "install manually: ${missing[*]}"; fi
fi

# ── 2. Rust toolchain (private to this build, not on PATH) ───────────────────
export CARGO_HOME="$BUILD_ROOT/cargo" RUSTUP_HOME="$BUILD_ROOT/rustup" CARGO_TARGET_DIR="$BUILD_ROOT/target"
CARGO="$CARGO_HOME/bin/cargo"
rust_ok() { [[ -x "$CARGO" ]] && printf '%s\n%s\n' "$MIN_RUST" "$("$CARGO" --version | awk '{print $2}')" | sort -V -C; }
if ! rust_ok; then
    say "installing Rust (stable, minimal) into $BUILD_ROOT"
    install -d -m 755 "$BUILD_ROOT"
    curl -fsSL --proto '=https' --tlsv1.2 https://sh.rustup.rs -o "$BUILD_ROOT/rustup-init.sh"
    sh "$BUILD_ROOT/rustup-init.sh" -y --profile minimal --default-toolchain stable --no-modify-path >/dev/null
    rust_ok || die "Rust >= $MIN_RUST is required"
fi
"$CARGO" --version

# ── 3. build (and test) the engine from this checkout ────────────────────────
cd "$REPO_DIR/engine"
if [[ $RUN_TESTS -eq 1 ]]; then
    say "cargo test (all crates, includes the security tests)"
    "$CARGO" test --release --locked --workspace -q
fi
say "cargo build --release --locked"
"$CARGO" build --release --locked -q
NEW_BIN="$CARGO_TARGET_DIR/release/oci-arm-catcher"
"$NEW_BIN" --version

# ── 4. user and directories ──────────────────────────────────────────────────
id "$SVC_USER" >/dev/null 2>&1 || {
    say "creating system user $SVC_USER"
    useradd --system --no-create-home --home-dir "$BASE" --shell /usr/sbin/nologin "$SVC_USER"
}
for d in "$BASE" "$BASE/bin" "$BASE/app" "$BASE/app/bin" "$BASE/conf" "$BASE/conf/oci" "$BASE/state"; do
    [[ -L "$d" ]] && die "$d is a symlink - refusing"
done
install -d -m 755 -o root -g root "$BASE" "$BASE/bin" "$BASE/app" "$BASE/app/bin"
chown -h root:root "$BASE"; chmod 755 "$BASE"      # in case an older layout made it the service user's
install -d -m 700 -o "$SVC_USER" -g "$SVC_USER" "$BASE/conf" "$BASE/conf/oci" "$BASE/state"
p="$(dirname "$BASE")"; while [[ "$p" != "/" ]]; do chmod o+x "$p"; p="$(dirname "$p")"; done

install -m 755 -o root -g root "$NEW_BIN" "$BASE/bin/oci-arm-catcher.new"
mv -f "$BASE/bin/oci-arm-catcher.new" "$BASE/bin/oci-arm-catcher"
install -m 755 -o root -g root "$REPO_DIR/app/bin/ctl.sh" "$BASE/app/bin/ctl.sh"
ln -sfn "$BASE/app/bin/ctl.sh" /usr/local/bin/oci-a1
# leftovers of the earlier bash-based layout
rm -rf "$BASE/app/lib" /etc/logrotate.d/oci-a1-catcher
rm -f "$BASE/app/bin/run.sh" "$BASE/app/bin/oci-guard.sh"

# ── 5. config files: written BY the service user, never overwritten ─────────
as_svc() { runuser -u "$SVC_USER" -- "$@"; }
put_new() {  # put_new DEST  (content on stdin) - no-op if DEST exists
    as_svc sh -c 'umask 077; [ -e "$1" ] || [ -L "$1" ] || { cat > "$1.tmp" && mv -f "$1.tmp" "$1"; }' _ "$1"
}
sed "s#@BASE@#$BASE#g" "$REPO_DIR/config/catcher.env.example" | put_new "$BASE/conf/catcher.env"
put_new "$BASE/conf/notify.env" <"$REPO_DIR/config/notify.env.example"
put_new "$BASE/conf/oci/config.example" <<EOF
[DEFAULT]
user=ocid1.user.oc1..REPLACE
fingerprint=aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99
tenancy=ocid1.tenancy.oc1..REPLACE
region=ap-tokyo-1
key_file=$BASE/conf/oci/oci_api_key.pem
EOF
if ! as_svc test -e "$BASE/conf/ssh.pub"; then
    for k in /root/.ssh/id_ed25519.pub /root/.ssh/id_ecdsa.pub /root/.ssh/id_rsa.pub; do
        if [[ -f "$k" && ! -L "$k" ]]; then put_new "$BASE/conf/ssh.pub" <"$k"; say "copied $k -> conf/ssh.pub"; break; fi
    done
    as_svc test -e "$BASE/conf/ssh.pub" || say "no SSH public key in /root/.ssh: create one (ssh-keygen -t ed25519) and copy it to $BASE/conf/ssh.pub"
fi
"$BASE/app/bin/ctl.sh" fix-perms >/dev/null

# ── 6. systemd (installed, NOT enabled) ──────────────────────────────────────
SYSTEMD_VER="$(systemctl --version | awk 'NR==1 {print $2}')"
say "systemd $SYSTEMD_VER: rendering the unit with the directives it supports"
bash "$REPO_DIR/systemd/render.sh" "$SYSTEMD_VER" "$BASE" "$SVC_USER" \
    <"$REPO_DIR/systemd/oci-a1-catcher.service" >/etc/systemd/system/oci-a1-catcher.service.new
mv -f /etc/systemd/system/oci-a1-catcher.service.new /etc/systemd/system/oci-a1-catcher.service
systemctl daemon-reload
systemctl reset-failed oci-a1-catcher 2>/dev/null || true
if command -v systemd-analyze >/dev/null; then
    warn="$(systemd-analyze verify /etc/systemd/system/oci-a1-catcher.service 2>&1 | grep -i 'oci-a1-catcher' || true)"
    [[ -z "$warn" ]] || { echo "$warn"; say "WARNING: systemd-analyze reported the lines above"; }
fi
if systemctl is-active -q oci-a1-catcher; then
    say "service was running: restarting on the new build"
    systemctl restart oci-a1-catcher
fi

cat <<EOF

Installed in $BASE - nothing launched, service not enabled.

  1. Upload your OCI API key to this machine (scp), then:
       oci-a1 install-key /root/oci_api_key.pem && shred -u /root/oci_api_key.pem
  2. Create $BASE/conf/oci/config from config.example (values from the console's
     "Configuration file preview"), then:  oci-a1 fix-perms
  3. oci-a1 discover     -> paste the OCID lines into $BASE/conf/catcher.env
  4. oci-a1 check        (read-only preflight)
  5. oci-a1 start        (retries every RETRY_INTERVAL s; stops by itself on success)
EOF
