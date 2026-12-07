#!/usr/bin/env bash
set -euo pipefail
umask 077

source_repo=$1
bundle=$2
stock=f9f06d2cb1917ed750371897a5805e0af5b797fe
fixture=$(mktemp -d /tmp/orbit-conn-paired.XXXXXXXX)
cleanup() {
    rm -rf -- "$fixture" && test ! -e "$fixture"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir "$fixture/home" "$fixture/tmp"

if ! (git -C "$source_repo" archive "$stock" apps/gateway apps/cli/app packages/php-sdk swamp bin docs | tar -x -C "$fixture"
      cp -a --reflink=auto "$source_repo/apps/gateway/vendor" "$fixture/apps/gateway/vendor"
      env -i PATH="$PATH" HOME="$fixture/home" TMPDIR="$fixture/tmp" ORBIT_HOME="$fixture/home" python3 "$fixture/bin/docs-openapi"
      python3 "$fixture/bin/mcp-tools"
      cd "$fixture/apps/gateway"
      pest=(env -i "PATH=$PATH" "HOME=$fixture/home" "TMPDIR=$fixture/tmp"
            php vendor/bin/pest --colors=never --no-progress --default-time-limit 30 --fail-on-empty-test-suite)
      timeout -k 5s 240s "${pest[@]}" --log-junit "$fixture/stock.xml" tests/Feature/Extensions/Conn/{ConnPairingFailure,ConnRevocation,ConnHeldSession,ConnNodeAccess}Test.php
    ) > "$fixture/stock.log" 2>&1; then
    printf 'stock_php=failed\n'
    exit 1
fi

python3 - "$fixture/stock.xml" <<'PY'
import sys
import xml.etree.ElementTree as ET

counts = {"tests": 0, "assertions": 0}
for name in sys.argv[1:]:
    summary = ET.parse(name).getroot().find("testsuite")
    assert int(summary.attrib["tests"]) > 0
    assert all(int(summary.attrib[key]) == 0 for key in ("errors", "failures", "skipped"))
    for key in counts:
        counts[key] += int(summary.attrib[key])
print(f"stock_suites=4 stock_tests={counts['tests']} stock_assertions={counts['assertions']}")
PY

if ! timeout -k 5s 45s "$bundle/conn-tests" --exact families::conn_tasks::conn::http::tests::conn_provider_boundary > "$fixture/http.log" 2>&1 ||
   ! timeout -k 5s 45s "$bundle/conn-tests" --exact families::conn_tasks::conn::attempt::tests::attempt_replays_recovers_and_retires_only_under_its_owner > "$fixture/attempt.log" 2>&1 ||
   ! grep -q '1 passed' "$fixture/attempt.log" ||
   ! grep -q '1 passed' "$fixture/http.log"; then
    printf 'rust_contracts=failed\n'
    exit 1
fi

cleanup
trap - EXIT
printf 'rust_contracts=2\nleftovers=0\n'
