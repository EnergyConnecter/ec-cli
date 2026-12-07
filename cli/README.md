# ec: the Energy Connect CLI

A single static binary for the Energy Connect public API (`/v1/public`). It is driven by the shared tool
catalog `backend/agent-tools/tools.json`, which is compiled in, so the CLI and `ec mcp` cannot drift apart.

Slice 1 (EC-4303): auth, the read commands and `ec orders create`. Slice B (EC-7825): `ec bids list` and the
four destructive commands, each previewed first and then confirmed. Slice C (EC-7826): the five carrier
writes, bid, accept, dispatch, pick up and deliver. Released binaries live on the public mirror, EnergyConnecter/ec-cli (EC-7827; see Install a release).

## Install a release

```
curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/EnergyConnecter/ec-cli/main/install.sh | sh
brew install energyconnecter/tap/ec-cli
```

The script checks the archive against `SHA256SUMS` and installs `ec` into `~/.local/bin` (`EC_INSTALL_DIR`
changes it, `EC_VERSION` pins a release), without elevated privileges. The checksum guards against a corrupt
download. To check that a release is authentic, run `gh attestation verify <archive> --repo EnergyConnecter/ec-cli`.
The public repository is a mirror that CI publishes from this directory.

## Install from source

```
cd cli
cargo build --release          # target/release/ec
```

Start-up and memory are measured, not assumed: `ec --version` answers from argv before clap or the catalog
is touched; CI builds `x86_64-unknown-linux-musl`, checks the binary is static and at most 8 MiB, and runs
`cargo test --release --test perf -- --ignored` against it.

## Sign in

```
ec auth login                 # hidden prompt, or pipe the key on stdin; stored under profile "default"
ec auth login --sandbox       # an ec_test_ key, stored under profile "sandbox"
ec auth login --profile work
```

`ec auth login` calls `GET /me` and stores the key only on a 200. A key that does not start with `ec_live_`
or `ec_test_`, or that the API refuses, stores nothing and exits 3. There is no `--key` flag, so the key
never lands in shell history or the process list.

- The key goes to the OS keychain: service `energyconnect-cli`, account = profile name.
- With no keychain (a headless Linux box), nothing is stored and the command exits 3. Set `EC_API_KEY`, or pass
  `--insecure-storage` to keep the key in `$XDG_CONFIG_HOME/ec/config.json` (`%APPDATA%\ec\config.json` on
  Windows), mode 0600, with a warning.
- `EC_KEYCHAIN=off` stops `ec` reading or writing the OS keychain. `ec auth logout` still deletes the profile's
  keychain entry.
- `EC_KEYCHAIN_SERVICE` is a test hook, not a user setting. It is honoured only when it starts with
  `energyconnect-cli` or `ec-test-`; any other value is ignored. The tests always set it to a throwaway
  `ec-test-...` value, so a test run never touches your own entries.
- `ec auth status [--json]` shows the company, roles, key prefix, scopes and the sandbox flag.
- `ec auth logout [--profile NAME]` removes the keychain entry and the profile.

The key comes from, in order: `EC_API_KEY`, the selected profile (`--profile`, `--sandbox`, or `EC_PROFILE`),
then `default`. With `--sandbox`, a key that is not `ec_test_` exits 3 before any request.

`EC_API_URL` and `--api-url` change the API base URL: `https://` anywhere, `http://` only for `localhost`,
`127.0.0.1` and `[::1]`. Anything else exits 2 before a request. A non-default host is printed on stderr.

## Commands

Every command's `--help` shows the catalog tool's title, description and result notice. Flags come from the
tool's input schema: each top-level scalar property is a `--kebab-case` flag; enums, integers, numbers and
booleans are checked before any request.

| Command | Tool |
| --- | --- |
| `ec auth status` | `whoami` |
| `ec partners find` | `find_partner` |
| `ec locations list` | `list_locations` |
| `ec orders list` | `list_orders` |
| `ec orders get <id>` | `get_order` |
| `ec orders create -f order.json` | `create_order` |
| `ec prices rack` | `get_rack_prices` |
| `ec prices spot` | `get_supplier_spot_prices` |
| `ec loads list` | `list_load_board` |
| `ec loads bid <id> --rate R` | `bid_on_load` |
| `ec loads accept <id> [--eta T] [--erp-id E]` | `accept_load` |
| `ec loads dispatch <id> [--driver-name N] [--driver-phone P] [--driver-email E] [--channels sms,email] [--self-dispatch]` | `dispatch_load` |
| `ec loads pickup <id> -f pickup.json` | `confirm_pickup` |
| `ec loads deliver <id> --gallons-delivered G` | `submit_delivery` |
| `ec invoices list` | `list_invoices` |
| `ec invoices get <id>` | `get_invoice` |
| `ec invoices pdf <id> [--output PATH] [--force]` | `get_invoice_pdf` |
| `ec bids list <orderId>` | `list_bids` |
| `ec orders cancel <id> [--reason R]` | `cancel_order` (confirm flow) |
| `ec bids accept <orderId> --bid-id <bidId>` | `accept_bid` (confirm flow) |
| `ec invoices issue <id>` | `issue_invoice` (confirm flow) |
| `ec invoices mark-paid <id> [--paid-at T] [--notes N]` | `mark_invoice_paid` (confirm flow) |

- `--json`: a list prints `{"untrusted_data": {items, page, pageSize, hasMore, total}}`, whichever envelope the
  endpoint uses; a single read prints `{"untrusted_data": <data>}`. Without it, a table (control characters in
  API text are stripped).
- `--page N --page-size N` pass through. `--all` loops while `hasMore` is true (at most 1000 pages) and, with
  `--json`, prints one JSON line per page.
- Every write command (`ec orders create` and the five carrier writes: `-f file.json`, `-f -` reads stdin) takes scalar flags that override the file's keys. It
  sends an `Idempotency-Key`: `--idempotency-key` (16-200 characters of `A-Za-z0-9_-`) or a random one,
  printed on stderr and, with `--json`, as `idempotencyKey`. After a timeout, re-run with the same key.
- `--dry-run` on a write command sends nothing and needs no key. It validates the body against the tool's input
  schema, prints the request with `X-API-Key: [REDACTED]`, and exits 0; an invalid body prints each error
  with its JSON path and exits 2.

## Confirm flow

`cancel_order`, `accept_bid`, `issue_invoice` and `mark_invoice_paid` cannot be undone. The public API has no
confirm step, so `ec_core` keeps the safety model on the client (catalog `confirmation: preview_token`):

1. Run the command with no confirm flag. It sends one `GET` (the order, the invoice, or for `ec bids accept`
   the order's bids), writes nothing, prints the preview and a `confirmToken`, and exits **8**. For
   `ec bids accept` the preview is a table of every bid with `*` on the one being accepted; a `--bid-id` that
   is not among them exits 4 and issues no token.
2. Run it again with `--confirm-token <token>`. It reads the record again (one more `GET`). If the token is
   valid for exactly these arguments and the record is the one that was previewed, it sends the write once
   and exits 0. Otherwise nothing is written: a new preview is printed and the exit code is 8 with
   `CONFIRM_TOKEN_EXPIRED`, `CONFIRM_TOKEN_MISMATCH` or `CONFIRM_TOKEN_MALFORMED` on stderr, or
   `CONFIRM_PREVIEW_CHANGED` when the order, invoice or bids changed since the preview (a carrier re-countered,
   a draft was edited). After `CONFIRM_PREVIEW_CHANGED`, show the new preview to the user again before
   confirming with the new token.
3. `--yes` makes both calls in one run, with no prompt (`--yes` with `--confirm-token` exits 2). Before it
   writes, it prints the preview and `ec: idempotency key <key>` on stderr, so a run that times out can be
   sent again with `--confirm-token` and the same key. Stdout is unchanged: the write's answer. With stdin and
   stderr both terminals and `--json` off, a bare run prints the preview on stderr and asks `<title>? [y/N]`;
   anything but `y` writes nothing and exits 8. With stdout redirected the prompt still works, because the
   preview is on stderr; if stderr is not a terminal, there is no prompt (exit 8, preview on stdout).

The token is `ect1.<expiry>.<previewDigest>.<hmac>`: an HMAC-SHA256, keyed from the API key, over the API URL,
the tool, the arguments (without the token), the SHA-256 of the record that was previewed, and the expiry. It
is valid for 5 minutes and nothing is stored on the server. The digest leaves out signed-URL keys (`url`,
and anything ending in `Url` or `URL`, such as `documents[].fileUrl`), which the API signs again on every read.
For `ec bids accept` it covers the selected bid only, so a new bid or a change to another bid does not void
the confirm; the preview still shows every bid.
The write's `Idempotency-Key` is derived from the token, so a retry of the same confirm (after a timeout)
carries the same key and the API replays the first answer instead of acting twice. A token sent again after
its write landed does not reach the API as a second write: the confirm reads the record first, sees the new
status, and refuses with exit 8 `CONFIRM_PREVIEW_CHANGED`. Nothing is written twice. A different
`Idempotency-Key` from the library caller never overrides the token's.

**What the token proves:** these exact arguments were previewed with this key within the last 5 minutes. It
does not prove that a person saw the preview. A program that holds the key can mint a token, pass `--yes`, or
type `y` on a pseudo-terminal. The control for agents is the flow in `SKILL.md`: preview, show the user, get a
yes, then confirm with the token. The token also appears in shell history; without the key it is useless, and
it expires.

- The bid tables (`ec bids list`, and the `ec bids accept` preview) show `id`, `status`, `rate`, `pricing`,
  `serviceFee`, `counterRate`, `needsReconfirmation`, the carrier name and `createdAt`. `pricing` holds the
  per-product lines (`productPricing`), shown beside `rate` when a bid has both. `--json` prints the API's rows unchanged.
- `ec invoices mark-paid --paid-at` takes the server's own form: a UTC time such as `2026-12-01T00:00:00Z`
  (seconds required, `Z` only, no offset). Anything else exits 2 before a token is minted.
- `--dry-run` works on all four: it sends nothing, needs no key, and prints the write request with
  `X-API-Key: [REDACTED]`. Its `Idempotency-Key` is a random one; the key a real confirm sends comes from the
  token, not from the dry-run output.
- `ec mcp` (EC-4304) gets the same behaviour by calling `ec_core::execute`, which returns
  `ToolOutput::Preview` and does the checking itself. A refused token (`expired`, `mismatch`, `malformed`,
  `changed`) comes back as `ToolOutput::Preview` with `refused` set and a new token, not as an error.
  `ec_core::prepare` only builds a request (for `--dry-run`); it sends nothing and checks no token.

## Retries and timeouts

10 s to connect, 30 s to read the response body, 60 s in total; a stall before the headers ends only at the 60 s total. A timeout is a transport error. A 429 `burst` waits
`retryAfterSec` (at most 60 s), up to 3 times; a `quota` 429 does not retry. A 409 `IDEMPOTENCY_IN_FLIGHT`
retries with the same key, up to 3 times. Transport errors and 502, 503, 504 retry up to 2 times, and a
write keeps its key. A 500 does not retry. A 409 `IDEMPOTENCY_OUTCOME_UNKNOWN` means the first request may
already have run (the API answered a 5xx or timed out holding the key); every command then prints a fixed hint on stderr before
the error, and the answer is to check the state and ask the user, never to re-run with a new key. A repeated
key is not a guarantee: the API lets a write through if its cache is down.

The five carrier writes send messages (a dispatch texts and emails the driver). A repeat with the same key and
the same body is answered from the first result and sends nothing; a changed body under a used key is a 409
`IDEMPOTENCY_KEY_CONFLICT` (exit 6). When a dispatch answer has `smsSent: false`, `ec` exits 0 and prints one
stderr line: a new key re-dispatches (SMS and email), the same key does not. `--self-dispatch` is a flag with no value and
needs an API key with a recorded creator.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | success |
| 2 | usage error, local validation, or an API 400 or 422 |
| 3 | no credential, or 401 or 403 |
| 4 | 404 |
| 5 | 429 after retries |
| 6 | 409 |
| 7 | transport error after retries |
| 8 | not confirmed: a destructive command previewed and wrote nothing (no token, a refused token, a changed record, or a prompt answered no) |
| 1 | anything else |

With `--json`, the error goes to stderr as `{"error": {"status", "code", "message"}}` and stdout stays empty, except exit 8: the preview and its `confirmToken` go to stdout as one JSON line, and the code (`CONFIRMATION_REQUIRED` or `CONFIRM_TOKEN_*`) to stderr.

## For agents

`ec skill` prints the embedded `SKILL.md`; `ec skill --agents` prints an `AGENTS.md` snippet.

## Use with AI assistants (MCP)

`ec mcp` runs a local [MCP](https://modelcontextprotocol.io) server on stdin and stdout, so Claude Desktop, Claude Code, Codex and Cursor can use the same tools as the CLI with your own API key. The host starts it; you never run it by hand.

Sign in once, so the key sits in the system keychain and in no host config file:

```
ec auth login            # a live key; ec auth login --sandbox for an ec_test_ key
```

Then point the host at the binary. `EC_API_KEY` in the host's config is the fallback when no keychain is available; it puts the key in plain text in that file. Use `--sandbox` to refuse any key that is not an `ec_test_` key, and try the sandbox first.

**Claude Desktop** (`claude_desktop_config.json`):

```json
{
  "mcpServers": {
    "energy-connect": { "command": "ec", "args": ["mcp", "--sandbox"] }
  }
}
```

**Claude Code:**

```
claude mcp add energy-connect -- ec mcp --sandbox
```

**Codex** (`~/.codex/config.toml`):

```toml
[mcp_servers.energy-connect]
command = "ec"
args = ["mcp", "--sandbox"]
```

**Cursor** (`.cursor/mcp.json`):

```json
{
  "mcpServers": {
    "energy-connect": { "command": "ec", "args": ["mcp", "--sandbox"] }
  }
}
```

If the host's `PATH` does not include `ec` (Claude Desktop on macOS often does not), set `command` to the absolute path of the binary, for example `/usr/local/bin/ec`; `which ec` prints it.

To use `EC_API_KEY` instead of the keychain, add `"env": {"EC_API_KEY": "ec_..."}` (Codex: an `[mcp_servers.energy-connect.env]` table).

What the server does:

- It lists only the tools your key may call. A tool whose scope the key lacks is hidden, not listed and failing. The startup line on stderr says how many it lists.
- The four destructive tools (`cancel_order`, `accept_bid`, `issue_invoice`, `mark_invoice_paid`) never write on the first call. It returns a preview of the record and a `confirmToken`; the assistant must show the preview, ask you, and call again with the same arguments plus the token. A refused, expired or mismatched token returns a new preview and writes nothing.
- Other writes, `create_order` included, have no preview of their own: they rely on the host's approval prompt.
- Everything an API call returns is wrapped in `untrusted_data`, and its text is stripped of control characters.
- A PDF over 2 MiB is not returned; the result says to use `ec invoices pdf`.
- Each tool call has a 45 second budget, retries included.

Two limits you should know:

- The confirm token does not prove that a person saw the preview. It proves the second call carries the arguments and the record the first call previewed. An assistant that calls both steps itself, with nobody asked, still writes.
- A host set to auto-approve tool calls skips its own prompt, so `create_order` then runs with no human step. Leave auto-approve off for this server, or use a read-only key.

## Develop

```
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
cargo test --release --test perf -- --ignored            # add EC_PERF_STRICT=1 for the tight local limits
```

TLS is rustls with bundled webpki roots; `HTTPS_PROXY` and custom CAs are not supported yet.
