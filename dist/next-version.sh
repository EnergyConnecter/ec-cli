#!/usr/bin/env bash
# Print the next release version.
#   next-version.sh <current> <patch|minor|major> [<other-version>...]
# The base is the highest of <current> and every <other-version> (the newest tag and the version in
# Cargo.toml may differ). Every input must be exactly X.Y.Z; anything else exits non-zero, printing
# nothing on stdout.
set -euo pipefail
[ $# -ge 2 ] || { echo "usage: next-version.sh <current> <patch|minor|major> [<other-version>...]" >&2; exit 2; }
cur=$1 kind=$2; shift 2
for v in "$cur" "$@"; do
  [[ $v =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] || { echo "not X.Y.Z: $v" >&2; exit 1; }
done
base=$(printf '%s\n' "$cur" "$@" | sort -t. -k1,1n -k2,2n -k3,3n | tail -1)
IFS=. read -r ma mi pa <<< "$base"
case $kind in
  patch) echo "$ma.$mi.$((pa + 1))" ;;
  minor) echo "$ma.$((mi + 1)).0" ;;
  major) echo "$((ma + 1)).0.0" ;;
  *) echo "bump must be patch, minor or major: $kind" >&2; exit 1 ;;
esac
