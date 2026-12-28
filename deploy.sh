#!/usr/bin/env bash
# Install / upgrade the Tokyo A1 catcher on this host. Idempotent; creates NO
# instance and touches NO key. Run as root from the repo checkout:
#
#   ./deploy.sh                      # base dir /home/dylan/oci-a1
#   ./deploy.sh --base /srv/oci-a1   # other persistent dir
#   ./deploy.sh --from-source        # skip the release download, build pinned tag with cargo
#   ./deploy.sh --binary /path/bin   # use a binary you already have
#
# Layout created under BASE (persistent, owned by service user, conf 600):
#   bin/oci-arm-catcher   pinned upstream binary
#   app/{bin,lib}         scripts from this repo
#   conf/catcher.env      settings (OCPUS=4 MEMORY_GB=24 BOOT_VOLUME_GB=150 RETRY_INTERVAL=300)
#   conf/oci/config       OCI API config   <- you put it here
#   conf/oci/oci_api_key.pem               <- you put it here (chmod 600)
#   conf/ssh.pub          public key for the instance
#   conf/notify.env       optional notifications
#   state/  logs/
set -euo pipefail

REPO_DIR="$(cd "$(dirname "$(readlink -f "$0")")" && pwd)"
# shellcheck source=UPSTREAM.lock
source "$REPO_DIR/UPSTREAM.lock"

BASE="/home/dylan/oci-a1"
SVC_USER="ocia1"
MODE="auto"
GIVEN_BIN=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --base) BASE="$2"; shift 2 ;;
        --user) SVC_USER="$2"; shift 2 ;;
        --from-source) MODE="source"; shift ;;
        --binary) MODE="given"; GIVEN_BIN="$2"; shift 2 ;;
        -h|--help) sed -n '2,22p' "$0"; exit 0 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
die() { printf '\033[1;31mERROR:\033[0m %s\n' "$*" >&2; exit 1; }

[[ $EUID -eq 0 ]] || die "run as root"
[[ -d /run/systemd/system ]] || die "systemd is not running on this host (PID 1: $(ps -p1 -o comm=))"
[[ "$BASE" == /* ]] || die "--base must be an absolute path"

# ── 1. packages ──────────────────────────────────────────────────────────────
say "system: $(. /etc/os-release; echo "$PRETTY_NAME") $(uname -m), glibc $(ldd --version 2>/dev/null | head -n1 | grep -oE '[0-9]+\.[0-9]+$' || echo '?')"
need=(curl jq openssl tar xz flock git)
missing=(); for c in "${need[@]}"; do command -v "$c" >/dev/null || missing+=("$c"); done
if [[ ${#missing[@]} -gt 0 ]]; then
    say "installing: ${missing[*]}"
    pkgs=("${missing[@]/flock/util-linux}"); pkgs=("${pkgs[@]/xz/xz-utils}")
    if command -v dnf >/dev/null; then dnf -y install "${pkgs[@]/xz-utils/xz}"
    elif command -v yum >/dev/null; then yum -y install epel-release || true; yum -y install "${pkgs[@]/xz-utils/xz}"
    elif command -v apt-get >/dev/null; then apt-get update -qq && apt-get install -y -qq "${pkgs[@]}"
    else die "install manually: ${missing[*]}"; fi
fi

# ── 2. user and directories ──────────────────────────────────────────────────
if ! id "$SVC_USER" >/dev/null 2>&1; then
    say "creating system user $SVC_USER"
    useradd --system --no-create-home --home-dir "$BASE" --shell /usr/sbin/nologin "$SVC_USER"
fi
install -d -m 700 -o "$SVC_USER" -g "$SVC_USER" "$BASE" "$BASE/conf" "$BASE/conf/oci" "$BASE/state" "$BASE/logs"
install -d -m 755 -o "$SVC_USER" -g "$SVC_USER" "$BASE/bin" "$BASE/app" "$BASE/app/bin" "$BASE/app/lib"
# the service user must be able to walk down to BASE
p="$(dirname "$BASE")"; while [[ "$p" != "/" ]]; do chmod o+x "$p"; p="$(dirname "$p")"; done

# ── 3. pinned upstream binary ────────────────────────────────────────────────
case "$(uname -m)" in
    x86_64)        TRIPLE="x86_64-unknown-linux-gnu" ;;
    aarch64|arm64) TRIPLE="aarch64-unknown-linux-gnu" ;;
    *) die "unsupported architecture $(uname -m)" ;;
esac
DEST="$BASE/bin/oci-arm-catcher"

binary_ok() { grep -q "$UPSTREAM_VERSION" <<<"$("$1" --version 2>/dev/null)"; }

install_release() {
    local tmp url name
    tmp="$(mktemp -d)"; name="oci-arm-catcher-$TRIPLE.tar.xz"
    url="https://github.com/$UPSTREAM_REPO/releases/download/$UPSTREAM_TAG"
    say "downloading $UPSTREAM_TAG release for $TRIPLE"
    curl -fsSL --proto '=https' --tlsv1.2 -o "$tmp/$name" "$url/$name" || { rm -rf "$tmp"; return 1; }
    curl -fsSL --proto '=https' --tlsv1.2 -o "$tmp/$name.sha256" "$url/$name.sha256" || { rm -rf "$tmp"; return 1; }
    (cd "$tmp" && sha256sum -c <(awk -v f="$name" '{print $1"  "f}' "$name.sha256")) >/dev/null \
        || { rm -rf "$tmp"; die "checksum mismatch for $name - refusing to install"; }
    tar -xJf "$tmp/$name" -C "$tmp"
    local bin; bin="$(find "$tmp" -type f -name oci-arm-catcher | head -n1)"
    if [[ -n "$bin" ]] && binary_ok "$bin"; then
        install -m 755 "$bin" "$DEST.new" && mv -f "$DEST.new" "$DEST"; rm -rf "$tmp"; return 0
    fi
    say "release binary does not run here (old glibc?) - will build from source"
    rm -rf "$tmp"; return 1
}

install_source() {
    say "building $UPSTREAM_TAG ($UPSTREAM_COMMIT) from source"
    command -v cc >/dev/null || {
        if command -v dnf >/dev/null; then dnf -y install gcc; elif command -v yum >/dev/null; then yum -y install gcc
        else apt-get install -y -qq build-essential; fi; }
    export CARGO_HOME=/opt/oci-a1-build/cargo RUSTUP_HOME=/opt/oci-a1-build/rustup
    if [[ ! -x "$CARGO_HOME/bin/cargo" ]]; then
        curl -fsSL --proto '=https' --tlsv1.2 https://sh.rustup.rs | sh -s -- -y --profile minimal --no-modify-path
    fi
    local src=/opt/oci-a1-build/src
    rm -rf "$src"; git clone -q --depth 1 --branch "$UPSTREAM_TAG" "https://github.com/$UPSTREAM_REPO" "$src"
    [[ "$(git -C "$src" rev-parse HEAD)" == "$UPSTREAM_COMMIT" ]] || die "tag $UPSTREAM_TAG does not point at pinned commit $UPSTREAM_COMMIT"
    (cd "$src" && "$CARGO_HOME/bin/cargo" build --release --locked -q)
    install -m 755 "$src/target/release/oci-arm-catcher" "$DEST.new" && mv -f "$DEST.new" "$DEST"
}

if [[ -x "$DEST" ]] && binary_ok "$DEST" && [[ "$MODE" == "auto" ]]; then
    say "binary $UPSTREAM_VERSION already installed"
else
    case "$MODE" in
        given)  binary_ok "$GIVEN_BIN" || die "$GIVEN_BIN is not oci-arm-catcher $UPSTREAM_VERSION"
                install -m 755 "$GIVEN_BIN" "$DEST" ;;
        source) install_source ;;
        auto)   install_release || install_source ;;
    esac
fi
binary_ok "$DEST" || die "installed binary does not report version $UPSTREAM_VERSION"
say "binary: $("$DEST" --version)  sha256 $(sha256sum "$DEST" | cut -c1-16)…"

# ── 4. scripts ───────────────────────────────────────────────────────────────
install -m 755 "$REPO_DIR"/app/bin/*.sh "$BASE/app/bin/"
install -m 644 "$REPO_DIR"/app/lib/*.sh "$BASE/app/lib/"
ln -sf "$BASE/app/bin/ctl.sh" /usr/local/bin/oci-a1

# ── 5. config (never overwritten) ────────────────────────────────────────────
if [[ ! -f "$BASE/conf/catcher.env" ]]; then
    sed "s#@BASE@#$BASE#g" "$REPO_DIR/config/catcher.env.example" >"$BASE/conf/catcher.env"
    say "created conf/catcher.env - fill in the OCIDs (oci-a1 discover helps)"
fi
[[ -f "$BASE/conf/notify.env" ]] || cp "$REPO_DIR/config/notify.env.example" "$BASE/conf/notify.env"
if [[ ! -f "$BASE/conf/ssh.pub" ]]; then
    for k in /root/.ssh/id_ed25519.pub /root/.ssh/id_rsa.pub /root/.ssh/id_ecdsa.pub; do
        [[ -f "$k" ]] && { cp "$k" "$BASE/conf/ssh.pub"; say "copied $k -> conf/ssh.pub"; break; }
    done
    [[ -f "$BASE/conf/ssh.pub" ]] || say "no SSH public key found: put one at $BASE/conf/ssh.pub (ssh-keygen -t ed25519)"
fi
if [[ ! -f "$BASE/conf/oci/config" ]]; then
    cat >"$BASE/conf/oci/config.example" <<EOF
[DEFAULT]
user=ocid1.user.oc1..REPLACE
fingerprint=aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99
tenancy=ocid1.tenancy.oc1..REPLACE
region=ap-tokyo-1
key_file=$BASE/conf/oci/oci_api_key.pem
EOF
fi
"$BASE/app/bin/ctl.sh" fix-perms >/dev/null

# ── 6. systemd (installed, NOT enabled) ──────────────────────────────────────
sed -e "s#@BASE@#$BASE#g" -e "s#@USER@#$SVC_USER#g" "$REPO_DIR/systemd/oci-a1-catcher.service" \
    >/etc/systemd/system/oci-a1-catcher.service
if [[ -d /etc/logrotate.d ]]; then
    cat >/etc/logrotate.d/oci-a1-catcher <<EOF
$BASE/logs/*.log {
    weekly
    rotate 8
    compress
    missingok
    notifempty
    copytruncate
    su $SVC_USER $SVC_USER
}
EOF
fi
systemctl daemon-reload
if systemctl is-active -q oci-a1-catcher; then
    say "service is running: restarting it on the new version"
    systemctl restart oci-a1-catcher
fi

cat <<EOF

Installed in $BASE (nothing launched, service not enabled).

Next steps (all read-only until the last one):
  1. Put your OCI API key and config here, on THIS machine only:
       $BASE/conf/oci/oci_api_key.pem
       $BASE/conf/oci/config          (template: config.example, region=ap-tokyo-1)
  2. oci-a1 fix-perms                 # chmod 600 / owner $SVC_USER
  3. oci-a1 discover                  # prints OCIDs -> edit $BASE/conf/catcher.env
  4. oci-a1 check                     # preflight, read-only
  5. oci-a1 start                     # begins retrying every 300 s; stops by itself on success
EOF
