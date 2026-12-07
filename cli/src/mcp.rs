//! `ec mcp`: a stdio MCP server over the shared tool catalog (EC-4304). Newline-delimited
//! JSON-RPC 2.0, one request at a time, no handshake state. Every tool runs through
//! `ec_core::execute`, so the confirm-token flow and the retry rules are the CLI's.
//!
//! Nothing here prints: `serve` takes the reply and log writers, and the bin passes stdout and stderr.

use crate::catalog;
use crate::exec::{execute, Ctx, ErrorKind, ExecError, ToolOutput};
use crate::request::new_idempotency_key;
use crate::text::{clean, clean_lines};
use base64::Engine as _;
use ring::digest;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Write};

/// One call's whole time budget, request retries and a confirm tool's two requests included.
pub const CALL_BUDGET_SECS: u64 = 45;
/// The longest request line read; a longer one is discarded and answered -32600.
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
/// The retry map's size: the oldest entry goes first.
const MAX_KEYS: usize = 256;
/// A PDF over this is not encoded: the bytes, the base64 copy and the reply line are all in memory.
pub const PDF_MAX_BYTES: usize = 2 * 1024 * 1024;

/// Protocol versions echoed back; any other value gets `LATEST`.
const PROTOCOLS: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const LATEST: &str = "2025-11-25";

pub const NEXT_TEXT: &str = "Nothing was written. Show the preview to the user and ask whether to go ahead. If they agree, call this tool again with the same arguments plus confirmToken.";
/// For a `refused: "changed"` preview: an earlier call may have written, so it must not say nothing was.
pub const NEXT_CHANGED_TEXT: &str = "The record changed since the preview, possibly because of an earlier call. Read it back before asking the user again.";
/// Own wording, not the CLI's: this server has no shell and the model does not choose keys.
pub const OUTCOME_UNKNOWN_HINT: &str = "The write may already have run. Read the record back with this server's get or list tools before doing anything else, and tell the user what you find. Do not call this tool again for the same action.";
pub const SMS_NOT_SENT_NOTE: &str = "The dispatch was recorded but the SMS was not sent. Tell the user. Do not call dispatch_load again unless the user asks: a new call dispatches again (SMS and email).";
pub const INVOICE_EMAIL_NOT_SENT_NOTE: &str = "The invoice was issued but the payer email was not sent. Tell the user. Do not call issue_invoice again: the invoice is already issued.";
const PDF_HINT: &str = "Tell the user to download this PDF with the ec command line tool: `ec invoices pdf`.";

/// Mirrors `hasScope` in `backend/src/middleware/requireScope.ts`.
pub fn has_scope(owned: &[String], required: &str) -> bool {
    let has = |s: &str| owned.iter().any(|o| o == s);
    if has("*") || has("admin") || has(required) {
        return true;
    }
    // `X:read` is also granted by `X:write` and by the legacy `X:read_write`.
    required.strip_suffix(":read").is_some_and(|r| has(&format!("{r}:write")) || has(&format!("{r}:read_write")))
}

/// The catalog tools whose every scope the key holds. The rest are hidden, not listed and failing.
pub fn visible(scopes: &[String]) -> impl Iterator<Item = &'static Value> + '_ {
    catalog::tools().iter().filter(move |t| {
        t["scopes"].as_array().is_some_and(|a| a.iter().all(|s| s.as_str().is_some_and(|s| has_scope(scopes, s))))
    })
}

fn tool_def(t: &Value) -> Value {
    let a = &t["annotations"];
    json!({
        "name": t["name"],
        "title": t["title"],
        "description": format!("{}\n\n{}", t["description"].as_str().unwrap_or(""), catalog::result_notice()),
        "inputSchema": t["inputSchema"],
        "annotations": {
            "title": t["title"],
            "readOnlyHint": a["readOnlyHint"],
            "destructiveHint": a["destructiveHint"],
            "idempotentHint": a["idempotentHint"],
            "openWorldHint": false,
        },
    })
}

/// A write with no confirm token: it carries its own Idempotency-Key.
fn is_plain_write(t: &Value) -> bool {
    let a = &t["annotations"];
    a["readOnlyHint"] == false && a["destructiveHint"] == false && t.get("confirmation").is_none()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// What makes two calls "the same action": the tool and its exact arguments (`Value` keeps keys sorted).
fn action_id(tool: &str, args: &Value) -> String {
    hex(digest::digest(&digest::SHA256, format!("{tool}\n{args}").as_bytes()).as_ref())
}

/// A hint on every error from a plain write that may have committed: no local VALIDATION error and
/// no 4xx, except a 409 still in flight. A confirm tool gets it only for `OUTCOME_UNKNOWN`: a
/// same-token retry re-reads the record first and refuses if it changed.
fn needs_hint(t: &Value, e: &ExecError) -> bool {
    if e.code == "IDEMPOTENCY_OUTCOME_UNKNOWN" {
        return true;
    }
    is_plain_write(t)
        && e.code != "VALIDATION"
        && e.status.is_none_or(|s| s >= 500 || e.code == "IDEMPOTENCY_IN_FLIGHT")
}

fn result(mut body: Value, hint: Option<&str>, is_error: bool) -> Value {
    if let Some(h) = hint {
        body["hint"] = h.into();
    }
    json!({"content": [{"type": "text", "text": body.to_string()}], "isError": is_error})
}

fn error_result(e: &ExecError, hint: Option<&str>) -> Value {
    let mut inner = json!({"status": e.status, "code": clean(&e.code), "message": clean_lines(&e.message)});
    if let Some(r) = &e.reset_at {
        inner["resetAt"] = clean(r).into();
    }
    result(json!({"untrusted_data": {"error": inner}}), hint, true)
}

/// Every string and object key in API data through `clean_lines`: newlines stay (notes are
/// multi-line), control and bidi characters go.
fn clean_value(v: &mut Value) {
    match v {
        Value::String(s) => *s = clean_lines(s),
        Value::Array(a) => a.iter_mut().for_each(clean_value),
        Value::Object(o) => {
            // Raw keys never leave: each key is cleaned. Keys that clean to the same name keep the
            // name for the first raw key in sorted order; the rest get `~1`, `~2`, ... in raw-key
            // order, skipping a name already taken, so no value is lost.
            let entries: Vec<(String, Value)> = std::mem::take(o)
                .into_iter()
                .map(|(k, mut x)| {
                    clean_value(&mut x);
                    (clean_lines(&k), x)
                })
                .collect();
            let cleaned: std::collections::HashSet<String> = entries.iter().map(|(c, _)| c.clone()).collect();
            let mut taken = std::collections::HashSet::new();
            // The last suffix used per base name, so k colliding keys cost O(k), not O(k^2).
            let mut last: HashMap<String, usize> = HashMap::new();
            let mut out = serde_json::Map::new();
            for (c, x) in entries {
                let mut key = c.clone();
                if taken.contains(&key) {
                    let n = last.entry(c.clone()).or_insert(0);
                    loop {
                        *n += 1;
                        key = format!("{c}~{n}");
                        if !taken.contains(&key) && !cleaned.contains(&key) {
                            break;
                        }
                    }
                }
                taken.insert(key.clone());
                out.insert(key, x);
            }
            *o = out;
        }
        _ => {}
    }
}

fn output_result(name: &str, args: &Value, out: ToolOutput) -> Value {
    match out {
        ToolOutput::Json(mut v) => {
            // After `execute`, so a confirm token (bound to the raw record inside it) is unaffected.
            clean_value(&mut v);
            let d = &v["untrusted_data"];
            let unsent = name == "dispatch_load" && d["smsQueued"] == true && d["smsSent"] == false;
            let unmailed = name == "issue_invoice" && d["emailNotSent"].is_string();
            result(v, unsent.then_some(SMS_NOT_SENT_NOTE).or(unmailed.then_some(INVOICE_EMAIL_NOT_SENT_NOTE)), false)
        }
        ToolOutput::Preview(mut v) => {
            clean_value(&mut v);
            v["next"] = if v["refused"] == "changed" { NEXT_CHANGED_TEXT } else { NEXT_TEXT }.into();
            result(v, None, false)
        }
        ToolOutput::Bytes(b) if b.len() > PDF_MAX_BYTES => {
            let msg = format!("the PDF is {} bytes, over the {PDF_MAX_BYTES} byte limit of this server", b.len());
            error_result(&ExecError::local(ErrorKind::Other, "PDF_TOO_LARGE", msg), Some(PDF_HINT))
        }
        ToolOutput::Bytes(b) => {
            let blob = base64::engine::general_purpose::STANDARD.encode(&b);
            drop(b);
            // The id passed the catalog's uuid check in `execute`.
            let uri = format!("ec://invoices/{}.pdf", args["id"].as_str().unwrap_or("invoice"));
            json!({"content": [{"type": "resource",
                                "resource": {"uri": uri, "mimeType": "application/pdf", "blob": blob}}],
                   "isError": false})
        }
    }
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

type RpcError = (i64, String);

struct Server {
    ctx: Ctx,
    scopes: Vec<String>,
    /// Idempotency-Key per logical write, so the model's identical retry reuses it.
    keys: Keys,
}

/// The retry map, at most `MAX_KEYS` entries: the oldest is evicted for a new one. An evicted
/// action's retry gets a new key; the hint is what covers that gap, as it does after a restart.
#[derive(Default)]
struct Keys {
    map: HashMap<String, String>,
    order: VecDeque<String>,
}

impl Keys {
    fn get_or_mint(&mut self, action: &str) -> String {
        if let Some(k) = self.map.get(action) {
            return k.clone();
        }
        if self.order.len() >= MAX_KEYS {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
        let k = new_idempotency_key();
        self.map.insert(action.to_string(), k.clone());
        self.order.push_back(action.to_string());
        k
    }

    fn clear(&mut self, action: &str) {
        if self.map.remove(action).is_some() {
            self.order.retain(|a| a != action);
        }
    }
}

impl Server {
    fn handle(&mut self, line: &str, log: &mut impl Write) -> Option<Value> {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return Some(rpc_error(Value::Null, -32700, "parse error"));
        };
        let Some(o) = v.as_object() else { return Some(rpc_error(Value::Null, -32600, "invalid request")) };
        let id = o.get("id").cloned();
        let Some(method) = o.get("method").and_then(Value::as_str) else {
            return Some(rpc_error(id.unwrap_or(Value::Null), -32600, "invalid request"));
        };
        // A notification gets no reply and runs nothing, so a write can never ride in one.
        let id = id?;
        let params = o.get("params").unwrap_or(&Value::Null);
        let reply: Result<Value, RpcError> = match method {
            "initialize" => Ok(initialize(params, log)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": visible(&self.scopes).map(tool_def).collect::<Vec<_>>()})),
            "tools/call" => self.call(params),
            _ => Err((-32601, format!("method not found: {}", clean(method)))),
        };
        Some(match reply {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err((code, m)) => rpc_error(id, code, &m),
        })
    }

    fn call(&mut self, params: &Value) -> Result<Value, RpcError> {
        let bad = |m: &str| (-32602, m.to_string());
        let name = params["name"].as_str().ok_or_else(|| bad("tools/call needs a tool name"))?;
        let args = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(a) if a.is_object() => a.clone(),
            Some(_) => return Err(bad("arguments must be an object")),
        };
        let t = visible(&self.scopes)
            .find(|t| t["name"] == name)
            .ok_or_else(|| bad(&format!("unknown tool: {}", clean(name))))?;
        Ok(self.run(name, t, &args))
    }

    fn run(&mut self, name: &str, t: &Value, args: &Value) -> Value {
        let mut ctx = self.ctx.clone();
        ctx.deadline = Some((ctx.now)() + CALL_BUDGET_SECS);
        let action = is_plain_write(t).then(|| action_id(name, args));
        if let Some(a) = &action {
            ctx.idempotency_key = Some(self.keys.get_or_mint(a));
        }
        match execute(name, args, &ctx) {
            Ok(out) => {
                if let Some(a) = &action {
                    self.keys.clear(a);
                }
                output_result(name, args, out)
            }
            Err(e) => {
                let hinted = needs_hint(t, &e);
                // Only a hinted error may have committed; any other outcome ends the action.
                if let (Some(a), false) = (&action, hinted) {
                    self.keys.clear(a);
                }
                error_result(&e, hinted.then_some(OUTCOME_UNKNOWN_HINT))
            }
        }
    }
}

fn initialize(params: &Value, log: &mut impl Write) -> Value {
    let asked = params["protocolVersion"].as_str().unwrap_or("");
    let answered = PROTOCOLS.iter().find(|p| **p == asked).copied().unwrap_or(LATEST);
    let info = &params["clientInfo"];
    let field = |k: &str| clean(info[k].as_str().unwrap_or("unknown"));
    let _ = writeln!(
        log,
        "ec mcp: client {} {} asked {}, answered {answered}",
        field("name"),
        field("version"),
        clean(asked)
    );
    json!({"protocolVersion": answered, "capabilities": {"tools": {}},
           "serverInfo": {"name": "ec", "version": env!("CARGO_PKG_VERSION")}})
}

enum Read {
    Line,
    TooLong,
    Eof,
}

/// One line into `buf` (newline included), never holding more than `MAX_LINE_BYTES`: an overlong
/// line is dropped as it streams past, through its `\n`, and reported as `TooLong`.
fn read_bounded(input: &mut impl BufRead, buf: &mut Vec<u8>) -> io::Result<Read> {
    buf.clear();
    let (mut too_long, mut any) = (false, false);
    loop {
        let avail = input.fill_buf()?;
        if avail.is_empty() {
            return Ok(if too_long {
                Read::TooLong
            } else if any {
                Read::Line
            } else {
                Read::Eof
            });
        }
        any = true;
        let (n, found) = match avail.iter().position(|b| *b == b'\n') {
            Some(i) => (i + 1, true),
            None => (avail.len(), false),
        };
        if !too_long {
            if buf.len() + n > MAX_LINE_BYTES {
                too_long = true;
                buf.clear();
                buf.shrink_to_fit();
            } else {
                buf.extend_from_slice(&avail[..n]);
            }
        }
        input.consume(n);
        if found {
            return Ok(if too_long { Read::TooLong } else { Read::Line });
        }
    }
}

/// Reads one JSON-RPC message per line from `input` until EOF and answers on `out`. `scopes` are the
/// key's own (from `/me`): a tool the key lacks is neither listed nor callable.
pub fn serve(
    input: impl BufRead,
    mut out: impl Write,
    mut log: impl Write,
    ctx: Ctx,
    scopes: &[String],
) -> io::Result<()> {
    let mut input = input;
    let mut server = Server { ctx, scopes: scopes.to_vec(), keys: Keys::default() };
    let mut buf = Vec::new();
    loop {
        let reply = match read_bounded(&mut input, &mut buf)? {
            Read::Eof => break,
            Read::TooLong => Some(rpc_error(Value::Null, -32600, "request line too long")),
            Read::Line => match std::str::from_utf8(&buf) {
                Err(_) => Some(rpc_error(Value::Null, -32700, "parse error: not valid UTF-8")),
                Ok(line) if line.trim().is_empty() => None,
                Ok(line) => server.handle(line, &mut log),
            },
        };
        if let Some(reply) = reply {
            // Straight to the writer: a 2 MiB PDF's reply is never also built as one more string.
            let mut w = io::BufWriter::new(&mut out);
            serde_json::to_writer(&mut w, &reply)?;
            w.write_all(b"\n")?;
            w.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    /// Every case of `backend/tests/middleware/require-scope.test.ts` (`hasScope`).
    #[test]
    fn has_scope_matches_the_backend_cases() {
        for (have, need, want) in [
            (&["invoices:read"][..], "invoices:read", true),
            (&["*"], "invoices:read", true),
            (&["*"], "platform_api_keys:manage", true),
            (&["admin"], "invoices:write", true),
            (&["admin"], "orders:read", true),
            (&["invoices:write"], "invoices:read", true),
            (&["orders:write"], "orders:read", true),
            (&["delivery_tickets:write"], "delivery_tickets:read", true),
            (&["invoices:write"], "orders:write", false),
            (&["invoices:write"], "orders:read", false),
            (&["invoices:read"], "invoices:write", false),
            (&["orders:read_write"], "orders:read", true),
            (&["platform:ping"], "invoices:read", false),
            (&[], "invoices:read", false),
            // Not in the backend table: the legacy form grants no write.
            (&["orders:read_write"], "orders:write", false),
        ] {
            assert_eq!(has_scope(&owned(have), need), want, "{have:?} for {need}");
        }
    }

    #[test]
    fn thousands_of_keys_cleaning_to_one_name_stay_linear_and_distinct() {
        // 5000 distinct raw keys "k" + 13 invisible characters, all cleaning to "k".
        let key = |i: usize| -> String {
            std::iter::once('k').chain((0..13).map(|b| if i >> b & 1 == 1 { '\u{200B}' } else { '\u{200C}' })).collect()
        };
        let mut v = Value::Object((0..5000).map(|i| (key(i), json!(i))).collect());
        let t = std::time::Instant::now();
        clean_value(&mut v);
        let took = t.elapsed();
        let o = v.as_object().unwrap();
        assert_eq!(o.len(), 5000, "no value lost");
        assert!(o.keys().all(|k| clean(k) == *k), "every key is clean");
        assert!(o.contains_key("k") && o.contains_key("k~4999"));
        assert!(took < std::time::Duration::from_secs(1), "took {took:?}");
        println!("clean_value of 5000 colliding keys: {took:?}");
    }

    #[test]
    fn the_retry_map_is_capped_and_evicts_the_oldest_and_clears_an_entry() {
        let mut k = Keys::default();
        let first = k.get_or_mint("a0");
        assert_eq!(k.get_or_mint("a0"), first, "the same action keeps its key");
        for i in 1..MAX_KEYS {
            k.get_or_mint(&format!("a{i}"));
        }
        assert_eq!((k.map.len(), k.order.len()), (MAX_KEYS, MAX_KEYS));
        k.get_or_mint("one-more");
        assert_eq!((k.map.len(), k.order.len()), (MAX_KEYS, MAX_KEYS), "still capped");
        assert!(!k.map.contains_key("a0"), "the oldest went");
        assert!(k.map.contains_key("a1") && k.map.contains_key("one-more"));
        assert_ne!(k.get_or_mint("a0"), first, "an evicted action gets a new key");
        k.clear("a2");
        assert!(!k.map.contains_key("a2") && !k.order.iter().any(|a| a == "a2"));
        k.clear("never-there");
    }

    #[test]
    fn a_hint_follows_the_error_class() {
        let plain = catalog::tool("create_order").unwrap();
        let confirm = catalog::tool("cancel_order").unwrap();
        let read = catalog::tool("list_orders").unwrap();
        let api = |status: u16, code: &str| ExecError {
            status: Some(status),
            code: code.into(),
            message: String::new(),
            reset_at: None,
            kind: ErrorKind::Other,
        };
        let local = |code: &str| ExecError::local(ErrorKind::Other, code, "");
        for e in [
            api(503, "X"),
            api(500, "X"),
            api(409, "IDEMPOTENCY_IN_FLIGHT"),
            api(409, "IDEMPOTENCY_OUTCOME_UNKNOWN"),
            local("TRANSPORT"),
            local("DEADLINE"),
            local("BAD_RESPONSE"),
        ] {
            assert!(needs_hint(plain, &e), "plain write, {}", e.code);
        }
        for e in [local("VALIDATION"), api(400, "X"), api(404, "X"), api(409, "OTHER"), api(429, "X")] {
            assert!(!needs_hint(plain, &e), "plain write, {} {:?}", e.code, e.status);
        }
        assert!(needs_hint(confirm, &api(409, "IDEMPOTENCY_OUTCOME_UNKNOWN")));
        assert!(!needs_hint(confirm, &api(503, "X")) && !needs_hint(confirm, &local("DEADLINE")));
        assert!(!needs_hint(read, &api(503, "X")));
    }
}
