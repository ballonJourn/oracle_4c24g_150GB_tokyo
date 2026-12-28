#!/usr/bin/env bash
# Render systemd/oci-a1-catcher.service for the systemd version on this host.
#   render.sh VERSION BASE USER < template > unit
# Template lines may start with a version tag:
#   @245@Key=value    keep only if systemd >= 245
#   @<232@Key=value   keep only if systemd <  232 (fallback for old hosts, e.g. CentOS 7 = 219)
# so that every directive in the result is one this systemd understands. An unknown directive
# is only a warning, but a missing one can change behaviour: on 219 `ProtectHome=read-only`
# without a working `ReadWritePaths=` made the state dir read-only.
set -euo pipefail
ver="${1:?version}"; base="${2:?base}"; user="${3:?user}"
[[ "$ver" =~ ^[0-9]+$ ]] || { echo "bad systemd version: $ver" >&2; exit 2; }
while IFS= read -r line || [[ -n "$line" ]]; do
    if [[ "$line" =~ ^@\<([0-9]+)@(.*)$ ]]; then
        (( ver < BASH_REMATCH[1] )) || continue
        line="${BASH_REMATCH[2]}"
    elif [[ "$line" =~ ^@([0-9]+)@(.*)$ ]]; then
        (( ver >= BASH_REMATCH[1] )) || continue
        line="${BASH_REMATCH[2]}"
    fi
    line="${line//@BASE@/$base}"
    printf '%s\n' "${line//@USER@/$user}"
done
