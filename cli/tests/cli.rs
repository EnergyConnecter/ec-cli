//! The `ec` binary against the mock: mappings, flags, output, paging, PDF, create,
//! dry run, auth, key hygiene, URL safety and exit codes.

mod common;

use common::{Mock, Resp, BID_A, BID_B, UUID};
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const SENTINEL: &str = "ec_live_SENTINEL0123456789";

struct Out {
    out: String,
    err: String,
    code: i32,
}

/// A fresh scratch dir on every call, so no test sees another's config or files.
fn home(name: &str) -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("ec-it-{}-{n}-{name}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The keychain service every test run uses: unique per scratch dir, never the real one.
fn harness_service(home: &std::path::Path) -> String {
    format!("ec-test-{}", home.file_name().unwrap().to_string_lossy())
}

/// Runs `ec` with a clean environment: HOME and the config dir in `home`, the keychain off, and
/// a throwaway keychain service. `ec auth logout` deletes in the real keychain even with
/// `EC_KEYCHAIN=off`, so without the service override a test run would delete a developer's own
/// `energyconnect-cli` entry. This is the only place a test starts the binary.
fn run_in(home: &PathBuf, args: &[&str], envs: &[(&str, &str)], stdin: Option<&str>) -> Out {
    run_with(home, args, envs, stdin.map_or(Input::Null, Input::Text))
}

/// What the binary's stdin is.
enum Input<'a> {
    Null,
    /// A pipe holding this text.
    Text(&'a str),
    /// A pseudo-terminal on stdin and stderr (stdout stays a pipe, as when output is redirected):
    /// `is_terminal()` is true on both, this line is typed on it, and stderr is read back from it.
    #[cfg(target_os = "linux")]
    Pty(&'a str),
    /// A pseudo-terminal on stdin only; stderr is a pipe.
    #[cfg(target_os = "linux")]
    PtyStdin(&'a str),
}

/// A pseudo-terminal pair: the master side (keep it open) and the slave side (the child's terminal).
/// Echo and output post-processing are off, so what the child writes comes back byte for byte.
#[cfg(target_os = "linux")]
fn pty_pair() -> (std::fs::File, std::os::fd::OwnedFd) {
    use std::os::fd::{FromRawFd, OwnedFd};
    let (mut master, mut slave) = (0, 0);
    // SAFETY: openpty writes two fresh descriptors that nothing else owns; termios is plain data.
    unsafe {
        let rc = libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), std::ptr::null());
        assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
        let mut t: libc::termios = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(slave, &mut t), 0);
        t.c_lflag &= !libc::ECHO;
        t.c_oflag &= !libc::OPOST;
        assert_eq!(libc::tcsetattr(slave, libc::TCSANOW, &t), 0);
        (std::fs::File::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
    }
}

// On Windows a child without SystemRoot cannot load Winsock (os error 10106), so env_clear()
// would turn every request into a transport error. Unix has no such variable.
fn keep_windows_sockets(c: &mut Command) {
    if let Some(v) = std::env::var_os("SystemRoot") {
        c.env("SystemRoot", v);
    }
}

fn run_with(home: &PathBuf, args: &[&str], envs: &[(&str, &str)], input: Input) -> Out {
    assert!(!envs.iter().any(|(k, _)| *k == "EC_KEYCHAIN_SERVICE"), "a test must not pick its own keychain service");
    #[allow(unused_mut)]
    let mut pty_master: Option<std::fs::File> = None;
    #[allow(unused_mut)]
    let mut err_slave: Option<Stdio> = None;
    let mut c = Command::new(env!("CARGO_BIN_EXE_ec"));
    c.args(args).env_clear();
    keep_windows_sockets(&mut c);
    c.env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("cfg"))
        .env("EC_KEYCHAIN", "off")
        .env("EC_KEYCHAIN_SERVICE", harness_service(home))
        .current_dir(home)
        .stdin(match &input {
            Input::Null => Stdio::null(),
            Input::Text(_) => Stdio::piped(),
            #[cfg(target_os = "linux")]
            Input::Pty(_) | Input::PtyStdin(_) => {
                let (master, slave) = pty_pair();
                if matches!(input, Input::Pty(_)) {
                    err_slave = Some(Stdio::from(slave.try_clone().unwrap()));
                }
                pty_master = Some(master);
                Stdio::from(slave)
            }
        })
        .stdout(Stdio::piped());
    // Windows reads its config dir from APPDATA, not XDG_CONFIG_HOME (credentials::config_path).
    #[cfg(windows)]
    c.env("APPDATA", home.join("cfg"));
    c.stderr(err_slave.take().unwrap_or_else(Stdio::piped));
    for (k, v) in envs {
        c.env(k, v);
    }
    let mut child = c.spawn().unwrap();
    // The parent's copies of the terminal's slave end must close, or reading the master never ends.
    drop(c);
    #[allow(unused_mut)]
    let mut tty_err: Option<Vec<u8>> = None;
    match input {
        Input::Null => {}
        Input::Text(s) => {
            // A test may assert the CLI exits before reading stdin, and then the
            // write races that exit. Only a broken pipe is allowed; the test's own asserts decide.
            if let Err(e) = child.stdin.take().unwrap().write_all(s.as_bytes()) {
                assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "{e}");
            }
        }
        #[cfg(target_os = "linux")]
        Input::Pty(line) | Input::PtyStdin(line) => {
            use std::io::Read;
            let master = pty_master.as_mut().unwrap();
            master.write_all(format!("{line}\n").as_bytes()).unwrap();
            if matches!(input, Input::Pty(_)) {
                // Ends with EIO when the child exits and the last slave descriptor closes.
                let mut buf = Vec::new();
                let _ = master.read_to_end(&mut buf);
                tty_err = Some(buf);
            }
        }
    }
    let o = child.wait_with_output().unwrap();
    drop(pty_master);
    Out {
        out: String::from_utf8_lossy(&o.stdout).into(),
        err: String::from_utf8_lossy(&tty_err.unwrap_or(o.stderr)).into(),
        code: o.status.code().unwrap_or(-1),
    }
}

/// A command against the mock with a live-looking sentinel key in `EC_API_KEY`.
fn ec(m: &Mock, args: &[&str]) -> Out {
    run_in(&home("ec"), args, &[("EC_API_URL", &m.url()), ("EC_API_KEY", SENTINEL)], None)
}

fn order_file(name: &str, v: &Value) -> String {
    let p = home(name).join("order.json");
    std::fs::write(&p, v.to_string()).unwrap();
    p.to_string_lossy().into()
}

fn lines() -> Value {
    json!({"lines": [{"product": "ULSD #2", "quantity": 100, "unitCode": "gal"}], "urgency": "routine", "notes": "from the file"})
}

// ── start-up ────────────────────────────────────────────────────────

#[test]
fn version_answers_from_argv() {
    let o = run_in(&home("v"), &["--version"], &[], None);
    assert_eq!((o.code, o.out.as_str()), (0, concat!("ec ", env!("CARGO_PKG_VERSION"), "\n")));
    assert_eq!(run_in(&home("v2"), &["-V"], &[], None).out, o.out);
}

#[test]
fn help_shows_the_catalog_title_description_and_notice_word_for_word() {
    let notice = ec_core::catalog::result_notice();
    for (res, verb, tool) in [
        ("auth", "status", "whoami"),
        ("partners", "find", "find_partner"),
        ("locations", "list", "list_locations"),
        ("orders", "list", "list_orders"),
        ("orders", "get", "get_order"),
        ("orders", "create", "create_order"),
        ("prices", "rack", "get_rack_prices"),
        ("prices", "spot", "get_supplier_spot_prices"),
        ("loads", "list", "list_load_board"),
        ("invoices", "list", "list_invoices"),
        ("invoices", "get", "get_invoice"),
        ("invoices", "pdf", "get_invoice_pdf"),
        ("orders", "cancel", "cancel_order"),
        ("invoices", "issue", "issue_invoice"),
        ("invoices", "mark-paid", "mark_invoice_paid"),
        ("bids", "list", "list_bids"),
        ("bids", "accept", "accept_bid"),
    ] {
        let t = ec_core::catalog::tool(tool).unwrap();
        let o = run_in(&home("h"), &[res, verb, "--help"], &[], None);
        assert_eq!(o.code, 0, "{res} {verb}: {}", o.err);
        for want in [t["title"].as_str().unwrap(), t["description"].as_str().unwrap(), notice] {
            assert!(o.out.contains(want), "{res} {verb} help lacks: {want}\n{}", o.out);
        }
    }
}

// ── read commands ───────────────────────────────────────────────────

#[test]
fn each_read_command_sends_its_tools_operation_with_the_key() {
    let m = Mock::start(common::api);
    let id = UUID;
    let order_path = format!("/v1/public/orders/{id}");
    let invoice_path = format!("/v1/public/invoices/{id}");
    let cases: Vec<(Vec<&str>, &str, &str)> = vec![
        (vec!["auth", "status"], "/v1/public/me", ""),
        (
            vec!["locations", "list", "--is-active", "true", "--search", "depot"],
            "/v1/public/locations",
            "isActive=true&search=depot",
        ),
        (
            vec!["partners", "find", "--search", "acme", "--status", "ACCEPTED"],
            "/v1/public/connections",
            "search=acme&status=ACCEPTED",
        ),
        (
            vec!["orders", "list", "--page-size", "50", "--role", "carrier"],
            "/v1/public/orders",
            "pageSize=50&role=carrier",
        ),
        (vec!["orders", "get", id, "--role", "originator"], &order_path, "role=originator"),
        (vec!["prices", "rack", "--product", "ULSD"], "/v1/public/pricing/rack", "product=ULSD"),
        (vec!["prices", "spot", "--terminal-id", "T1"], "/v1/public/pricing/spot", "terminalId=T1"),
        (vec!["loads", "list", "--page", "2"], "/v1/public/orders/load-board", "page=2"),
        (
            vec!["invoices", "list", "--status", "PAID", "--role", "issuer"],
            "/v1/public/invoices",
            "role=issuer&status=PAID",
        ),
        (vec!["invoices", "get", id], &invoice_path, ""),
    ];
    for (n, (args, path, query)) in cases.iter().enumerate() {
        let o = ec(&m, args);
        assert_eq!(o.code, 0, "{args:?}: {}", o.err);
        let r = &m.requests()[n];
        assert_eq!((r.method.as_str(), r.path(), r.query()), ("GET", *path, *query), "{args:?}");
        assert_eq!(r.header("x-api-key"), Some(SENTINEL));
        assert!(r.header("idempotency-key").is_none());
    }
    assert_eq!(m.hits(), cases.len());
}

#[test]
fn flags_come_from_the_schema_and_a_bad_one_sends_nothing() {
    let m = Mock::start(common::api);
    for args in [
        vec!["orders", "list", "--status", "SHIPPED"],
        vec!["orders", "list", "--page-size", "many"],
        vec!["orders", "list", "--page-size", "101"],
        vec!["orders", "list", "--page", "0"],
        vec!["orders", "list", "--nope", "1"],
        vec!["orders", "get", "not-a-uuid"],
        vec!["prices", "rack", "--page-size", "1.5"],
        vec!["invoices", "list", "--role", "boss"],
    ] {
        let o = ec(&m, &args);
        assert_eq!(o.code, 2, "{args:?}: {} {}", o.out, o.err);
        assert!(o.out.is_empty());
    }
    assert_eq!(m.hits(), 0);
}

#[test]
fn json_list_is_exactly_the_untrusted_data_page() {
    let m = Mock::start(common::api);
    let o = ec(&m, &["--json", "partners", "find"]);
    let v: Value = serde_json::from_str(o.out.trim()).unwrap();
    assert_eq!(v.as_object().unwrap().len(), 1);
    let page = v["untrusted_data"].as_object().unwrap();
    let mut keys: Vec<_> = page.keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["hasMore", "items", "page", "pageSize", "total"]);
    assert_eq!(page["items"][0]["toCompany"]["name"], "Seller Co");
    let board: Value = serde_json::from_str(ec(&m, &["--json", "loads", "list"]).out.trim()).unwrap();
    assert_eq!(board["untrusted_data"]["total"], Value::Null);
    assert_eq!(board["untrusted_data"]["items"][0]["destinationCity"], "Peoria");
    let one: Value = serde_json::from_str(ec(&m, &["--json", "orders", "get", UUID]).out.trim()).unwrap();
    assert_eq!(one["untrusted_data"]["poNumber"], "PO-2");
}

#[test]
fn table_output_has_columns_and_a_row() {
    let m = Mock::start(common::api);
    let o = ec(&m, &["prices", "rack"]);
    assert_eq!(
        o.out,
        "terminalId  product  price  unit  effectiveAt\nT1          ULSD     2.5    gal   2026-12-04T10:00:00Z\n"
    );
    let s = ec(&m, &["auth", "status"]);
    assert!(
        s.out.contains("Acme Fuel") && s.out.contains("ec_live_ab12") && s.out.contains("orders:read"),
        "{}",
        s.out
    );
}

#[test]
fn api_text_in_a_table_cannot_carry_control_characters() {
    let m = Mock::script(vec![Resp::json(
        200,
        json!({"success": true, "data": [{"id": "a\u{1b}[2Jb", "status": "x\u{9b}31m\r\ny", "poNumber": "\u{7}\u{7f}\u{85}\u{202E}\u{2066}\u{200B}\u{FEFF}\u{2028}ok"}],
               "meta": {"total": 1, "page": 1, "pageSize": 20, "hasMore": false}}),
    )]);
    let o = ec(&m, &["orders", "list"]);
    assert_eq!(o.code, 0);
    for ch in o.out.chars() {
        let hidden =
            matches!(ch, '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}');
        assert!((ch == '\n' || !ch.is_control()) && !hidden, "control or hidden char {ch:?} in {:?}", o.out);
    }
    assert!(o.out.contains("ok"));
}

#[test]
fn all_pages_stream_one_json_line_each() {
    let page = |p: u64, more: bool| {
        Resp::json(
            200,
            json!({"success": true, "data": [order_id(p)], "meta": {"total": 3, "page": p, "pageSize": 1, "totalPages": 3, "hasMore": more}}),
        )
    };
    fn order_id(p: u64) -> Value {
        json!({"id": format!("o{p}")})
    }
    let m = Mock::script(vec![page(1, true), page(2, true), page(3, false)]);
    let o = ec(&m, &["--json", "orders", "list", "--all", "--page-size", "1"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let got: Vec<Value> = o.out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(got.len(), 3);
    assert_eq!(got[2]["untrusted_data"]["items"][0]["id"], "o3");
    let queries: Vec<String> = m.requests().iter().map(|r| r.query().to_string()).collect();
    assert_eq!(queries, ["page=1&pageSize=1", "page=2&pageSize=1", "page=3&pageSize=1"]);
    assert!(!o.err.contains("cursor"), "{}", o.err);
}

#[test]
fn all_with_updated_since_walks_by_cursor_never_page() {
    let m = Mock::start(|n, _| {
        Resp::json(
            200,
            json!({"success": true, "data": [{"id": format!("o{n}")}],
                   "meta": {"pageSize": 1, "hasMore": n < 2, "nextCursor": format!("c{}", n + 1)}}),
        )
    });
    let o = ec(&m, &["--json", "orders", "list", "--all", "--updated-since", "2026-12-01T00:00:00Z", "--page", "4"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let got: Vec<Value> = o.out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(got.len(), 3);
    assert_eq!(got[0]["untrusted_data"]["nextCursor"], "c1");
    assert_eq!(got[2]["untrusted_data"]["nextCursor"], "c3");
    let queries: Vec<String> = m.requests().iter().map(|r| r.query().to_string()).collect();
    assert!(queries.iter().all(|q| q.contains("updatedSince=") && !q.contains("page=")), "{queries:?}");
    assert!(!queries[0].contains("cursor="), "{queries:?}");
    assert!(queries[1].contains("cursor=c1") && queries[2].contains("cursor=c2"), "{queries:?}");
    assert!(o.err.contains("--cursor c3"), "{}", o.err);
}

#[test]
fn invoices_list_sends_updated_since_and_cursor() {
    let m = Mock::script(vec![Resp::json(
        200,
        json!({"success": true, "data": [], "meta": {"pageSize": 20, "hasMore": false, "nextCursor": "c9"}}),
    )]);
    let o = ec(&m, &["invoices", "list", "--updated-since", "2026-12-01T00:00:00Z", "--cursor", "c8"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let q = m.requests()[0].query().to_string();
    assert!(q.contains("cursor=c8") && q.contains("updatedSince="), "{q}");
    assert!(o.err.contains("--cursor c9"), "{}", o.err);
}

#[test]
fn all_stops_after_a_thousand_pages() {
    let m = Mock::start(|n, _| {
        Resp::json(
            200,
            json!({"success": true, "data": [], "meta": {"total": 0, "page": n + 1, "pageSize": 1, "hasMore": true}}),
        )
    });
    let o = ec(&m, &["--json", "orders", "list", "--all"]);
    assert_eq!(o.code, 0);
    assert_eq!(m.hits(), 1000);
    assert!(o.err.contains("1000 pages"));
}

// ── invoice pdf ─────────────────────────────────────────────────────

#[test]
fn pdf_is_written_refused_on_overwrite_and_forced() {
    let m = Mock::start(common::api);
    let h = home("pdf");
    let env = [("EC_API_URL", m.url()), ("EC_API_KEY", SENTINEL.to_string())];
    let envs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let o = run_in(&h, &["invoices", "pdf", UUID], &envs, None);
    assert_eq!(o.code, 0, "{}", o.err);
    let file = h.join(format!("invoice-{UUID}.pdf"));
    assert_eq!(std::fs::read(&file).unwrap(), b"%PDF-1.4 fake");
    let hits = m.hits();
    let again = run_in(&h, &["invoices", "pdf", UUID], &envs, None);
    assert_eq!(again.code, 2);
    assert!(again.err.contains("--force"));
    assert_eq!(m.hits(), hits, "a refused overwrite sends no request");
    std::fs::write(&file, b"old").unwrap();
    let forced =
        run_in(&h, &["--json", "invoices", "pdf", UUID, "--force", "--output", file.to_str().unwrap()], &envs, None);
    assert_eq!(forced.code, 0);
    let v: Value = serde_json::from_str(forced.out.trim()).unwrap();
    assert_eq!((v["bytes"].as_u64(), v["path"].as_str()), (Some(13), file.to_str()));
    assert_eq!(std::fs::read(&file).unwrap(), b"%PDF-1.4 fake");
}

#[test]
fn a_non_pdf_answer_is_an_error_and_writes_no_file() {
    let m = Mock::script(vec![Resp::json(200, json!({"success": true}))]);
    let h = home("pdf2");
    let o = run_in(&h, &["invoices", "pdf", UUID], &[("EC_API_URL", &m.url()), ("EC_API_KEY", SENTINEL)], None);
    assert_eq!(o.code, 1);
    assert!(!h.join(format!("invoice-{UUID}.pdf")).exists());
}

// ── orders create and dry run ───────────────────────────────────────

#[test]
fn create_sends_the_merged_body_with_an_idempotency_key() {
    let m = Mock::start(common::api);
    let f = order_file("c1", &lines());
    let o = ec(
        &m,
        &[
            "--json",
            "orders",
            "create",
            "-f",
            &f,
            "--urgency",
            "urgent",
            "--po-number",
            "PO-9",
            "--idempotency-key",
            "my-key-0123456789",
        ],
    );
    assert_eq!(o.code, 0, "{}", o.err);
    let r = &m.requests()[0];
    assert_eq!((r.method.as_str(), r.path()), ("POST", "/v1/public/orders"));
    assert_eq!(r.header("idempotency-key"), Some("my-key-0123456789"));
    let body: Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(body["urgency"], "urgent", "a flag overrides the file");
    assert_eq!(body["notes"], "from the file");
    assert_eq!(body["poNumber"], "PO-9");
    assert!(o.err.contains("my-key-0123456789"));
    let v: Value = serde_json::from_str(o.out.trim()).unwrap();
    assert_eq!(v["idempotencyKey"], "my-key-0123456789");
    assert_eq!(v["untrusted_data"]["poNumber"], "PO-7");
}

#[test]
fn create_reads_stdin_and_makes_a_random_key() {
    let m = Mock::start(common::api);
    let h = home("c2");
    let o = run_in(
        &h,
        &["orders", "create", "-f", "-"],
        &[("EC_API_URL", &m.url()), ("EC_API_KEY", SENTINEL)],
        Some(&lines().to_string()),
    );
    assert_eq!(o.code, 0, "{}", o.err);
    let key = m.requests()[0].header("idempotency-key").unwrap().to_string();
    assert_eq!(key.len(), 32);
    assert!(o.err.contains(&key));
}

#[test]
fn a_bad_idempotency_key_exits_2_with_no_request() {
    let m = Mock::start(common::api);
    let f = order_file("c3", &lines());
    for bad in ["short", "has spaces in it 0123456789", &"a".repeat(201)] {
        assert_eq!(ec(&m, &["orders", "create", "-f", &f, "--idempotency-key", bad]).code, 2);
    }
    assert_eq!(m.hits(), 0);
}

#[test]
fn dry_run_sends_nothing_needs_no_key_and_redacts() {
    let m = Mock::start(common::api);
    let f = order_file("d1", &lines());
    let o = run_in(
        &home("d1"),
        &["orders", "create", "-f", &f, "--dry-run", "--idempotency-key", "my-key-0123456789"],
        &[("EC_API_URL", &m.url())],
        None,
    );
    assert_eq!(o.code, 0, "{}", o.err);
    assert_eq!(m.hits(), 0);
    let v: Value = serde_json::from_str(&o.out).unwrap();
    assert_eq!(v["method"], "POST");
    assert_eq!(v["headers"]["X-API-Key"], "[REDACTED]");
    assert_eq!(v["headers"]["Idempotency-Key"], "my-key-0123456789");
    assert_eq!(v["body"]["lines"][0]["product"], "ULSD #2");
    assert!(v["url"].as_str().unwrap().ends_with("/v1/public/orders"));
}

#[test]
fn dry_run_lists_each_error_with_its_json_path_and_exits_2() {
    let m = Mock::start(common::api);
    let bad = order_file(
        "d2",
        &json!({"lines": [{"product": "ULSD", "quantity": "lots", "unitCode": "barrel"}], "urgency": "someday"}),
    );
    let o = ec(&m, &["orders", "create", "-f", &bad, "--dry-run"]);
    assert_eq!(o.code, 2);
    for path in ["$.lines[0].quantity", "$.lines[0].unitCode", "$.urgency"] {
        assert!(o.err.contains(path), "{path} missing from {}", o.err);
    }
    let missing = order_file("d3", &json!({"notes": "no lines"}));
    let o = ec(&m, &["orders", "create", "-f", &missing, "--dry-run"]);
    assert_eq!(o.code, 2);
    assert!(o.err.contains("$.lines"), "{}", o.err);
    assert_eq!(m.hits(), 0);
}

#[test]
fn a_real_create_with_an_invalid_body_also_sends_nothing() {
    let m = Mock::start(common::api);
    let bad = order_file("d4", &json!({"lines": []}));
    assert_eq!(ec(&m, &["orders", "create", "-f", &bad]).code, 2);
    assert_eq!(m.hits(), 0);
}

// ── carrier writes ────────────────────────────────────────

const CARRIER_KEY: &str = "carrier-key-0123456789";
const HINT: &str = "not even with a new key";

fn pickup_file(name: &str) -> String {
    order_file(
        name,
        &json!({"lines": [{"orderLineIndex": 0, "netGallons": 8000, "grossGallons": 8050}], "notes": "from the file"}),
    )
}

/// The five carrier writes: verb, catalog tool, route suffix, arguments after the order id, and the
/// body those arguments must send (never `id`).
fn carrier_runs(pick: &str) -> Vec<(&'static str, &'static str, &'static str, Vec<String>, Value)> {
    let s = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    vec![
        ("bid", "bid_on_load", "bids", s(&["--rate", "2.5", "--message", "hi"]), json!({"rate": 2.5, "message": "hi"})),
        (
            "accept",
            "accept_load",
            "accept",
            s(&["--eta", "2026-12-05T10:00:00Z", "--erp-id", "E1"]),
            json!({"eta": "2026-12-05T10:00:00Z", "erpId": "E1"}),
        ),
        (
            "dispatch",
            "dispatch_load",
            "dispatch",
            s(&["--driver-name", "Dee", "--driver-phone", "5551234567", "--channels", "sms"]),
            json!({"driverName": "Dee", "driverPhone": "5551234567", "channels": ["sms"]}),
        ),
        (
            "pickup",
            "confirm_pickup",
            "confirm-pickup",
            s(&["-f", pick]),
            json!({"lines": [{"orderLineIndex": 0, "netGallons": 8000, "grossGallons": 8050}], "notes": "from the file"}),
        ),
        (
            "deliver",
            "submit_delivery",
            "delivery",
            s(&["--gallons-delivered", "8000"]),
            json!({"gallonsDelivered": 8000.0}),
        ),
    ]
}

fn carrier(m: &Mock, verb: &str, id: &str, args: &[String], extra: &[&str]) -> Out {
    let mut a = vec!["loads", verb, id];
    a.extend(args.iter().map(String::as_str));
    a.extend_from_slice(extra);
    ec(m, &a)
}

fn dispatch_args() -> Vec<String> {
    carrier_runs("")[2].3.clone()
}

fn dispatch_answer(sms_sent: bool) -> Resp {
    Resp::json(
        200,
        json!({"success": true, "data": {"orderId": UUID, "driverFlowState": "DISPATCHED", "smsQueued": true,
               "smsSent": sms_sent, "smsError": "carrier said \u{1b}[2J boom", "emailQueued": false, "redispatch": false}}),
    )
}

fn last_json_line(s: &str) -> Value {
    serde_json::from_str(s.trim_end().lines().last().unwrap()).unwrap()
}

#[test]
fn carrier_write_help_shows_title_description_and_notice() {
    let notice = ec_core::catalog::result_notice();
    for (verb, tool, _, _, _) in carrier_runs("") {
        let t = ec_core::catalog::tool(tool).unwrap();
        let o = run_in(&home("ch"), &["loads", verb, "--help"], &[], None);
        assert_eq!(o.code, 0, "{verb}: {}", o.err);
        for want in [t["title"].as_str().unwrap(), t["description"].as_str().unwrap(), notice] {
            assert!(o.out.contains(want), "loads {verb} help lacks: {want}\n{}", o.out);
        }
    }
    // The root help names a "no command yet" tool only when the embedded catalog carries it.
    let root = run_in(&home("ch"), &["--help"], &[], None);
    let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/commands.rs")).unwrap();
    let not_yet = &src[src.find("pub const NOT_YET").unwrap()..];
    let not_yet = &not_yet[..not_yet.find("];").unwrap()];
    let in_catalog: Vec<&str> = ec_core::catalog::tools()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .filter(|n| not_yet.contains(&format!("(\"{n}\"")))
        .collect();
    assert_eq!(root.out.contains("no command yet"), !in_catalog.is_empty(), "{}", root.out);
    for n in in_catalog {
        assert!(root.out.contains(n), "root help lacks {n}\n{}", root.out);
    }
}

/// (resource, verb, tool) for every row of the command table, read from its source because the
/// table is private to the binary.
fn command_rows() -> Vec<(String, String, String)> {
    let src = include_str!("../src/commands.rs");
    let table = &src[src.find("pub const COMMANDS").unwrap()..];
    let table = &table[..table.find("\n];").unwrap()];
    let mut rows = vec![];
    for chunk in table.split("cmd(").skip(1) {
        let lits: Vec<&str> = chunk.split('"').skip(1).step_by(2).take(3).collect();
        rows.push((lits[0].to_string(), lits[1].to_string(), lits[2].to_string()));
    }
    rows
}

#[test]
fn every_write_command_has_dry_run_and_idempotency_key_flags() {
    // A write that fell through to `read` would send with a random key and no --dry-run.
    let plain: Vec<_> = command_rows()
        .into_iter()
        .filter(|(_, _, tool)| {
            let t = ec_core::catalog::tool(tool).unwrap();
            t.get("confirmation").is_none() && t["operations"].as_array().unwrap().last().unwrap()["method"] != "GET"
        })
        .collect();
    assert!(plain.len() >= 6, "orders create and the five carrier writes: {plain:?}");
    for (res, verb, _) in plain {
        let o = run_in(&home("cf"), &[&res, &verb, "--help"], &[], None);
        for flag in ["--dry-run", "--idempotency-key", "--file"] {
            assert!(o.out.contains(flag), "{res} {verb} has no {flag}:\n{}", o.out);
        }
    }
}

#[test]
fn each_carrier_write_posts_its_operation_with_key_and_body() {
    let pick = pickup_file("c2");
    for (verb, _, suffix, args, body) in carrier_runs(&pick) {
        let m = Mock::start(common::api);
        let o = carrier(&m, verb, UUID, &args, &["--json", "--idempotency-key", CARRIER_KEY]);
        assert_eq!(o.code, 0, "{verb}: {}", o.err);
        let reqs = m.requests();
        assert_eq!(reqs.len(), 1, "{verb}");
        let r = &reqs[0];
        assert_eq!((r.method.as_str(), r.path()), ("POST", format!("/v1/public/orders/{UUID}/{suffix}").as_str()));
        assert_eq!(r.header("x-api-key"), Some(SENTINEL), "{verb}");
        assert_eq!(r.header("idempotency-key"), Some(CARRIER_KEY), "{verb}");
        let sent: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(sent, body, "{verb}");
        assert!(sent.get("id").is_none(), "{verb}: the id is in the path, not the body");
        assert_eq!(one_json_line(&o.out)["idempotencyKey"], CARRIER_KEY);
    }
}

#[test]
fn dispatch_channels_flag_repeats_splits_and_checks_enum() {
    let base = ["--driver-name", "Dee", "--driver-phone", "5551234567"];
    for (extra, want) in [
        (vec!["--channels", "sms"], json!(["sms"])),
        (vec!["--channels", "sms,email"], json!(["sms", "email"])),
        (vec!["--channels", "sms", "--channels", "email"], json!(["sms", "email"])),
    ] {
        let m = Mock::start(common::api);
        let mut a: Vec<&str> = vec!["loads", "dispatch", UUID];
        a.extend(base);
        a.extend(&extra);
        let o = ec(&m, &a);
        assert_eq!(o.code, 0, "{extra:?}: {}", o.err);
        let sent: Value = serde_json::from_str(&m.requests()[0].body).unwrap();
        assert_eq!(sent["channels"], want, "{extra:?}");
    }
    let m = Mock::start(common::api);
    let o = ec(&m, &["loads", "dispatch", UUID, "--channels", "fax"]);
    assert_eq!((o.code, m.hits()), (2, 0), "{}", o.err);
}

#[test]
fn carrier_write_schema_errors_exit_2_with_no_request() {
    let m = Mock::start(common::api);
    let bad_pick = order_file("c4", &json!({"lines": [{"orderLineIndex": 0, "grossGallons": 8050}]}));
    let cases: Vec<Vec<&str>> = vec![
        vec!["loads", "bid", UUID],
        vec!["loads", "bid", UUID, "--rate", "0"],
        vec!["loads", "deliver", UUID],
        vec!["loads", "bid", "not-a-uuid", "--rate", "2"],
        vec!["loads", "accept", "not-a-uuid"],
        vec!["loads", "dispatch", "not-a-uuid"],
        vec!["loads", "pickup", "not-a-uuid"],
        vec!["loads", "deliver", "not-a-uuid", "--gallons-delivered", "1"],
        vec!["loads", "pickup", UUID, "-f", &bad_pick],
    ];
    for a in cases {
        let o = ec(&m, &a);
        assert_eq!(o.code, 2, "{a:?}: {}", o.err);
    }
    assert_eq!(m.hits(), 0);
}

#[test]
fn carrier_write_dry_run_sends_nothing_needs_no_key_and_redacts() {
    let pick = pickup_file("c5");
    for (verb, _, suffix, args, body) in carrier_runs(&pick) {
        for key in [None, Some(CARRIER_KEY)] {
            let m = Mock::start(common::api);
            let mut a = vec!["loads", verb, UUID, "--dry-run"];
            a.extend(args.iter().map(String::as_str));
            if let Some(k) = key {
                a.extend(["--idempotency-key", k]);
            }
            let o = run_in(&home("c5"), &a, &[("EC_API_URL", &m.url())], None);
            assert_eq!((o.code, m.hits()), (0, 0), "{verb}: {}", o.err);
            let v: Value = serde_json::from_str(&o.out).unwrap();
            assert_eq!(v["method"], "POST");
            assert!(v["url"].as_str().unwrap().ends_with(&format!("/orders/{UUID}/{suffix}")), "{verb}");
            assert_eq!(v["body"], body, "{verb}");
            assert_eq!(v["headers"]["X-API-Key"], "[REDACTED]");
            match key {
                Some(k) => assert_eq!(v["headers"]["Idempotency-Key"], k),
                None => assert!(v["headers"]["Idempotency-Key"].as_str().is_some_and(|k| k.len() >= 16)),
            }
        }
    }
}

#[test]
fn dispatch_with_sms_not_sent_warns_and_exits_0() {
    for json_mode in [false, true] {
        let m = Mock::script(vec![dispatch_answer(false)]);
        let mut extra = vec!["--idempotency-key", CARRIER_KEY];
        if json_mode {
            extra.push("--json");
        }
        let o = carrier(&m, "dispatch", UUID, &dispatch_args(), &extra);
        assert_eq!(o.code, 0, "{}", o.err);
        let warned: Vec<&str> = o.err.lines().filter(|l| l.contains("SMS was not sent")).collect();
        assert_eq!(warned.len(), 1, "{}", o.err);
        assert!(
            warned[0].contains("same key will not resend")
                && warned[0].contains("a new key re-dispatches (SMS and email)"),
            "{}",
            warned[0]
        );
        assert!(!o.err.contains("boom") && !o.out.contains('\u{1b}'), "API text stays in untrusted_data");
        if json_mode {
            let v = one_json_line(&o.out);
            assert_eq!(v["untrusted_data"]["smsSent"], false);
            assert_eq!(v["idempotencyKey"], CARRIER_KEY);
        }
    }
    // Control: a sent SMS prints no warning.
    let m = Mock::script(vec![dispatch_answer(true)]);
    let o = carrier(&m, "dispatch", UUID, &dispatch_args(), &[]);
    assert_eq!(o.code, 0);
    assert!(!o.err.contains("SMS was not sent"), "{}", o.err);
}

#[test]
fn issue_with_a_blocked_payer_email_warns_after_the_write_and_a_normal_issue_does_not() {
    let issue = |email_not_sent: Option<&'static str>| {
        Mock::start(move |n, r| {
            if r.method == "POST" && r.path().ends_with("/issue") {
                let mut d = json!({"id": UUID, "invoiceNumber": "INV-1", "status": "OUTSTANDING"});
                if let Some(why) = email_not_sent {
                    d["emailNotSent"] = json!(why);
                }
                Resp::json(200, json!({"success": true, "data": d}))
            } else {
                common::api(n, r)
            }
        })
    };
    for json_mode in [false, true] {
        let m = issue(Some("original_documents_only\u{1b}[2J"));
        let mut a = vec!["invoices", "issue", UUID, "--yes"];
        if json_mode {
            a.insert(0, "--json");
        }
        let o = ec(&m, &a);
        assert_eq!(o.code, 0, "{}", o.err);
        let warned: Vec<&str> = o.err.lines().filter(|l| l.contains("payer email was not sent")).collect();
        assert_eq!(warned.len(), 1, "{}", o.err);
        assert!(
            !o.err.contains("original_documents_only") && !o.out.contains('\u{1b}'),
            "API text stays out of the warning"
        );
    }
    // Control: no field, no warning. A preview (exit 8) never warns either.
    let m = issue(None);
    let o = ec(&m, &["invoices", "issue", UUID, "--yes"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert!(!o.err.contains("payer email"), "{}", o.err);
    let p = ec(&issue(Some("send_policy_unavailable")), &["invoices", "issue", UUID]);
    assert_eq!(p.code, 8);
    assert!(!p.err.contains("payer email was not sent"), "{}", p.err);
}

#[test]
fn a_retried_dispatch_reuses_key_and_body() {
    let m = Mock::script(vec![
        Resp::err(504, "GATEWAY_TIMEOUT", "slow"),
        dispatch_answer(true).with_header("Idempotency-Replayed", "true"),
    ]);
    let o = carrier(&m, "dispatch", UUID, &dispatch_args(), &[]);
    assert_eq!(o.code, 0, "{}", o.err);
    let reqs = m.requests();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].header("idempotency-key").is_some());
    assert_eq!(reqs[0].header("idempotency-key"), reqs[1].header("idempotency-key"));
    assert_eq!(reqs[0].body, reqs[1].body);
}

#[test]
fn same_key_dispatch_rerun_sends_once_and_changed_body_conflicts() {
    // The API's idempotency rules: same key and body replays, same key and another body is a 409.
    let seen: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>> = Default::default();
    let sends = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (st, n) = (seen.clone(), sends.clone());
    let m = Mock::start(move |_, r| {
        let key = r.header("idempotency-key").unwrap_or("").to_string();
        let mut seen = st.lock().unwrap();
        match seen.get(&key) {
            Some(body) if *body == r.body => dispatch_answer(true).with_header("Idempotency-Replayed", "true"),
            Some(_) => Resp::err(409, "IDEMPOTENCY_KEY_CONFLICT", "the key was used with another body"),
            None => {
                n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                seen.insert(key, r.body.clone());
                dispatch_answer(true)
            }
        }
    });
    let run = |extra: &[&str]| {
        let mut e = vec!["--json", "--idempotency-key", CARRIER_KEY];
        e.extend_from_slice(extra);
        carrier(&m, "dispatch", UUID, &dispatch_args(), &e)
    };
    let (a, b) = (run(&[]), run(&[]));
    assert_eq!((a.code, b.code), (0, 0), "{} {}", a.err, b.err);
    assert_eq!(sends.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(a.out, b.out, "both runs print the same untrusted_data");
    let c = run(&["--driver-email", "else@example.com"]);
    assert_eq!(c.code, 6, "{}", c.err);
    assert_eq!(sends.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(!c.err.contains(HINT), "a key conflict is not an unknown outcome: {}", c.err);
}

#[test]
fn dispatch_outcome_unknown_after_504_exits_6_and_says_do_not_rekey() {
    for json_mode in [false, true] {
        let m = Mock::script(vec![
            Resp::err(504, "GATEWAY_TIMEOUT", "slow"),
            Resp::err(409, "IDEMPOTENCY_OUTCOME_UNKNOWN", "the first request timed out"),
        ]);
        let mut extra = vec!["--idempotency-key", CARRIER_KEY];
        if json_mode {
            extra.push("--json");
        }
        let o = carrier(&m, "dispatch", UUID, &dispatch_args(), &extra);
        assert_eq!((o.code, m.hits()), (6, 2), "{}", o.err);
        let hint = o.err.find(HINT).unwrap_or_else(|| panic!("no hint in {}", o.err));
        assert!(o.err.contains("ec orders get <id> --role carrier"), "{}", o.err);
        let error =
            o.err.find("IDEMPOTENCY_OUTCOME_UNKNOWN").or_else(|| o.err.find("the first request timed out")).unwrap();
        assert!(hint < error, "the hint comes before the error: {}", o.err);
        if json_mode {
            assert_eq!(last_json_line(&o.err)["error"]["code"], "IDEMPOTENCY_OUTCOME_UNKNOWN");
        }
    }
}

#[test]
fn carrier_writes_never_leak_the_key() {
    let pick = pickup_file("c10");
    let echo = Mock::script(vec![Resp::err(500, "FAIL", &format!("rejected {SENTINEL}"))]);
    let ok = Mock::start(common::api);
    for (verb, _, _, args, _) in carrier_runs(&pick) {
        for (m, extra) in [(&echo, vec!["--json"]), (&echo, vec![]), (&ok, vec!["--dry-run"]), (&ok, vec![])] {
            let o = carrier(m, verb, UUID, &args, &extra);
            assert!(
                !o.out.contains(SENTINEL) && !o.err.contains(SENTINEL),
                "{verb} {extra:?} leaked:\n{}\n{}",
                o.out,
                o.err
            );
        }
    }
}

#[test]
fn self_dispatch_is_a_presence_flag_and_absent_sends_no_key() {
    let body_of = |m: &Mock| -> Value { serde_json::from_str(&m.requests()[0].body).unwrap() };
    let m = Mock::start(common::api);
    assert_eq!(ec(&m, &["loads", "dispatch", UUID, "--self-dispatch"]).code, 0);
    assert_eq!(body_of(&m), json!({"selfDispatch": true}));

    let m = Mock::start(common::api);
    assert_eq!(ec(&m, &["loads", "dispatch", UUID, "--driver-name", "Dee"]).code, 0);
    assert_eq!(body_of(&m), json!({"driverName": "Dee"}), "an absent flag adds no selfDispatch key");

    let m = Mock::start(common::api);
    let f = order_file("c17", &json!({"selfDispatch": true}));
    assert_eq!(ec(&m, &["loads", "dispatch", UUID, "-f", &f]).code, 0);
    assert_eq!(body_of(&m), json!({"selfDispatch": true}), "the file's value is kept");

    let m = Mock::start(common::api);
    let o = ec(&m, &["loads", "dispatch", UUID, "--self-dispatch", "true"]);
    assert_eq!((o.code, m.hits()), (2, 0), "{}", o.err);
}

/// Mock for a confirm write: every GET is the order, the first POST is a gateway timeout, the next
/// is the API's "the first one may have run" 409.
fn timed_out_cancel() -> Mock {
    let posts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    Mock::start(move |n, r| {
        if r.method == "GET" {
            return common::api(n, r);
        }
        match posts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => Resp::err(504, "GATEWAY_TIMEOUT", "slow"),
            _ => Resp::err(409, "IDEMPOTENCY_OUTCOME_UNKNOWN", "the first request timed out"),
        }
    })
}

#[test]
fn confirm_write_outcome_unknown_prints_the_same_hint() {
    // Two runs on one mock: the preview run takes the GET; the --confirm-token run takes the
    // POST 504 and the POST 409 (and re-reads the record first, which is a GET).
    let m = timed_out_cancel();
    let preview = ec(&m, &["--json", "orders", "cancel", UUID]);
    assert_eq!(preview.code, 8, "{}", preview.err);
    let token = one_json_line(&preview.out)["confirmToken"].as_str().unwrap().to_string();
    let o = ec(&m, &["--json", "orders", "cancel", UUID, "--confirm-token", &token]);
    assert_eq!(o.code, 6, "{}", o.err);
    assert!(o.err.contains(HINT), "{}", o.err);
    assert_eq!(last_json_line(&o.err)["error"]["code"], "IDEMPOTENCY_OUTCOME_UNKNOWN");
    assert_eq!(writes(&m).len(), 2, "the 504 was retried once, then the 409 stopped it");
    assert_eq!(writes(&m)[0].header("idempotency-key"), writes(&m)[1].header("idempotency-key"));
}

#[test]
fn other_409s_print_no_outcome_hint() {
    let m = Mock::script(vec![Resp::err(409, "CONFLICT", "plain conflict")]);
    let o = ec(&m, &["orders", "get", UUID]);
    assert_eq!(o.code, 6, "{}", o.err);
    assert!(!o.err.contains(HINT), "{}", o.err);
    let m = Mock::script(vec![Resp::err(409, "IDEMPOTENCY_KEY_CONFLICT", "other body")]);
    let o = carrier(&m, "dispatch", UUID, &dispatch_args(), &[]);
    assert_eq!(o.code, 6, "{}", o.err);
    assert!(!o.err.contains(HINT), "{}", o.err);
}

#[test]
fn skill_carrier_flow_forbids_rekey_after_outcome_unknown() {
    let skill = include_str!("../skill/SKILL.md");
    let flow = skill.split("## Carrier flow").nth(1).expect("a Carrier flow section").split("\n## ").next().unwrap();
    for phrase in ["IDEMPOTENCY_OUTCOME_UNKNOWN", "not even with a new key", "ec orders get", "--self-dispatch"] {
        assert!(flow.contains(phrase), "the carrier flow lacks {phrase}");
    }
}

// ── the key never leaks ─────────────────────────────────────────────

#[test]
fn the_sentinel_key_never_reaches_stdout_or_stderr() {
    let f = order_file("leak", &lines());
    let dry = ["orders", "create", "-f", &f, "--dry-run"];
    let echo = |status: u16| Mock::script(vec![Resp::err(status, "FAIL", &format!("rejected {SENTINEL}"))]);
    let ok = Mock::start(common::api);
    let m401 = echo(401);
    let m500 = echo(500);
    let runs: Vec<(&Mock, Vec<&str>)> = vec![
        (&ok, vec!["auth", "status"]),
        (&ok, vec!["--json", "orders", "list"]),
        (&ok, vec!["orders", "create", "-f", &f]),
        (&ok, dry.to_vec()),
        (&m401, vec!["auth", "status"]),
        (&m401, vec!["--json", "orders", "list"]),
        (&m500, vec!["orders", "list"]),
        (&m500, vec!["--json", "orders", "get", UUID]),
        (&ok, vec!["orders", "cancel", UUID, "--yes"]),
        (&ok, vec!["--json", "orders", "cancel", UUID]),
        (&ok, vec!["orders", "cancel", UUID]),
        (&ok, vec!["--json", "orders", "cancel", UUID, "--confirm-token", "garbage"]),
        (&ok, vec!["--json", "bids", "accept", UUID, "--bid-id", BID_A, "--yes"]),
        (&ok, vec!["orders", "cancel", UUID, "--dry-run"]),
        (&m401, vec!["orders", "cancel", UUID, "--yes"]),
        (&m500, vec!["--json", "invoices", "mark-paid", UUID, "--yes"]),
    ];
    for (m, args) in runs {
        let o = ec(m, &args);
        assert!(!o.out.contains(SENTINEL) && !o.err.contains(SENTINEL), "{args:?} leaked:\n{}\n{}", o.out, o.err);
    }
}

// ── auth ────────────────────────────────────────────────────────────

fn mem_login(m: &Mock, h: &PathBuf, extra: &[&str], key: &str) -> Out {
    let mut args = vec!["auth", "login"];
    args.extend_from_slice(extra);
    run_in(h, &args, &[("EC_API_URL", &m.url())], Some(&format!("{key}\n")))
}

#[test]
fn login_checks_me_then_stores_and_status_logout_follow() {
    let m = Mock::start(common::api);
    let h = home("login");
    let o = mem_login(&m, &h, &["--insecure-storage"], "ec_live_goodkey1234");
    assert_eq!(o.code, 0, "{}", o.err);
    assert!(o.out.contains("Acme Fuel"));
    assert!(o.err.contains("warning") && o.err.contains("plain text"));
    assert_eq!(m.requests()[0].path(), "/v1/public/me");
    assert_eq!(m.requests()[0].header("x-api-key"), Some("ec_live_goodkey1234"));
    let cfg = h.join("cfg/ec/config.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&cfg).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let conf: Value = serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
    assert_eq!(conf["profiles"]["default"]["storage"], "file");
    assert_eq!(conf["profiles"]["default"]["keyPrefix"], "ec_live_ab12");
    assert!(conf["profiles"]["default"].get("apiUrl").is_some(), "an explicit URL is remembered");
    assert!(o.out.contains("profile default") && !o.out.contains("goodkey1234") && !o.err.contains("goodkey1234"));

    // status takes the key from the stored profile
    let s = run_in(&h, &["auth", "status", "--json"], &[("EC_API_URL", &m.url())], None);
    assert_eq!(s.code, 0, "{}", s.err);
    let v: Value = serde_json::from_str(s.out.trim()).unwrap();
    assert_eq!(v["untrusted_data"]["company"]["name"], "Acme Fuel");
    assert_eq!(m.requests().last().unwrap().header("x-api-key"), Some("ec_live_goodkey1234"));

    // EC_API_KEY beats the profile
    run_in(&h, &["auth", "status"], &[("EC_API_URL", &m.url()), ("EC_API_KEY", "ec_live_fromenv00000")], None);
    assert_eq!(m.requests().last().unwrap().header("x-api-key"), Some("ec_live_fromenv00000"));

    let l = run_in(&h, &["auth", "logout"], &[], None);
    assert_eq!(l.code, 0, "{}", l.err);
    let hits = m.hits();
    let after = run_in(&h, &["auth", "status"], &[("EC_API_URL", &m.url())], None);
    assert_eq!(after.code, 3);
    assert_eq!(m.hits(), hits);
    assert!(!std::fs::read_to_string(&cfg).unwrap().contains("goodkey1234"));
}

#[test]
fn login_with_a_wrong_prefix_or_a_401_stores_nothing_and_exits_3() {
    let m = Mock::start(common::api);
    let h = home("badlogin");
    let o = mem_login(&m, &h, &["--insecure-storage"], "sk_not_ours_123456");
    assert_eq!(o.code, 3);
    assert_eq!(m.hits(), 0, "a wrong prefix sends no request");
    let denied = Mock::script(vec![Resp::err(401, "UNAUTHORIZED", "no")]);
    let o = mem_login(&denied, &h, &["--insecure-storage"], "ec_live_revoked12345");
    assert_eq!(o.code, 3);
    assert_eq!(denied.hits(), 1);
    assert!(!h.join("cfg/ec/config.json").exists());
    // --sandbox refuses a live key before any request
    let o = mem_login(&m, &h, &["--sandbox", "--insecure-storage"], "ec_live_goodkey1234");
    assert_eq!((o.code, m.hits()), (3, 0));
}

#[test]
fn login_with_no_keychain_stores_nothing_and_names_the_two_ways_out() {
    let m = Mock::start(common::api);
    let h = home("nokc");
    let o = mem_login(&m, &h, &[], "ec_live_goodkey1234");
    assert_eq!(o.code, 3);
    assert!(o.err.contains("EC_API_KEY") && o.err.contains("--insecure-storage"), "{}", o.err);
    assert!(!h.join("cfg/ec/config.json").exists());
}

#[test]
fn sandbox_login_uses_the_sandbox_profile_and_sandbox_guards_the_key() {
    let m = Mock::start(common::api);
    let h = home("sbx");
    let o = mem_login(&m, &h, &["--sandbox", "--insecure-storage"], "ec_test_sandboxkey123");
    assert_eq!(o.code, 0, "{}", o.err);
    let conf: Value = serde_json::from_str(&std::fs::read_to_string(h.join("cfg/ec/config.json")).unwrap()).unwrap();
    assert!(conf["profiles"].get("sandbox").is_some() && conf["profiles"].get("default").is_none());
    let s = run_in(&h, &["--sandbox", "auth", "status"], &[("EC_API_URL", &m.url())], None);
    assert_eq!(s.code, 0, "{}", s.err);
    // a live key from the environment under --sandbox: exit 3, zero hits
    let hits = m.hits();
    let live =
        run_in(&h, &["--sandbox", "orders", "list"], &[("EC_API_URL", &m.url()), ("EC_API_KEY", SENTINEL)], None);
    assert_eq!(live.code, 3);
    assert_eq!(m.hits(), hits);
    assert!(!live.err.contains(SENTINEL));
}

#[test]
fn no_credential_exits_3_without_a_request() {
    let m = Mock::start(common::api);
    let o = run_in(&home("nocred"), &["orders", "list"], &[("EC_API_URL", &m.url())], None);
    assert_eq!((o.code, m.hits()), (3, 0));
    assert!(o.err.contains("EC_API_KEY"));
}

// ── API URL safety ──────────────────────────────────────────────────

#[test]
fn http_is_accepted_only_for_loopback_hosts() {
    let f = order_file("url", &lines());
    let dry =
        |url: &str| run_in(&home("url"), &["orders", "create", "-f", &f, "--dry-run", "--api-url", url], &[], None);
    for ok in [
        "http://127.0.0.1:9/v1/public",
        "http://localhost:9/v1/public",
        "http://[::1]:9/v1/public",
        "https://example.com/v1/public",
    ] {
        let o = dry(ok);
        assert_eq!(o.code, 0, "{ok}: {}", o.err);
        let v: Value = serde_json::from_str(&o.out).unwrap();
        assert!(v["url"].as_str().unwrap().starts_with(ok), "{}", o.out);
    }
    for bad in [
        "http://example.com/v1/public",
        "http://localhost.evil.com/v1/public",
        "http://127.0.0.1.evil.com/v1/public",
        "http://[::1].evil.com/v1/public",
        "http://localhost@evil.com/",
        "ftp://localhost/",
    ] {
        let o = dry(bad);
        assert_eq!(o.code, 2, "{bad}");
        assert!(o.out.is_empty());
    }
}

#[test]
fn a_refused_url_sends_no_request_and_a_live_one_reaches_the_mock() {
    let m = Mock::start(common::api);
    let o = run_in(
        &home("url2"),
        &["orders", "list", "--api-url", "http://localhost.evil.com/v1/public"],
        &[("EC_API_KEY", SENTINEL)],
        None,
    );
    assert_eq!(o.code, 2);
    assert_eq!(m.hits(), 0);
    // localhost and the IPv6 loopback, when the host has one, reach a mock bound there
    let by_name = m.url().replace("127.0.0.1", "localhost");
    assert_eq!(
        run_in(&home("url3"), &["auth", "status", "--api-url", &by_name], &[("EC_API_KEY", SENTINEL)], None).code,
        0
    );
    if common::ipv6_loopback_available() {
        let v6 = Mock::start_on("::1", common::api).unwrap();
        let o =
            run_in(&home("url4"), &["auth", "status"], &[("EC_API_URL", &v6.url()), ("EC_API_KEY", SENTINEL)], None);
        assert_eq!(o.code, 0, "{}", o.err);
        assert_eq!(v6.hits(), 1);
    } else {
        eprintln!("no IPv6 loopback on this host: [::1] is covered by the parse-only dry-run case");
    }
}

#[test]
fn a_non_default_host_is_printed_on_stderr() {
    let m = Mock::start(common::api);
    let o = ec(&m, &["auth", "status"]);
    assert!(o.err.contains("using API host 127.0.0.1"), "{}", o.err);
}

// ── exit codes ──────────────────────────────────────────────────────

#[test]
fn api_statuses_map_to_exit_codes_and_json_errors() {
    let table: Vec<(Resp, i32, usize)> = vec![
        (Resp::err(400, "BAD", "m"), 2, 1),
        (Resp::err(422, "BAD", "m"), 2, 1),
        (Resp::err(401, "UNAUTHORIZED", "m"), 3, 1),
        (Resp::err(403, "FORBIDDEN", "m"), 3, 1),
        (Resp::err(404, "NOT_FOUND", "m"), 4, 1),
        (Resp::rate_limit("quota", 99), 5, 1),
        (Resp::err(409, "IDEMPOTENCY_KEY_CONFLICT", "m"), 6, 1),
        (Resp::err(500, "INTERNAL", "m"), 1, 1),
    ];
    for (resp, code, hits) in table {
        let status = resp.status;
        let m = Mock::script(vec![resp]);
        let o = ec(&m, &["--json", "orders", "get", UUID]);
        assert_eq!((o.code, m.hits()), (code, hits), "HTTP {status}");
        assert!(o.out.is_empty(), "stdout stays empty on an error");
        let e: Value = serde_json::from_str(o.err.lines().last().unwrap()).unwrap();
        assert_eq!(e["error"]["status"], status);
        assert!(e["error"]["code"].is_string() && e["error"]["message"].is_string());
    }
}

#[test]
fn a_quota_429_says_when_it_resets() {
    let m = Mock::script(vec![Resp::rate_limit("quota", 99)]);
    let o = ec(&m, &["orders", "list"]);
    assert_eq!(o.code, 5);
    assert!(o.err.contains("2026-12-31T00:00:00Z"), "{}", o.err);
}

#[test]
fn a_usage_error_with_json_is_error_json_on_stderr() {
    let m = Mock::start(common::api);
    let o = ec(&m, &["--json", "orders", "list", "--status", "SHIPPED"]);
    assert_eq!(o.code, 2);
    assert!(o.out.is_empty());
    let e: Value = serde_json::from_str(o.err.trim()).unwrap();
    assert_eq!(e["error"]["code"], "USAGE");
}

// ── skill ───────────────────────────────────────────────────────────

#[test]
fn skill_prints_the_embedded_files() {
    let h = home("skill");
    let skill = run_in(&h, &["skill"], &[], None);
    assert_eq!(skill.out, include_str!("../skill/SKILL.md"));
    assert!(skill.out.starts_with("---\nname: energy-connect-cli"));
    let agents = run_in(&h, &["skill", "--agents"], &[], None);
    assert_eq!(agents.out, include_str!("../skill/agents-snippet.md"));
    assert!(skill.out.contains(ec_core::catalog::result_notice()));
}

// ── mcp ─────────────────────────────────────────────────────────────

#[test]
fn mcp_answers_json_rpc_lines_on_stdout_and_exits_0_at_eof() {
    let m = Mock::start(common::api);
    let h = home("mcp");
    let lines = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "list_orders", "arguments": {}}}),
    ]
    .map(|l| l.to_string() + "\n")
    .concat();
    let o = run_in(&h, &["mcp"], &[("EC_API_URL", &m.url()), ("EC_API_KEY", SENTINEL)], Some(&lines));
    assert_eq!(o.code, 0, "{}", o.err);
    let replies: Vec<Value> =
        o.out.lines().map(|l| serde_json::from_str(l).expect("one JSON message per line")).collect();
    assert_eq!(replies.len(), 3, "the notification got no reply");
    assert!(replies.iter().all(|r| r["jsonrpc"] == "2.0"));
    let tools: Vec<&str> =
        replies[1]["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(tools, ["list_orders", "get_order", "create_order", "cancel_order"], "the /me scopes decide");
    assert_eq!(replies[2]["result"]["isError"], false);
    assert!(o.err.contains("ec mcp: 4 tools for Acme Fuel (sandbox: false)"), "{}", o.err);
    assert!(o.err.contains("asked 2025-06-18, answered 2025-06-18"), "{}", o.err);
    assert!(!o.out.contains(SENTINEL) && !o.err.contains(SENTINEL));
    assert_eq!(m.requests()[0].path(), "/v1/public/me", "the scopes are read before stdin");
}

#[test]
fn mcp_with_no_credential_exits_3_before_reading_stdin() {
    let m = Mock::start(common::api);
    let o = run_in(&home("mcp-nokey"), &["mcp", "--json"], &[("EC_API_URL", &m.url())], Some("{\"id\":1}\n"));
    assert_eq!(o.code, 3);
    assert_eq!(o.out, "");
    assert!(o.err.contains("NO_CREDENTIAL"), "{}", o.err);
    assert_eq!(m.hits(), 0);
}

#[test]
fn mcp_startup_whoami_has_a_15_second_deadline_and_an_offline_api_exits_7() {
    // /me stalls far past the deadline; without it the binary would wait out its 60 s total.
    let m = Mock::script(vec![Resp::json(200, common::me(false)).after(std::time::Duration::from_secs(40))]);
    let t = std::time::Instant::now();
    let o =
        run_in(&home("mcp-stall"), &["mcp", "--json"], &[("EC_API_URL", &m.url()), ("EC_API_KEY", SENTINEL)], Some(""));
    assert_eq!(o.code, 7, "{}", o.err);
    assert_eq!(o.out, "");
    assert!(t.elapsed() < std::time::Duration::from_secs(25), "took {:?}", t.elapsed());
}

#[test]
fn mcp_sandbox_refuses_a_key_that_is_not_ec_test() {
    let m = Mock::start(common::api);
    let o = run_in(
        &home("mcp-sb"),
        &["mcp", "--sandbox", "--json"],
        &[("EC_API_URL", &m.url()), ("EC_API_KEY", SENTINEL)],
        Some(""),
    );
    assert_eq!(o.code, 3);
    assert_eq!(o.out, "");
    assert!(o.err.contains("SANDBOX_KEY") && !o.err.contains(SENTINEL), "{}", o.err);
    assert_eq!(m.hits(), 0);
}

// ── no test may touch a real keychain entry ─────────────────────────

#[test]
fn the_harness_never_uses_the_real_keychain_service() {
    let h = home("svc");
    let svc = harness_service(&h);
    assert_ne!(svc, ec_core::credentials::DEFAULT_SERVICE);
    assert!(svc.starts_with("ec-test-"), "{svc}");
    assert_ne!(svc, harness_service(&home("svc")), "one service per scratch dir");
    // The binary is started in exactly one place, and that place sets the service.
    let src = include_str!("cli.rs");
    assert_eq!(src.matches("Command::new(env!(\"CARGO_BIN_EXE_ec\"))").count(), 1);
    assert_eq!(src.matches(".env(\"EC_KEYCHAIN_SERVICE\", harness_service(home))").count(), 1);
    // The perf harness starts the binary too, and sets one as well.
    let perf = include_str!("perf.rs");
    assert!(perf.contains(".env(\"EC_KEYCHAIN_SERVICE\", format!(\"ec-test-perf-"));
}

#[test]
fn json_login_and_logout_print_json_objects() {
    let m = Mock::start(common::api);
    let h = home("jsonauth");
    let env = [("EC_API_URL", m.url())];
    let envs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let o = run_in(&h, &["--json", "auth", "login", "--insecure-storage"], &envs, Some("ec_live_goodkey1234\n"));
    assert_eq!(o.code, 0, "{}", o.err);
    let v: Value = serde_json::from_str(o.out.trim()).unwrap();
    assert_eq!(v["loggedIn"], true);
    assert_eq!((v["profile"].as_str(), v["storage"].as_str()), (Some("default"), Some("file")));
    assert_eq!(v["untrusted_data"]["company"], "Acme Fuel");
    assert!(!o.out.contains("goodkey1234"));
    let l = run_in(&h, &["--json", "auth", "logout"], &envs, None);
    assert_eq!(l.code, 0, "{}", l.err);
    let v: Value = serde_json::from_str(l.out.trim()).unwrap();
    assert_eq!((v["loggedOut"].as_bool(), v["profile"].as_str()), (Some(true), Some("default")));
}

// ── destructive commands: preview, token, --yes, prompt ─────────────

fn one_json_line(s: &str) -> Value {
    assert_eq!(s.trim_end().lines().count(), 1, "not one line: {s:?}");
    serde_json::from_str(s).unwrap()
}

fn writes(m: &Mock) -> Vec<common::Req> {
    m.requests().into_iter().filter(|r| r.method != "GET").collect()
}

/// The four confirm commands: arguments, the write's method and path.
fn confirm_runs() -> Vec<(Vec<&'static str>, &'static str, String)> {
    let (o, i) = (format!("/v1/public/orders/{UUID}"), format!("/v1/public/invoices/{UUID}"));
    vec![
        (vec!["orders", "cancel", UUID, "--reason", "dup"], "POST", format!("{o}/cancel")),
        (vec!["invoices", "issue", UUID], "POST", format!("{i}/issue")),
        (
            vec!["invoices", "mark-paid", UUID, "--paid-at", "2026-12-01T00:00:00Z", "--notes", "check 12"],
            "PUT",
            format!("{i}/mark-paid"),
        ),
        (vec!["bids", "accept", UUID, "--bid-id", BID_A], "PUT", format!("{o}/bids/{BID_A}/accept")),
    ]
}

#[test]
fn a_non_interactive_preview_exits_8_with_the_preview_on_stdout_and_the_error_on_stderr() {
    let m = Mock::start(common::api);
    let o = ec(&m, &["--json", "orders", "cancel", UUID]);
    assert_eq!(o.code, 8, "{}", o.err);
    let v = one_json_line(&o.out);
    assert!(v["untrusted_data"].is_object());
    assert!(v["confirmToken"].as_str().unwrap().starts_with("ect1."));
    assert!(v["expiresAt"].as_str().unwrap().ends_with('Z'));
    let e: Value = serde_json::from_str(o.err.lines().last().unwrap()).unwrap();
    assert_eq!(e["error"]["code"], "CONFIRMATION_REQUIRED");
    assert_eq!((m.hits(), writes(&m).len()), (1, 0));
    assert_eq!(m.requests()[0].method, "GET");
    // Text mode: the same, as a record with the token.
    let t = ec(&m, &["orders", "cancel", UUID]);
    assert_eq!(t.code, 8);
    assert!(t.out.contains("confirmToken") && t.out.contains("expiresAt") && t.out.contains("poNumber"), "{}", t.out);
    assert!(t.err.contains("nothing was written"), "{}", t.err);
    assert!(writes(&m).is_empty());
}

#[test]
fn confirming_by_token_writes_once_and_a_tampered_token_exits_8_with_no_write() {
    let m = Mock::start(common::api);
    let args = ["--json", "orders", "cancel", UUID, "--reason", "dup"];
    let token = one_json_line(&ec(&m, &args).out)["confirmToken"].as_str().unwrap().to_string();
    let mut confirm = args.to_vec();
    confirm.extend(["--confirm-token", &token]);
    let o = ec(&m, &confirm);
    assert_eq!(o.code, 0, "{}", o.err);
    let v = one_json_line(&o.out);
    assert_eq!(v, json!({"untrusted_data": {"id": UUID, "status": "CANCELLED"}}));
    let w = writes(&m);
    assert_eq!(
        (w.len(), w[0].method.as_str(), w[0].path()),
        (1, "POST", format!("/v1/public/orders/{UUID}/cancel").as_str())
    );
    assert_eq!(serde_json::from_str::<Value>(&w[0].body).unwrap(), json!({"reason": "dup"}));
    assert_eq!(w[0].header("idempotency-key").map(str::len), Some(64));
    assert!(!w[0].body.contains(&token) && !w[0].target.contains(&token));

    let flipped = format!("{}{}", &token[..token.len() - 1], if token.ends_with('0') { '1' } else { '0' });
    let mut bad = args.to_vec();
    bad.extend(["--confirm-token", &flipped]);
    let o = ec(&m, &bad);
    assert_eq!(o.code, 8);
    let e: Value = serde_json::from_str(o.err.lines().last().unwrap()).unwrap();
    assert_eq!(e["error"]["code"], "CONFIRM_TOKEN_MISMATCH");
    assert!(one_json_line(&o.out)["confirmToken"].is_string(), "a new preview comes back");
    assert_eq!(writes(&m).len(), 1, "the tampered token wrote nothing");
}

#[test]
fn a_record_that_changed_since_the_preview_exits_8_with_a_new_preview_and_no_write() {
    let bumped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = bumped.clone();
    let m = Mock::start(move |n, r| {
        if r.method == "GET" && r.path().ends_with("/bids") {
            let rate = if flag.load(std::sync::atomic::Ordering::SeqCst) { 2.9 } else { 2.1 };
            return Resp::json(200, json!({"success": true, "data": [common::bid_row(BID_A, "Carrier A", "x", rate)]}));
        }
        common::api(n, r)
    });
    let args = ["--json", "bids", "accept", UUID, "--bid-id", BID_A];
    let token = one_json_line(&ec(&m, &args).out)["confirmToken"].as_str().unwrap().to_string();
    bumped.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut confirm = args.to_vec();
    confirm.extend(["--confirm-token", &token]);
    let o = ec(&m, &confirm);
    assert_eq!(o.code, 8, "{}", o.err);
    let e: Value = serde_json::from_str(o.err.lines().last().unwrap()).unwrap();
    assert_eq!(e["error"]["code"], "CONFIRM_PREVIEW_CHANGED");
    let v = one_json_line(&o.out);
    assert_eq!(v["untrusted_data"]["items"][0]["rate"], 2.9);
    assert_ne!(v["confirmToken"], json!(token));
    assert!(writes(&m).is_empty());
}

#[test]
fn yes_with_a_record_that_changes_between_the_two_reads_exits_8_with_a_fresh_preview_and_no_write() {
    // The first read (the preview) sees rate 2.1; every later read sees 2.9.
    let m = Mock::start(|n, r| {
        if r.method == "GET" && r.path().ends_with("/bids") {
            let rate = if n == 0 { 2.1 } else { 2.9 };
            return Resp::json(200, json!({"success": true, "data": [common::bid_row(BID_A, "Carrier A", "x", rate)]}));
        }
        common::api(n, r)
    });
    let o = ec(&m, &["--json", "bids", "accept", UUID, "--bid-id", BID_A, "--yes"]);
    assert_eq!(o.code, 8, "{}", o.err);
    let e: Value = serde_json::from_str(o.err.lines().last().unwrap()).unwrap();
    assert_eq!(e["error"]["code"], "CONFIRM_PREVIEW_CHANGED");
    assert_eq!(one_json_line(&o.out)["untrusted_data"]["items"][0]["rate"], 2.9);
    assert!(writes(&m).is_empty());
}

#[test]
fn yes_previews_then_writes_for_each_of_the_four_commands() {
    for (args, method, path) in confirm_runs() {
        let m = Mock::start(common::api);
        let mut a = args.clone();
        a.push("--yes");
        let o = ec(&m, &a);
        assert_eq!(o.code, 0, "{args:?}: {}", o.err);
        let reqs = m.requests();
        assert_eq!(reqs.len(), 3, "{args:?}: the preview, the re-read, the write");
        assert_eq!((reqs[0].method.as_str(), reqs[1].method.as_str()), ("GET", "GET"));
        assert_eq!((reqs[2].method.as_str(), reqs[2].path()), (method, path.as_str()), "{args:?}");
    }
    let m = Mock::start(common::api);
    let o = ec(&m, &["orders", "cancel", UUID, "--yes", "--confirm-token", "x"]);
    assert_eq!((o.code, m.hits()), (2, 0));
}

#[test]
fn dry_run_prints_the_write_redacted_with_no_key_and_no_request() {
    let m = Mock::start(common::api);
    let run = |args: &[&str]| run_in(&home("dry"), args, &[("EC_API_URL", &m.url())], None);
    let o = run(&["orders", "cancel", UUID, "--reason", "dup", "--dry-run"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let v: Value = serde_json::from_str(&o.out).unwrap();
    assert_eq!(v["method"], "POST");
    assert!(v["url"].as_str().unwrap().ends_with(&format!("/orders/{UUID}/cancel")));
    assert_eq!(v["headers"]["X-API-Key"], "[REDACTED]");
    assert_eq!(v["body"], json!({"reason": "dup"}));
    let b = run(&["bids", "accept", UUID, "--bid-id", BID_A, "--dry-run"]);
    assert_eq!(b.code, 0, "{}", b.err);
    assert!(b.out.contains(&format!("/bids/{BID_A}/accept")));
    assert_eq!(run(&["orders", "cancel", "not-a-uuid", "--dry-run"]).code, 2);
    assert_eq!(m.hits(), 0);
}

#[test]
fn a_paid_at_that_is_not_iso_utc_exits_2_before_any_request() {
    let m = Mock::start(common::api);
    for bad in ["2026-12-01T00:00:00+02:00", "2026-12-01 00:00:00Z", "2026-12-01T00:00Z"] {
        for extra in [vec![], vec!["--dry-run"], vec!["--yes"]] {
            let mut a = vec!["invoices", "mark-paid", UUID, "--paid-at", bad];
            a.extend(extra.clone());
            let o = ec(&m, &a);
            assert_eq!(o.code, 2, "{a:?}: {}", o.err);
            assert!(o.err.contains("paidAt"), "{}", o.err);
        }
    }
    assert_eq!(m.hits(), 0);
    let ok = ec(&m, &["invoices", "mark-paid", UUID, "--paid-at", "2026-12-01T00:00:00Z", "--yes"]);
    assert_eq!(ok.code, 0, "{}", ok.err);
}

#[test]
fn bids_list_reads_the_bids_and_prints_the_bare_page_or_the_table() {
    let m = Mock::start(common::api);
    let j = ec(&m, &["--json", "bids", "list", UUID]);
    assert_eq!(j.code, 0, "{}", j.err);
    let page = &one_json_line(&j.out)["untrusted_data"];
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!((&page["page"], &page["total"], &page["hasMore"]), (&json!(1), &json!(2), &json!(false)));
    let t = ec(&m, &["bids", "list", UUID]);
    let header = t.out.lines().next().unwrap();
    assert!(t.out.contains("Carrier A") && t.out.contains(BID_B));
    assert_eq!(
        header.split_whitespace().collect::<Vec<_>>(),
        ["id", "status", "rate", "pricing", "serviceFee", "counterRate", "needsReconfirmation", "name", "createdAt"]
    );
    for r in m.requests() {
        assert_eq!((r.method.as_str(), r.target.as_str()), ("GET", format!("/v1/public/orders/{UUID}/bids").as_str()));
    }
}

#[test]
fn bid_tables_show_the_service_fee_reconfirmation_and_product_pricing_beside_the_rate() {
    let mut flat = common::bid_row(BID_A, "Flat Co", "m", 2.1);
    flat["serviceFee"] = json!(0.03);
    flat["needsReconfirmation"] = json!(true);
    flat["productPricing"] = json!([{"product": "ULSD", "rate": 2.4}]);
    let mut lines = common::bid_row(BID_B, "Lines Co", "m", 0.0);
    lines["rate"] = Value::Null;
    lines["productPricing"] = json!([{"product": "ULSD", "rate": 2.55}]);
    let m = Mock::start(move |n, r| {
        if r.method == "GET" && r.path().ends_with("/bids") {
            return Resp::json(200, json!({"success": true, "data": [flat.clone(), lines.clone()]}));
        }
        common::api(n, r)
    });
    let list = ec(&m, &["bids", "list", UUID]);
    let row = |out: &str, id: &str| out.lines().find(|l| l.contains(id)).unwrap().to_string();
    let (a, b) = (row(&list.out, BID_A), row(&list.out, BID_B));
    assert!(a.contains("2.1") && a.contains("0.03") && a.contains("true"), "{a}");
    assert!(a.contains("ULSD") && a.contains("2.4"), "a bid with a rate and lines shows both: {a}");
    assert!(b.contains("ULSD") && b.contains("2.55"), "{b}");
    // The accept preview shows the same columns for every bid.
    let o = ec(&m, &["bids", "accept", UUID, "--bid-id", BID_B]);
    assert_eq!(o.code, 8, "{}", o.err);
    assert!(o.out.contains("serviceFee") && o.out.contains("needsReconfirmation") && o.out.contains("ULSD"));
    // --json keeps the API's own rows: no synthetic column.
    let j = one_json_line(&ec(&m, &["--json", "bids", "list", UUID]).out);
    assert!(j["untrusted_data"]["items"][1].get("pricing").is_none());
}

#[test]
fn an_unknown_bid_exits_4_with_no_token_and_no_write() {
    let m = Mock::start(common::api);
    let o = ec(&m, &["--json", "bids", "accept", UUID, "--bid-id", "123e4567-e89b-12d3-a456-426614174999"]);
    assert_eq!((o.code, m.hits(), writes(&m).len()), (4, 1, 0));
    assert!(o.out.is_empty());
    assert!(o.err.contains("BID_NOT_FOUND"));
}

#[test]
fn a_confirm_command_with_no_credential_exits_3_without_a_request() {
    let m = Mock::start(common::api);
    let o = run_in(&home("nocred2"), &["orders", "cancel", UUID, "--yes"], &[("EC_API_URL", &m.url())], None);
    assert_eq!((o.code, m.hits()), (3, 0));
}

#[cfg(target_os = "linux")]
fn ec_pty(m: &Mock, args: &[&str], line: &str) -> Out {
    run_with(&home("pty"), args, &[("EC_API_URL", &m.url()), ("EC_API_KEY", SENTINEL)], Input::Pty(line))
}

#[cfg(target_os = "linux")]
#[test]
fn the_prompt_writes_on_y_and_writes_nothing_on_n_or_enter() {
    let m = Mock::start(common::api);
    let yes = ec_pty(&m, &["orders", "cancel", UUID], "y");
    assert_eq!(yes.code, 0, "{}", yes.err);
    assert!(yes.err.contains("Cancel an order? [y/N]"), "{}", yes.err);
    assert!(yes.err.contains("confirmToken") && yes.err.contains("poNumber"), "the preview is on stderr: {}", yes.err);
    assert!(yes.out.contains("CANCELLED") && !yes.out.contains("confirmToken"), "{}", yes.out);
    assert_eq!(writes(&m).len(), 1);

    for answer in ["n", "", "no", "maybe"] {
        let m = Mock::start(common::api);
        let o = ec_pty(&m, &["orders", "cancel", UUID], answer);
        assert_eq!(o.code, 8, "{answer:?}: {}", o.err);
        assert!(o.err.contains("nothing was written"), "{answer:?}: {}", o.err);
        assert!(o.out.is_empty(), "{answer:?}: nothing on stdout: {}", o.out);
        assert_eq!((m.hits(), writes(&m).len()), (1, 0), "{answer:?}");
    }
    // --json never prompts, even on a terminal.
    let m = Mock::start(common::api);
    let o = ec_pty(&m, &["--json", "orders", "cancel", UUID], "y");
    assert_eq!((o.code, writes(&m).len()), (8, 0));
}

#[cfg(target_os = "linux")]
#[test]
fn the_bid_preview_lists_every_bid_and_stars_the_one_being_accepted() {
    let m = Mock::start(common::api);
    let o = ec_pty(&m, &["bids", "accept", UUID, "--bid-id", BID_B], "n");
    assert_eq!(o.code, 8, "{}", o.err);
    assert!(o.err.lines().any(|l| l.starts_with(&format!("* {BID_B}"))), "{}", o.err);
    assert!(o.err.lines().any(|l| l.starts_with(&format!("  {BID_A}"))), "{}", o.err);
    assert_eq!(writes(&m).len(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn with_stderr_not_a_terminal_there_is_no_prompt_and_the_preview_goes_to_stdout() {
    let m = Mock::start(common::api);
    let o = run_with(
        &home("pty2"),
        &["orders", "cancel", UUID],
        &[("EC_API_URL", &m.url()), ("EC_API_KEY", SENTINEL)],
        Input::PtyStdin("y"),
    );
    assert_eq!(o.code, 8, "{}", o.err);
    assert!(!o.err.contains("[y/N]") && o.err.contains("nothing was written"), "{}", o.err);
    assert!(o.out.contains("confirmToken"), "{}", o.out);
    assert_eq!(writes(&m).len(), 0, "nobody answered blind");
}

#[test]
fn yes_prints_the_cleaned_preview_and_the_idempotency_key_on_stderr_before_writing() {
    let m = Mock::start(common::api_dirty);
    let o = ec(&m, &["orders", "cancel", UUID, "--yes"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let key = m.requests().iter().find(|r| r.method == "POST").unwrap().header("idempotency-key").unwrap().to_string();
    assert!(o.err.contains(&format!("ec: idempotency key {key}")), "{}", o.err);
    assert!(o.err.contains("confirmToken") && o.err.contains("evil[2Jtext"), "{}", o.err);
    for ch in o.err.chars() {
        let hidden = matches!(ch, '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
        assert!((ch == '\n' || !ch.is_control()) && !hidden, "control or hidden {ch:?} in {}", o.err);
    }
    // stdout keeps its meaning: the write's answer, not the preview.
    assert!(o.out.contains("CANCELLED") && !o.out.contains("confirmToken"), "{}", o.out);
    // The same key is what a resend with the printed token would use.
    let token = o.err.lines().find_map(|l| l.strip_prefix("confirmToken  ")).unwrap().trim().to_string();
    assert_eq!(ec_core::confirm::idempotency_key(&token), key);
}

#[cfg(target_os = "linux")]
#[test]
fn untrusted_text_in_a_text_preview_never_reaches_the_terminal() {
    let m = Mock::start(common::api_dirty);
    for args in [vec!["bids", "accept", UUID, "--bid-id", BID_A], vec!["orders", "cancel", UUID]] {
        let o = ec_pty(&m, &args, "n");
        assert_eq!(o.code, 8, "{args:?}: {}", o.err);
        for ch in o.out.chars().chain(o.err.chars()) {
            let hidden = matches!(ch, '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
            assert!((ch == '\n' || !ch.is_control()) && !hidden, "{args:?}: control or hidden {ch:?}");
        }
        assert!(o.err.contains("evil[2Jtext"), "{args:?}: the cleaned text is still shown: {}", o.err);
    }
}
