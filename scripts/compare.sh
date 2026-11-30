#!/usr/bin/env bash
# Compares rip with ripgrep: runs both with the same arguments in the current
# directory and checks that the sorted output and the exit code are the same.
# Output is sorted because threads finish files in any order.
#
# usage: scripts/compare.sh ARGS...
#   RIP: the rip binary (default: target/release/rip next to this script)
#   RG:  the ripgrep binary (default: rg)
set -u
here=$(cd "$(dirname "$0")/.." && pwd)
rip=${RIP:-$here/target/release/rip}
rg=${RG:-rg}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Both read stdin as a file when it is a pipe, so give them none.
"$rg" "$@" </dev/null | LC_ALL=C sort >"$tmp/rg"
rg_exit=${PIPESTATUS[0]}
"$rip" "$@" </dev/null | LC_ALL=C sort >"$tmp/rip"
rip_exit=${PIPESTATUS[0]}

if cmp -s "$tmp/rg" "$tmp/rip" && [ "$rg_exit" = "$rip_exit" ]; then
  echo "OK   $* ($(wc -l <"$tmp/rg") lines, exit $rg_exit)"
else
  echo "DIFF $* (rg: $(wc -l <"$tmp/rg") lines, exit $rg_exit;" \
    "rip: $(wc -l <"$tmp/rip") lines, exit $rip_exit)"
  diff "$tmp/rg" "$tmp/rip" | head -10
  exit 1
fi
