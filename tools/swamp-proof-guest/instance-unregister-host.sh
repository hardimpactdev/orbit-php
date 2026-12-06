#!/bin/sh
# Waits used by the standalone checkout unregister proof on its own nested Nodes.
set -eu

case "$1" in
  initial-fire)
    timeout "$2" sh -ec 'until test -s "$1"; do sleep 1; done' sh "$3"
    ;;
  quiet)
    wc -l <"$3"
    sleep "$2"
    wc -l <"$3"
    ;;
  unit-change)
    timeout 120 sh -ec '
      until test "$(systemctl show -p ActiveState --value "$1")" = deactivating; do sleep 0.1; done
      printf "\n# Foreign revision after admission\n" >>"$2"
    ' sh "$2" "$3"
    ;;
  *) exit 2 ;;
esac
