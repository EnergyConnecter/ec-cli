#!/usr/bin/env bash
# Self-test for next-version.sh. Run: bash dist/next-version.selftest.sh
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
fail=0
want() { # <expected> <args...>
  local exp=$1; shift
  local got; got=$("$here/next-version.sh" "$@" 2>/dev/null) || got="(exit $?)"
  if [ "$got" = "$exp" ]; then echo "ok   $*"; else echo "FAIL $*: want '$exp', got '$got'"; fail=1; fi
}
want 0.1.2 0.1.1 patch
want 0.2.0 0.1.1 minor
want 1.0.0 0.1.1 major
want 0.1.10 0.1.9 patch
want 0.1.4 0.1.1 patch 0.1.3
want 0.1.4 0.1.3 patch 0.1.1
want 0.11.0 0.9.9 minor 0.10.0 0.2.0
for bad in 1.2 v1.2.3 1.2.3-rc1 1.2.3.4 01.2.3 ''; do want "(exit 1)" "$bad" patch; done
want "(exit 1)" 1.2.3 patch 1.2
want "(exit 1)" 1.2.3 huge
want "(exit 2)" 1.2.3
exit $fail
