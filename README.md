# ec: the Energy Connect command-line client

`ec` is a single static binary for the Energy Connect public API. It also runs as a local MCP server for
Claude Desktop, Claude Code, Codex and Cursor (`ec mcp`). The full command reference is in
[`cli/README.md`](cli/README.md).

## Set up with your AI agent

Paste this into Claude Code, Codex, Cursor or any coding agent that can run shell commands:

```text
Set up the Energy Connect `ec` command-line client on this machine.

1. Install it. On macOS or Linux with Homebrew: `brew install energyconnecter/tap/ec-cli`. Otherwise run
   `curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/EnergyConnecter/ec-cli/main/install.sh | sh`.
   Check it with `ec --version`.
2. Ask me to create an API key in the Energy Connect portal under Settings > Integrations > API Access.
   Use a sandbox (ec_test_) key unless I say I want live data.
3. Do not ask for the key, and do not run the login yourself. Tell me to run `ec auth login` in my own
   terminal and paste the key at its hidden prompt. Never put the key in a command line, a file or this chat.
4. When I say I am done, run `ec auth status` and tell me the company and key type it shows. If it fails,
   show me the error and stop.
5. Then give yourself access, whichever fits this tool: run `ec skill --agents` and add its output to this
   project's agent instructions file (AGENTS.md or CLAUDE.md), or configure `ec mcp` as an MCP server
   (command `ec`, args `mcp`; add `--sandbox` for a sandbox key). Ask me which I prefer if both would work.
6. Read `ec skill` before you run any command that writes. Preview first and get my explicit yes for each
   write.
```

## Install

macOS and Linux (arm64 and x86_64):

```sh
curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/EnergyConnecter/ec-cli/main/install.sh | sh
```

or with Homebrew:

```sh
brew install energyconnecter/tap/ec-cli
```

The script installs `ec` into `~/.local/bin` (set `EC_INSTALL_DIR` to change it, `EC_VERSION=0.1.3` to pin a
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
notes say they are ad-hoc signed. An ad-hoc signed `ec` installed with Homebrew or the install script
runs as is, because neither marks the download as quarantined. If you download a macOS archive with a browser
instead, macOS blocks it the first time; run `xattr -d com.apple.quarantine ec` once after unpacking.

## Use

```sh
ec auth login      # reads your API key from a hidden prompt or stdin
ec --version
```

## Contributing

Pull requests are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for how to build, test and propose a change.

## Security and license

Report a vulnerability as described in [SECURITY.md](SECURITY.md). Apache License 2.0, see [LICENSE](LICENSE).
