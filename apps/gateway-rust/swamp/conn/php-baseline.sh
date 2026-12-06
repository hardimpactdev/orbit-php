#!/usr/bin/env bash
set -euo pipefail
umask 077

operation=$1
source_repo=$2
vendor_dir=$3
stock=f9f06d2cb1917ed750371897a5805e0af5b797fe

case "$operation" in
    pairing_create) suites=(ConnPairingFailure ConnPairingRenew ConnNodeAccess) ;;
    pairing_revoke) suites=(ConnRevocation) ;;
    session_hold) suites=(ConnHeldSession) ;;
    gateway_sessions_revoke) suites=(ConnEnvironmentRenew ConnNodeAccess) ;;
    environment_renew) suites=(ConnEnvironmentRenew) ;;
    *) exit 2 ;;
esac
[[ -d "$vendor_dir" && -f "$vendor_dir/bin/pest" ]]
vendor_dir=$(realpath -- "$vendor_dir")

fixture=$(mktemp -d "/tmp/orbit-conn-${operation}.XXXXXXXX")
cleanup() {
    rm -rf -- "$fixture"
    test ! -e "$fixture"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir "$fixture/tmp" "$fixture/home"

# Keep raw test output private, including on failure. Only emit fixed diagnostics
# and numeric counters after checking Pest's result.
if ! (git -C "$source_repo" archive "$stock" apps/gateway apps/cli/app packages/php-sdk swamp bin docs | tar -x -C "$fixture" &&
      cp -a --reflink=auto "$vendor_dir" "$fixture/apps/gateway/vendor" &&
      env -i PATH="$PATH" HOME="$fixture/home" TMPDIR="$fixture/tmp" ORBIT_HOME="$fixture/home" \
          python3 "$fixture/bin/docs-openapi" &&
      python3 "$fixture/bin/mcp-tools") >"$fixture/setup.log" 2>&1; then
    echo 'Stock fixture setup failed'
    exit 1
fi

tests=()
for suite in "${suites[@]}"; do
    tests+=("tests/Feature/Extensions/Conn/${suite}Test.php")
done

if ! (cd "$fixture/apps/gateway"
      env -i PATH="$PATH" HOME="$fixture/home" TMPDIR="$fixture/tmp" \
          timeout --kill-after=5s 240s php vendor/bin/pest --compact --default-time-limit 30 --log-junit "$fixture/junit.xml" "${tests[@]}") \
          >"$fixture/pest.out" 2>"$fixture/pest.err"; then
    echo 'Stock PHP feature tests failed or timed out'
    exit 1
fi

counts=$(python3 - "$fixture/junit.xml" <<'PYXML'
import json
import sys
import xml.etree.ElementTree as ET

summary = ET.parse(sys.argv[1]).getroot().find("testsuite")
if summary is None or any(int(summary.attrib[key]) for key in ("errors", "failures", "skipped")):
    sys.exit("Stock PHP test summary contains unsuccessful cases")
counts = {key: int(summary.attrib[key]) for key in ("tests", "assertions")}
if min(counts.values()) <= 0:
    sys.exit("Stock PHP did not execute assertions")
print(json.dumps(counts))
PYXML
)
fixture_name=${fixture##*/}
cleanup
trap - EXIT
python3 - "$operation" "$stock" "$counts" "$fixture_name" <<'PYJSON'
import json
import sys

scenario, stock, counts, fixture = sys.argv[1:]
print(json.dumps({
    "scenario": scenario,
    "stock": stock,
    "fixture": fixture,
    "provider": "fake",
    "test_counts": json.loads(counts),
    "leftovers": 0,
}, separators=(",", ":")))
PYJSON
