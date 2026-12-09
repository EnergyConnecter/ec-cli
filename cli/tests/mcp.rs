//! `ec_core::mcp::serve` in process against the mock: the protocol, the tool list, scope hiding,
//! results, the confirm flow, the retry key and hint rules, and the per-call deadline.

mod common;

use common::{Mock, Resp, BID_A, UUID};
use ec_core::mcp::{self, serve};
use ec_core::{catalog, confirm, Ctx, Timeouts};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

const KEY: &str = "ec_test_sentinelkey";
const NOW: u64 = 1_800_000_000;
const ALL: &[&str] = &["*"];

/// A ctx with a no-op sleeper and a fixed clock.
fn ctx(m: &Mock) -> Ctx {
    let mut c = Ctx::new(m.url(), Some(KEY.into()));
    c.sleeper = Arc::new(|_| {});
    c.now = Arc::new(|| NOW);
    c
}

fn request(id: Value, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

fn call_line(id: i64, tool: &str, args: Value) -> String {
    request(json!(id), "tools/call", json!({"name": tool, "arguments": args}))
}

/// Feeds the lines to one server and returns its replies and its log.
fn drive(c: Ctx, scopes: &[&str], lines: &[String]) -> (Vec<Value>, String) {
    let scopes: Vec<String> = scopes.iter().map(|s| s.to_string()).collect();
    let (mut out, mut log) = (Vec::new(), Vec::new());
    let input = lines.join("\n") + "\n";
    serve(input.as_bytes(), &mut out, &mut log, c, &scopes).unwrap();
    let replies = String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    (replies, String::from_utf8(log).unwrap())
}

/// One tools/call on its own server: the `result` object.
fn call_once(c: Ctx, tool: &str, args: Value) -> Value {
    drive(c, ALL, &[call_line(1, tool, args)]).0.remove(0)["result"].clone()
}

/// The JSON inside a result's one text block.
fn body(result: &Value) -> Value {
    let content = result["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "text");
    serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap()
}

fn error_code(result: &Value) -> String {
    assert_eq!(result["isError"], true, "{result}");
    body(result)["untrusted_data"]["error"]["code"].as_str().unwrap().to_string()
}

fn names(reply: &Value) -> Vec<String> {
    reply["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
}

fn order_args() -> Value {
    json!({"lines": [{"product": "ULSD #2", "quantity": 100}]})
}

fn posts(m: &Mock) -> Vec<common::Req> {
    m.requests().into_iter().filter(|r| r.method != "GET").collect()
}

// ── protocol ────────────────────────────────────────────────────────

#[test]
fn initialize_echoes_a_known_version_and_falls_back_to_the_latest_and_logs_the_client() {
    let m = Mock::start(common::api);
    for (asked, want) in [
        ("2024-11-05", "2024-11-05"),
        ("2025-03-26", "2025-03-26"),
        ("2025-06-18", "2025-06-18"),
        ("2025-11-25", "2025-11-25"),
        ("2026-07-28", "2025-11-25"),
        ("garbage", "2025-11-25"),
    ] {
        let params = json!({"protocolVersion": asked, "capabilities": {},
                            "clientInfo": {"name": "desk\u{1b}[2Jtop", "version": "1.\u{202E}2"}});
        let (r, log) = drive(ctx(&m), ALL, &[request(json!(1), "initialize", params)]);
        assert_eq!(
            r[0]["result"],
            json!({"protocolVersion": want, "capabilities": {"tools": {}},
                   "serverInfo": {"name": "ec", "version": env!("CARGO_PKG_VERSION")}})
        );
        assert_eq!(log, format!("ec mcp: client desk[2Jtop 1.2 asked {asked}, answered {want}\n"));
    }
    assert_eq!(m.hits(), 0);
}

#[test]
fn tools_work_with_no_initialize_first() {
    let m = Mock::start(common::api);
    let lines = [request(json!(1), "tools/list", json!({})), call_line(2, "list_orders", json!({}))];
    let (r, _) = drive(ctx(&m), ALL, &lines);
    assert_eq!(names(&r[0]).len(), catalog::tools().len());
    assert_eq!(r[1]["result"]["isError"], false);
}

#[test]
fn json_rpc_errors_and_notifications() {
    let m = Mock::start(common::api);
    let lines = [
        "this is not json".to_string(),
        "[]".to_string(),
        "[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}]".to_string(),
        "7".to_string(),
        request(json!("abc-1"), "no/such", json!({})),
        request(json!(2), "tools/call", json!({"arguments": {}})),
        request(json!(3), "tools/call", json!({"name": "list_orders", "arguments": [1]})),
        request(json!(4), "tools/call", json!({"name": "nope", "arguments": {}})),
        request(json!(5.5), "ping", json!({})),
        // A notification: no reply, and a tools/call sent as one runs nothing.
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
        json!({"jsonrpc": "2.0", "method": "tools/call", "params": {"name": "create_order", "arguments": order_args()}})
            .to_string(),
        request(json!(null), "ping", json!({})),
    ];
    let (r, _) = drive(ctx(&m), ALL, &lines);
    let code = |i: usize| (r[i]["error"]["code"].clone(), r[i]["id"].clone());
    assert_eq!(code(0), (json!(-32700), Value::Null));
    assert_eq!(code(1), (json!(-32600), Value::Null));
    assert_eq!(code(2), (json!(-32600), Value::Null));
    assert_eq!(code(3), (json!(-32600), Value::Null));
    assert_eq!(code(4), (json!(-32601), json!("abc-1")));
    assert_eq!(code(5), (json!(-32602), json!(2)));
    assert_eq!(code(6), (json!(-32602), json!(3)));
    assert_eq!(code(7), (json!(-32602), json!(4)));
    assert_eq!((r[8]["result"].clone(), r[8]["id"].clone()), (json!({}), json!(5.5)));
    assert_eq!((r[9]["result"].clone(), r[9]["id"].clone()), (json!({}), Value::Null));
    assert_eq!(r.len(), 10, "the two notifications got no reply");
    assert_eq!(m.hits(), 0, "no request reached the API, a notification's write included");
}

#[test]
fn eof_ends_serve_with_ok_and_blank_lines_are_skipped() {
    let m = Mock::start(common::api);
    let mut out = Vec::new();
    serve("\n\n".as_bytes(), &mut out, Vec::new(), ctx(&m), &[]).unwrap();
    assert!(out.is_empty());
}

fn drive_bytes(c: Ctx, input: &[u8]) -> Vec<Value> {
    let mut out = Vec::new();
    serve(input, &mut out, Vec::new(), c, &[]).unwrap();
    String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

#[test]
fn an_overlong_line_is_discarded_and_answered_and_the_next_request_still_works() {
    let m = Mock::start(common::api);
    let ping = request(json!(9), "ping", json!({}));
    let mut input = vec![b'x'; CAP + 1];
    input.extend_from_slice(format!("\n{ping}\n").as_bytes());
    // The cap counts the newline: a line of exactly the cap (newline included) is read, not refused.
    let mut exact = vec![b' '; CAP - 1];
    exact.extend_from_slice(format!("\n{ping}\n").as_bytes());
    let r = drive_bytes(ctx(&m), &input);
    assert_eq!((r[0]["error"]["code"].clone(), r[0]["id"].clone()), (json!(-32600), Value::Null));
    assert_eq!((r[1]["result"].clone(), r[1]["id"].clone()), (json!({}), json!(9)));
    assert_eq!(r.len(), 2);
    let r = drive_bytes(ctx(&m), &exact);
    assert_eq!(r.len(), 1, "a blank line at the cap is skipped, then the ping answers");
    assert_eq!(r[0]["id"], 9);
    // An overlong last line with no newline at EOF is refused too.
    let r = drive_bytes(ctx(&m), &vec![b'x'; CAP + 1]);
    assert_eq!(r[0]["error"]["code"], -32600);
}

#[test]
fn a_line_that_is_not_utf8_is_a_parse_error_and_the_server_keeps_going() {
    let m = Mock::start(common::api);
    let mut input = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"\xff\xfe\"}\n".to_vec();
    input.extend_from_slice(format!("{}\n", request(json!(2), "ping", json!({}))).as_bytes());
    let r = drive_bytes(ctx(&m), &input);
    assert_eq!((r[0]["error"]["code"].clone(), r[0]["id"].clone()), (json!(-32700), Value::Null));
    assert_eq!((r[1]["result"].clone(), r[1]["id"].clone()), (json!({}), json!(2)));
}

#[test]
fn a_non_hinted_outcome_ends_the_action_and_a_hinted_one_keeps_its_key() {
    let key_of = |m: &Mock| -> Vec<String> {
        posts(m).iter().map(|p| p.header("idempotency-key").unwrap().to_string()).collect()
    };
    // 400: it did not run, so the identical call gets a new key.
    let bad = Mock::script(vec![Resp::err(400, "BAD", "x")]);
    drive(ctx(&bad), ALL, &[call_line(1, "create_order", order_args()), call_line(2, "create_order", order_args())]);
    let k = key_of(&bad);
    assert_eq!(k.len(), 2);
    assert_ne!(k[0], k[1]);
    // A local validation error never sends, and leaves nothing behind that a later valid call reuses.
    let ok = Mock::start(common::api);
    drive(ctx(&ok), ALL, &[call_line(1, "create_order", json!({})), call_line(2, "create_order", order_args())]);
    assert_eq!(key_of(&ok).len(), 1);
    // 503 (hinted): the key stays, as the retry-key test shows; here a 404 then a 503 on one action.
    let down = Mock::script(vec![Resp::err(503, "UNAVAILABLE", "down")]);
    drive(ctx(&down), ALL, &[call_line(1, "create_order", order_args()), call_line(2, "create_order", order_args())]);
    let k = key_of(&down);
    assert!(k.iter().all(|x| *x == k[0]));
}

/// The documented 8 MiB request-line cap, spelled out so the test breaks if the constant moves.
const CAP: usize = 8 * 1024 * 1024;
const DIRTY: &str = "evil\u{202E}a\u{200B}b\u{9b}c\u{7f}d\u{1b}[2Je";
const CLEAN: &str = "evilabcd[2Je";

/// Neither the raw character nor its JSON `\uXXXX` escape survives in `v`.
fn no_forbidden_chars(v: &Value) {
    let s = v.to_string();
    for bad in ['\u{202E}', '\u{200B}', '\u{9b}', '\u{7f}', '\u{1b}'] {
        let escaped = format!("\\u{:04x}", bad as u32);
        assert!(!s.contains(bad) && !s.contains(&escaped), "{bad:?} in {s}");
    }
}

#[test]
fn colliding_keys_after_cleaning_both_survive() {
    let m = Mock::script(vec![Resp::json(
        200,
        json!({"success": true, "data": {"id": UUID, "rate": 1.5, "rate\u{200B}": 9.9, "\u{1b}rate": 7.7}}),
    )]);
    let r = call_once(ctx(&m), "get_order", json!({"id": UUID}));
    let d = body(&r)["untrusted_data"].clone();
    // Never a raw key: no forbidden character anywhere in the result, keys included.
    no_forbidden_chars(&body(&r));
    // Sorted raw keys: ESC+rate, id, rate, rate+ZWSP. The first to clean to "rate" keeps it.
    assert_eq!(d, json!({"id": UUID, "rate": 7.7, "rate~1": 1.5, "rate~2": 9.9}));
}

#[test]
fn api_text_in_a_success_and_a_preview_is_cleaned_and_the_confirm_token_still_binds_the_raw_record() {
    let m = Mock::start(|n, r| {
        if r.method == "GET" && r.path() == format!("/v1/public/orders/{UUID}") {
            let mut o = common::order_row(2);
            o["notes"] = json!(DIRTY);
            return Resp::json(200, json!({"success": true, "data": o}));
        }
        common::api(n, r)
    });
    let r = call_once(ctx(&m), "get_order", json!({"id": UUID}));
    assert_eq!(r["isError"], false);
    assert_eq!(body(&r)["untrusted_data"]["notes"], CLEAN);
    no_forbidden_chars(&body(&r)["untrusted_data"]);

    let args = json!({"id": UUID});
    let p = body(&call_once(ctx(&m), "cancel_order", args.clone()));
    assert_eq!(p["untrusted_data"]["notes"], CLEAN);
    // Only the API's data: `confirmToken` is hex that changes every run and can spell "202e".
    no_forbidden_chars(&p["untrusted_data"]);
    // The token was minted over the raw record: confirming still writes.
    let token = p["confirmToken"].as_str().unwrap();
    let done = call_once(ctx(&m), "cancel_order", with_token(&args, token));
    assert_eq!(done["isError"], false, "{done}");
    assert_eq!(posts(&m).len(), 1);
}

#[test]
fn a_changed_record_preview_does_not_say_nothing_was_written() {
    let changed = Arc::new(AtomicU64::new(0));
    let flag = changed.clone();
    let m = Mock::start(move |n, r| {
        let mut resp = common::api(n, r);
        if r.method == "GET" && flag.load(Ordering::SeqCst) == 1 {
            resp = Resp::json(200, json!({"success": true, "data": {"id": UUID, "status": "CHANGED"}}));
        }
        resp
    });
    let args = json!({"id": UUID});
    let p = body(&call_once(ctx(&m), "cancel_order", args.clone()));
    assert_eq!(p["next"], mcp::NEXT_TEXT);
    changed.store(1, Ordering::SeqCst);
    let b = body(&call_once(ctx(&m), "cancel_order", with_token(&args, p["confirmToken"].as_str().unwrap())));
    assert_eq!(b["refused"], "changed");
    assert_eq!(b["next"], mcp::NEXT_CHANGED_TEXT);
    assert!(!mcp::NEXT_CHANGED_TEXT.contains("Nothing was written"));
    assert!(posts(&m).is_empty());
}

// ── tools ───────────────────────────────────────────────────────────

#[test]
fn the_full_list_is_the_catalog_with_annotations_and_the_result_notice() {
    let m = Mock::start(common::api);
    let (r, _) = drive(ctx(&m), ALL, &[request(json!(1), "tools/list", json!({}))]);
    let tools = r[0]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), catalog::tools().len());
    for (got, want) in tools.iter().zip(catalog::tools()) {
        let n = &want["name"];
        assert_eq!(got["name"], *n);
        assert_eq!(got["title"], want["title"], "{n}");
        assert_eq!(got["inputSchema"], want["inputSchema"], "{n}");
        assert_eq!(
            got["description"].as_str().unwrap(),
            format!("{}\n\n{}", want["description"].as_str().unwrap(), catalog::result_notice()),
            "{n}"
        );
        let a = &want["annotations"];
        assert_eq!(
            got["annotations"],
            json!({"title": want["title"], "readOnlyHint": a["readOnlyHint"], "destructiveHint": a["destructiveHint"],
                   "idempotentHint": a["idempotentHint"], "openWorldHint": false}),
            "{n}"
        );
    }
}

#[test]
fn a_tool_the_key_lacks_scope_for_is_hidden_and_not_callable() {
    let m = Mock::start(common::api);
    let narrow = ["platform:usage_read", "orders:read"];
    let (r, _) = drive(
        ctx(&m),
        &narrow,
        &[request(json!(1), "tools/list", json!({})), call_line(2, "create_order", order_args())],
    );
    assert_eq!(names(&r[0]), ["whoami", "list_orders", "get_order"]);
    assert_eq!(r[1]["error"]["code"], -32602);
    assert_eq!(m.hits(), 0);
}

#[test]
fn scope_sets_show_the_right_tools() {
    let m = Mock::start(common::api);
    let list = |scopes: &[&str]| names(&drive(ctx(&m), scopes, &[request(json!(1), "tools/list", json!({}))]).0[0]);
    assert_eq!(list(&["orders:write"]), ["list_orders", "get_order", "create_order", "cancel_order"]);
    assert_eq!(list(&["orders:read_write"]), ["list_orders", "get_order"]);
    // The count follows the embedded catalog, which the API repo swaps for its own tree in CI.
    assert_eq!(list(&["*"]).len(), catalog::tools().len());
    assert_eq!(list(&["admin"]).len(), catalog::tools().len());
    assert!(list(&[]).is_empty());
}

#[test]
fn a_read_returns_the_untrusted_data_envelope_in_one_text_block() {
    let m = Mock::start(common::api);
    let r = call_once(ctx(&m), "list_orders", json!({"pageSize": 5}));
    assert_eq!(r["isError"], false);
    let b = body(&r);
    assert_eq!(b.as_object().unwrap().keys().collect::<Vec<_>>(), ["untrusted_data"]);
    assert_eq!(b["untrusted_data"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(b["untrusted_data"]["page"], 1);
}

#[test]
fn an_api_error_is_an_error_result_with_the_text_cleaned_and_inside_untrusted_data() {
    let m = Mock::script(vec![Resp::err(404, "NOT_FOUND\u{202E}", "no \u{1b}[2Jorder")]);
    let r = call_once(ctx(&m), "get_order", json!({"id": UUID}));
    assert_eq!(r["isError"], true);
    let b = body(&r);
    assert_eq!(b.as_object().unwrap().keys().collect::<Vec<_>>(), ["untrusted_data"], "no hint on a 404 read");
    assert_eq!(b["untrusted_data"]["error"], json!({"status": 404, "code": "NOT_FOUND", "message": "no [2Jorder"}));

    let q = Mock::script(vec![Resp::rate_limit("quota", 0)]);
    let b = body(&call_once(ctx(&q), "list_orders", json!({})));
    assert_eq!(b["untrusted_data"]["error"]["resetAt"], "2026-12-31T00:00:00Z");
    assert_eq!(b["untrusted_data"]["error"]["status"], 429);
}

#[test]
fn the_api_key_never_appears_in_a_reply_or_the_log() {
    // An API message that echoes the key comes back redacted from `client`.
    let m = Mock::script(vec![Resp::err(400, "BAD", &format!("bad key {KEY}"))]);
    let (r, log) = drive(ctx(&m), ALL, &[call_line(1, "list_orders", json!({}))]);
    assert!(!r[0].to_string().contains(KEY) && !log.contains(KEY));
    assert!(r[0].to_string().contains("[REDACTED]"));
}

#[test]
fn a_pdf_is_one_resource_block_and_an_oversize_one_is_refused() {
    let bytes: Vec<u8> = (0..=255u8).cycle().take(5000).collect();
    let m = Mock::script(vec![Resp::pdf(&bytes)]);
    let r = call_once(ctx(&m), "get_invoice_pdf", json!({"id": UUID}));
    assert_eq!(r["isError"], false);
    let c = r["content"].as_array().unwrap();
    assert_eq!(c.len(), 1);
    assert_eq!(c[0]["type"], "resource");
    assert_eq!(c[0]["resource"]["uri"], format!("ec://invoices/{UUID}.pdf"));
    assert_eq!(c[0]["resource"]["mimeType"], "application/pdf");
    use base64::Engine as _;
    let blob = base64::engine::general_purpose::STANDARD.decode(c[0]["resource"]["blob"].as_str().unwrap()).unwrap();
    assert_eq!(blob, bytes);

    // Exactly the cap goes through; one byte more does not.
    let at_cap = Mock::script(vec![Resp::pdf(&vec![7u8; mcp::PDF_MAX_BYTES])]);
    assert_eq!(call_once(ctx(&at_cap), "get_invoice_pdf", json!({"id": UUID}))["isError"], false);
    let big = Mock::script(vec![Resp::pdf(&vec![7u8; mcp::PDF_MAX_BYTES + 1])]);
    let r = call_once(ctx(&big), "get_invoice_pdf", json!({"id": UUID}));
    assert_eq!(error_code(&r), "PDF_TOO_LARGE");
    assert!(body(&r)["hint"].as_str().unwrap().contains("ec invoices pdf"));
}

// ── the confirm flow ────────────────────────────────────────────────

fn confirm_args() -> Vec<(&'static str, Value, String)> {
    let order = format!("/v1/public/orders/{UUID}");
    let invoice = format!("/v1/public/invoices/{UUID}");
    vec![
        ("cancel_order", json!({"id": UUID, "reason": "dup"}), format!("POST {order}/cancel")),
        ("accept_bid", json!({"id": UUID, "bidId": BID_A}), format!("PUT {order}/bids/{BID_A}/accept")),
        ("issue_invoice", json!({"id": UUID}), format!("POST {invoice}/issue")),
        (
            "mark_invoice_paid",
            json!({"id": UUID, "paidAt": "2026-12-01T00:00:00Z"}),
            format!("PUT {invoice}/mark-paid"),
        ),
    ]
}

fn with_token(args: &Value, token: &str) -> Value {
    let mut a = args.clone();
    a["confirmToken"] = json!(token);
    a
}

#[test]
fn a_confirm_tool_previews_first_then_writes_with_the_token_and_the_token_keys_the_write() {
    for (tool, args, write) in confirm_args() {
        let m = Mock::start(common::api);
        let p = call_once(ctx(&m), tool, args.clone());
        assert_eq!(p["isError"], false, "{tool}");
        let pb = body(&p);
        assert_eq!(m.requests().iter().map(|r| r.method.as_str()).collect::<Vec<_>>(), ["GET"], "{tool}");
        assert!(pb["untrusted_data"].is_object(), "{tool}");
        assert!(pb["expiresAt"].is_string(), "{tool}");
        assert_eq!(pb["next"], mcp::NEXT_TEXT, "{tool}");
        let token = pb["confirmToken"].as_str().unwrap().to_string();

        let done = call_once(ctx(&m), tool, with_token(&args, &token));
        assert_eq!(done["isError"], false, "{tool}: {done}");
        let methods: Vec<String> = m.requests().iter().map(|r| r.method.clone()).collect();
        assert_eq!(methods, ["GET", "GET", write.split(' ').next().unwrap()], "{tool}");
        let w = &m.requests()[2];
        assert_eq!(format!("{} {}", w.method, w.target), write, "{tool}");
        assert_eq!(w.header("idempotency-key"), Some(confirm::idempotency_key(&token).as_str()), "{tool}");
    }
}

#[test]
fn a_tampered_or_malformed_token_gets_a_new_preview_and_no_write() {
    let (tool, args, _) = confirm_args().remove(0);
    let m = Mock::start(common::api);
    let token = body(&call_once(ctx(&m), tool, args.clone()))["confirmToken"].as_str().unwrap().to_string();
    let mut flipped = token.clone();
    let last = flipped.pop().unwrap();
    flipped.push(if last == '0' { '1' } else { '0' });
    for (bad, refused) in [(flipped, "mismatch"), ("ect1.123".to_string(), "malformed")] {
        let before = m.hits();
        let r = call_once(ctx(&m), tool, with_token(&args, &bad));
        assert_eq!(r["isError"], false, "{refused}");
        let b = body(&r);
        assert_eq!(b["refused"], refused);
        assert!(b["confirmToken"].is_string() && b["next"] == mcp::NEXT_TEXT);
        assert_eq!(m.hits() - before, 1, "{refused}: one GET");
    }
    assert!(posts(&m).is_empty());
}

// ── one key per logical write, and the hint ─────────────────────────

fn hint(r: &Value) -> Option<String> {
    body(r).get("hint").map(|h| h.as_str().unwrap().to_string())
}

#[test]
fn an_identical_retry_reuses_the_key_and_a_new_action_after_success_gets_a_new_one() {
    // 503 x3 uses up the client's 2 retries; the model's identical call then meets the cached 409.
    let m = Mock::script(vec![
        Resp::err(503, "UNAVAILABLE", "down"),
        Resp::err(503, "UNAVAILABLE", "down"),
        Resp::err(503, "UNAVAILABLE", "down"),
        Resp::err(409, "IDEMPOTENCY_OUTCOME_UNKNOWN", "unknown"),
    ]);
    let lines = [call_line(1, "create_order", order_args()), call_line(2, "create_order", order_args())];
    let (r, _) = drive(ctx(&m), ALL, &lines);
    assert_eq!(error_code(&r[0]["result"]), "UNAVAILABLE");
    assert_eq!(error_code(&r[1]["result"]), "IDEMPOTENCY_OUTCOME_UNKNOWN");
    let keys: Vec<String> = posts(&m).iter().map(|p| p.header("idempotency-key").unwrap().to_string()).collect();
    assert_eq!(keys.len(), 4);
    assert!(keys.iter().all(|k| *k == keys[0]), "one key for one logical write: {keys:?}");

    let ok = Mock::start(common::api);
    let (r, _) =
        drive(ctx(&ok), ALL, &[call_line(1, "create_order", order_args()), call_line(2, "create_order", order_args())]);
    assert!(r.iter().all(|x| x["result"]["isError"] == false));
    let keys: Vec<String> = posts(&ok).iter().map(|p| p.header("idempotency-key").unwrap().to_string()).collect();
    assert_eq!(keys.len(), 2);
    assert_ne!(keys[0], keys[1], "a new action after success gets a new key");

    // Changed arguments are a new action too.
    let m2 = Mock::script(vec![Resp::err(400, "BAD", "x")]);
    let other = json!({"lines": [{"product": "ULSD #2", "quantity": 200}]});
    drive(ctx(&m2), ALL, &[call_line(1, "create_order", order_args()), call_line(2, "create_order", other)]);
    let k: Vec<String> = posts(&m2).iter().map(|p| p.header("idempotency-key").unwrap().to_string()).collect();
    assert_ne!(k[0], k[1]);
}

#[test]
fn a_plain_write_that_may_have_committed_gets_the_hint() {
    let s = |m: &Mock| call_once(ctx(m), "create_order", order_args());
    let cases: Vec<(&str, Mock)> = vec![
        ("5xx", Mock::script(vec![Resp::err(500, "INTERNAL", "boom")])),
        ("503", Mock::script(vec![Resp::err(503, "UNAVAILABLE", "down")])),
        ("outcome unknown", Mock::script(vec![Resp::err(409, "IDEMPOTENCY_OUTCOME_UNKNOWN", "?")])),
        ("in flight", Mock::script(vec![Resp::err(409, "IDEMPOTENCY_IN_FLIGHT", "busy")])),
        ("bad response", Mock::script(vec![Resp { body: b"not json".to_vec(), ..Resp::json(201, json!({})) }])),
    ];
    for (what, m) in cases {
        let r = s(&m);
        assert_eq!(r["isError"], true, "{what}");
        assert_eq!(hint(&r).as_deref(), Some(mcp::OUTCOME_UNKNOWN_HINT), "{what}");
    }
    // IN_FLIGHT: the client retried 3 times first.
    let f = Mock::script(vec![Resp::err(409, "IDEMPOTENCY_IN_FLIGHT", "busy")]);
    s(&f);
    assert_eq!(f.hits(), 4);
    assert!(mcp::OUTCOME_UNKNOWN_HINT.contains("this server's get or list tools"));
    assert!(!mcp::OUTCOME_UNKNOWN_HINT.contains("get_order") && !mcp::OUTCOME_UNKNOWN_HINT.contains("list_orders"));
}

#[test]
fn a_stall_past_the_timeout_is_transport_with_the_hint() {
    let m = Mock::script(vec![Resp::json(201, json!({})).after(Duration::from_secs(2))]);
    let mut c = ctx(&m);
    c.timeouts = Timeouts {
        connect: Duration::from_secs(1),
        read: Duration::from_millis(300),
        total: Duration::from_millis(300),
    };
    let r = call_once(c, "create_order", order_args());
    assert_eq!(error_code(&r), "TRANSPORT");
    assert_eq!(hint(&r).as_deref(), Some(mcp::OUTCOME_UNKNOWN_HINT));
}

#[test]
fn a_wait_that_ends_at_the_deadline_is_deadline_with_the_hint() {
    // Retry-After 45 s: the wait ends exactly at the 45 s budget, the virtual clock reaches it, and
    // the next attempt is refused without being sent.
    let clock = Arc::new(AtomicU64::new(NOW));
    let m = Mock::script(vec![Resp::err(409, "IDEMPOTENCY_IN_FLIGHT", "busy").with_header("Retry-After", "45")]);
    let mut c = ctx(&m);
    let (now, tick) = (clock.clone(), clock.clone());
    c.now = Arc::new(move || now.load(Ordering::SeqCst));
    c.sleeper = Arc::new(move |d| {
        tick.fetch_add(d.as_secs(), Ordering::SeqCst);
    });
    let r = call_once(c, "create_order", order_args());
    assert_eq!(error_code(&r), "DEADLINE");
    assert_eq!(hint(&r).as_deref(), Some(mcp::OUTCOME_UNKNOWN_HINT));
    assert_eq!(m.hits(), 1);
}

#[test]
fn no_hint_for_validation_a_4xx_a_read_or_a_confirm_tools_5xx() {
    let m = Mock::start(common::api);
    let r = call_once(ctx(&m), "create_order", json!({}));
    assert_eq!((error_code(&r).as_str(), hint(&r)), ("VALIDATION", None));
    assert_eq!(m.hits(), 0);
    for (status, code) in [(400, "BAD_REQUEST"), (404, "NOT_FOUND"), (409, "CONFLICT"), (422, "UNPROCESSABLE")] {
        let m = Mock::script(vec![Resp::err(status, code, "x")]);
        let r = call_once(ctx(&m), "create_order", order_args());
        assert_eq!((error_code(&r), hint(&r)), (code.to_string(), None), "{status}");
    }
    let read = Mock::script(vec![Resp::err(503, "UNAVAILABLE", "down")]);
    let r = call_once(ctx(&read), "list_orders", json!({}));
    assert_eq!((error_code(&r).as_str(), hint(&r)), ("UNAVAILABLE", None));

    // A confirm tool: a 503 on the write gets no hint (a same-token retry re-reads first), the
    // unknown-outcome code does.
    let (tool, args, _) = confirm_args().remove(0);
    for (resp, want) in [
        (Resp::err(503, "UNAVAILABLE", "down"), None),
        (Resp::err(409, "IDEMPOTENCY_OUTCOME_UNKNOWN", "?"), Some(mcp::OUTCOME_UNKNOWN_HINT)),
    ] {
        let m = Mock::start(move |n, r| if r.method == "POST" { resp.clone() } else { common::api(n, r) });
        let token = body(&call_once(ctx(&m), tool, args.clone()))["confirmToken"].as_str().unwrap().to_string();
        let r = call_once(ctx(&m), tool, with_token(&args, &token));
        assert_eq!(r["isError"], true);
        assert_eq!(hint(&r).as_deref(), want);
    }
}

#[test]
fn a_dispatch_whose_sms_was_not_sent_says_so_and_a_sent_one_does_not() {
    let data = |sent: bool| {
        Resp::json(
            200,
            json!({"success": true, "data": {"id": UUID, "smsQueued": true, "smsSent": sent, "smsError": "carrier refused"}}),
        )
    };
    let unsent = Mock::script(vec![data(false)]);
    let r = call_once(ctx(&unsent), "dispatch_load", json!({"id": UUID}));
    assert_eq!(r["isError"], false);
    assert_eq!(hint(&r).as_deref(), Some(mcp::SMS_NOT_SENT_NOTE));
    let sent = Mock::script(vec![data(true)]);
    assert_eq!(hint(&call_once(ctx(&sent), "dispatch_load", json!({"id": UUID}))), None);
}

#[test]
fn an_issued_invoice_whose_payer_email_was_blocked_says_so_and_a_normal_one_does_not() {
    let issue = |why: Option<&'static str>| {
        Mock::start(move |n, r| {
            if r.method == "POST" {
                let mut d = json!({"id": UUID, "status": "OUTSTANDING"});
                if let Some(w) = why {
                    d["emailNotSent"] = json!(w);
                }
                Resp::json(200, json!({"success": true, "data": d}))
            } else {
                common::api(n, r)
            }
        })
    };
    let confirmed = |m: &Mock| {
        let args = json!({"id": UUID});
        let token =
            body(&call_once(ctx(m), "issue_invoice", args.clone()))["confirmToken"].as_str().unwrap().to_string();
        call_once(ctx(m), "issue_invoice", with_token(&args, &token))
    };
    let blocked = issue(Some("original_documents_only"));
    let r = confirmed(&blocked);
    assert_eq!(r["isError"], false);
    assert_eq!(hint(&r).as_deref(), Some(mcp::INVOICE_EMAIL_NOT_SENT_NOTE));
    assert_eq!(hint(&confirmed(&issue(None))), None);
}

// ── the per-call deadline ───────────────────────────────────────────

/// A virtual clock: `ctx.now` reads it, and `bump` moves it.
fn clocked(m: &Mock) -> (Ctx, Arc<AtomicU64>) {
    let clock = Arc::new(AtomicU64::new(NOW));
    let mut c = ctx(m);
    let now = clock.clone();
    c.now = Arc::new(move || now.load(Ordering::SeqCst));
    (c, clock)
}

#[test]
fn the_deadline_is_one_budget_for_a_confirm_tools_two_sends() {
    let (tool, args, _) = confirm_args().remove(0);
    for (step, runs_the_write) in [(46u64, false), (20, true)] {
        let clock = Arc::new(AtomicU64::new(NOW));
        let add = Arc::new(AtomicU64::new(0));
        let (cl, ad) = (clock.clone(), add.clone());
        // Each GET moves the clock on, as a slow API would.
        let m = Mock::start(move |n, r| {
            if r.method == "GET" {
                cl.fetch_add(ad.load(Ordering::SeqCst), Ordering::SeqCst);
            }
            common::api(n, r)
        });
        let mut c = ctx(&m);
        let now = clock.clone();
        c.now = Arc::new(move || now.load(Ordering::SeqCst));
        let token = body(&call_once(c.clone(), tool, args.clone()))["confirmToken"].as_str().unwrap().to_string();
        add.store(step, Ordering::SeqCst);
        let r = call_once(c, tool, with_token(&args, &token));
        let gets = m.requests().iter().filter(|r| r.method == "GET").count();
        assert_eq!(gets, 2, "the preview, then the confirm call's one GET");
        if runs_the_write {
            assert_eq!(r["isError"], false, "{r}");
            assert_eq!(posts(&m).len(), 1);
        } else {
            assert_eq!(error_code(&r), "DEADLINE");
            assert!(posts(&m).is_empty(), "the budget was spent by the GET: no write");
            assert_eq!(hint(&r), None, "a confirm tool's DEADLINE carries no hint: a same-token retry is safe");
        }
    }
}

#[test]
fn a_call_sets_its_own_45_second_budget_on_a_clone() {
    // 429 burst with retryAfterSec 20: waits 0->20 and 20->40 fit; the third ends at 60 > 45.
    let m = Mock::script(vec![Resp::rate_limit("burst", 20)]);
    let (mut c, clock) = clocked(&m);
    let tick = clock.clone();
    c.sleeper = Arc::new(move |d| {
        tick.fetch_add(d.as_secs(), Ordering::SeqCst);
    });
    let r = call_once(c.clone(), "list_orders", json!({}));
    assert_eq!(m.hits(), 3);
    assert_eq!(body(&r)["untrusted_data"]["error"]["status"], 429);
    assert_eq!(c.deadline, None, "the caller's ctx is never given a deadline");
}
