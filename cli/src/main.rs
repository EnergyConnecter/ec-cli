//! The `ec` binary: argv fast path, clap tree built from the catalog, the global flags,
//! `auth` and `skill`, and the exit-code mapping. All API work is `ec_core::execute`.

mod commands;
mod output;

use clap::builder::PossibleValuesParser;
use clap::error::ErrorKind as ClapKind;
use clap::{Arg, ArgAction, ArgMatches, Command as Clap};
use commands::{Command, COMMANDS, NOT_YET};
use ec_core::credentials::{self, Config, Keychain};
use ec_core::{
    catalog, execute, new_idempotency_key, prepare, validate_idempotency_key, Ctx, ErrorKind, ExecError, ToolOutput,
};
use serde_json::{json, Map, Value};
use std::io::{IsTerminal, Read, Write};

const SKILL: &str = include_str!("../skill/SKILL.md");
const AGENTS: &str = include_str!("../skill/agents-snippet.md");
const RESOURCES: &[&str] =
    &["auth", "partners", "locations", "orders", "prices", "loads", "invoices", "bids", "deliveries"];
const MAX_PAGES: u32 = 1000;

fn main() {
    let argv: Vec<String> = std::env::args().collect();
    // Answer before building clap or touching the catalog.
    if argv.len() == 2 && matches!(argv[1].as_str(), "--version" | "-V") {
        println!("ec {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    std::process::exit(run(&argv));
}

fn run(argv: &[String]) -> i32 {
    let m = match build_cli(resource_of(argv)).try_get_matches_from(argv) {
        Ok(m) => m,
        Err(e) => {
            let code = e.exit_code();
            let plain = matches!(
                e.kind(),
                ClapKind::DisplayHelp | ClapKind::DisplayVersion | ClapKind::DisplayHelpOnMissingArgumentOrSubcommand
            );
            if !plain && argv.iter().any(|a| a == "--json") {
                let first =
                    e.to_string().lines().next().unwrap_or("usage error").trim_start_matches("error: ").to_string();
                eprintln!("{}", output::error_json(&ExecError::local(ErrorKind::Usage, "USAGE", first)));
            } else {
                let _ = e.print();
            }
            return code;
        }
    };
    let json = flag(&m, "json");
    match dispatch(&m) {
        Ok(()) => 0,
        Err(e) => report(json, &e),
    }
}

fn exit_code(e: &ExecError) -> i32 {
    match e.kind {
        ErrorKind::Usage => 2,
        ErrorKind::Auth => 3,
        ErrorKind::NotFound => 4,
        ErrorKind::RateLimited => 5,
        ErrorKind::Conflict => 6,
        ErrorKind::Transport => 7,
        ErrorKind::NotConfirmed => 8,
        ErrorKind::Other => 1,
    }
}

/// Printed by `report` for every command, so a confirm write that times out gets it too.
const OUTCOME_UNKNOWN_HINT: &str = "the write may already have run; check its current state (for a load, `ec orders get <id> --role carrier`) and ask the user; do not run it again, not even with a new key";

fn report(json: bool, e: &ExecError) -> i32 {
    // Only a write can get this code (the API's idempotency middleware skips GET and HEAD).
    if e.code == "IDEMPOTENCY_OUTCOME_UNKNOWN" {
        eprintln!("ec: {OUTCOME_UNKNOWN_HINT}");
    }
    if json {
        eprintln!("{}", output::error_json(e));
    } else {
        for line in output::clean_lines(&e.message).lines() {
            eprintln!("ec: {line}");
        }
        if let Some(r) = &e.reset_at {
            eprintln!("ec: the quota resets at {}", output::clean(r));
        }
    }
    exit_code(e)
}

// ── clap tree, built from the catalog ──────────────────────────────

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn kebab(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_uppercase() {
            out.push('-');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// The resource argv names, so only its subcommands are built.
fn resource_of(argv: &[String]) -> Option<&'static str> {
    let mut it = argv.iter().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--profile" | "--api-url" => {
                it.next();
            }
            s if s.starts_with('-') => {}
            s => return RESOURCES.iter().chain(&["skill", "mcp"]).find(|r| **r == s).copied(),
        }
    }
    None
}

fn scalar_props(tool: &'static Value, skip: Option<&str>) -> Vec<(&'static str, &'static Value)> {
    tool["inputSchema"]["properties"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(n, p)| {
            Some(n.as_str()) != skip
                && match p["type"].as_str() {
                    Some("string" | "integer" | "number" | "boolean") => true,
                    // An array of strings is a repeatable flag; an array of objects goes in through `-f`.
                    Some("array") => p["items"]["type"].as_str() == Some("string"),
                    _ => false,
                }
        })
        .map(|(n, p)| (n.as_str(), p))
        .collect()
}

fn prop_arg(name: &'static str, prop: &'static Value) -> Arg {
    let mut a = Arg::new(name).long(leak(kebab(name))).value_name(leak(name.to_ascii_uppercase()));
    if let Some(d) = prop["description"].as_str() {
        a = a.help(d);
    }
    let choices = |p: &'static Value| -> Option<PossibleValuesParser> {
        let vals: Vec<&'static str> =
            p["enum"].as_array()?.iter().filter_map(Value::as_str).map(|s| leak(s.to_string())).collect();
        Some(PossibleValuesParser::new(vals))
    };
    match prop["type"].as_str() {
        Some("integer") => a.value_parser(clap::value_parser!(i64)),
        Some("number") => a.value_parser(clap::value_parser!(f64)),
        // A presence flag: `--self-dispatch`, never `--self-dispatch true`.
        Some("boolean") => a.action(ArgAction::SetTrue),
        Some("array") => {
            let a = a.action(ArgAction::Append).value_delimiter(',');
            match choices(&prop["items"]) {
                Some(v) => a.value_parser(v),
                None => a,
            }
        }
        _ => match choices(prop) {
            Some(v) => a.value_parser(v),
            None => a,
        },
    }
}

/// A write with no confirm step: it takes `-f`, `--dry-run` and `--idempotency-key`.
fn is_plain_write(tool: &str) -> bool {
    catalog::tool(tool).is_some_and(|t| {
        t.get("confirmation").is_none()
            && t["operations"].as_array().and_then(|o| o.last()).is_some_and(|o| o["method"] != "GET")
    })
}

fn tool_command(c: &'static Command) -> Clap {
    let t = catalog::tool(c.tool).expect("COMMANDS names a catalog tool");
    let title = t["title"].as_str().unwrap_or(c.tool);
    let desc = t["description"].as_str().unwrap_or("");
    let long = format!("{title}\n\n{desc}\n\n{}", catalog::result_notice());
    let mut cmd = Clap::new(c.verb).about(title.to_string()).long_about(long);
    if let Some(p) = c.positional {
        let help = t["inputSchema"]["properties"][p]["description"].as_str().unwrap_or("").to_string();
        cmd = cmd.arg(Arg::new(p).required(true).value_name(leak(p.to_ascii_uppercase())).help(help));
    }
    for (name, prop) in scalar_props(t, c.positional) {
        cmd = cmd.arg(prop_arg(name, prop));
    }
    if t["envelope"].is_string() {
        cmd = cmd.arg(
            Arg::new("all")
                .long("all")
                .action(ArgAction::SetTrue)
                .help("Fetch every page (at most 1000), one JSON line per page with --json"),
        );
    }
    if t.get("confirmation").is_some() {
        return cmd
            .arg(
                Arg::new("yes")
                    .long("yes")
                    .action(ArgAction::SetTrue)
                    .conflicts_with("confirmToken")
                    .help("Preview, then confirm with the token just minted, with no prompt"),
            )
            .arg(
                Arg::new("dry-run")
                    .long("dry-run")
                    .action(ArgAction::SetTrue)
                    .help("Validate and print the write request with the key redacted; send nothing and need no key"),
            );
    }
    if is_plain_write(c.tool) {
        return cmd
            .arg(
                Arg::new("file")
                    .short('f')
                    .long("file")
                    .value_name("PATH")
                    .help("Request body JSON from a file, or - for stdin; the flags below override its keys"),
            )
            .arg(
                Arg::new("dry-run")
                    .long("dry-run")
                    .action(ArgAction::SetTrue)
                    .help("Validate and print the request with the key redacted; send nothing and need no key"),
            )
            .arg(Arg::new("idempotency-key").long("idempotency-key").value_name("KEY").help(
                "16-200 characters of A-Z a-z 0-9 _ -; default: a random one. Re-run with the same key after a timeout",
            ));
    }
    match (c.resource, c.verb) {
        ("invoices", "pdf") => cmd
            .arg(
                Arg::new("output")
                    .long("output")
                    .value_name("PATH")
                    .help("Where to write the PDF (default invoice-<id>.pdf)"),
            )
            .arg(Arg::new("force").long("force").action(ArgAction::SetTrue).help("Overwrite an existing file")),
        _ => cmd,
    }
}

fn resource_command(r: &'static str) -> Clap {
    let mut cmd = Clap::new(r).subcommand_required(true).arg_required_else_help(true);
    for c in COMMANDS.iter().filter(|c| c.resource == r) {
        cmd = cmd.subcommand(tool_command(c));
    }
    if r == "auth" {
        cmd = cmd
            .about("Log in, check and forget the API key")
            .subcommand(
                Clap::new("login")
                    .about("Read an API key (hidden prompt or piped stdin), check it with GET /me, and store it")
                    .arg(
                        Arg::new("insecure-storage")
                            .long("insecure-storage")
                            .action(ArgAction::SetTrue)
                            .help("With no OS keychain, keep the key in the 0600 config file"),
                    ),
            )
            .subcommand(Clap::new("logout").about("Remove the stored key and the profile"));
    }
    cmd
}

/// The root help footer; `None` when every catalog tool has a command. A NOT_YET
/// entry the embedded catalog does not carry yet is not named.
fn after_help(not_yet: &[(&str, &str)]) -> Option<String> {
    let waiting: Vec<String> =
        not_yet.iter().filter(|(t, _)| catalog::tool(t).is_some()).map(|(t, k)| format!("{t} ({k})")).collect();
    (!waiting.is_empty()).then(|| format!("Catalog tools with no command yet: {}", waiting.join(", ")))
}

fn build_cli(only: Option<&'static str>) -> Clap {
    let mut root = Clap::new("ec")
        .about("Energy Connect command-line client for the public API. Version: ec --version")
        .disable_version_flag(true)
        .subcommand_required(true)
        .arg_required_else_help(true)
        .arg(
            Arg::new("json")
                .long("json")
                .global(true)
                .action(ArgAction::SetTrue)
                .help("Machine-readable output; errors as JSON on stderr"),
        )
        .arg(
            Arg::new("profile")
                .long("profile")
                .global(true)
                .value_name("NAME")
                .help("Credential profile (default: default; EC_PROFILE)"),
        )
        .arg(
            Arg::new("sandbox")
                .long("sandbox")
                .global(true)
                .action(ArgAction::SetTrue)
                .help("Use the sandbox profile and refuse any key that is not ec_test_"),
        )
        .arg(
            Arg::new("api-url")
                .long("api-url")
                .global(true)
                .value_name("URL")
                .help("API base URL (EC_API_URL); https, or http for localhost only"),
        );
    if let Some(h) = only.is_none().then(|| after_help(NOT_YET)).flatten() {
        root = root.after_help(h);
    }
    for r in RESOURCES.iter().filter(|r| only.is_none_or(|o| o == **r)) {
        root = root.subcommand(resource_command(r));
    }
    if only.is_none_or(|o| o == "skill") {
        root = root.subcommand(Clap::new("skill").about("Print the agent skill file (SKILL.md)").arg(
            Arg::new("agents").long("agents").action(ArgAction::SetTrue).help("Print the AGENTS.md snippet instead"),
        ));
    }
    if only.is_none_or(|o| o == "mcp") {
        root = root.subcommand(Clap::new("mcp").about("Run an MCP server on stdin and stdout for AI assistants"));
    }
    root
}

// ── dispatch ───────────────────────────────────────────────────────

fn flag(m: &ArgMatches, id: &str) -> bool {
    m.try_get_one::<bool>(id).ok().flatten().copied().unwrap_or(false)
}

fn text(m: &ArgMatches, id: &str) -> Option<String> {
    m.try_get_one::<String>(id).ok().flatten().cloned()
}

fn dispatch(m: &ArgMatches) -> Result<(), ExecError> {
    let (res, rm) = m.subcommand().expect("subcommand required");
    if res == "skill" {
        print!("{}", if flag(rm, "agents") { AGENTS } else { SKILL });
        return Ok(());
    }
    if res == "mcp" {
        return mcp(rm);
    }
    let (verb, vm) = rm.subcommand().expect("subcommand required");
    match (res, verb) {
        ("auth", "login") => login(vm),
        ("auth", "logout") => logout(vm),
        _ => {
            let c = commands::find(res, verb).expect("clap only builds known commands");
            run_command(c, vm)
        }
    }
}

fn load_config() -> Config {
    Config::load(&credentials::config_path().unwrap_or_default())
}

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

/// The API URL (flag, `EC_API_URL`, profile, default), checked, with its host on stderr when it
/// is not the default. Returns the URL and whether the user named it explicitly.
fn api_url(m: &ArgMatches, cfg: &Config, profile: &str) -> Result<(String, Option<String>), ExecError> {
    let explicit = text(m, "api-url").or_else(|| env("EC_API_URL"));
    let raw =
        explicit.clone().or_else(|| cfg.api_url(profile)).unwrap_or_else(|| credentials::DEFAULT_API_URL.to_string());
    let url = credentials::check_api_url(&raw)?;
    let host = credentials::api_host(&url);
    if host != credentials::DEFAULT_HOST {
        eprintln!("ec: using API host {}", output::clean(&host));
    }
    let explicit = explicit.map(|u| credentials::check_api_url(&u)).transpose()?;
    Ok((url, explicit))
}

fn profile_of(m: &ArgMatches) -> String {
    credentials::selected_profile(text(m, "profile").as_deref(), flag(m, "sandbox"), env("EC_PROFILE").as_deref())
}

fn session(m: &ArgMatches, need_key: bool) -> Result<Ctx, ExecError> {
    let cfg = load_config();
    let profile = profile_of(m);
    let (url, _) = api_url(m, &cfg, &profile)?;
    let key = if need_key {
        Some(credentials::resolve_key(env("EC_API_KEY").as_deref(), &profile, flag(m, "sandbox"), &Keychain, &cfg)?)
    } else {
        None
    };
    Ok(Ctx::new(url, key))
}

/// `ec mcp`: resolve the key and the key's scopes first, so a missing credential exits 3 before
/// stdin is read and nothing but the server's own replies ever reaches stdout.
fn mcp(m: &ArgMatches) -> Result<(), ExecError> {
    let ctx = session(m, true)?;
    // A short deadline on the startup read, so an offline API fails fast (exit 7), not after 60 s.
    let mut first = ctx.clone();
    first.deadline = Some((first.now)() + 15);
    let me = json_output(execute("whoami", &json!({}), &first)?)?;
    let d = &me["untrusted_data"];
    let scopes: Vec<String> = d["credential"]["scopes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_str().map(String::from))
        .collect();
    eprintln!(
        "ec mcp: {} tools for {} (sandbox: {})",
        ec_core::mcp::visible(&scopes).count(),
        output::cell(&d["company"]["name"]),
        d["credential"]["sandbox"] == true
    );
    let stdin = std::io::stdin();
    ec_core::mcp::serve(stdin.lock(), std::io::stdout().lock(), std::io::stderr(), ctx, &scopes)
        .map_err(|e| ExecError::local(ErrorKind::Other, "IO", format!("the MCP stream failed: {e}")))
}

fn out(s: &str) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(s.as_bytes());
}

fn json_line(v: &Value) {
    out(&format!("{v}\n"));
}

/// Flags to tool arguments, typed by the schema.
fn flag_args(c: &Command, m: &ArgMatches) -> Map<String, Value> {
    let t = catalog::tool(c.tool).expect("tool");
    let mut args = Map::new();
    for (name, prop) in scalar_props(t, c.positional) {
        let v = match prop["type"].as_str() {
            Some("integer") => m.get_one::<i64>(name).map(|v| json!(v)),
            Some("number") => m.get_one::<f64>(name).map(|v| json!(v)),
            // Only when given: an absent flag must not put `false` in the body.
            Some("boolean") => m.get_flag(name).then_some(json!(true)),
            Some("array") => m.get_many::<String>(name).map(|v| json!(v.collect::<Vec<_>>())),
            _ => m.get_one::<String>(name).map(|v| json!(v)),
        };
        if let Some(v) = v {
            args.insert(name.to_string(), v);
        }
    }
    if let Some(p) = c.positional {
        if let Some(v) = text(m, p) {
            args.insert(p.to_string(), json!(v));
        }
    }
    args
}

fn json_output(o: ToolOutput) -> Result<Value, ExecError> {
    match o {
        ToolOutput::Json(v) => Ok(v),
        ToolOutput::Bytes(_) => {
            Err(ExecError::local(ErrorKind::Other, "BAD_RESPONSE", "the API sent a file where data was expected"))
        }
        ToolOutput::Preview(_) => {
            Err(ExecError::local(ErrorKind::Other, "BAD_RESPONSE", "a preview came back where data was expected"))
        }
    }
}

fn run_command(c: &'static Command, m: &ArgMatches) -> Result<(), ExecError> {
    let args = flag_args(c, m);
    if catalog::tool(c.tool).is_some_and(|t| t.get("confirmation").is_some()) {
        return confirm(c, args, m);
    }
    if is_plain_write(c.tool) {
        return write(c, args, m);
    }
    match (c.resource, c.verb) {
        ("invoices", "pdf") => pdf(c, args, m),
        _ => read(c, args, m),
    }
}

/// A list (one page, or every page) or a single record.
fn read(c: &Command, mut args: Map<String, Value>, m: &ArgMatches) -> Result<(), ExecError> {
    let json = flag(m, "json");
    let all = flag(m, "all");
    let ctx = session(m, true)?;
    let mut page = args.get("page").and_then(Value::as_u64).unwrap_or(1);
    // An updatedSince walk pages by cursor; the API ignores `page` there.
    let sync = args.contains_key("updatedSince");
    if sync && all {
        args.remove("page");
    }
    let mut cursor: Option<String> = None;
    let mut n = 0u32;
    loop {
        if all && !sync {
            args.insert("page".into(), json!(page));
        }
        let v = json_output(execute(c.tool, &Value::Object(args.clone()), &ctx)?)?;
        let data = &v["untrusted_data"];
        if let Some(next) = data["nextCursor"].as_str() {
            cursor = Some(next.to_string());
        }
        n += 1;
        if json {
            json_line(&v);
        } else if let Some(items) = data["items"].as_array() {
            out(&output::table(&output::with_pricing(items, c.columns), c.columns, n == 1));
        } else if c.resource == "auth" {
            out(&output::whoami(data));
        } else {
            out(&output::record(data));
        }
        // `page` is dropped with `v` at the end of each turn: a page is printed, then freed.
        if !data["hasMore"].as_bool().unwrap_or(false) {
            break;
        }
        if !all {
            if !json && !sync {
                eprintln!("ec: more rows: --page {} or --all", page + 1);
            }
            break;
        }
        if n >= MAX_PAGES {
            eprintln!("ec: stopped after {MAX_PAGES} pages");
            break;
        }
        if !sync {
            page += 1;
        } else if let Some(next) = &cursor {
            args.insert("cursor".into(), json!(next));
        } else {
            break; // hasMore with no cursor to follow
        }
    }
    // Printed even with --json: stdout stays one JSON line per page.
    if let Some(next) = cursor {
        eprintln!("ec: resume this sync with --cursor {next}");
    }
    Ok(())
}

fn write(c: &Command, flags: Map<String, Value>, m: &ArgMatches) -> Result<(), ExecError> {
    let json = flag(m, "json");
    let usage = |msg: String| ExecError::local(ErrorKind::Usage, "USAGE", msg);
    let mut body = match text(m, "file") {
        None => Map::new(),
        Some(f) => {
            let raw = if f == "-" {
                let mut s = String::new();
                std::io::stdin().read_to_string(&mut s).map(|_| s)
            } else {
                std::fs::read_to_string(&f)
            }
            .map_err(|e| usage(format!("could not read {f}: {e}")))?;
            match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Object(o)) => o,
                Ok(_) => return Err(usage(format!("{f} must hold a JSON object"))),
                Err(e) => return Err(usage(format!("{f} is not valid JSON: {e}"))),
            }
        }
    };
    body.extend(flags);
    let args = Value::Object(body);
    let key = match text(m, "idempotency-key") {
        Some(k) => {
            validate_idempotency_key(&k)?;
            k
        }
        None => new_idempotency_key(),
    };
    if flag(m, "dry-run") {
        let mut ctx = session(m, false)?;
        ctx.idempotency_key = Some(key);
        let d = prepare(c.tool, &args, &ctx)?.describe();
        out(&if json { format!("{d}\n") } else { format!("{d:#}\n") });
        return Ok(());
    }
    let mut ctx = session(m, true)?;
    ctx.idempotency_key = Some(key.clone());
    prepare(c.tool, &args, &ctx)?;
    // Before the request, so a timeout still leaves the key to re-run with.
    eprintln!("ec: idempotency key {key}");
    let mut v = json_output(execute(c.tool, &args, &ctx)?)?;
    // A fixed line: `smsError` is API text and stays inside `untrusted_data`.
    if c.tool == "dispatch_load" && v["untrusted_data"]["smsQueued"] == true && v["untrusted_data"]["smsSent"] == false
    {
        eprintln!(
            "ec: the dispatch was recorded but the SMS was not sent; re-running with the same key will not resend it, and a new key re-dispatches (SMS and email), so use one only after checking with the user"
        );
    }
    if json {
        v["idempotencyKey"] = json!(key);
        json_line(&v);
    } else {
        out(&output::record(&v["untrusted_data"]));
    }
    Ok(())
}

/// The human preview: the record, or the list as a table with `*` on the row the write acts on,
/// then the token and when it expires. All API text goes through `output`'s cleaning.
fn preview_text(c: &Command, p: &Value) -> String {
    let data = &p["untrusted_data"];
    let sel = p["selected"].as_object().and_then(|o| o.values().next()).and_then(Value::as_str);
    let mut s = match data["items"].as_array() {
        Some(items) => {
            let legend = if sel.is_some() { "* marks the row to act on\n" } else { "" };
            format!("{}{legend}", output::marked_table(&output::with_pricing(items, c.columns), c.columns, sel))
        }
        None => output::record(data),
    };
    s.push('\n');
    s.push_str(&output::record(&json!({"confirmToken": p["confirmToken"], "expiresAt": p["expiresAt"]})));
    s
}

/// The exit-8 error: a preview was shown and nothing was written.
fn not_confirmed(refused: Option<&str>, declined: bool) -> ExecError {
    let (code, why) = match refused {
        Some("changed") => (
            "CONFIRM_PREVIEW_CHANGED".to_string(),
            "the record changed since it was previewed; a new preview and token were printed, so show it to the user again"
                .to_string(),
        ),
        Some(r) => (
            format!("CONFIRM_TOKEN_{}", r.to_ascii_uppercase()),
            format!("the confirm token is {r} for these arguments; a new preview and token were printed"),
        ),
        None if declined => ("CONFIRMATION_REQUIRED".to_string(), "the answer was not y".to_string()),
        None => (
            "CONFIRMATION_REQUIRED".to_string(),
            "this was a preview; run again with --confirm-token <confirmToken> within 5 minutes, or pass --yes"
                .to_string(),
        ),
    };
    ExecError::local(ErrorKind::NotConfirmed, &code, format!("nothing was written: {why}"))
}

/// `<title>? [y/N]` on stderr, one line from stdin.
fn ask(title: &str) -> bool {
    eprint!("{}? [y/N] ", output::clean_lines(title));
    let mut s = String::new();
    std::io::stdin().read_line(&mut s).is_ok() && matches!(s.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// A destructive tool: preview first, write only with a token that `execute` checked. `--yes` and
/// the prompt make the same two calls, so no path skips the token.
fn confirm(c: &Command, args: Map<String, Value>, m: &ArgMatches) -> Result<(), ExecError> {
    let json = flag(m, "json");
    if flag(m, "dry-run") {
        let d = prepare(c.tool, &Value::Object(args), &session(m, false)?)?.describe();
        out(&if json { format!("{d}\n") } else { format!("{d:#}\n") });
        return Ok(());
    }
    let ctx = session(m, true)?;
    let given = args.contains_key("confirmToken");
    let p = match execute(c.tool, &Value::Object(args.clone()), &ctx)? {
        ToolOutput::Preview(p) => p,
        // The token was valid, so this is the write's answer.
        written => return print_written(c, json_output(written)?, json),
    };
    let yes = flag(m, "yes");
    // The question goes to stderr, so the preview must be visible there too: with stdout redirected
    // the answer would be blind, so there is no prompt unless both stdin and stderr are terminals.
    let prompt = !yes && !given && !json && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let token = p["confirmToken"].as_str().unwrap_or("");
    let mut shown = false;
    if prompt {
        eprint!("{}", preview_text(c, &p));
        shown = true;
    }
    if yes {
        // Before the write, so a run that times out can be sent again with the same key.
        eprint!("{}", preview_text(c, &p));
        eprintln!("ec: idempotency key {}", ec_core::confirm::idempotency_key(token));
    }
    if yes || (prompt && ask(catalog::tool(c.tool).and_then(|t| t["title"].as_str()).unwrap_or(c.tool))) {
        return confirm_with(c, &ctx, &args, token, json);
    }
    if !shown {
        if json {
            json_line(&p);
        } else {
            out(&preview_text(c, &p));
        }
    }
    Err(not_confirmed(p["refused"].as_str(), prompt))
}

/// Send the write with the token the preview minted.
fn confirm_with(c: &Command, ctx: &Ctx, args: &Map<String, Value>, token: &str, json: bool) -> Result<(), ExecError> {
    let mut args = args.clone();
    args.insert("confirmToken".into(), json!(token));
    match execute(c.tool, &Value::Object(args), ctx)? {
        // The record changed between the two reads (or the token was refused): the same as a
        // `--confirm-token` run, a fresh preview on stdout and exit 8, nothing written.
        ToolOutput::Preview(p) => {
            if json {
                json_line(&p);
            } else {
                out(&preview_text(c, &p));
            }
            Err(not_confirmed(p["refused"].as_str(), false))
        }
        written => print_written(c, json_output(written)?, json),
    }
}

fn print_written(c: &Command, v: Value, json: bool) -> Result<(), ExecError> {
    // A fixed line, never the API's value: it is text from the API. Only on the confirmed write, not the preview.
    if c.tool == "issue_invoice" && v["untrusted_data"]["emailNotSent"].is_string() {
        eprintln!(
            "ec: the invoice was issued but the payer email was not sent; send it from the portal or tell the payer"
        );
    }
    if json {
        json_line(&v);
    } else {
        out(&output::record(&v["untrusted_data"]));
    }
    Ok(())
}

fn pdf(c: &Command, args: Map<String, Value>, m: &ArgMatches) -> Result<(), ExecError> {
    let ctx = session(m, true)?;
    let args = Value::Object(args);
    // Validates the id (a uuid), so the default file name below is safe.
    prepare(c.tool, &args, &ctx)?;
    let path = text(m, "output").unwrap_or_else(|| format!("invoice-{}.pdf", args["id"].as_str().unwrap_or("")));
    let force = flag(m, "force");
    if !force && std::path::Path::new(&path).exists() {
        return Err(ExecError::local(
            ErrorKind::Usage,
            "EXISTS",
            format!("{path} already exists; pass --force to overwrite it"),
        ));
    }
    let ToolOutput::Bytes(bytes) = execute(c.tool, &args, &ctx)? else {
        return Err(ExecError::local(ErrorKind::Other, "BAD_RESPONSE", "the API sent data where a PDF was expected"));
    };
    let mut o = std::fs::OpenOptions::new();
    o.write(true);
    if force {
        o.create(true).truncate(true);
    } else {
        o.create_new(true);
    }
    let io = |e: std::io::Error| ExecError::local(ErrorKind::Usage, "WRITE", format!("could not write {path}: {e}"));
    o.open(&path).and_then(|mut f| f.write_all(&bytes)).map_err(io)?;
    if flag(m, "json") {
        json_line(&json!({"path": path, "bytes": bytes.len()}));
    } else {
        out(&format!("wrote {} ({} bytes)\n", output::clean(&path), bytes.len()));
    }
    Ok(())
}

// ── auth ───────────────────────────────────────────────────────────

fn read_key() -> Result<String, ExecError> {
    let none = || ExecError::local(ErrorKind::Auth, "NO_KEY", "no API key was given");
    let raw = if std::io::stdin().is_terminal() {
        rpassword::prompt_password("API key: ").map_err(|_| none())?
    } else {
        let mut s = String::new();
        std::io::stdin().read_line(&mut s).map_err(|_| none())?;
        s
    };
    let key = raw.trim().to_string();
    if key.is_empty() {
        return Err(none());
    }
    Ok(key)
}

fn login(m: &ArgMatches) -> Result<(), ExecError> {
    let sandbox = flag(m, "sandbox");
    let profile = profile_of(m);
    let key = read_key()?;
    // Wrong prefix: nothing is stored and no request is sent.
    credentials::check_key_prefix(&key, sandbox)?;
    let mut cfg = load_config();
    let (url, explicit) = api_url(m, &cfg, &profile)?;
    let me = json_output(execute("whoami", &json!({}), &Ctx::new(url, Some(key.clone())))?)?;
    let data = &me["untrusted_data"];
    let prefix =
        data["credential"]["keyPrefix"].as_str().map_or_else(|| key.chars().take(12).collect(), str::to_string);
    let warning = credentials::store_key(
        &profile,
        &key,
        &prefix,
        explicit.as_deref(),
        flag(m, "insecure-storage"),
        &Keychain,
        &mut cfg,
    )?;
    if let Some(w) = warning {
        eprintln!("ec: {w}");
    }
    if flag(m, "json") {
        let storage = if flag(m, "insecure-storage") { "file" } else { "keychain" };
        // The company name is API text, so it rides inside untrusted_data like every other read.
        json_line(&json!({"loggedIn": true, "profile": profile, "storage": storage,
                          "untrusted_data": {"company": data["company"]["name"]}}));
    } else {
        out(&format!(
            "logged in to {} as profile {}\n",
            output::cell(&data["company"]["name"]),
            output::clean(&profile)
        ));
    }
    Ok(())
}

fn logout(m: &ArgMatches) -> Result<(), ExecError> {
    let profile = profile_of(m);
    if let Some(w) = credentials::logout(&profile, &Keychain, &mut load_config())? {
        eprintln!("ec: {}", output::clean(&w));
    }
    if flag(m, "json") {
        json_line(&json!({"loggedOut": true, "profile": profile}));
    } else {
        out(&format!("logged out profile {}\n", output::clean(&profile)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(kind: ErrorKind) -> ExecError {
        ExecError::local(kind, "X", "m")
    }

    #[test]
    fn exit_codes() {
        for (kind, code) in [
            (ErrorKind::Usage, 2),
            (ErrorKind::Auth, 3),
            (ErrorKind::NotFound, 4),
            (ErrorKind::RateLimited, 5),
            (ErrorKind::Conflict, 6),
            (ErrorKind::Transport, 7),
            (ErrorKind::NotConfirmed, 8),
            (ErrorKind::Other, 1),
        ] {
            assert_eq!(exit_code(&e(kind)), code);
        }
    }

    #[test]
    fn after_help_lists_the_waiting_tools_and_is_absent_when_none_wait() {
        assert_eq!(after_help(&[]), None);
        // Names come from the embedded catalog; a name it lacks is left out.
        assert_eq!(
            after_help(&[("whoami", "t1"), ("get_order", "t2"), ("not_in_catalog", "t3")]).as_deref(),
            Some("Catalog tools with no command yet: whoami (t1), get_order (t2)")
        );
        assert_eq!(after_help(&[("not_in_catalog", "t3")]), None);
    }

    #[test]
    fn not_confirmed_names_the_code_and_says_nothing_was_written() {
        for (refused, declined, code) in [
            (None, false, "CONFIRMATION_REQUIRED"),
            (None, true, "CONFIRMATION_REQUIRED"),
            (Some("expired"), false, "CONFIRM_TOKEN_EXPIRED"),
            (Some("mismatch"), false, "CONFIRM_TOKEN_MISMATCH"),
            (Some("malformed"), false, "CONFIRM_TOKEN_MALFORMED"),
            (Some("changed"), false, "CONFIRM_PREVIEW_CHANGED"),
        ] {
            let e = not_confirmed(refused, declined);
            assert_eq!((e.code.as_str(), e.kind, exit_code(&e)), (code, ErrorKind::NotConfirmed, 8));
            assert!(e.message.starts_with("nothing was written"));
        }
    }

    #[test]
    fn kebab_flags() {
        assert_eq!(kebab("pageSize"), "page-size");
        assert_eq!(kebab("destinationZip"), "destination-zip");
        assert_eq!(kebab("poNumber"), "po-number");
    }

    #[test]
    fn resource_of_skips_global_values() {
        let a = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(resource_of(&a(&["ec", "--profile", "orders", "prices", "rack"])), Some("prices"));
        assert_eq!(resource_of(&a(&["ec", "--json", "orders", "list"])), Some("orders"));
        assert_eq!(resource_of(&a(&["ec", "help"])), None);
        assert_eq!(resource_of(&a(&["ec"])), None);
    }

    #[test]
    fn every_command_builds_and_has_unique_flags() {
        // clap debug-asserts on duplicate ids and bad definitions while building.
        build_cli(None).debug_assert();
    }
}
