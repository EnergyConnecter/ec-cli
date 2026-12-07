# ec: the Energy Connect command-line client

`ec` is a single static binary for the Energy Connect public API. It also runs as a local MCP server for
Claude Desktop, Claude Code, Codex and Cursor (`ec mcp`). The full command reference is in
[`cli/README.md`](cli/README.md).

This repository is a read-only mirror. CI publishes it from the Energy Connect source tree, and the
Releases here carry the signed binaries. It does not take pull requests; see [CONTRIBUTING.md](CONTRIBUTING.md).

## Install

macOS and Linux (arm64 and x86_64):

```sh
curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/EnergyConnecter/ec-cli/main/install.sh | sh
```

or with Homebrew:

```sh
brew install energyconnecter/tap/ec-cli
```

The script installs `ec` into `~/.local/bin` (set `EC_INSTALL_DIR` to change it, `EC_VERSION=0.1.0` to pin a
release). It checks the archive against the release's `SHA256SUMS` and never asks for elevated privileges.
Windows: download `ec-x86_64-pc-windows-msvc.zip` from the [latest release](../../releases/latest). The Windows
build is not code-signed yet.

## Verify a download

`SHA256SUMS` comes from the same place as the archive, so it guards against a corrupt download, not against a
compromised release. For authenticity, check the build provenance with the GitHub CLI:

```sh
gh attestation verify ec-aarch64-apple-darwin.tar.gz --repo EnergyConnecter/ec-cli
```

The macOS binaries are signed with a Developer ID certificate and notarized by Apple, except in releases whose
notes say they are ad-hoc signed (0.1.0 is). An ad-hoc signed `ec` installed with Homebrew or the install script
runs as is, because neither marks the download as quarantined. If you download a macOS archive with a browser
instead, macOS blocks it the first time; run `xattr -d com.apple.quarantine ec` once after unpacking.

## Use

```sh
ec auth login      # reads your API key from a hidden prompt or stdin
ec --version
```

## Security and license

Report a vulnerability as described in [SECURITY.md](SECURITY.md). Apache License 2.0, see [LICENSE](LICENSE).
