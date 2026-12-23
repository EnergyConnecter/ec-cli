//! `ec_core` against the mock, by tool name, with no clap tree: the library seam
//! for `ec mcp`, the envelopes, and every retry rule with an injected sleeper.

mod common;

use common::{Mock, Resp, UUID};
use ec_core::{execute, prepare, Ctx, ErrorKind, Timeouts, ToolOutput};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A ctx whose sleeper records the waits instead of sleeping.
fn ctx(m: &Mock) -> (Ctx, Arc<Mutex<Vec<Duration>>>) {
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let mut c = Ctx::new(m.url(), Some("ec_test_sentinelkey".into()));
    let s = sleeps.clone();
    c.sleeper = Arc::new(move |d| s.lock().unwrap().push(d));
    (c, sleeps)
}

fn secs(s: &Arc<Mutex<Vec<Duration>>>) -> Vec<u64> {
    s.lock().unwrap().iter().map(Duration::as_secs).collect()
}

fn json_of(o: ToolOutput) -> Value {
    match o {
        ToolOutput::Json(v) => v,
        ToolOutput::Bytes(_) => panic!("bytes"),
        ToolOutput::Preview(_) => panic!("preview"),
    }
}

fn preview_of(o: ToolOutput) -> Value {
    match o {
        ToolOutput::Preview(v) => v,
        ToolOutput::Json(_) | ToolOutput::Bytes(_) => panic!("expected a preview"),
    }
}

#[test]
fn execute_by_tool_name_list_and_create() {
    let m = Mock::start(common::api);
    let (c, _) = ctx(&m);
    let list = json_of(execute("list_orders", &json!({"pageSize": 5, "status": "DRAFT"}), &c).unwrap());
    assert_eq!(list["untrusted_data"]["page"], 1);
    assert_eq!(list["untrusted_data"]["items"].as_array().unwrap().len(), 1);

    let created =
        json_of(execute("create_order", &json!({"lines": [{"product": "ULSD #2", "quantity": 100}]}), &c).unwrap());
    assert_eq!(created["untrusted_data"]["poNumber"], "PO-7");

    let reqs = m.requests();
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].target, "/v1/public/orders?pageSize=5&status=DRAFT");
    assert_eq!(reqs[0].header("x-api-key"), Some("ec_test_sentinelkey"));
    assert!(reqs[0].header("idempotency-key").is_none());
    assert_eq!(reqs[1].method, "POST");
    assert_eq!(reqs[1].path(), "/v1/public/orders");
    assert_eq!(reqs[1].header("content-type"), Some("application/json"));
    assert_eq!(reqs[1].header("idempotency-key").map(str::len), Some(32));
    assert_eq!(
        serde_json::from_str::<Value>(&reqs[1].body).unwrap(),
        json!({"lines": [{"product": "ULSD #2", "quantity": 100}]})
    );
}

#[test]
fn prepare_validates_and_builds_without_a_key_or_a_request() {
    let m = Mock::start(common::api);
    let c = Ctx::new(m.url(), None);
    let p = prepare("get_order", &json!({"id": UUID}), &c).unwrap();
    assert_eq!(p.url, format!("{}/orders/{UUID}", m.url()));
    let e = prepare("get_order", &json!({"id": "nope"}), &c).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Usage);
    assert!(e.message.contains("$.id"));
    assert_eq!(m.hits(), 0);
}

#[test]
fn the_three_envelopes_give_one_page_shape() {
    let want = |items: usize, page: u64, size: u64, more: bool, total: Value| json!({"untrusted_data": {"items": vec![json!({"id": 1}); items], "page": page, "pageSize": size, "hasMore": more, "total": total}});
    let meta = Mock::script(vec![Resp::json(
        200,
        json!({"success": true, "data": [{"id": 1}], "meta": {"total": 40, "page": 2, "pageSize": 1, "totalPages": 40, "hasMore": true}}),
    )]);
    assert_eq!(json_of(execute("list_orders", &json!({}), &ctx(&meta).0).unwrap()), want(1, 2, 1, true, json!(40)));
    let bare = Mock::script(vec![Resp::json(200, json!({"success": true, "data": [{"id": 1}]}))]);
    assert_eq!(
        json_of(execute("list_bids", &json!({"id": UUID}), &ctx(&bare).0).unwrap()),
        want(1, 1, 1, false, json!(1))
    );
    let board = Mock::script(vec![Resp::json(
        200,
        json!({"success": true, "data": {"loads": [{"id": 1}], "pagination": {"page": 3, "pageSize": 20, "hasMore": true}}}),
    )]);
    assert_eq!(
        json_of(execute("list_load_board", &json!({}), &ctx(&board).0).unwrap()),
        want(1, 3, 20, true, Value::Null)
    );
}

#[test]
fn a_pdf_comes_back_as_bytes_and_anything_else_is_an_error() {
    let ok = Mock::script(vec![Resp::pdf(b"%PDF-1.4 x")]);
    match execute("get_invoice_pdf", &json!({"id": UUID}), &ctx(&ok).0).unwrap() {
        ToolOutput::Bytes(b) => assert_eq!(b, b"%PDF-1.4 x"),
        ToolOutput::Json(_) | ToolOutput::Preview(_) => panic!("json"),
    }
    let bad = Mock::script(vec![Resp::json(200, json!({"success": true}))]);
    let e = execute("get_invoice_pdf", &json!({"id": UUID}), &ctx(&bad).0).unwrap_err();
    assert_eq!(e.code, "NOT_A_PDF");
}

// ── retry rules ─────────────────────────────────────────────────────

const ORDER: fn() -> Value = || json!({"lines": [{"product": "ULSD", "quantity": 1}]});

#[test]
fn burst_429_waits_retry_after_capped_at_60_and_retries_three_times() {
    let m = Mock::script(vec![
        Resp::rate_limit("burst", 2),
        Resp::rate_limit("burst", 120),
        Resp::rate_limit("burst", 1),
        Resp::json(200, common::me(false)),
    ]);
    let (c, sleeps) = ctx(&m);
    assert!(execute("whoami", &json!({}), &c).is_ok());
    assert_eq!(m.hits(), 4);
    assert_eq!(secs(&sleeps), vec![2, 60, 1]);

    let m = Mock::script(vec![Resp::rate_limit("burst", 1)]);
    let (c, sleeps) = ctx(&m);
    let e = execute("whoami", &json!({}), &c).unwrap_err();
    assert_eq!((e.kind, e.status), (ErrorKind::RateLimited, Some(429)));
    assert_eq!((m.hits(), sleeps.lock().unwrap().len()), (4, 3));
}

#[test]
fn quota_429_does_not_retry_and_carries_reset_at() {
    let m = Mock::script(vec![Resp::rate_limit("quota", 3600)]);
    let (c, sleeps) = ctx(&m);
    let e = execute("whoami", &json!({}), &c).unwrap_err();
    assert_eq!(e.kind, ErrorKind::RateLimited);
    assert_eq!(e.reset_at.as_deref(), Some("2026-12-31T00:00:00Z"));
    assert_eq!((m.hits(), sleeps.lock().unwrap().len()), (1, 0));
}

#[test]
fn in_flight_409_retries_with_the_same_key_three_times() {
    let inflight = || Resp::err(409, "IDEMPOTENCY_IN_FLIGHT", "still running").with_header("Retry-After", "1");
    let m = Mock::script(vec![inflight(), inflight(), common::api(0, &fake_post())]);
    let (c, sleeps) = ctx(&m);
    assert!(execute("create_order", &ORDER(), &c).is_ok());
    let keys: Vec<_> = m.requests().iter().map(|r| r.header("idempotency-key").unwrap().to_string()).collect();
    assert_eq!(keys.len(), 3);
    assert!(keys.iter().all(|k| *k == keys[0]), "{keys:?}");
    assert_eq!(secs(&sleeps), vec![1, 1]);

    let m = Mock::script(vec![inflight()]);
    let (c, _) = ctx(&m);
    let e = execute("create_order", &ORDER(), &c).unwrap_err();
    assert_eq!((e.kind, m.hits()), (ErrorKind::Conflict, 4));
}

fn fake_post() -> common::Req {
    common::Req { method: "POST".into(), target: "/v1/public/orders".into(), headers: vec![], body: String::new() }
}

#[test]
fn any_other_409_exits_conflict_with_one_request() {
    for code in ["IDEMPOTENCY_KEY_CONFLICT", "IDEMPOTENCY_OUTCOME_UNKNOWN", "ORDER_STATE"] {
        let m = Mock::script(vec![Resp::err(409, code, "no")]);
        let (c, sleeps) = ctx(&m);
        let e = execute("create_order", &ORDER(), &c).unwrap_err();
        assert_eq!(
            (e.kind, e.code.as_str(), m.hits(), sleeps.lock().unwrap().len()),
            (ErrorKind::Conflict, code, 1, 0)
        );
    }
}

#[test]
fn gateway_errors_retry_twice_and_a_write_keeps_its_key() {
    for status in [502u16, 503, 504] {
        let m = Mock::script(vec![
            Resp::err(status, "UP", "x"),
            Resp::err(status, "UP", "x"),
            common::api(0, &fake_post()),
        ]);
        let (c, sleeps) = ctx(&m);
        assert!(execute("create_order", &ORDER(), &c).is_ok(), "{status}");
        let keys: Vec<_> = m.requests().iter().map(|r| r.header("idempotency-key").unwrap().to_string()).collect();
        assert_eq!(keys.len(), 3);
        assert!(keys.iter().all(|k| *k == keys[0]));
        assert_eq!(sleeps.lock().unwrap().len(), 2);
    }
    let m = Mock::script(vec![Resp::err(503, "UP", "x")]);
    let (c, _) = ctx(&m);
    let e = execute("whoami", &json!({}), &c).unwrap_err();
    assert_eq!((e.kind, e.status, m.hits()), (ErrorKind::Other, Some(503), 3));
}

#[test]
fn a_stalled_dispatch_retries_with_the_same_key_and_body() {
    // The first answer is slower than the 1 s timeouts; the retry must carry the same key. ureq 2
    // applies `timeout_read` to the body only, so a stall before the headers ends at `total`: set both.
    let m = Mock::start(|n, _| {
        let ok = Resp::json(200, json!({"success": true, "data": {"orderId": UUID, "smsQueued": false}}));
        if n == 0 {
            ok.after(Duration::from_millis(1600))
        } else {
            ok
        }
    });
    let (mut c, sleeps) = ctx(&m);
    c.timeouts =
        Timeouts { connect: Duration::from_secs(1), read: Duration::from_secs(1), total: Duration::from_secs(1) };
    let args = json!({"id": UUID, "driverName": "Dee", "driverPhone": "5551234567", "channels": ["sms"]});
    assert!(execute("dispatch_load", &args, &c).is_ok());
    let reqs = m.requests();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].header("idempotency-key").is_some());
    assert_eq!(reqs[0].header("idempotency-key"), reqs[1].header("idempotency-key"));
    assert_eq!(reqs[0].body, reqs[1].body);
    assert_eq!(sleeps.lock().unwrap().len(), 1);
}

#[test]
fn a_500_is_one_request() {
    let m = Mock::script(vec![Resp::err(500, "INTERNAL", "boom")]);
    let (c, sleeps) = ctx(&m);
    let e = execute("whoami", &json!({}), &c).unwrap_err();
    assert_eq!((e.kind, e.status, m.hits(), sleeps.lock().unwrap().len()), (ErrorKind::Other, Some(500), 1, 0));
}

#[test]
fn a_refused_connection_is_a_transport_error_after_two_retries() {
    // The local end of an open connection: nothing listens on its port, and no other test can take it
    // while `held` is open.
    let peer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let held = std::net::TcpStream::connect(peer.local_addr().unwrap()).unwrap();
    let port = held.local_addr().unwrap().port();
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let mut c = Ctx::new(format!("http://127.0.0.1:{port}/v1/public"), Some("ec_test_sentinelkey".into()));
    let s = sleeps.clone();
    c.sleeper = Arc::new(move |d| s.lock().unwrap().push(d));
    let e = execute("whoami", &json!({}), &c).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Transport);
    assert_eq!(sleeps.lock().unwrap().len(), 2);
    assert!(!e.message.contains("sentinelkey"));
}

#[test]
fn a_stalled_server_hits_the_read_timeout_and_counts_as_transport() {
    let m = Mock::script(vec![Resp::json(200, common::me(false)).after(Duration::from_millis(600))]);
    let (mut c, sleeps) = ctx(&m);
    c.timeouts = Timeouts {
        connect: Duration::from_millis(200),
        read: Duration::from_millis(100),
        total: Duration::from_millis(400),
    };
    let started = std::time::Instant::now();
    let e = execute("whoami", &json!({}), &c).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Transport);
    assert_eq!(sleeps.lock().unwrap().len(), 2);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn no_credential_is_an_auth_error_with_no_request() {
    let m = Mock::start(common::api);
    let c = Ctx::new(m.url(), None);
    let e = execute("whoami", &json!({}), &c).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Auth);
    assert_eq!(m.hits(), 0);
}

#[test]
fn an_error_body_that_echoes_the_key_is_redacted() {
    let m = Mock::script(vec![Resp::err(401, "UNAUTHORIZED", "bad key ec_test_sentinelkey")]);
    let (c, _) = ctx(&m);
    let e = execute("whoami", &json!({}), &c).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Auth);
    assert!(!e.message.contains("sentinelkey"), "{}", e.message);
}

/// The perf fixture is what the plan says: 100 rows of about 2 KB, every `Order` property.
#[test]
fn the_perf_fixture_has_every_order_property_and_is_page_sized() {
    let row = common::order_row(0);
    let props = common::spec()["components"]["schemas"]["Order"]["properties"].as_object().unwrap();
    assert_eq!(row.as_object().unwrap().len(), props.len(), "a row carries every property of the spec's Order");
    let row_bytes = row.to_string().len();
    // Lower bounds only: a spec change that grows `Order` is not a CLI defect.
    assert!(row_bytes > 2000, "a row is at least 2 KB, got {row_bytes}");
    let page_bytes = common::order_page(1, 100, 50).to_string().len();
    assert!(page_bytes > 190_000, "a page is about 200 KB, got {page_bytes}");
}

// ── the confirm flow: preview, token, write ─────────────────────────

const NOW: u64 = 1_800_000_000;
const OTHER_UUID: &str = "123e4567-e89b-12d3-a456-426614174999";

/// `c` with the clock fixed at `now`.
fn at(c: &Ctx, now: u64) -> Ctx {
    let mut c = c.clone();
    c.now = Arc::new(move || now);
    c
}

/// Each confirm tool: its arguments, the preview read, the write, and the write's body.
type Case = (&'static str, Value, String, (&'static str, String), Value);

fn confirm_cases() -> Vec<Case> {
    let order = format!("/v1/public/orders/{UUID}");
    let invoice = format!("/v1/public/invoices/{UUID}");
    vec![
        (
            "cancel_order",
            json!({"id": UUID, "reason": "dup"}),
            order.clone(),
            ("POST", format!("{order}/cancel")),
            json!({"reason": "dup"}),
        ),
        ("issue_invoice", json!({"id": UUID}), invoice.clone(), ("POST", format!("{invoice}/issue")), json!({})),
        (
            "mark_invoice_paid",
            json!({"id": UUID, "paidAt": "2026-12-01T00:00:00Z", "notes": "check 12"}),
            invoice.clone(),
            ("PUT", format!("{invoice}/mark-paid")),
            json!({"paidAt": "2026-12-01T00:00:00Z", "notes": "check 12"}),
        ),
        (
            "accept_bid",
            json!({"id": UUID, "bidId": common::BID_A}),
            format!("{order}/bids"),
            ("PUT", format!("{order}/bids/{}/accept", common::BID_A)),
            json!({}),
        ),
    ]
}

fn with_token(args: &Value, token: &str) -> Value {
    let mut a = args.clone();
    a["confirmToken"] = json!(token);
    a
}

fn only_reads(m: &Mock) -> bool {
    m.requests().iter().all(|r| r.method == "GET")
}

fn token_of(tool: &str, args: &Value, c: &Ctx) -> String {
    preview_of(execute(tool, args, c).unwrap())["confirmToken"].as_str().unwrap().to_string()
}

#[test]
fn a_preview_sends_one_get_with_no_query_and_returns_a_token() {
    for (tool, args, read, _, _) in confirm_cases() {
        let m = Mock::start(common::api);
        let (c, _) = ctx(&m);
        let p = preview_of(execute(tool, &args, &at(&c, NOW)).unwrap());
        assert_eq!(m.hits(), 1, "{tool}");
        let r = &m.requests()[0];
        assert_eq!((r.method.as_str(), r.target.as_str()), ("GET", read.as_str()), "{tool}: path only, no query");
        assert!(p["confirmToken"].as_str().unwrap().starts_with("ect1."), "{tool}");
        assert_eq!(p["expiresAt"], ec_core::confirm::rfc3339(NOW + 300), "{tool}");
        assert!(p.get("refused").is_none(), "{tool}");
        assert!(p.get("untrusted_data").is_some(), "{tool}");
    }
}

#[test]
fn the_bid_preview_is_the_bare_page_of_all_bids_with_the_selected_one_named_outside_it() {
    let m = Mock::start(common::api);
    let (c, _) = ctx(&m);
    let args = json!({"id": UUID, "bidId": common::BID_B});
    let p = preview_of(execute("accept_bid", &args, &at(&c, NOW)).unwrap());
    let page = &p["untrusted_data"];
    assert_eq!(
        (page["page"].clone(), page["pageSize"].clone(), page["hasMore"].clone(), page["total"].clone()),
        (json!(1), json!(2), json!(false), json!(2))
    );
    let ids: Vec<&str> = page["items"].as_array().unwrap().iter().map(|b| b["id"].as_str().unwrap()).collect();
    assert_eq!(ids, [common::BID_A, common::BID_B]);
    assert_eq!(p["selected"], json!({"bidId": common::BID_B}));
    assert!(page.get("selected").is_none(), "selected is never inside the API's data");
    // A record preview names no selected row.
    let o = preview_of(execute("cancel_order", &json!({"id": UUID}), &at(&c, NOW)).unwrap());
    assert!(o.get("selected").is_none() && o["untrusted_data"]["poNumber"] == "PO-2");
}

#[test]
fn a_valid_token_sends_exactly_the_write_keyed_by_the_token() {
    for (tool, args, _, (method, path), body) in confirm_cases() {
        let m = Mock::start(common::api);
        let (c, _) = ctx(&m);
        let c = at(&c, NOW);
        let token = token_of(tool, &args, &c);
        let done = json_of(execute(tool, &with_token(&args, &token), &c).unwrap());
        assert!(done["untrusted_data"].is_object(), "{tool}");
        let methods: Vec<String> = m.requests().iter().map(|r| r.method.clone()).collect();
        assert_eq!(methods, ["GET", "GET", method], "{tool}: the preview, the re-read, then exactly the write");
        let w = &m.requests()[2];
        assert_eq!((w.method.as_str(), w.target.as_str()), (method, path.as_str()), "{tool}");
        assert_eq!(serde_json::from_str::<Value>(&w.body).unwrap(), body, "{tool}");
        let key = ec_core::confirm::idempotency_key(&token);
        assert_eq!(w.header("idempotency-key"), Some(key.as_str()), "{tool}");
        assert!(ec_core::validate_idempotency_key(&key).is_ok());
        let seen = format!("{} {:?} {}", w.target, w.headers, w.body);
        assert!(!seen.contains(&token) && !seen.contains("confirmToken"), "{tool}: the token is sent nowhere");
    }
}

#[test]
fn the_tokens_key_beats_a_different_ctx_key() {
    let m = Mock::start(common::api);
    let (mut c, _) = ctx(&m);
    c.idempotency_key = Some("ctx-key-0123456789".into());
    let c = at(&c, NOW);
    let args = json!({"id": UUID});
    let token = token_of("cancel_order", &args, &c);
    execute("cancel_order", &with_token(&args, &token), &c).unwrap();
    let key = ec_core::confirm::idempotency_key(&token);
    assert_eq!(m.requests()[2].header("idempotency-key"), Some(key.as_str()));
}

#[test]
fn the_same_token_twice_sends_the_same_key() {
    let m = Mock::start(common::api);
    let (c, _) = ctx(&m);
    let c = at(&c, NOW);
    let args = json!({"id": UUID, "reason": "dup"});
    let confirmed = with_token(&args, &token_of("cancel_order", &args, &c));
    execute("cancel_order", &confirmed, &c).unwrap();
    execute("cancel_order", &confirmed, &c).unwrap();
    let reqs = m.requests();
    assert_eq!((reqs.len(), reqs[2].method.as_str(), reqs[4].method.as_str()), (5, "POST", "POST"));
    assert_eq!(reqs[2].header("idempotency-key"), reqs[4].header("idempotency-key"));
}

#[test]
fn argument_order_does_not_matter() {
    let m = Mock::start(common::api);
    let (c, _) = ctx(&m);
    let c = at(&c, NOW);
    let (_, args, _, _, body) = confirm_cases().remove(2);
    let token = token_of("mark_invoice_paid", &args, &c);
    let mut reordered = serde_json::Map::new();
    reordered.insert("notes".into(), args["notes"].clone());
    reordered.insert("confirmToken".into(), json!(token));
    reordered.insert("paidAt".into(), args["paidAt"].clone());
    reordered.insert("id".into(), args["id"].clone());
    json_of(execute("mark_invoice_paid", &Value::Object(reordered), &c).unwrap());
    assert_eq!(serde_json::from_str::<Value>(&m.requests()[2].body).unwrap(), body);
}

#[test]
fn an_expired_token_is_refused_at_expiry_and_after_with_a_fresh_preview() {
    let m = Mock::start(common::api);
    let (c, _) = ctx(&m);
    let args = json!({"id": UUID});
    let token = token_of("cancel_order", &args, &at(&c, NOW));
    for late in [NOW + 300, NOW + 301] {
        let p = preview_of(execute("cancel_order", &with_token(&args, &token), &at(&c, late)).unwrap());
        assert_eq!(p["refused"], "expired");
        assert_ne!(p["confirmToken"], json!(token));
        assert_eq!(p["expiresAt"], ec_core::confirm::rfc3339(late + 300));
    }
    assert!(only_reads(&m), "no write was sent");
    // One second before expiry still confirms.
    json_of(execute("cancel_order", &with_token(&args, &token), &at(&c, NOW + 299)).unwrap());
    assert_eq!(m.requests().last().unwrap().method, "POST");
}

#[test]
fn a_tampered_or_mismatched_token_is_refused_and_sends_no_write() {
    let m = Mock::start(common::api);
    let (c, _) = ctx(&m);
    let c = at(&c, NOW);
    let cancel = json!({"id": UUID, "reason": "dup"});
    let token = token_of("cancel_order", &cancel, &c);
    let parts: Vec<&str> = token.split('.').collect();
    let (exp, digest, mac) = (parts[1], parts[2], parts[3]);
    let last = if mac.ends_with('0') { '1' } else { '0' };
    let flipped = format!("ect1.{exp}.{digest}.{}{last}", &mac[..63]);
    let edited_expiry = format!("ect1.{}.{digest}.{mac}", exp.parse::<u64>().unwrap() + 1);
    // The preview digest is inside the MAC: another record's digest does not verify.
    let edited_digest = format!("ect1.{exp}.{}.{mac}", "0".repeat(64));
    let paid_token = token_of("mark_invoice_paid", &json!({"id": UUID, "notes": "a"}), &c);
    let accept_token = token_of("accept_bid", &json!({"id": UUID, "bidId": common::BID_A}), &c);

    let mut other_key = ctx(&m).0;
    other_key.api_key = Some("ec_test_othersentinel".into());
    let elsewhere = Mock::start(common::api);
    let mut other_url = ctx(&elsewhere).0;
    other_url.api_key = c.api_key.clone();

    let cases: Vec<(&str, &str, Value, String, &Ctx, &str)> = vec![
        ("one hex flipped", "cancel_order", cancel.clone(), flipped, &c, "mismatch"),
        ("expiry edited", "cancel_order", cancel.clone(), edited_expiry, &c, "mismatch"),
        ("preview digest edited", "cancel_order", cancel.clone(), edited_digest, &c, "mismatch"),
        ("other order id", "cancel_order", json!({"id": OTHER_UUID, "reason": "dup"}), token.clone(), &c, "mismatch"),
        ("other reason", "cancel_order", json!({"id": UUID, "reason": "x"}), token.clone(), &c, "mismatch"),
        ("other notes", "mark_invoice_paid", json!({"id": UUID, "notes": "b"}), paid_token, &c, "mismatch"),
        ("other bid", "accept_bid", json!({"id": UUID, "bidId": common::BID_B}), accept_token, &c, "mismatch"),
        ("other tool", "issue_invoice", json!({"id": UUID}), token.clone(), &c, "mismatch"),
        ("other key", "cancel_order", cancel.clone(), token.clone(), &other_key, "mismatch"),
        ("other api_url", "cancel_order", cancel.clone(), token.clone(), &other_url, "mismatch"),
        ("garbage", "cancel_order", cancel.clone(), "garbage".into(), &c, "malformed"),
    ];
    for (what, tool, args, tok, ctx, want) in cases {
        let p = preview_of(execute(tool, &with_token(&args, &tok), &at(ctx, NOW)).unwrap());
        assert_eq!(p["refused"], want, "{what}");
        assert_ne!(p["confirmToken"], json!(tok), "{what}: a new token");
    }
    assert!(only_reads(&m) && only_reads(&elsewhere), "no refused token sent a write");
}

/// A mock whose bid A rate is 2.1, or 2.9 once `bumped` is set: the carrier re-counters in between.
fn mock_with_a_movable_bid_rate(bumped: Arc<std::sync::atomic::AtomicBool>) -> Mock {
    Mock::start(move |n, r| {
        if r.method == "GET" && r.path().ends_with("/bids") {
            let rate = if bumped.load(std::sync::atomic::Ordering::SeqCst) { 2.9 } else { 2.1 };
            return Resp::json(
                200,
                json!({"success": true, "data": [common::bid_row(common::BID_A, "Carrier A", "can do", rate),
                                                  common::bid_row(common::BID_B, "Carrier B", "later", 2.3)]}),
            );
        }
        common::api(n, r)
    })
}

#[test]
fn an_unchanged_record_confirms_but_a_changed_bid_rate_refuses_with_no_write() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let bumped = Arc::new(AtomicBool::new(false));
    let m = mock_with_a_movable_bid_rate(bumped.clone());
    let (c, _) = ctx(&m);
    let c = at(&c, NOW);
    let args = json!({"id": UUID, "bidId": common::BID_A});

    // Same record: GET, GET, then the write.
    let token = token_of("accept_bid", &args, &c);
    json_of(execute("accept_bid", &with_token(&args, &token), &c).unwrap());
    let methods: Vec<String> = m.requests().iter().map(|r| r.method.clone()).collect();
    assert_eq!(methods, ["GET", "GET", "PUT"]);

    // The rate moved after the preview: refused as changed, a new preview, no write.
    let token = token_of("accept_bid", &args, &c);
    bumped.store(true, Ordering::SeqCst);
    let before = m.hits();
    let p = preview_of(execute("accept_bid", &with_token(&args, &token), &c).unwrap());
    assert_eq!(p["refused"], "changed");
    assert_ne!(p["confirmToken"], json!(token));
    let items = p["untrusted_data"]["items"].as_array().unwrap();
    assert_eq!(items[0]["rate"], 2.9, "the new preview shows the new rate");
    let after: Vec<String> = m.requests()[before - 1..].iter().map(|r| r.method.clone()).collect();
    assert_eq!(m.hits() - before, 1);
    assert!(after.iter().all(|x| x == "GET"), "no write after the change");
    assert_eq!(m.requests().iter().filter(|r| r.method == "PUT").count(), 1, "only the first confirm wrote");

    // The token minted from the new preview confirms.
    let fresh = p["confirmToken"].as_str().unwrap();
    json_of(execute("accept_bid", &with_token(&args, fresh), &c).unwrap());
    assert_eq!(m.requests().iter().filter(|r| r.method == "PUT").count(), 2);
}

#[test]
fn a_resigned_document_url_does_not_void_a_confirm_but_a_real_field_change_does() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let cancelled = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let (flag, counter) = (cancelled.clone(), reads.clone());
    let m = Mock::start(move |n, r| {
        let order_get = r.method == "GET" && r.path() == format!("/v1/public/orders/{UUID}");
        if !order_get {
            return common::api(n, r);
        }
        // Every read signs the document URL again, as toPublicOrder does.
        let sig = counter.fetch_add(1, Ordering::SeqCst);
        let mut o = common::order_row(2);
        o["status"] = json!(if flag.load(Ordering::SeqCst) { "CANCELLED" } else { "OPEN" });
        // A driver ping moves the ETA between any two reads.
        o["computedEta"] = json!(600 + sig);
        o["computedEtaAt"] = json!(format!("2026-12-04T10:00:{sig:02}Z"));
        // The ping is a prisma update, so @updatedAt moves with it.
        o["updatedAt"] = json!(format!("2026-12-04T11:00:{sig:02}Z"));
        o["documents"] = json!([{"id": UUID, "fileUrl": format!("https://gcs.example/doc?sig={sig}"),
                                  "downloadUrl": format!("/v1/public/orders/{UUID}/documents/{UUID}/content")}]);
        Resp::json(200, json!({"success": true, "data": o}))
    });
    let (c, _) = ctx(&m);
    let c = at(&c, NOW);
    let args = json!({"id": UUID});

    let token = token_of("cancel_order", &args, &c);
    let shown = preview_of(execute("cancel_order", &args, &c).unwrap());
    assert_eq!(shown["untrusted_data"]["documents"][0]["fileUrl"], "https://gcs.example/doc?sig=1", "shown as read");
    json_of(execute("cancel_order", &with_token(&args, &token), &c).unwrap());
    assert_eq!(m.requests().iter().filter(|r| r.method == "POST").count(), 1, "the new signature did not refuse it");

    let token = token_of("cancel_order", &args, &c);
    cancelled.store(true, Ordering::SeqCst);
    let p = preview_of(execute("cancel_order", &with_token(&args, &token), &c).unwrap());
    assert_eq!(p["refused"], "changed");
    assert_eq!(m.requests().iter().filter(|r| r.method == "POST").count(), 1, "no second write");
}

#[test]
fn a_selected_bid_whose_only_change_is_updated_at_is_refused_as_changed() {
    use std::sync::atomic::{AtomicBool, Ordering};
    // A fees-only change is not in the bid DTO; the bid's updatedAt is the only trace of it.
    let touched = Arc::new(AtomicBool::new(false));
    let flag = touched.clone();
    let m = Mock::start(move |n, r| {
        if r.method == "GET" && r.path().ends_with("/bids") {
            let mut a = common::bid_row(common::BID_A, "Carrier A", "x", 2.1);
            if flag.load(Ordering::SeqCst) {
                a["updatedAt"] = json!("2026-12-04T12:00:00Z");
            }
            return Resp::json(200, json!({"success": true, "data": [a]}));
        }
        common::api(n, r)
    });
    let (c, _) = ctx(&m);
    let c = at(&c, NOW);
    let args = json!({"id": UUID, "bidId": common::BID_A});
    let token = token_of("accept_bid", &args, &c);
    touched.store(true, Ordering::SeqCst);
    let p = preview_of(execute("accept_bid", &with_token(&args, &token), &c).unwrap());
    assert_eq!(p["refused"], "changed");
    assert!(only_reads(&m));
}

#[test]
fn a_selected_row_with_no_list_to_select_from_gets_no_token_and_no_write() {
    let m = Mock::start(|n, r| {
        if r.method == "GET" && r.path().ends_with("/bids") {
            return Resp::json(200, json!({"success": true, "data": {"id": common::BID_A, "rate": 2.1}}));
        }
        common::api(n, r)
    });
    let (c, _) = ctx(&m);
    let c = at(&c, NOW);
    let args = json!({"id": UUID, "bidId": common::BID_A});
    let e = execute("accept_bid", &args, &c).unwrap_err();
    assert_eq!(e.code, "BAD_RESPONSE");
    let e = execute("accept_bid", &with_token(&args, "ect1.1.2.3"), &c).unwrap_err();
    assert_eq!(e.code, "BAD_RESPONSE");
    assert!(only_reads(&m));
}

#[test]
fn a_changed_invoice_total_is_refused() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let edited = Arc::new(AtomicBool::new(false));
    let flag = edited.clone();
    let m = Mock::start(move |n, r| {
        if r.method == "GET" && r.path() == format!("/v1/public/invoices/{UUID}") {
            let total = if flag.load(Ordering::SeqCst) { 99.0 } else { 10.5 };
            return Resp::json(200, json!({"success": true, "data": {"id": UUID, "status": "DRAFT", "total": total}}));
        }
        common::api(n, r)
    });
    let (c, _) = ctx(&m);
    let c = at(&c, NOW);
    let args = json!({"id": UUID});
    let token = token_of("issue_invoice", &args, &c);
    edited.store(true, Ordering::SeqCst);
    let p = preview_of(execute("issue_invoice", &with_token(&args, &token), &c).unwrap());
    assert_eq!(p["refused"], "changed");
    assert!(only_reads(&m));
}

#[test]
fn a_new_bid_after_the_preview_does_not_void_the_confirm_but_the_selected_bids_change_does() {
    use std::sync::atomic::{AtomicU8, Ordering};
    // 0: the bids as previewed; 1: a third bid arrives and bid B moves; 2: bid A, the selected one, moves.
    let phase = Arc::new(AtomicU8::new(0));
    let ph = phase.clone();
    let m = Mock::start(move |n, r| {
        if r.method == "GET" && r.path().ends_with("/bids") {
            let p = ph.load(Ordering::SeqCst);
            let mut rows = vec![
                common::bid_row(common::BID_A, "Carrier A", "can do", if p == 2 { 2.9 } else { 2.1 }),
                common::bid_row(common::BID_B, "Carrier B", "later", if p == 1 { 2.0 } else { 2.3 }),
            ];
            if p >= 1 {
                rows.push(common::bid_row("123e4567-e89b-12d3-a456-4266141740c3", "Carrier C", "new", 1.9));
            }
            return Resp::json(200, json!({"success": true, "data": rows}));
        }
        common::api(n, r)
    });
    let (c, _) = ctx(&m);
    let c = at(&c, NOW);
    let args = json!({"id": UUID, "bidId": common::BID_A});
    let puts = || m.requests().iter().filter(|r| r.method == "PUT").count();

    let token = token_of("accept_bid", &args, &c);
    phase.store(1, Ordering::SeqCst);
    json_of(execute("accept_bid", &with_token(&args, &token), &c).unwrap());
    assert_eq!(puts(), 1, "a new bid and another bid's change did not refuse it");

    phase.store(0, Ordering::SeqCst);
    let token = token_of("accept_bid", &args, &c);
    phase.store(2, Ordering::SeqCst);
    let p = preview_of(execute("accept_bid", &with_token(&args, &token), &c).unwrap());
    assert_eq!(p["refused"], "changed");
    assert_eq!(p["untrusted_data"]["items"].as_array().unwrap().len(), 3, "the preview still shows every bid");
    assert_eq!(puts(), 1);
}

#[test]
fn an_unknown_bid_gets_no_token_and_no_write() {
    let m = Mock::start(common::api);
    let (c, _) = ctx(&m);
    let e = execute("accept_bid", &json!({"id": UUID, "bidId": OTHER_UUID}), &c).unwrap_err();
    assert_eq!((e.kind, e.code.as_str(), e.status), (ErrorKind::NotFound, "BID_NOT_FOUND", Some(404)));
    assert_eq!(m.hits(), 1);
    assert!(only_reads(&m));
}

#[test]
fn two_bids_sharing_the_selected_id_get_no_token_and_no_write_at_preview_or_confirm() {
    let m = Mock::start(|n, r| {
        if r.method == "GET" && r.path().ends_with("/bids") {
            let rows = [
                common::bid_row(common::BID_A, "Carrier A", "x", 2.1),
                common::bid_row(common::BID_A, "Carrier A again", "y", 9.9),
            ];
            return Resp::json(200, json!({"success": true, "data": rows}));
        }
        common::api(n, r)
    });
    let (c, _) = ctx(&m);
    let c = at(&c, NOW);
    let args = json!({"id": UUID, "bidId": common::BID_A});
    let e = execute("accept_bid", &args, &c).unwrap_err();
    assert_eq!((e.kind, e.code.as_str(), e.status), (ErrorKind::NotFound, "BID_NOT_FOUND", Some(404)));
    // A token minted elsewhere does not get past it either.
    let e = execute("accept_bid", &with_token(&args, "ect1.1.2.3"), &c).unwrap_err();
    assert_eq!(e.code, "BID_NOT_FOUND");
    assert!(only_reads(&m));
}

#[test]
fn a_confirm_tool_with_no_credential_is_an_auth_error_with_no_request() {
    for (tool, args, _, _, _) in confirm_cases() {
        let m = Mock::start(common::api);
        let e = execute(tool, &args, &Ctx::new(m.url(), None)).unwrap_err();
        assert_eq!((e.kind, m.hits()), (ErrorKind::Auth, 0), "{tool}");
    }
}

#[test]
fn a_bad_argument_sends_nothing_for_a_confirm_tool() {
    let m = Mock::start(common::api);
    let (c, _) = ctx(&m);
    let e = execute("cancel_order", &json!({"id": "nope"}), &c).unwrap_err();
    assert_eq!((e.kind, m.hits()), (ErrorKind::Usage, 0));
}

#[test]
fn paid_at_must_be_iso_utc_like_the_server_requires_and_is_refused_before_a_token_is_minted() {
    let m = Mock::start(common::api);
    let (c, _) = ctx(&m);
    for bad in [
        "2026-12-01T00:00:00+00:00",
        "2026-12-01T00:00:00+02:00",
        "2026-12-01 00:00:00Z",
        "2026-12-01T00:00Z",
        "2026-12-01T00:00:00z",
        "2026-02-30T00:00:00Z",
        "2026-12-01",
    ] {
        let args = json!({"id": UUID, "paidAt": bad});
        let e = execute("mark_invoice_paid", &args, &c).unwrap_err();
        assert_eq!((e.kind, e.code.as_str()), (ErrorKind::Usage, "VALIDATION"), "{bad}");
        assert!(e.message.contains("$.paidAt"), "{bad}: {}", e.message);
        assert_eq!(prepare("mark_invoice_paid", &args, &c).unwrap_err().kind, ErrorKind::Usage, "{bad}");
    }
    assert_eq!(m.hits(), 0, "no request for a refused paidAt");
    for good in ["2026-12-01T00:00:00Z", "2026-12-01T00:00:00.250Z"] {
        let p = preview_of(execute("mark_invoice_paid", &json!({"id": UUID, "paidAt": good}), &c).unwrap());
        assert!(p["confirmToken"].is_string(), "{good}");
    }
}

#[test]
fn the_key_never_appears_in_a_preview_or_a_refusal() {
    let m = Mock::start(common::api);
    let (c, _) = ctx(&m);
    let args = json!({"id": UUID});
    let p = preview_of(execute("cancel_order", &args, &c).unwrap());
    let r = preview_of(execute("cancel_order", &with_token(&args, "garbage"), &c).unwrap());
    for v in [p, r] {
        assert!(!v.to_string().contains("sentinelkey"));
    }
}

// ── the per-call deadline ─────────────────────────────────

use std::sync::atomic::{AtomicU64, Ordering};

/// A virtual clock: `now` reads it and the sleeper advances it by what it was asked to wait.
fn virtual_clock(c: &mut Ctx, start: u64) -> Arc<AtomicU64> {
    let clock = Arc::new(AtomicU64::new(start));
    let (now, tick) = (clock.clone(), clock.clone());
    c.now = Arc::new(move || now.load(Ordering::SeqCst));
    c.sleeper = Arc::new(move |d| {
        tick.fetch_add(d.as_secs(), Ordering::SeqCst);
    });
    clock
}

#[test]
fn a_retry_wait_that_would_end_past_the_deadline_is_not_taken() {
    let m = Mock::script(vec![Resp::rate_limit("burst", 10)]);
    let (mut c, _) = ctx(&m);
    virtual_clock(&mut c, NOW);
    c.deadline = Some(NOW + 25);
    let e = execute("list_orders", &json!({}), &c).unwrap_err();
    // Waits 0->10 and 10->20; the next would end at 30 > 25, so the API's own 429 stands.
    assert_eq!(m.hits(), 3);
    assert_eq!((e.status, e.kind), (Some(429), ErrorKind::RateLimited));
}

#[test]
fn with_no_deadline_the_same_bursts_use_all_three_waits() {
    let m = Mock::script(vec![Resp::rate_limit("burst", 10)]);
    let (mut c, _) = ctx(&m);
    virtual_clock(&mut c, NOW);
    assert_eq!(c.deadline, None);
    execute("list_orders", &json!({}), &c).unwrap_err();
    assert_eq!(m.hits(), 4, "the CLI's retry behaviour: three waits, four requests");
}

#[test]
fn nothing_is_sent_once_the_deadline_has_passed() {
    let m = Mock::start(common::api);
    let (mut c, _) = ctx(&m);
    virtual_clock(&mut c, NOW);
    c.deadline = Some(NOW);
    let e = execute("list_orders", &json!({}), &c).unwrap_err();
    assert_eq!((e.code.as_str(), e.status, e.kind), ("DEADLINE", None, ErrorKind::Transport));
    assert_eq!(m.hits(), 0);
}

#[test]
fn a_stalled_write_is_cut_at_the_deadline_not_at_the_total_timeout() {
    let m = Mock::script(vec![Resp::json(201, json!({"success": true, "data": {}})).after(Duration::from_secs(5))]);
    let (mut c, _) = ctx(&m);
    // Real clock; the default 60 s total would wait out the whole 5 s stall.
    c.sleeper = Arc::new(|_| {});
    let now = (c.now)();
    c.deadline = Some(now + 2);
    let t = std::time::Instant::now();
    let e = execute("create_order", &json!({"lines": [{"product": "ULSD #2", "quantity": 100}]}), &c).unwrap_err();
    assert!(t.elapsed() < Duration::from_secs(4), "took {:?}", t.elapsed());
    // Whole-second clock: the last attempt can find the deadline already passed.
    assert!(matches!(e.code.as_str(), "TRANSPORT" | "DEADLINE") && e.status.is_none(), "{e:?}");
    assert_eq!(e.kind, ErrorKind::Transport);
}
