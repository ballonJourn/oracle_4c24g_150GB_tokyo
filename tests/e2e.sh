#!/usr/bin/env bash
# End-to-end test against tests/mock_oci.py (verifies real RSA signatures).
# Uses a throwaway RSA key generated in a temp dir, NOT an Oracle key. No network.
#
#   tests/e2e.sh /path/to/oci-arm-catcher
set -uo pipefail
REPO="$(cd "$(dirname "$(readlink -f "$0")")/.." && pwd)"
BIN="${1:?usage: tests/e2e.sh /path/to/oci-arm-catcher}"
PORT="${MOCK_PORT:-8799}"
PASS=0; FAIL=0
T="$(mktemp -d)"; MOCK_PID=0
cleanup() { [[ $MOCK_PID -gt 0 ]] && kill "$MOCK_PID" 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT

check() { if eval "$2"; then echo "  PASS  $1"; PASS=$((PASS+1)); else echo "  FAIL  $1"; FAIL=$((FAIL+1)); fi; }

# ── fixture: a deployed BASE in a temp dir ───────────────────────────────────
B="$T/base"
mkdir -p "$B"/{bin,app/bin,app/lib,conf/oci,state,logs}
cp "$REPO"/app/bin/*.sh "$B/app/bin/"; cp "$REPO"/app/lib/*.sh "$B/app/lib/"
cp "$BIN" "$B/bin/oci-arm-catcher"
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$B/conf/oci/oci_api_key.pem" 2>/dev/null
openssl pkey -in "$B/conf/oci/oci_api_key.pem" -pubout -out "$T/pub.pem"
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$T/wrong.pem" 2>/dev/null
cat >"$B/conf/oci/config" <<EOF
[DEFAULT]
user=ocid1.user.oc1..testuser
fingerprint=12:34:56:78:9a:bc:de:f0:12:34:56:78:9a:bc:de:f0
tenancy=ocid1.tenancy.oc1..testtenancy
region=ap-tokyo-1
key_file=$B/conf/oci/oci_api_key.pem
EOF
echo "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITEST test@e2e" >"$B/conf/ssh.pub"
sed -e "s#@BASE@#$B#g" \
    -e 's#ocid1.tenancy.oc1..REPLACE#ocid1.tenancy.oc1..testtenancy#' \
    -e 's#REPLACE:AP-TOKYO-1-AD-1#Test:AP-TOKYO-1-AD-1#' \
    -e 's#ocid1.subnet.oc1.ap-tokyo-1.REPLACE#ocid1.subnet.oc1.ap-tokyo-1.testsubnet#' \
    -e 's#ocid1.image.oc1.ap-tokyo-1.REPLACE#ocid1.image.oc1.ap-tokyo-1.testubuntu#' \
    "$REPO/config/catcher.env.example" >"$B/conf/catcher.env"
chmod 700 "$B/conf" "$B/conf/oci"; find "$B/conf" -type f -exec chmod 600 {} +

export OCI_A1_BASE="$B" OCI_ARM_CATCHER_ENDPOINT="http://127.0.0.1:$PORT"

start_mock() {   # start_mock VAR=value ...
    [[ $MOCK_PID -gt 0 ]] && { kill "$MOCK_PID" 2>/dev/null; wait "$MOCK_PID" 2>/dev/null; }
    : >"$T/launches.jsonl"
    env MOCK_PUBKEY="$T/pub.pem" MOCK_RECORD="$T/launches.jsonl" "$@" \
        python3 -I "$REPO/tests/mock_oci.py" "$PORT" & MOCK_PID=$!
    for _ in $(seq 50); do curl -s -o /dev/null "http://127.0.0.1:$PORT/" && return; sleep 0.1; done
}
fast_interval() { sed -i 's/^RETRY_INTERVAL=.*/RETRY_INTERVAL=1/' "$B/conf/catcher.env"; }
real_interval() { sed -i 's/^RETRY_INTERVAL=.*/RETRY_INTERVAL=300/' "$B/conf/catcher.env"; }
reset_state() { rm -f "$B"/state/DONE "$B"/state/STOPPED; }
launches() { if [[ -f "$T/launches.jsonl" ]]; then wc -l <"$T/launches.jsonl" | tr -d " "; else echo 0; fi; }

echo "== duplicate guard (signed GET, paginated ListInstances)"
start_mock MOCK_EXISTING=terminated
"$B/app/bin/oci-guard.sh" >/dev/null 2>&1; rc=$?
check "terminated A1 + other shapes over 2 pages -> no live A1 (exit 0)" "[[ $rc -eq 0 ]]"
start_mock MOCK_EXISTING=running
out="$("$B/app/bin/oci-guard.sh" 2>/dev/null)"; rc=$?
check "running A1 on page 2 -> exit 10" "[[ $rc -eq 10 ]]"
check "  reports its OCID" "[[ '$out' == ocid1.instance.oc1.ap-tokyo-1.test4* ]]"
cp "$B/conf/oci/oci_api_key.pem" "$T/good.pem"; cp "$T/wrong.pem" "$B/conf/oci/oci_api_key.pem"
"$B/app/bin/oci-guard.sh" >/dev/null 2>&1; rc=$?
check "wrong key -> mock rejects signature -> exit 3 (permanent)" "[[ $rc -eq 3 ]]"
cp "$T/good.pem" "$B/conf/oci/oci_api_key.pem"

echo "== preflight (ctl.sh check, read-only)"
start_mock MOCK_EXISTING=terminated
"$B/app/bin/ctl.sh" check >"$T/check.out" 2>&1; rc=$?
check "check passes on a correct Tokyo 4/24/150/300 config" "[[ $rc -eq 0 ]]"
check "  check made no launch call" "[[ $(launches) -eq 0 ]]"
sed -i 's/^OCPUS=.*/OCPUS=2/' "$B/conf/catcher.env"
"$B/app/bin/ctl.sh" check >"$T/check.out" 2>&1; rc=$?
check "check refuses OCPUS=2" "[[ $rc -ne 0 ]] && grep -q 'OCPUS=2, expected 4' '$T/check.out'"
sed -i 's/^OCPUS=.*/OCPUS=4/' "$B/conf/catcher.env"
chmod 644 "$B/conf/oci/oci_api_key.pem"
"$B/app/bin/ctl.sh" check >"$T/check.out" 2>&1; rc=$?
check "check refuses a key that is not chmod 600" "[[ $rc -ne 0 ]] && grep -q 'must be 600' '$T/check.out'"
chmod 600 "$B/conf/oci/oci_api_key.pem"

echo "== hunt: 2x Out of host capacity, then success"
fast_interval; reset_state; start_mock MOCK_FAILS=2 MOCK_EXISTING=terminated
timeout 60 "$B/app/bin/run.sh" >"$T/run.out" 2>&1; rc=$?
check "run.sh exit 0" "[[ $rc -eq 0 ]]"
check "  3 LaunchInstance calls (2 retries + success)" "[[ $(launches) -eq 3 ]]"
check "  DONE written with the instance OCID" "grep -q 'ocid1.instance.oc1.ap-tokyo-1.caught' '$B/state/DONE'"
check "  every request: A1.Flex, 4 OCPU, 24 GB, 150 GB boot, Tokyo AD" \
    "jq -e -s 'length == 3 and all(.[]; .shape == \"VM.Standard.A1.Flex\" and .shapeConfig.ocpus == 4 and .shapeConfig.memoryInGBs == 24 and .sourceDetails.bootVolumeSizeInGBs == 150 and .availabilityDomain == \"Test:AP-TOKYO-1-AD-1\")' '$T/launches.jsonl' >/dev/null"
check "  SSH public key passed in metadata" "jq -e -s 'all(.[]; .metadata.ssh_authorized_keys | test(\"AAAAITEST\"))' '$T/launches.jsonl' >/dev/null"

echo "== after success: never launches again"
start_mock MOCK_FAILS=0
timeout 20 "$B/app/bin/run.sh" >/dev/null 2>&1; rc=$?
check "second run exits 0 immediately" "[[ $rc -eq 0 ]]"
check "  zero LaunchInstance calls" "[[ $(launches) -eq 0 ]]"

echo "== restart when an A1 already exists (crash / reboot / manual)"
reset_state; start_mock MOCK_FAILS=0 MOCK_EXISTING=running
timeout 20 "$B/app/bin/run.sh" >/dev/null 2>&1; rc=$?
check "exit 0 and DONE written" "[[ $rc -eq 0 && -f '$B/state/DONE' ]]"
check "  zero LaunchInstance calls" "[[ $(launches) -eq 0 ]]"

echo "== permanent error (LimitExceeded) stops for good"
reset_state; start_mock MOCK_LAUNCH=limit MOCK_EXISTING=terminated
timeout 30 "$B/app/bin/run.sh" >/dev/null 2>&1; rc=$?
check "exit 3 (systemd RestartPreventExitStatus)" "[[ $rc -eq 3 ]]"
check "  STOPPED written with reason" "grep -q 'LimitExceeded' '$B/state/STOPPED'"
check "  exactly 1 launch attempt, no loop" "[[ $(launches) -eq 1 ]]"
timeout 20 "$B/app/bin/run.sh" >/dev/null 2>&1; rc=$?
check "  rerun refuses until reset (exit 3, no new call)" "[[ $rc -eq 3 && $(launches) -eq 1 ]]"

echo "== revoked key during hunt (401) stops for good"
reset_state; start_mock MOCK_LAUNCH=auth MOCK_EXISTING=terminated
timeout 30 "$B/app/bin/run.sh" >/dev/null 2>&1; rc=$?
check "exit 3, STOPPED written" "[[ $rc -eq 3 && -f '$B/state/STOPPED' ]]"

echo "== systemctl stop (SIGTERM) mid-hunt leaves state untouched"
reset_state; real_interval; start_mock MOCK_FAILS=1000 MOCK_EXISTING=terminated
"$B/app/bin/run.sh" >/dev/null 2>&1 & RUN=$!
for _ in $(seq 100); do [[ $(launches) -ge 1 ]] && break; sleep 0.1; done
kill -TERM "$RUN"; wait "$RUN"; rc=$?
check "exit 143 (no restart loop, no STOPPED/DONE)" "[[ $rc -eq 143 && ! -f '$B/state/STOPPED' && ! -f '$B/state/DONE' ]]"
check "  catcher child is gone" "! pgrep -f '$B/bin/oci-arm-catcher' >/dev/null"

echo "== lock: two hunters never run at once"
reset_state; start_mock MOCK_FAILS=1000 MOCK_EXISTING=terminated
"$B/app/bin/run.sh" >/dev/null 2>&1 & RUN=$!
for _ in $(seq 100); do [[ $(launches) -ge 1 ]] && break; sleep 0.1; done
timeout 20 "$B/app/bin/run.sh" >/dev/null 2>&1; rc=$?
check "second concurrent run exits without launching" "[[ $rc -eq 3 && $(launches) -eq 1 ]]"
kill -TERM "$RUN"; wait "$RUN" 2>/dev/null

echo
echo "result: $PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
