#!/usr/bin/env bash
# Render the Homebrew formula for a release (EC-7933, AC6):
#   render-formula.sh X.Y.Z <SHA256SUMS>   prints Formula/ec-cli.rb on stdout
# Exits non-zero, printing nothing, if the version is malformed or any of the four archives has no
# exact line in SHA256SUMS. The template sits next to this script (and is mirrored beside it).
set -euo pipefail

die() { printf 'render-formula: %s\n' "$*" >&2; exit 1; }
[ $# -eq 2 ] || die "usage: $0 X.Y.Z <SHA256SUMS>"
version=$1 sums=$2
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "version '$version' is not X.Y.Z"
[ -f "$sums" ] || die "no such file: $sums"
tmpl=$(dirname "${BASH_SOURCE[0]}")/homebrew/ec-cli.rb.tmpl
[ -f "$tmpl" ] || die "no template at $tmpl"

args=(-e "s/@VERSION@/$version/g")
for target in aarch64-apple-darwin x86_64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl; do
  sum=$(awk -v n="ec-$target.tar.gz" '$2 == n { print $1; c++ } END { exit c != 1 }' "$sums") \
    || die "SHA256SUMS has no single line for ec-$target.tar.gz"
  [[ $sum =~ ^[0-9a-f]{64}$ ]] || die "malformed checksum for ec-$target.tar.gz"
  key=$(printf '%s' "$target" | tr 'a-z-' 'A-Z_')
  args+=(-e "s/@SHA_$key@/$sum/g")
done
sed "${args[@]}" "$tmpl"
