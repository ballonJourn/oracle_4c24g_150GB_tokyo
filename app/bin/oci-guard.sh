#!/usr/bin/env bash
# Read-only duplicate guard: is there already a live VM.Standard.A1.Flex instance
# in the compartment? Runs before every (re)start so a crash, reboot or manual
# restart can never create a second 4-OCPU instance (on PAYG that would bill).
#
# Signs GET requests itself (OCI HTTP Signatures, rsa-sha256) with openssl, the
# same scheme the OCI SDKs use. Only GET is ever sent from this script.
#
# Exit: 0  no live A1 instance
#       10 a live A1 instance exists (its OCID on stdout)
#       3  permanent problem (401/403/404: bad key, fingerprint or OCID)
#       1  transient problem (network, 429, 5xx) -> caller decides
set -u
source "$(dirname "$(readlink -f "$0")")/../lib/common.sh"

SHAPE="VM.Standard.A1.Flex"
LIVE_STATES='["PROVISIONING","STARTING","RUNNING","STOPPING","STOPPED","MOVING","CREATING_IMAGE"]'

# oci_get HOST PATH_AND_QUERY OUT_BODY OUT_HEADERS -> prints HTTP status
oci_get() {
    local host="$1" target="$2" body="$3" hdrs="$4"
    local tenancy user fp key date signing sig base
    tenancy="$(oci_conf tenancy)"; user="$(oci_conf user)"; fp="$(oci_conf fingerprint)"
    key="$(oci_key_file)"
    date="$(LC_ALL=C date -u '+%a, %d %b %Y %H:%M:%S GMT')"
    signing="date: ${date}
(request-target): get ${target}
host: ${host}"
    sig="$(printf '%s' "$signing" | openssl dgst -sha256 -sign "$key" | openssl base64 -A)" || return 1
    base="${OCI_ARM_CATCHER_ENDPOINT:-https://${host}}"
    {
        printf 'header = "date: %s"\n' "$date"
        printf 'header = "host: %s"\n' "$host"
        printf 'header = "authorization: Signature version=\\"1\\",keyId=\\"%s/%s/%s\\",algorithm=\\"rsa-sha256\\",headers=\\"date (request-target) host\\",signature=\\"%s\\""\n' \
            "$tenancy" "$user" "$fp" "$sig"
    } | curl -sS -m 30 -K - -o "$body" -D "$hdrs" -w '%{http_code}' "${base}${target}"
}

main() {
    local region compartment host status page="" tmp found
    [[ -r "$OCI_CONFIG" ]] || { log "OCI config not readable: $OCI_CONFIG"; exit 3; }
    [[ -r "$(oci_key_file)" ]] || { log "API key not readable: $(oci_key_file)"; exit 3; }
    region="$(oci_conf region)"
    compartment="$(env_get "$ENV_FILE" COMPARTMENT_ID)" || { log "COMPARTMENT_ID missing in $ENV_FILE"; exit 3; }
    host="iaas.${region}.oraclecloud.com"
    tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT

    while :; do
        local q="/20160918/instances?compartmentId=${compartment}&limit=100"
        [[ -n "$page" ]] && q+="&page=$(jq -rn --arg p "$page" '$p | @uri')"
        status="$(oci_get "$host" "$q" "$tmp/body" "$tmp/hdrs")" || status="000"
        case "$status" in
            200) ;;
            401|403|404)
                log "ListInstances refused ($status): $(jq -r '.code + ": " + .message' "$tmp/body" 2>/dev/null)"
                exit 3 ;;
            *)
                log "ListInstances transient failure (HTTP $status)"
                exit 1 ;;
        esac
        found="$(jq -r --arg shape "$SHAPE" --argjson live "$LIVE_STATES" \
            '[.[] | select(.shape == $shape and (.lifecycleState as $s | $live | index($s)))][0]
             | select(. != null) | "\(.id) \(.lifecycleState) \(.displayName)"' "$tmp/body")"
        if [[ -n "$found" ]]; then
            echo "$found"
            exit 10
        fi
        page="$(grep -i '^opc-next-page:' "$tmp/hdrs" | tail -n1 | cut -d' ' -f2- | tr -d '\r')"
        [[ -z "$page" ]] && break
    done
    exit 0
}
main "$@"
