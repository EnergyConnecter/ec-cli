# Contributing

Pull requests are welcome. For a larger change, open an issue first so we can agree on the approach.

## Build and test

The crate lives in `cli/`. The checks below are the ones CI runs; run them from `cli/` before you open a
pull request:

```sh
cd cli
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

The toolchain is pinned in `cli/rust-toolchain.toml`. If you change a workflow or a script in `dist/`, also run
`bash dist/workflows.selftest.sh` and `bash dist/next-version.selftest.sh` from the repository root.

## The contract files

`contract/openapi.public.json` and `contract/tools.json` are generated from the Energy Connect API and are
updated by automated "API: ..." pull requests. Do not edit them by hand: a hand edit is overwritten by the
next update. If the API itself needs to change, say so in an issue.

## Releases

Maintainers cut a release with the bump workflow. It raises the version, tags it and starts the release
workflow, which builds, signs and publishes the binaries. A pull request should not change the version.

## Bugs and security

Report a bug in a GitHub issue, or email **support@energyconnecter.ai**, with the output of `ec --version` and
what you ran. For a security problem, follow [SECURITY.md](SECURITY.md) and do not open a public issue.
