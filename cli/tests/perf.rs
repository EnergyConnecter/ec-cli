//! Start-up time and peak memory, enforced. Run in CI against the musl binary the size
//! step checked:
//!
//!   EC_PERF_BIN=target/x86_64-unknown-linux-musl/release/ec cargo test --release --test perf -- --ignored
//!
//! `EC_PERF_STRICT=1` tightens the time limits to 10 ms and 20 ms (the local run).
//! Linux only: `ru_maxrss` is KiB there. One test, so the measurements never overlap.
//!
//! Peak RSS comes from `wait4`, which is exact (no sampling, so no race on a busy runner).
//! Linux seeds a child's `ru_maxrss` with the high-water mark of the process that exec'd it, so
//! this process must stay small: the mock API runs in a second process (this same binary, re-run
//! as `serve_mock`) and builds the 270 KB pages there, never here. The test fails when the single
//! page does not read at least one fixture page above the floor (a bare `ec --version`): a
//! measurement that read this process's own peak gives a delta near 0, whatever the allocator.
#![cfg(target_os = "linux")]

mod common;

use common::{Mock, Resp};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const RUNS: usize = 50;
const PAGES: usize = 50;
const RSS_CEILING_KIB: i64 = 15 * 1024;
const RSS_RATIO: f64 = 1.25;
/// The `ec mcp` PDF cap (`mcp::PDF_MAX_BYTES`): the largest PDF it still encodes.
const PDF_BYTES: usize = 2 * 1024 * 1024;

fn bin() -> String {
    std::env::var("EC_PERF_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_ec").to_string())
}

fn command(args: &[&str], url: &str) -> Command {
    let mut c = Command::new(bin());
    c.args(args)
        .env_clear()
        .env("EC_API_URL", url)
        .env("EC_API_KEY", "ec_test_perfkey0123456789")
        .env("EC_KEYCHAIN", "off")
        // Never the service a user's real entries live under.
        .env("EC_KEYCHAIN_SERVICE", format!("ec-test-perf-{}", std::process::id()))
        .env("HOME", std::env::temp_dir())
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    // On Windows a child without SystemRoot cannot load Winsock (os error 10106).
    if let Some(v) = std::env::var_os("SystemRoot") {
        c.env("SystemRoot", v);
    }
    c
}

fn median_ms(args: &[&str], url: &str) -> f64 {
    let mut times: Vec<Duration> = (0..RUNS)
        .map(|_| {
            let mut c = command(args, url);
            c.stdout(Stdio::null());
            let t = Instant::now();
            let s = c.status().unwrap();
            let d = t.elapsed();
            assert!(s.success(), "{args:?} exited {s}");
            d
        })
        .collect();
    times.sort();
    times[RUNS / 2].as_secs_f64() * 1000.0
}

/// Peak RSS (KiB) of one run, from `wait4`, and the number of output lines.
fn peak_rss_kib(args: &[&str], url: &str) -> (i64, usize) {
    let mut child = command(args, url).stdout(Stdio::piped()).spawn().unwrap();
    let pid = child.id() as libc::pid_t;
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 64 * 1024];
        let mut lines = 0;
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 {
                break;
            }
            lines += buf[..n].iter().filter(|b| **b == b'\n').count();
        }
        lines
    });
    let mut status = 0;
    // SAFETY: a zeroed rusage is a valid out-parameter, and `pid` is our own unreaped child.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::wait4(pid, &mut status, 0, &mut ru) };
    assert_eq!(r, pid, "wait4 failed");
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0, "{args:?} failed, wait status {status}");
    // Reaped above; dropping `Child` does not wait again.
    drop(child);
    (ru.ru_maxrss, reader.join().unwrap())
}

/// `peak_rss_kib` for a command that reads stdin: pipes `input`, closes stdin, then reads peak RSS
/// from `wait4` as above. Also returns the stdout bytes, so a run can prove it carried the payload.
fn peak_rss_kib_stdin(args: &[&str], url: &str, input: &str) -> (i64, usize, usize) {
    let mut child = command(args, url).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let pid = child.id() as libc::pid_t;
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 64 * 1024];
        let (mut lines, mut bytes) = (0, 0);
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 {
                break;
            }
            bytes += n;
            lines += buf[..n].iter().filter(|b| **b == b'\n').count();
        }
        (lines, bytes)
    });
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    drop(stdin);
    let mut status = 0;
    // SAFETY: a zeroed rusage is a valid out-parameter, and `pid` is our own unreaped child.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::wait4(pid, &mut status, 0, &mut ru) };
    assert_eq!(r, pid, "wait4 failed");
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0, "{args:?} failed, wait status {status}");
    drop(child);
    let (lines, bytes) = reader.join().unwrap();
    (ru.ru_maxrss, lines, bytes)
}

/// The JSON-RPC lines of an MCP session: `initialize`, then each `calls` entry as a `tools/call`.
fn mcp_session(calls: &[(&str, &str)]) -> String {
    let mut s = String::from(
        "{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n",
    );
    for (i, (tool, args)) in calls.iter().enumerate() {
        s.push_str(&format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{},\"method\":\"tools/call\",\"params\":{{\"name\":\"{tool}\",\"arguments\":{args}}}}}\n",
            i + 1
        ));
    }
    s
}

// ── the mock, in its own process ────────────────────────────────────

fn mock() -> Mock {
    Mock::start(|_, r| {
        if r.path().ends_with("/me") {
            // `ec mcp` lists only what these scopes allow: the order reads and the invoice PDF.
            let mut me = common::me(true);
            me["data"]["credential"]["scopes"] = serde_json::json!(["orders:read", "invoices:read"]);
            return Resp::json(200, me);
        }
        if r.path().ends_with("/pdf") {
            return Resp::pdf(&vec![b'%'; PDF_BYTES]);
        }
        let page =
            r.query().split('&').find_map(|kv| kv.strip_prefix("page=")).and_then(|v| v.parse().ok()).unwrap_or(1);
        Resp::json(200, common::order_page(page, 100, PAGES))
    })
}

/// Not a test: the mock API server, started by `startup_and_memory_budgets` as a child process.
/// Without `EC_PERF_MOCK_CHILD=1` it returns at once.
#[test]
#[ignore = "helper process for startup_and_memory_budgets"]
fn serve_mock() {
    if std::env::var("EC_PERF_MOCK_CHILD").is_err() {
        return;
    }
    let m = mock();
    println!("PORT={}", m.port);
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

struct MockProc {
    child: Child,
    url: String,
}

impl MockProc {
    fn start() -> MockProc {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "serve_mock", "--ignored", "--nocapture", "--test-threads=1"])
            .env("EC_PERF_MOCK_CHILD", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let port = lines
            .find_map(|l| l.ok()?.split_once("PORT=").map(|x| x.1.trim().to_string()))
            .expect("the mock process never printed its port");
        // Keep draining so the child never blocks on a full pipe.
        std::thread::spawn(move || lines.for_each(drop));
        MockProc { child, url: format!("http://127.0.0.1:{port}/v1/public") }
    }
}

impl Drop for MockProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "perf budgets: run with --release --ignored (CI does, against the musl binary)"]
fn startup_and_memory_budgets() {
    let strict = std::env::var("EC_PERF_STRICT").is_ok_and(|v| v == "1");
    let (version_limit, status_limit) = if strict { (10.0, 20.0) } else { (50.0, 100.0) };
    let m = MockProc::start();
    let url = m.url.clone();
    println!("binary: {}   strict: {strict}", bin());

    // Memory first, while this process is still small.
    let (floor, _) = peak_rss_kib(&["--version"], &url);
    let (single, single_lines) = peak_rss_kib(&["orders", "list", "--page-size", "100", "--json"], &url);
    assert_eq!(single_lines, 1, "the single-page run printed one page");
    let (all, all_lines) = peak_rss_kib(&["orders", "list", "--page-size", "100", "--json", "--all"], &url);
    assert_eq!(all_lines, PAGES, "--all printed every page");
    let ratio = all as f64 / single as f64;
    println!(
        "peak RSS  --version {floor} KiB  single page {single} KiB ({:.1} MiB)  --all x{PAGES} {all} KiB  ratio {ratio:.3}",
        single as f64 / 1024.0
    );

    // `ec mcp`: one 270 KB page, fifty of them in one process, and the largest PDF it encodes.
    let list = ("list_orders", "{\"pageSize\":100}");
    let (mcp_single, single_replies, _) = peak_rss_kib_stdin(&["mcp"], &url, &mcp_session(&[list]));
    assert_eq!(single_replies, 2, "initialize and one call were answered");
    let fifty = mcp_session(&[list; RUNS]);
    let (mcp_many, many_replies, _) = peak_rss_kib_stdin(&["mcp"], &url, &fifty);
    assert_eq!(many_replies, RUNS + 1, "every call was answered");
    let mcp_ratio = mcp_many as f64 / mcp_single as f64;
    let pdf_call = ("get_invoice_pdf", "{\"id\":\"123e4567-e89b-12d3-a456-426614174000\"}");
    let (mcp_pdf, pdf_replies, pdf_out) = peak_rss_kib_stdin(&["mcp"], &url, &mcp_session(&[pdf_call]));
    assert_eq!(pdf_replies, 2);
    assert!(pdf_out > PDF_BYTES * 4 / 3, "the PDF run carried the encoded PDF ({pdf_out} bytes out), not an error");
    println!(
        "peak RSS  ec mcp single page {mcp_single} KiB ({:.1} MiB)  x{RUNS} {mcp_many} KiB  ratio {mcp_ratio:.3}  2 MiB PDF {mcp_pdf} KiB ({:.1} MiB)",
        mcp_single as f64 / 1024.0,
        mcp_pdf as f64 / 1024.0
    );

    let version = median_ms(&["--version"], &url);
    let status = median_ms(&["auth", "status"], &url);
    println!("ec --version      median of {RUNS}: {version:.2} ms (limit {version_limit} ms)");
    println!("ec auth status    median of {RUNS}: {status:.2} ms (limit {status_limit} ms)");

    // Built here only now, after every measurement: this process must stay small while they run.
    let page_kib = common::order_page(1, 100, PAGES).to_string().len() as i64 / 1024;
    assert!(
        single - floor >= page_kib,
        "the single page ({single} KiB) is only {} KiB above the floor ({floor} KiB), under the {page_kib} KiB page it holds: the measurement is blind (it read the parent's peak?)",
        single - floor
    );
    assert!(
        mcp_single - floor >= page_kib,
        "the ec mcp page ({mcp_single} KiB) is only {} KiB above the floor ({floor} KiB), under the {page_kib} KiB page it holds: the measurement is blind",
        mcp_single - floor
    );
    assert!(
        mcp_single <= RSS_CEILING_KIB,
        "ec mcp single-page peak RSS {mcp_single} KiB is over {RSS_CEILING_KIB} KiB"
    );
    assert!(mcp_ratio <= RSS_RATIO, "ec mcp x{RUNS} peak RSS {mcp_many} KiB is {mcp_ratio:.3}x one call {mcp_single} KiB (limit {RSS_RATIO}x): replies are being held");
    assert!(mcp_pdf <= RSS_CEILING_KIB, "ec mcp 2 MiB PDF peak RSS {mcp_pdf} KiB is over {RSS_CEILING_KIB} KiB");
    assert!(version <= version_limit, "ec --version median {version:.2} ms is over {version_limit} ms");
    assert!(status <= status_limit, "ec auth status median {status:.2} ms is over {status_limit} ms");
    assert!(single <= RSS_CEILING_KIB, "single-page peak RSS {single} KiB is over {RSS_CEILING_KIB} KiB");
    assert!(ratio <= RSS_RATIO, "--all peak RSS {all} KiB is {ratio:.3}x the single page {single} KiB (limit {RSS_RATIO}x): pages are being held");
}
