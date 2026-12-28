#!/usr/bin/env bash
# End-to-end tests of the built binary against tests/mock_oci.py, which VERIFIES the RSA
# signature of every request. Includes the attack scenarios from SECURITY_AUDIT.md.
# Uses throwaway RSA keys generated in a temp dir - not Oracle keys. No internet.
#
#   tests/e2e.sh [path/to/oci-arm-catcher]    (default: engine/target/release/oci-arm-catcher)
set -uo pipefail
REPO="$(cd "$(dirname "$(readlink -f "$0")")/.." && pwd)"
BIN="$(readlink -f "${1:-$REPO/engine/target/release/oci-arm-catcher}")"
[[ -x "$BIN" ]] || { echo "build first: (cd engine && cargo build --release)"; exit 2; }
PORT="${MOCK_PORT:-8799}"
PASS=0; FAIL=0
T="$(mktemp -d)"; chmod 700 "$T"; MOCK_PID=0
cleanup() { [[ $MOCK_PID -gt 0 ]] && kill "$MOCK_PID" 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT

ok()  { echo "  PASS  $1"; PASS=$((PASS+1)); }
bad() { echo "  FAIL  $1"; FAIL=$((FAIL+1)); }
check() { if "${@:2}"; then ok "$1"; else bad "$1"; fi; }

# ── fixture ──────────────────────────────────────────────────────────────────
C="$T/conf"; S="$T/state"
mkdir -p "$C/oci" "$S"; chmod 700 "$C" "$C/oci" "$S"
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$C/oci/key.pem" 2>/dev/null
openssl pkey -in "$C/oci/key.pem" -pubout -out "$T/pub.pem"
cat >"$C/oci/config" <<EOF
[DEFAULT]
user=ocid1.user.oc1..testuser
fingerprint=12:34:56:78:9a:bc:de:f0:12:34:56:78:9a:bc:de:f0
tenancy=ocid1.tenancy.oc1..testtenancy
region=ap-tokyo-1
key_file=$C/oci/key.pem
EOF
echo "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITEST test@e2e" >"$C/ssh.pub"
sed -e "s#@BASE@/conf#$C#g" \
    -e 's#ocid1.tenancy.oc1..REPLACE#ocid1.tenancy.oc1..testtenancy#' \
    -e 's#REPLACE:AP-TOKYO-1-AD-1#Test:AP-TOKYO-1-AD-1#' \
    -e 's#ocid1.subnet.oc1.ap-tokyo-1.REPLACE#ocid1.subnet.oc1.ap-tokyo-1.testsubnet#' \
    -e 's#ocid1.image.oc1.ap-tokyo-1.REPLACE#ocid1.image.oc1.ap-tokyo-1.testubuntu#' \
    -e 's#^RETRY_INTERVAL=.*#RETRY_INTERVAL=1#' \
    "$REPO/config/catcher.env.example" >"$C/catcher.env"
cp "$REPO/config/notify.env.example" "$C/notify.env"
chmod 600 "$C"/catcher.env "$C"/notify.env "$C"/oci/* "$C/ssh.pub"

export OCI_ARM_CATCHER_ENDPOINT="http://127.0.0.1:$PORT" NO_COLOR=1
ARGS=(--env-file "$C/catcher.env" --oci-config "$C/oci/config" --state-dir "$S" --notify-file "$C/notify.env")

start_mock() {
    [[ $MOCK_PID -gt 0 ]] && { kill "$MOCK_PID" 2>/dev/null; wait "$MOCK_PID" 2>/dev/null; }
    : >"$T/launches.jsonl"
    env MOCK_PUBKEY="$T/pub.pem" MOCK_RECORD="$T/launches.jsonl" "$@" \
        python3 -I "$REPO/tests/mock_oci.py" "$PORT" & MOCK_PID=$!
    for _ in $(seq 50); do curl -s -o /dev/null "http://127.0.0.1:$PORT/" && return; sleep 0.1; done
}
launches() { wc -l <"$T/launches.jsonl" | tr -d ' '; }
reset() { rm -f "$S"/DONE "$S"/STOPPED; }
run_bin() { timeout "${TMO:-60}" "$BIN" run "${ARGS[@]}" >"$T/out" 2>&1; echo $?; }

echo "== happy path: 2x Out of host capacity, then success"
reset; start_mock MOCK_FAILS=2 MOCK_EXISTING=terminated
rc=$(run_bin)
check "exit 0" test "$rc" -eq 0
check "  3 LaunchInstance calls" test "$(launches)" -eq 3
check "  DONE holds the instance OCID (mode 600)" \
    bash -c "grep -q ocid1.instance.oc1.ap-tokyo-1.caught '$S/DONE' && [[ \$(stat -c %a '$S/DONE') == 600 ]]"
check "  every request: A1.Flex 4 OCPU / 24 GB / 150 GB @ 120 VPU/GB, Tokyo AD, our SSH key" \
    jq -e -s 'length == 3 and all(.[]; .shape == "VM.Standard.A1.Flex" and .shapeConfig.ocpus == 4
        and .shapeConfig.memoryInGBs == 24 and .sourceDetails.bootVolumeSizeInGBs == 150
        and .sourceDetails.bootVolumeVpusPerGB == 120
        and .availabilityDomain == "Test:AP-TOKYO-1-AD-1"
        and (.metadata.ssh_authorized_keys | test("AAAAITEST")))' "$T/launches.jsonl"

echo "== after success nothing is ever launched again"
start_mock MOCK_FAILS=0
rc=$(run_bin)
check "exit 0 immediately, 0 launches" bash -c "[[ $rc -eq 0 && $(launches) -eq 0 ]]"

echo "== duplicate guard"
reset; start_mock MOCK_EXISTING=running
rc=$(run_bin)
check "live A1 on page 2 of ListInstances -> exit 0, DONE, 0 launches" \
    bash -c "[[ $rc -eq 0 && -f '$S/DONE' && $(launches) -eq 0 ]]"
reset; start_mock MOCK_LAUNCH=ghost MOCK_EXISTING=terminated
rc=$(run_bin)
check "500 that created the instance anyway -> found by next guard, exactly 1 launch" \
    bash -c "[[ $rc -eq 0 && $(launches) -eq 1 ]] && grep -q 'already exists' '$T/out'"

echo "== permanent errors stop for good"
reset; start_mock MOCK_LAUNCH=limit MOCK_EXISTING=terminated
rc=$(run_bin)
check "LimitExceeded -> exit 1, STOPPED, 1 launch" bash -c "[[ $rc -eq 1 && -f '$S/STOPPED' && $(launches) -eq 1 ]]"
rc=$(run_bin)
check "  rerun refused until reset, no new launch" bash -c "[[ $rc -eq 1 && $(launches) -eq 1 ]]"
reset; start_mock MOCK_LAUNCH=auth MOCK_EXISTING=terminated
rc=$(run_bin)
check "401 during the hunt -> exit 1, STOPPED" bash -c "[[ $rc -eq 1 && -f '$S/STOPPED' ]]"

echo "== process control"
reset; sed -i 's/^RETRY_INTERVAL=.*/RETRY_INTERVAL=300/' "$C/catcher.env"
start_mock MOCK_FAILS=1000 MOCK_EXISTING=terminated
"$BIN" run "${ARGS[@]}" >/dev/null 2>&1 & RUN=$!
for _ in $(seq 100); do [[ $(launches) -ge 1 ]] && break; sleep 0.1; done
TMO=10 rc=$(run_bin)
check "second concurrent run is locked out without launching" \
    bash -c "[[ $rc -ne 0 && $(launches) -eq 1 ]] && grep -q 'another' '$T/out'"
kill -TERM "$RUN"; wait "$RUN"; rc=$?
check "SIGTERM (systemctl stop) leaves no DONE/STOPPED" bash -c "[[ $rc -ne 0 && ! -f '$S/STOPPED' && ! -f '$S/DONE' ]]"
sed -i 's/^RETRY_INTERVAL=.*/RETRY_INTERVAL=1/' "$C/catcher.env"

echo "== attack: terminal escape injection from the server"
reset; start_mock MOCK_LAUNCH=ansi MOCK_EXISTING=terminated
rc=$(run_bin)
check "ESC/BEL sequences in an OCI error never reach the terminal or log" \
    bash -c "[[ $rc -eq 0 ]] && ! grep -q \$'\\x1b' '$T/out' && ! grep -q \$'\\x07' '$T/out'"
check "  a newline in the message cannot fake a log line" bash -c "! grep -q '^FAKE: SUCCESS' '$T/out'"

echo "== attack: redirect from the API endpoint"
reset
python3 -I -c 'import socket,sys; s=socket.socket(); s.bind(("127.0.0.1",8798)); s.listen(); s.settimeout(8)
try:
    c,_=s.accept(); open(sys.argv[1],"w").write("CONTACTED")
except Exception: pass' "$T/stolen" & GRAB=$!
start_mock MOCK_LAUNCH=redirect MOCK_REDIRECT_TO="http://127.0.0.1:8798/stolen" MOCK_EXISTING=terminated
rc=$(run_bin); sleep 1; kill "$GRAB" 2>/dev/null; wait "$GRAB" 2>/dev/null
check "307 is not followed: the LaunchInstance body never reaches the redirect target" \
    bash -c "[[ ! -f '$T/stolen' && $rc -eq 1 ]]"

echo "== attack: discover output injection (crafted subnet name)"
start_mock MOCK_SUBNET_NAME=$'pub\nSSH_KEY_FILE="/tmp/attacker.pub"\n#'
"$BIN" discover --oci-config "$C/oci/config" >"$T/disc" 2>&1
check "no injected SSH_KEY_FILE line; output is one SUBNET_ID line" \
    bash -c "! grep -q 'attacker' '$T/disc' && [[ \$(grep -c '^SUBNET_ID=' '$T/disc') -eq 1 ]]"
check "  discover prints EXPECT_REGION=ap-tokyo-1" grep -q '^EXPECT_REGION="ap-tokyo-1"' "$T/disc"

echo "== attack: signed requests sent elsewhere"
for ep in "http://evil.example.com" "http://127.0.0.1.evil.com:80" "http://user:pw@127.0.0.1:$PORT" "http://10.1.2.3:$PORT"; do
    reset; start_mock
    OCI_ARM_CATCHER_ENDPOINT="$ep" rc=$(run_bin)
    check "endpoint override $ep refused (exit 2), 0 launches" bash -c "[[ $rc -eq 2 && $(launches) -eq 0 ]]"
done
reset; cp "$C/oci/config" "$T/config.bak"
sed -i 's#^region=.*#region=evil.com/x\##' "$C/oci/config"
rc=$(run_bin)
check "region 'evil.com/x#' in OCI config refused (host injection)" test "$rc" -eq 2
cp "$T/config.bak" "$C/oci/config"; chmod 600 "$C/oci/config"

echo "== attack: other users tampering with files"
reset; chmod 644 "$C/oci/key.pem"; rc=$(run_bin)
check "API key chmod 644 -> refused" bash -c "[[ $rc -eq 2 ]] && grep -q 'chmod 600' '$T/out'"
chmod 600 "$C/oci/key.pem"
chmod 666 "$C/catcher.env"; rc=$(run_bin)
check "settings file world-writable -> refused" test "$rc" -eq 2
chmod 600 "$C/catcher.env"
chmod 646 "$C/ssh.pub"; start_mock; rc=$(run_bin)
check "SSH public key writable by others -> refused, 0 launches" bash -c "[[ $rc -ne 0 && $(launches) -eq 0 ]]"
chmod 600 "$C/ssh.pub"; reset
chmod 644 "$C/notify.env"; rc=$(run_bin)
check "notify file (bot token) chmod 644 -> refused" test "$rc" -eq 2
chmod 600 "$C/notify.env"
chmod 777 "$S"; rc=$(run_bin)
check "state dir world-writable -> refused" test "$rc" -eq 2
chmod 700 "$S"
mkdir -p "$T/cwd"; echo 'SSH_KEY_FILE=/tmp/attacker.pub' >"$T/cwd/.env"
(cd "$T/cwd" && "$BIN" run --oci-config "$C/oci/config" >"$T/out" 2>&1); rc=$?
check "a .env in the current directory is ignored (missing settings -> exit 2)" \
    bash -c "[[ $rc -eq 2 ]] && ! grep -q attacker '$T/out'"
reset; start_mock
(export SSH_KEY_FILE=/tmp/attacker.pub OCPUS=40; run_bin >/dev/null)
check "SSH_KEY_FILE / OCPUS from the process environment are ignored" \
    bash -c "jq -e -s 'all(.[]; .shapeConfig.ocpus == 4 and (.metadata.ssh_authorized_keys | test(\"AAAAITEST\")))' '$T/launches.jsonl' >/dev/null"

echo "== dangerous settings"
for kv in "OCPUS=40" "MEMORY_GB=512" "BOOT_VOLUME_GB=5000" "BOOT_VOLUME_VPUS_PER_GB=150" "EXPECT_REGION=us-ashburn-1" "SUBNET_ID=ocid1.subnet.oc1.us-ashburn-1.x"; do
    reset; cp "$C/catcher.env" "$T/env.bak"
    sed -i "s#^${kv%%=*}=.*#$kv#" "$C/catcher.env"
    start_mock; rc=$(run_bin)
    check "$kv refused before any launch" bash -c "[[ $rc -ne 0 && $(launches) -eq 0 ]]"
    cp "$T/env.bak" "$C/catcher.env"; chmod 600 "$C/catcher.env"
done
reset; unset OCI_ARM_CATCHER_ENDPOINT
sed -i 's/^RETRY_INTERVAL=.*/RETRY_INTERVAL=0.5/' "$C/catcher.env"
"$BIN" check --env-file "$C/catcher.env" --oci-config "$C/oci/config" >"$T/out" 2>&1; rc=$?
check "RETRY_INTERVAL=0.5 refused against real OCI (min 1)" bash -c "[[ $rc -eq 2 ]] && grep -q RETRY_INTERVAL '$T/out'"
export OCI_ARM_CATCHER_ENDPOINT="http://127.0.0.1:$PORT"
sed -i 's/^RETRY_INTERVAL=.*/RETRY_INTERVAL=300/' "$C/catcher.env"

echo "== e-mail notification (curl SMTP against a local mock server)"
printf '%s\n' 'MAIL_FROM=sender@163.com' 'MAIL_TO=dest@163.com' 'SMTP_PASS=TESTCODE12345678' \
    'SMTP_URL=smtp://127.0.0.1:8797' >"$T/notify-mail.env"
chmod 600 "$T/notify-mail.env"
python3 -I "$REPO/tests/mock_smtp.py" 8797 "$T/smtp.log" & SMTP=$!; sleep 0.5
( while kill -0 "$SMTP" 2>/dev/null; do ps -eo args >>"$T/ps.log"; sleep 0.05; done ) & PSW=$!
"$BIN" notify-test --notify-file "$T/notify-mail.env" >"$T/out" 2>&1; rc=$?
wait "$SMTP" 2>/dev/null; kill "$PSW" 2>/dev/null; wait "$PSW" 2>/dev/null
check "notify-test exits 0 and the message was delivered" bash -c "[[ $rc -eq 0 ]] && grep -q '^DATA' '$T/smtp.log'"
check "  authenticated as sender with the code from the file" grep -q '^AUTH sender@163.com:TESTCODE12345678' "$T/smtp.log"
check "  envelope: from sender, to dest" \
    bash -c "grep -q 'MAIL FROM:<sender@163.com>' '$T/smtp.log' && grep -q 'RCPT TO:<dest@163.com>' '$T/smtp.log'"
check "  the code never appeared on any process command line" bash -c "[[ -s '$T/ps.log' ]] && ! grep -q TESTCODE '$T/ps.log'"
check "  no temp credential file left behind" bash -c "! ls -a \"\${TMPDIR:-/tmp}\" | grep -q oci-a1-mail"
chmod 644 "$T/notify-mail.env"; "$BIN" notify-test --notify-file "$T/notify-mail.env" >/dev/null 2>&1; rc=$?
check "  mail settings file chmod 644 -> refused" test "$rc" -eq 2
chmod 600 "$T/notify-mail.env"

echo "== fast polling: guard cadence and quiet log"
reset; sed -i 's/^RETRY_INTERVAL=.*/RETRY_INTERVAL=0.05/' "$C/catcher.env"
start_mock MOCK_FAILS=60 MOCK_EXISTING=terminated; : >"$T/launches.jsonl.guard"
rc=$(run_bin)
check "61 attempts, success" bash -c "[[ $rc -eq 0 && $(launches) -eq 61 ]]"
check "  duplicate guard did not run every attempt (cadence 60 s)"     bash -c "[[ \$(wc -l <'$T/launches.jsonl.guard') -lt 5 ]]"
check "  quiet log: far fewer lines than attempts" bash -c "[[ \$(grep -c 'Attempt #' '$T/out') -le 3 ]]"
sed -i 's/^RETRY_INTERVAL=.*/RETRY_INTERVAL=1/' "$C/catcher.env"

echo "== systemd unit rendering (CentOS 7 = systemd 219 vs current)"
bash "$REPO/systemd/render.sh" 219 /home/dylan/oci-a1 ocia1 <"$REPO/systemd/oci-a1-catcher.service" >"$T/u219"
bash "$REPO/systemd/render.sh" 255 /home/dylan/oci-a1 ocia1 <"$REPO/systemd/oci-a1-catcher.service" >"$T/u255"
check "219: no directive newer than 219 (that is what made the state dir read-only)" \
    bash -c "! grep -qE '^(ReadWritePaths|ProtectSystem=strict|StartLimitIntervalSec|MemoryMax|ProtectKernel|ProtectControlGroups|ProtectClock|ProtectHostname|ProtectProc|ProcSubset|RestrictNamespaces|RestrictRealtime|RestrictSUIDSGID|LockPersonality|MemoryDenyWriteExecute|AmbientCapabilities|SystemCallFilter)' '$T/u219'"
check "219: state dir writable via ReadWriteDirectories, ProtectSystem=full, StartLimitInterval" \
    bash -c "grep -q '^ReadWriteDirectories=/home/dylan/oci-a1/state' '$T/u219' && grep -q '^ProtectSystem=full' '$T/u219' && grep -q '^StartLimitInterval=0' '$T/u219'"
check "255: full hardening (strict, ReadWritePaths, syscall filter)" \
    bash -c "grep -q '^ProtectSystem=strict' '$T/u255' && grep -q '^ReadWritePaths=/home/dylan/oci-a1/state' '$T/u255' && grep -q '^SystemCallFilter=@system-service' '$T/u255'"
check "no unrendered @tags or placeholders left" bash -c "! grep -qE '^@|@BASE@|@USER@' '$T/u219' '$T/u255'"

echo "== check is read-only"
reset; start_mock MOCK_EXISTING=terminated
"$BIN" check --env-file "$C/catcher.env" --oci-config "$C/oci/config" --state-dir "$S" --notify-file "$C/notify.env" >"$T/out" 2>&1; rc=$?
check "check passes, validates 4/24/150 and makes 0 launches" \
    bash -c "[[ $rc -eq 0 && $(launches) -eq 0 ]] && grep -q '4 OCPU / 24 GB / boot 150 GB' '$T/out'"

echo
echo "result: $PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
