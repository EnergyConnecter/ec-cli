#!/bin/sh
# Install the Energy Connect CLI (`ec`).
#
#   curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/EnergyConnecter/ec-cli/main/install.sh | sh
#
# Env: EC_VERSION (X.Y.Z, default the latest release), EC_INSTALL_DIR (default $HOME/.local/bin).
# It downloads the archive and SHA256SUMS from the GitHub Release, checks the archive against the
# line that names it exactly, and copies `ec` into the install directory. It never asks for
# elevated privileges. The checksum comes from the same place as the archive, so it guards against
# a corrupt download, not a compromised release: use `gh attestation verify` for that (see README).
# The whole script sits in main() so a truncated download runs nothing.

main() {
  set -eu
  base="https://github.com/EnergyConnecter/ec-cli/releases"

  die() { printf 'ec install: %s\n' "$*" >&2; exit 1; }

  # POSIX sh: a case pattern, not grep, so a newline in the value cannot slip past a line match.
  valid_version() {
    case $1 in '' | *[!0-9.]* | .* | *.) return 1 ;; esac
    old=$IFS; IFS=.; set -f; set -- $1; set +f; IFS=$old
    [ $# -eq 3 ] && [ -n "$1" ] && [ -n "$2" ] && [ -n "$3" ]
  }

  fetch() { # fetch <url> <file>
    curl --proto '=https' --tlsv1.2 -fsSL -o "$2" "$1" || die "download failed: $1"
  }

  case "$(uname -s)/$(uname -m)" in
    Darwin/arm64) target=aarch64-apple-darwin ;;
    Darwin/x86_64) target=x86_64-apple-darwin ;;
    Linux/x86_64 | Linux/amd64) target=x86_64-unknown-linux-musl ;;
    Linux/aarch64 | Linux/arm64) target=aarch64-unknown-linux-musl ;;
    *) die "unsupported platform: $(uname -s) $(uname -m)" ;;
  esac

  if [ -n "${EC_VERSION+x}" ]; then
    valid_version "$EC_VERSION" || die "EC_VERSION must look like 1.2.3"
    url="$base/download/v$EC_VERSION"
  else
    url="$base/latest/download"
  fi

  if command -v sha256sum >/dev/null 2>&1; then
    sha() { sha256sum "$1" | awk '{print $1}'; }
  elif command -v shasum >/dev/null 2>&1; then
    sha() { shasum -a 256 "$1" | awk '{print $1}'; }
  else
    die "need sha256sum or shasum to check the download"
  fi

  dir=${EC_INSTALL_DIR:-$HOME/.local/bin}
  if [ -d "$dir" ] && [ ! -w "$dir" ]; then die "$dir is not writable"; fi

  archive="ec-$target.tar.gz"
  tmp=$(mktemp -d) || die "cannot make a temp dir"
  trap 'rm -rf "$tmp"' EXIT INT TERM

  fetch "$url/SHA256SUMS" "$tmp/SHA256SUMS"
  fetch "$url/$archive" "$tmp/$archive"

  # The line's name must be exactly the archive name, and there must be exactly one.
  want=$(awk -v n="$archive" '$2 == n { print $1; c++ } END { exit c != 1 }' "$tmp/SHA256SUMS") \
    || die "SHA256SUMS has no single line for $archive"
  case $want in *[!0-9a-f]* | '') die "SHA256SUMS has a malformed checksum for $archive" ;; esac
  [ "${#want}" -eq 64 ] || die "SHA256SUMS has a malformed checksum for $archive"
  got=$(sha "$tmp/$archive") || die "could not checksum $archive"
  [ "$got" = "$want" ] || die "checksum mismatch for $archive: expected $want, got $got"

  tar -xzf "$tmp/$archive" -C "$tmp" ec || die "could not unpack $archive"
  [ -f "$tmp/ec" ] || die "$archive holds no ec binary"

  mkdir -p "$dir" || die "cannot create $dir"
  cp "$tmp/ec" "$dir/.ec.$$" || die "cannot write to $dir"
  chmod 755 "$dir/.ec.$$"
  mv -f "$dir/.ec.$$" "$dir/ec"

  printf 'installed ec to %s/ec\n' "$dir"
  case ":$PATH:" in
    *":$dir:"*) ;;
    *) printf 'add it to your PATH:  export PATH="%s:$PATH"\n' "$dir" ;;
  esac
}

main "$@"
