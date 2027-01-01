#!/usr/bin/env bash
set -euo pipefail

label="${1:?usage: v5check.sh <label> <command...>}"
shift

img="$(mktemp /tmp/xfuse-v5-${label}.XXXXXX.img)"
log="$(mktemp /tmp/xfuse-v5-${label}.XXXXXX.log)"
cleanup() {
  rm -f -- "$img" "$log"
}
trap cleanup EXIT

truncate -s 320M "$img"
mkfs.xfs -m crc=1,finobt=1,rmapbt=0,reflink=0 -f "$img" >"$log" 2>&1

if "$@" "$img" >>"$log" 2>&1; then
  xfs_repair -n "$img" >>"$log" 2>&1
  status=$?
else
  status=$?
fi

if [ "$status" -eq 0 ]; then
  echo "PASS $label"
  rm -f -- "$img" "$log"
  trap - EXIT
  exit 0
fi

echo "FAIL $label (exit $status)"
echo "image: $img"
echo "log: $log"
tail -n 120 "$log" || true
trap - EXIT
exit "$status"
