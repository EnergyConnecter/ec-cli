#!/usr/bin/env bash
# Selftest for the formula renderer and for the rules the workflows must keep: pinned actions, a
# read-only default token, the only write scopes, secrets read in one step, the head-of-main check,
# and the bump workflow's push. The workflow rules are checked on the real files AND on mutated
# copies that each break one rule, so each check is shown to fire.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/.." && pwd)
WF=$REPO/.github/workflows
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
N=0

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
pass() { N=$((N + 1)); }
assert_eq() { [ "$2" = "$3" ] || fail "$1: expected '$3', got '$2'"; pass; }

# ---- the formula ---------------------------------------------------------------------
TARGETS="aarch64-apple-darwin x86_64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl"
sums=$T/SHA256SUMS; : >"$sums"
for t in $TARGETS; do printf '%s  ec-%s.tar.gz\n' "$(printf '%s' "$t" | sha256sum | awk '{print $1}')" "$t" >>"$sums"; done
printf '%s  ec-windows.zip\n' "$(printf 'w' | sha256sum | awk '{print $1}')" >>"$sums"
F=$T/ec-cli.rb
"$HERE/render-formula.sh" 1.2.3 "$sums" >"$F" || fail "render failed on a complete SHA256SUMS"
has() { grep -Fq -- "$2" "$1" || fail "formula lacks: $2"; pass; }
has "$F" 'version "1.2.3"'
has "$F" 'conflicts_with "ec"'
grep -qxF '  test do' "$F" || fail "formula lacks a test do block"; pass
has "$F" 'ec --version'
assert_eq "no placeholder left" "$(grep -c '@[A-Z_0-9]*@' "$F" || true)" 0
assert_eq "four urls" "$(grep -c '^ *url "' "$F")" 4
assert_eq "four sha256" "$(grep -c '^ *sha256 "' "$F")" 4
for t in $TARGETS; do
  want=$(printf '%s' "$t" | sha256sum | awk '{print $1}')
  assert_eq "$t: its url, then its sha256" \
    "$(awk -v t="$t" '$0 ~ "download/v1.2.3/ec-" t "\\.tar\\.gz\"" { getline; print $2 }' "$F")" "\"$want\""
done
if command -v ruby >/dev/null 2>&1; then ruby -c "$F" >/dev/null || fail "formula is not valid ruby"; pass; fi

for t in $TARGETS; do
  grep -v "ec-$t.tar.gz" "$sums" >"$T/short" || true
  if "$HERE/render-formula.sh" 1.2.3 "$T/short" >"$T/out" 2>"$T/err"; then fail "missing $t checksum: expected a refusal"; fi
  [ ! -s "$T/out" ] || fail "missing $t checksum: partial formula on stdout"
  has "$T/err" "no single line for ec-$t.tar.gz"
done
sed 's/^[0-9a-f]*  ec-x86_64-apple-darwin/abc  ec-x86_64-apple-darwin/' "$sums" >"$T/bad"
if "$HERE/render-formula.sh" 1.2.3 "$T/bad" >/dev/null 2>"$T/err"; then fail "malformed checksum: expected a refusal"; fi
has "$T/err" "malformed checksum"
for v in "1.2" "v1.2.3" "1.2.3-rc1" ""; do
  if "$HERE/render-formula.sh" "$v" "$sums" >/dev/null 2>"$T/err"; then fail "version '$v': expected a refusal"; fi
  has "$T/err" "is not X.Y.Z"
done

# ---- workflow rules ----------------------------------------------------------
# Reads a workflow with awk over its fixed layout (jobs at 2 spaces, steps at 6, "- name:" first).
cat >"$T/sites.awk" <<'AWK'
# secret references: job<TAB>step<TAB>secret. Skips the boolean form `secrets.X != ''`.
BEGIN { job = "-"; step = "-"; q = "\047" }
/^jobs:/ { inj = 1; next }
inj && /^  [A-Za-z0-9_-]+:[ ]*$/ { job = $1; sub(":", "", job); step = "-"; next }
inj && /^      - name:/ { step = $0; sub(/^      - name:[ ]*/, "", step); next }
{
  line = $0
  while (match(line, /secrets\.[A-Za-z0-9_]+/)) {
    s = substr(line, RSTART + 8, RLENGTH - 8); rest = substr(line, RSTART + RLENGTH)
    if (rest !~ ("^[ ]*!=[ ]*" q q)) print job "\t" step "\t" s
    line = rest
  }
}
AWK
cat >"$T/perms.awk" <<'AWK'
# permission entries: job<TAB>"key: value"; job is "-" for the top-level block.
/^jobs:/ { inj = 1 }
/^permissions:/ { mode = "top"; next }
mode == "top" && /^  [a-z-]+:/ { x = $0; gsub(/^[ ]+|[ ]+$/, "", x); print "-\t" x; next }
mode == "top" && !/^  / { mode = "" }
inj && /^  [A-Za-z0-9_-]+:[ ]*$/ { job = $1; sub(":", "", job); mode = "" }
inj && /^    permissions:/ { mode = "job"; next }
mode == "job" && /^      [a-z-]+:/ { x = $0; gsub(/^[ ]+|[ ]+$/, "", x); print job "\t" x; next }
mode == "job" && !/^      / { mode = "" }
AWK

# step_body <workflow> <step name>: the lines of one step ("      - name:" starts it).
step_body() { awk -v n="$2" '/^      - name:/ { on = ($0 == "      - name: " n) } /^  [A-Za-z0-9_-]+:[ ]*$/ { on = 0 } on' "$1"; }

# job_body <workflow> <job>: the lines of one job.
# Exit 141 is SIGPIPE: `job_body | grep -q` stops reading at the first match, and under pipefail
# awk's next write would fail the rule on a body over its 4 KB buffer (sign is about 6 KB).
job_body() { awk -v j="$2" '/^  [A-Za-z0-9_-]+:[ ]*$/ { on = ($1 == j ":") } on' "$1" || [ $? = 141 ]; }

# check_all <dir holding ci.yml release.yml audit.yml bump.yml>: prints each violation, fails if
# there is one.
check_all() {
  local d=$1 bad=0 f line n
  v() { echo "violation: $*"; bad=1; }
  for f in "$d/ci.yml" "$d/release.yml" "$d/audit.yml" "$d/bump.yml"; do
    [ -f "$f" ] || { v "missing $f"; continue; }
    # every action pinned by a full 40-hex SHA
    n=0
    while IFS= read -r line; do
      n=$((n + 1))
      printf '%s\n' "$line" | grep -Eq 'uses: [^@ ]+@[0-9a-f]{40}( |$)' || v "$(basename "$f"): action not pinned by full SHA: $line"
    done < <(grep -E '^[ ]*(- )?uses:' "$f" || true)
    [ "$n" -gt 0 ] || v "$(basename "$f"): no actions found, the check read nothing"
    # every step is named, so a step-level secret is attributed to the right step
    [ "$(grep -cE '^      - [a-z]' "$f" | tr -d ' ')" = "$(grep -cE '^      - name:' "$f" | tr -d ' ')" ] || v "$(basename "$f"): a step has no name"
    # top-level permissions is exactly contents: read
    [ "$(awk -f "$T/perms.awk" "$f" | awk -F'\t' '$1 == "-"')" = "$(printf -- '-\tcontents: read')" ] \
      || v "$(basename "$f"): top-level permissions is not exactly 'contents: read'"
    grep -qE '^concurrency:' "$f" || v "$(basename "$f"): no concurrency group"
    # no secret in a job-level or workflow-level env
    awk -f "$T/sites.awk" "$f" | awk -F'\t' '$2 == "-" { print "violation: '"$(basename "$f")"': secret " $3 " is read at job or workflow level, not in a step" }' | grep . && bad=1 || true
  done
  # write scopes: every `: write` anywhere is publish's contents or attest's two
  local writes; writes=$({ for f in "$d"/*.yml; do awk -f "$T/perms.awk" "$f" | grep ': write$' | sed "s|^|$(basename "$f")\t|" || true; done; } | sort)
  [ "$writes" = "$(printf 'release.yml\tattest\tattestations: write\nrelease.yml\tattest\tid-token: write\nrelease.yml\tpublish\tcontents: write')" ] \
    || v "write scopes are not exactly publish:contents and attest:id-token+attestations: $(printf '%s' "$writes" | tr '\n\t' ' |')"
  # secrets: which job or step may read which
  local job step sec
  while IFS=$'\t' read -r job step sec; do
    case $sec in
      MACOS_CERT_P12_BASE64 | MACOS_CERT_PASSWORD | APPLE_API_KEY_P8 | APPLE_API_KEY_ID | APPLE_API_ISSUER_ID)
        [ "$job" = sign ] || v "release.yml: $sec read in job '$job', only sign may" ;;
      TAP_DEPLOY_KEY) [ "$job" = homebrew ] || v "release.yml: TAP_DEPLOY_KEY read in job '$job', only homebrew may" ;;
      *) v "release.yml: unexpected secret $sec" ;;
    esac
  done < <(awk -f "$T/sites.awk" "$d/release.yml")
  while IFS=$'\t' read -r job step sec; do
    [ "$sec" = RELEASE_DEPLOY_KEY ] && [ "$job" = bump ] && [ "$step" = "Push main and the tag" ] || v "bump.yml: secret $sec read in job '$job' step '$step', only RELEASE_DEPLOY_KEY in the bump job's 'Push main and the tag' is allowed"
  done < <(awk -f "$T/sites.awk" "$d/bump.yml")
  [ "$(awk -f "$T/sites.awk" "$d/bump.yml" | wc -l | tr -d ' ')" -ge 1 ] || v "bump.yml: the deploy key is not read anywhere"
  # release.yml: head-of-main check, tag trigger
  grep -q 'refs/heads/main' "$d/release.yml" && grep -q '= "\$GITHUB_SHA"' "$d/release.yml" || v "release.yml: no GITHUB_SHA == head of main check"
  grep -qF "tags: ['v*']" "$d/release.yml" || v "release.yml: not triggered by v* tags"
  # bump.yml: dispatch only, main only, in environment release, no compiler, git and ssh by absolute path
  local bump=$d/bump.yml bj ps
  [ "$(awk '/^on:/ { o = 1; next } /^[a-z]/ { o = 0 } o && /^  [a-z_]+:/' "$bump")" = "  workflow_dispatch:" ] || v "bump.yml: has a trigger besides workflow_dispatch"
  bj=$(job_body "$bump" bump)
  [ -n "$bj" ] || v "bump.yml: no bump job"
  printf '%s\n' "$bj" | grep -qxF "    if: github.ref == 'refs/heads/main'" || v "bump.yml: no github.ref == refs/heads/main check on the bump job"
  [ "$(grep -c '^    environment:' "$bump")" = 1 ] && printf '%s\n' "$bj" | grep -qxF '    environment: release' \
    || v "bump.yml: the bump job must run in environment release"
  printf '%s\n' "$bj" | grep -qE '(^|[^a-z_])cargo|rustup' && v "bump.yml: the bump job must run no cargo or rustup"
  ps=$(step_body "$bump" "Push main and the tag")
  [ -n "$ps" ] || v "bump.yml: no 'Push main and the tag' step"
  printf '%s\n' "$ps" | grep -qxF '          GIT=/usr/bin/git' && printf '%s\n' "$ps" | grep -qF 'GIT_SSH_COMMAND="/usr/bin/ssh ' \
    || v "bump.yml: the push step must call git and ssh by absolute path"
  printf '%s\n' "$ps" | grep -qE '^          (git|ssh) ' && v "bump.yml: the push step calls git or ssh through PATH"
  printf '%s\n' "$ps" | grep -qF -- '--atomic' || v "bump.yml: the push of main and the tag must be atomic"
  grep -qE '^    timeout-minutes: 10$' "$bump" || v "bump.yml: no 10 minute timeout"
  # Three approvals: `release` (the reviewer) holds every secret, and only sign, publish and homebrew name it.
  local r=$d/release.yml j body
  [ "$(grep -c '^    environment:' "$r")" = 3 ] || v "release.yml: exactly 3 jobs may name an environment"
  for j in sign publish homebrew; do
    job_body "$r" "$j" | grep -qxF '    environment: release' || v "release.yml: $j must run in environment release"
  done
  [ "$(grep -c 'release-secrets' "$r")" = 0 ] || v "release.yml: release-secrets must not exist, a no-reviewer environment is not a gate"
  [ "$(grep -c 'secrets-check' "$r")" = 0 ] || v "release.yml: the secrets-check job must not exist"
  for j in preflight build attest publish smoke; do
    job_body "$r" "$j" | grep -qE 'secrets\.' && v "release.yml: the $j job must not reference secrets."
  done
  job_body "$r" publish | grep -qE '^    needs: .*attest' || v "release.yml: publish must need attest, which needs sign"
  job_body "$r" attest | grep -qE '^    needs: .*sign' || v "release.yml: attest must need sign"
  # A manual run is a signing dry run: nothing after sign may run unless a tag was pushed.
  grep -qE '^  workflow_dispatch:' "$r" || v "release.yml: no workflow_dispatch dry run"
  for j in attest publish homebrew; do
    job_body "$r" "$j" | grep -qxF "    if: github.event_name == 'push'" || v "release.yml: $j must run on a tag push only"
  done
  job_body "$r" preflight | grep -qF '"$GITHUB_REF" = refs/heads/main' || v "release.yml: a dry run must be refused off main"
  # The sign job runs on macOS /bin/bash 3.2 (the dry run of 2026-12-08 died on mapfile, exit 127).
  job_body "$r" sign | grep -qE '\b(mapfile|readarray)\b|declare -A' && v "release.yml: the sign job runs on bash 3.2: no mapfile, readarray or declare -A"
  # download-artifact drops the mode: sign must chmod each ec before codesign and tar.
  local cm co
  cm=$(job_body "$r" sign | grep -n 'chmod 755 "$dir/ec"' | head -1 | cut -d: -f1)
  co=$(job_body "$r" sign | grep -n 'codesign --force' | head -1 | cut -d: -f1)
  [ -n "$cm" ] && [ -n "$co" ] && [ "$cm" -lt "$co" ] || v "release.yml: sign must chmod 755 each ec before codesign"
  # Each signing step runs on exactly one MACOS_SIGNING value, and an unknown value fails.
  body=$(job_body "$r" sign)
  printf '%s\n' "$body" | grep -A1 -xF '      - name: Sign, notarize and package' | grep -qxF "        if: vars.MACOS_SIGNING != 'adhoc'" \
    || v "release.yml: the Developer ID step must run only when MACOS_SIGNING is not adhoc"
  printf '%s\n' "$body" | grep -A1 -xF '      - name: Ad-hoc sign and package' | grep -qxF "        if: vars.MACOS_SIGNING == 'adhoc'" \
    || v "release.yml: the ad-hoc step must run only when MACOS_SIGNING is adhoc"
  printf '%s\n' "$body" | grep -qF "MACOS_SIGNING must be unset or 'adhoc'" || v "release.yml: an unknown MACOS_SIGNING value must fail"
  # Build runs untrusted build scripts: no environment, no secret. The secret jobs run no compiler.
  body=$(job_body "$r" build)
  printf '%s\n' "$body" | grep -qE '^    environment:|secrets\.' && v "release.yml: the build job must have no environment and no secret"
  for j in sign homebrew publish; do
    job_body "$r" "$j" | grep -qE '(^|[^a-z_])cargo|rustup' && v "release.yml: the $j job must run no cargo or rustup"
  done
  grep -qF '/home/linuxbrew/.linuxbrew/bin/brew shellenv' "$r" || v "release.yml: the smoke job does not put Homebrew on PATH on Linux"
  body=$(job_body "$r" homebrew)
  printf '%s\n' "$body" | grep -qF 'GIT_SSH_COMMAND="/usr/bin/ssh ' && printf '%s\n' "$body" | grep -qxF '          GIT=/usr/bin/git' \
    || v "release.yml: homebrew must call git and ssh by absolute path"
  printf '%s\n' "$body" | grep -qE '^          (git|ssh) ' && v "release.yml: homebrew calls git or ssh through PATH"
  [ "$bad" = 0 ]
}

OUT=$(check_all "$WF" 2>&1) || { printf '%s\n' "$OUT" >&2; fail "the real workflows break a rule"; }
pass

# mutant <desc> <file: ci.yml|release.yml|audit.yml|bump.yml> <sed expr> <phrase>: break one rule in
# a copy and require check_all to refuse with that phrase.
mutant() {
  local desc=$1 file=$2 expr=$3 phrase=$4 m=$T/mut
  rm -rf "$m"; mkdir -p "$m"; cp "$WF"/*.yml "$m/"
  sed "$expr" "$m/$file" >"$m/$file.new" && mv "$m/$file.new" "$m/$file"
  if cmp -s "$m/$file" "$WF/$file"; then fail "$desc: the mutation changed nothing"; fi
  if OUT=$(check_all "$m" 2>&1); then fail "$desc: check_all passed a broken workflow"; fi
  printf '%s' "$OUT" | grep -Fq -- "$phrase" || { printf '%s\n' "$OUT" >&2; fail "$desc: refused, but without '$phrase'"; }
  pass
}
mutant "action pinned by tag" ci.yml '0,/@3d3c42e5aac5ba805825da76410c181273ba90b1/s//@v7/' "not pinned by full SHA"
mutant "short sha" release.yml '0,/@cf430e030ddbb5b0abf93d22962f4752f3646cd9/s//@cf430e0/' "not pinned by full SHA"
mutant "top-level permissions widened" audit.yml '0,/^  contents: read$/s//  contents: write/' "top-level permissions is not exactly"
mutant "top-level permissions gains a scope" ci.yml 's/^  contents: read$/&\n  packages: read/' "top-level permissions is not exactly"
mutant "write scope on another job" release.yml 's/^      contents: write$/&\n      id-token: write/' "write scopes are not exactly"
mutant "contents: write on attest" release.yml 's/^      attestations: write$/&\n      contents: write/' "write scopes are not exactly"
mutant "write scope in ci" ci.yml 's/^    timeout-minutes: 30$/&\n    permissions:\n      contents: write/' "write scopes are not exactly"
mutant "tap key in a job-level env" release.yml 's/^    timeout-minutes: 45$/&\n    env:\n      K: ${{ secrets.TAP_DEPLOY_KEY }}/' "read at job or workflow level"
mutant "signing key read in the wrong job" release.yml 's/^          GH_TOKEN: ${{ github.token }}$/&\n          K: ${{ secrets.APPLE_API_KEY_P8 }}/' "only sign may"
mutant "tap key read in the sign job" release.yml 's/^          TEAM_ID: ${{ vars.APPLE_TEAM_ID }}$/&\n          K: ${{ secrets.TAP_DEPLOY_KEY }}/' "only homebrew may"
mutant "an unlisted secret" release.yml 's/^          TEAM_ID: ${{ vars.APPLE_TEAM_ID }}$/&\n          K: ${{ secrets.SOMETHING_ELSE }}/' "unexpected secret"
mutant "ad-hoc step runs unconditionally" release.yml "/^        if: vars.MACOS_SIGNING == 'adhoc'\$/d" "the ad-hoc step must run only when"
mutant "Developer ID step skipped when signing is on" release.yml "s/^        if: vars.MACOS_SIGNING != 'adhoc'\$/        if: false/" "the Developer ID step must run only when"
mutant "bash 4 builtin in the sign job" release.yml 's/^          search=()$/          mapfile -t search < \/dev\/null/' 'runs on bash 3.2'
mutant "unknown MACOS_SIGNING accepted" release.yml "/MACOS_SIGNING must be unset or 'adhoc'/d" "an unknown MACOS_SIGNING value must fail"
mutant "head-of-main check removed" release.yml '/refs\/heads\/main/d' "no GITHUB_SHA == head of main check"
mutant "brew not put on PATH on Linux" release.yml '/brew shellenv/d' "does not put Homebrew on PATH"
mutant "environment on the build job" release.yml 's/^    timeout-minutes: 30$/&\n    environment: release/' "exactly 3 jobs may name an environment"
mutant "secret in the build job" release.yml 's/^    timeout-minutes: 30$/&\n    env:\n      K: ${{ secrets.TAP_DEPLOY_KEY }}/' "build job must have no environment and no secret"
mutant "cargo in the sign job" release.yml '/kcpw=$(uuidgen)/s/$/\n          cargo build/' "sign job must run no cargo"
mutant "rustup in the homebrew job" release.yml 's/^          GIT=\/usr\/bin\/git$/&\n          rustup show/' "homebrew job must run no cargo"
mutant "cargo in the publish job" release.yml 's/^          gh release create/          cargo build \&\& gh release create/' "publish job must run no cargo"
mutant "homebrew calls git through PATH" release.yml 's/^          GIT=\/usr\/bin\/git$/          GIT=git/' "homebrew must call git and ssh by absolute path"
mutant "sign loses its chmod" release.yml '/chmod 755 "$dir\/ec"/d' "sign must chmod 755 each ec before codesign"
mutant "sign chmods after codesign" release.yml 's/^            chmod 755 "$dir\/ec"$/            : late/;s/^            codesign --verify --strict --verbose=2 "$dir\/ec"$/&\n            chmod 755 "$dir\/ec"/' "sign must chmod 755 each ec before codesign"
mutant "a fourth job names the environment" release.yml '0,/^    timeout-minutes: 10$/s//&\n    environment: release/' "exactly 3 jobs may name an environment"
mutant "publish loses the environment" release.yml '/^  publish:$/,/^    environment: release$/s/^    environment: release$/    environment: other/' "publish must run in environment release"
mutant "homebrew loses the environment" release.yml '/^  homebrew:$/,/^    environment: release$/s/^    environment: release$/    environment: other/' "homebrew must run in environment release"
mutant "the release-secrets environment returns" release.yml 's/^    environment: release$/    environment: release-secrets/' "release-secrets must not exist"
mutant "a secrets-check job returns" release.yml 's/^  build:$/  secrets-check:\n    runs-on: ubuntu-24.04\n  build:/' "secrets-check job must not exist"
mutant "secret read in preflight" release.yml '0,/^          TAG: ${{ github.ref_name }}$/s//&\n          K: ${{ secrets.TAP_DEPLOY_KEY }}/' "preflight job must not reference secrets."
mutant "secret read in publish" release.yml 's/^          GH_TOKEN: ${{ github.token }}$/&\n          K: ${{ secrets.APPLE_API_KEY_ID }}/' "publish job must not reference secrets."
mutant "secret read in smoke" release.yml 's/^          HOMEBREW_NO_AUTO_UPDATE: .1.$/&\n          K: ${{ secrets.TAP_DEPLOY_KEY }}/' "smoke job must not reference secrets."
mutant "publish stops waiting for attest" release.yml 's/^    needs: \[preflight, attest\]$/    needs: [preflight]/' "publish must need attest"
mutant "attest stops waiting for sign" release.yml 's/^    needs: \[build, sign\]$/    needs: [build]/' "attest must need sign"
mutant "release loses its concurrency group" release.yml '/^concurrency:/,/^  cancel-in-progress/d' "no concurrency group"
mutant "publish runs on a dry run" release.yml '/^  publish:$/,/^    runs-on:/{/^    if: github.event_name == .push.$/d}' "publish must run on a tag push only"
mutant "attest runs on a dry run" release.yml '/^  attest:$/,/^    runs-on:/{/^    if: github.event_name == .push.$/d}' "attest must run on a tag push only"
mutant "homebrew runs on a dry run" release.yml '/^  homebrew:$/,/^    runs-on:/{/^    if: github.event_name == .push.$/d}' "homebrew must run on a tag push only"
mutant "dry run allowed off main" release.yml '/a dry run runs on main only/d' "refused off main"
mutant "an unnamed step" ci.yml 's/^      - name: Format$/      - run: true\n      - name: Format/' "a step has no name"

mutant "bump action pinned by tag" bump.yml '0,/@3d3c42e5aac5ba805825da76410c181273ba90b1/s//@v7/' "not pinned by full SHA"
mutant "bump permissions widened" bump.yml 's/^  contents: read$/  contents: write/' "top-level permissions is not exactly"
mutant "bump loses its concurrency group" bump.yml '/^concurrency:/,/^  cancel-in-progress/d' "no concurrency group"
mutant "bump has an unnamed step" bump.yml 's/^      - name: Commit and tag$/      - run: true\n      - name: Commit and tag/' "a step has no name"
mutant "deploy key read in another bump step" bump.yml '0,/^          BUMP: ${{ inputs.bump }}$/s//&\n          K: ${{ secrets.RELEASE_DEPLOY_KEY }}/' "only RELEASE_DEPLOY_KEY in the bump job"
mutant "deploy key in a job-level env" bump.yml 's/^    timeout-minutes: 10$/&\n    env:\n      K: ${{ secrets.RELEASE_DEPLOY_KEY }}/' "read at job or workflow level"
mutant "bump reads another secret" bump.yml 's/^          RELEASE_DEPLOY_KEY: ${{ secrets.RELEASE_DEPLOY_KEY }}$/&\n          K: ${{ secrets.TAP_DEPLOY_KEY }}/' "bump.yml: secret TAP_DEPLOY_KEY"
mutant "bump loses its ref check" bump.yml "/if: github.ref == 'refs\/heads\/main'/d" "no github.ref"
mutant "bump leaves its environment" bump.yml 's/^    environment: release$/    environment: other/' "must run in environment release"
mutant "bump gains a push trigger" bump.yml 's/^  workflow_dispatch:$/  push:\n  workflow_dispatch:/' "besides workflow_dispatch"
mutant "cargo in the bump job" bump.yml 's/^          git tag -a .*$/&\n          cargo update/' "bump job must run no cargo"
mutant "rustup in the bump job" bump.yml 's/^          git config user.name .*$/&\n          rustup show/' "bump job must run no cargo"
mutant "push calls git through PATH" bump.yml 's/^          GIT=\/usr\/bin\/git$/          GIT=git/' "absolute path"
mutant "push calls ssh through PATH" bump.yml 's/GIT_SSH_COMMAND="\/usr\/bin\/ssh /GIT_SSH_COMMAND="ssh /' "absolute path"
mutant "push is not atomic" bump.yml 's/ --atomic//' "must be atomic"
mutant "bump loses its timeout" bump.yml '/^    timeout-minutes: 10$/d' "no 10 minute timeout"

echo "workflows.selftest: $N checks passed"
