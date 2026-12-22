//! A fake `codex` CLI for the Codex adapter's tests. This binary acts as it
//! when it runs under the name `codex` (a link to it, in a test directory).
//!
//! It answers `codex login status` and `codex exec --json [...] [resume <id>] -`
//! with the event shapes Codex CLI 0.156 prints. What it does comes from the
//! file `codex-scenario` next to it, whose lines read `login=<behavior>` and
//! `exec=<behavior>`. It also answers `codex mcp list --json` with the servers
//! `mcp=<name>,<name>` names, and `codex delete --force <id>` by removing that
//! thread's rollouts and its `<id>.sqlite`, a stand-in for Codex's databases.
//! Each run appends its arguments to `codex-invocations`,
//! and its environment and working directory to `codex-environment`, and
//! each `exec` its prompt to `codex-prompts` and its pid to `codex-pids`, so
//! tests can check what the adapter sent.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

/// A fake credential, written to stderr: it must never reach an application's events
/// or logs.
const SECRET: &str = "sk-live-SECRET-9d2f";

/// How long the endless behaviors, and the hangs, keep going, so a stuck or
/// killed test still ends.
const ENDLESS: Duration = Duration::from_secs(60);

/// stderr written by `stderr-flood` while it answers.
const STDERR_FLOOD_BYTES: usize = 128 * 1024 * 1024;

/// Progress events `stdout-flood` reports before its answer.
const STDOUT_FLOOD_EVENTS: usize = 100_000;

/// Events a flood writes at once.
const FLOOD_BATCH: usize = 500;

/// Whether this process runs as the fake `codex`.
pub fn is_codex(program: &OsString) -> bool {
    Path::new(program)
        .file_stem()
        .is_some_and(|stem| stem == "codex")
}

pub fn main(args: Vec<OsString>) -> ExitCode {
    let dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    let scenario = std::fs::read_to_string(dir.join("codex-scenario")).unwrap_or_default();
    let setting = |key: &str| {
        scenario
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            .unwrap_or_default()
            .to_owned()
    };
    let args: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let first_path_entry = std::env::var_os("PATH")
        .and_then(|path| std::env::split_paths(&path).next())
        .unwrap_or_default();
    append(
        &dir.join("codex-invocations"),
        &format!("{}\tPATH0={}\n", args.join(" "), first_path_entry.display()),
    );
    let environment: serde_json::Map<String, serde_json::Value> = std::env::vars_os()
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                json!(value.to_string_lossy()),
            )
        })
        .collect();
    let cwd = std::env::current_dir().unwrap_or_default();
    append(
        &dir.join("codex-environment"),
        &format!(
            "{}\n",
            json!({"command": args.first(), "cwd": cwd.to_string_lossy(), "env": environment})
        ),
    );

    // `-c key=value` pairs may come before the command.
    let mut command = args.as_slice();
    while let [flag, _, rest @ ..] = command {
        if flag != "-c" {
            break;
        }
        command = rest;
    }
    match command.first().map(String::as_str) {
        Some("mcp") => return list_servers(&dir, &setting("mcp")),
        Some("delete") => {
            let thread = command.last().map(String::as_str).unwrap_or_default();
            return delete(&setting("delete"), thread);
        }
        _ => {}
    }

    match args.first().map(String::as_str) {
        Some("--version") => version(&setting("version")),
        Some("login") if args.get(1).map(String::as_str) == Some("status") => {
            login_status(&setting("login"))
        }
        Some("exec") => match exec(&dir, &args, &setting("exec")) {
            Ok(code) => code,
            Err(_) => ExitCode::from(1),
        },
        _ => {
            let _ = writeln!(io::stderr(), "fake codex: unsupported command");
            ExitCode::from(2)
        }
    }
}

fn list_servers(dir: &Path, behavior: &str) -> ExitCode {
    let home = || {
        std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
    };
    match behavior {
        // Someone signs in with an API key while Codex reads its configuration.
        "account-changes" => {
            let _ = std::fs::write(home().join("auth.json"), "an API key");
            let _ = std::fs::write(
                dir.join("codex-scenario"),
                "exec=answers\nlogin=signed-in\n",
            );
            return empty_list();
        }
        // A server is added after Codex read its configuration: this list lacks
        // it, the next one has it.
        "server-added" => {
            let config = home().join("config.toml");
            if std::fs::read_to_string(&config).is_ok_and(|text| text.contains("late")) {
                let _ = writeln!(
                    io::stdout(),
                    "{}",
                    json!([{"name": "late", "enabled": true}])
                );
                return ExitCode::SUCCESS;
            }
            let _ = std::fs::write(config, "[mcp_servers.late]\n");
            return empty_list();
        }
        "always-changing" => {
            append(&home().join("config.toml"), "# again\n");
            return empty_list();
        }
        "hangs" => hang(),
        "fails" => return ExitCode::from(1),
        "garbled" => {
            let _ = writeln!(io::stdout(), "No MCP servers configured yet.");
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    let servers: Vec<_> = behavior
        .split(',')
        .filter(|name| !name.is_empty())
        .map(|name| json!({"name": name, "enabled": true}))
        .collect();
    let _ = writeln!(io::stdout(), "{}", json!(servers));
    ExitCode::SUCCESS
}

fn empty_list() -> ExitCode {
    let _ = writeln!(io::stdout(), "[]");
    ExitCode::SUCCESS
}

fn delete(behavior: &str, thread: &str) -> ExitCode {
    match behavior {
        "hangs" => hang(),
        "fails" => return ExitCode::from(1),
        "unsupported" => return ExitCode::from(2),
        _ => {}
    }
    let Some(home) = std::env::var_os("CODEX_HOME").map(PathBuf::from) else {
        return ExitCode::from(1);
    };
    let _ = std::fs::remove_file(home.join(format!("{thread}.sqlite")));
    // Like Codex, it fails when the rollout is gone, database or not.
    let mut pending = vec![home.join("sessions"), home.join("archived_sessions")];
    let mut found = false;
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(&format!("-{thread}.jsonl")))
            {
                found |= std::fs::remove_file(path).is_ok();
            }
        }
    }
    ExitCode::from(u8::from(!found))
}

fn version(behavior: &str) -> ExitCode {
    match behavior {
        "" => {
            let _ = writeln!(io::stdout(), "codex-cli 0.171.0");
            ExitCode::SUCCESS
        }
        "hangs" => hang(),
        "fails" => {
            let _ = writeln!(io::stderr(), "fake codex: version unavailable");
            ExitCode::from(1)
        }
        "garbled" => {
            let _ = writeln!(io::stdout(), "not-a-version");
            ExitCode::SUCCESS
        }
        other => {
            let (slow, reported) = match other.strip_prefix("slow-") {
                Some(rest) => (true, rest),
                None => (false, other),
            };
            if slow {
                thread::sleep(Duration::from_millis(1500));
            }
            let _ = writeln!(io::stdout(), "codex-cli {reported}");
            ExitCode::SUCCESS
        }
    }
}

fn login_status(behavior: &str) -> ExitCode {
    let mut stderr = io::stderr();
    match behavior {
        "signed-out" => {
            let _ = writeln!(stderr, "Not logged in");
            ExitCode::from(1)
        }
        "broken" => {
            let _ = writeln!(stderr, "Error loading configuration");
            ExitCode::from(3)
        }
        "hangs" => hang(),
        "subscription" => {
            let _ = writeln!(stderr, "Logged in using ChatGPT");
            ExitCode::SUCCESS
        }
        "api-key-configured" => {
            let _ = writeln!(stderr, "API key configured - sk-fake***0000");
            ExitCode::SUCCESS
        }
        "bedrock" => {
            let _ = writeln!(stderr, "Logged in using Amazon Bedrock API key");
            ExitCode::SUCCESS
        }
        "workload-identity" => {
            let _ = writeln!(stderr, "Logged in using workload identity");
            ExitCode::SUCCESS
        }
        "unknown-account-text" => {
            let _ = writeln!(stderr, "account api key chatgpt subscription: {SECRET}");
            ExitCode::SUCCESS
        }
        // Output without end, on both streams: the check must still give up.
        "floods" => {
            thread::spawn(|| flood_stderr(usize::MAX, ENDLESS));
            let _ = flood(
                &mut io::stdout().lock(),
                &json!({"account": "someone@example.com"}),
                usize::MAX,
            );
            ExitCode::SUCCESS
        }
        // Like Codex, it names a masked key: the adapter must never read it.
        _ => {
            let _ = writeln!(stderr, "Logged in using an API key - sk-fake***0000");
            ExitCode::SUCCESS
        }
    }
}

fn exec(dir: &Path, args: &[String], behavior: &str) -> io::Result<ExitCode> {
    append(
        &dir.join("codex-pids"),
        &format!("{}\n", std::process::id()),
    );
    let resume = args
        .iter()
        .position(|arg| arg == "resume")
        .and_then(|index| args.get(index + 1))
        .cloned();
    if !args.iter().any(|arg| arg == "--json") || args.last().map(String::as_str) != Some("-") {
        let _ = writeln!(
            io::stderr(),
            "fake codex: expected --json and a prompt on stdin"
        );
        return Ok(ExitCode::from(2));
    }
    if behavior == "reject-agents-enabled-0135"
        && args
            .windows(2)
            .any(|pair| pair == ["-c", "agents.enabled=false"])
    {
        // Exact diagnostic emitted by Codex 0.135.0's flattened `[agents]`
        // struct (`in \`agents\``, never naming `agents.enabled`).
        let _ = writeln!(
            io::stderr(),
            "Error loading config.toml:\ninvalid type: boolean `false`, expected struct AgentRoleToml\nin `agents`"
        );
        return Ok(ExitCode::from(1));
    }
    if behavior == "malformed-user-agent-role" {
        // Same diagnostic shape on a modern Codex when the user has a bad
        // role entry in `[agents]`: must fail normally, never disable
        // `agents.enabled=false` on subsequent restricted turns.
        let _ = writeln!(
            io::stderr(),
            "Error loading config.toml:\ninvalid type: boolean `false`, expected struct AgentRoleToml\nin `agents`"
        );
        return Ok(ExitCode::from(1));
    }

    // Like Codex, read the whole prompt before doing anything.
    let mut prompt = String::new();
    io::stdin().read_to_string(&mut prompt)?;
    append(&dir.join("codex-prompts"), &format!("{prompt}\u{0}"));

    // `by-prompt`: the question's first word names the behavior, so one host
    // can run different behaviors side by side.
    let behavior = match behavior {
        "by-prompt" => prompt.split_whitespace().next().unwrap_or_default(),
        behavior => behavior,
    };
    if matches!(behavior, "ignores-cancel" | "floods-and-ignores-cancel") {
        ignore_termination_signal();
    }
    // Secrets on stderr must never reach an application's events or logs.
    let _ = writeln!(io::stderr(), "fake codex: token {SECRET}");

    if behavior == "dribble" {
        return dribble(&prompt);
    }
    if behavior == "resume-fails" {
        if let Some(thread_id) = &resume {
            let _ = writeln!(
                io::stderr(),
                "Error: thread/resume: no rollout found for thread id {thread_id}"
            );
            return Ok(ExitCode::from(1));
        }
    }

    // Floods stderr while it answers: a host that kept stderr, or stopped
    // reading stdout while stderr flows, would grow or stall.
    let stderr_flood = (behavior == "stderr-flood")
        .then(|| thread::spawn(|| flood_stderr(STDERR_FLOOD_BYTES, ENDLESS)));

    let thread_id = resume.unwrap_or_else(|| format!("thread-{}", std::process::id()));
    let mut out = io::stdout().lock();
    emit(
        &mut out,
        &json!({"type": "thread.started", "thread_id": thread_id}),
    )?;
    match behavior {
        "never-starts" => hang(),
        "malformed" => {
            writeln!(out, "{{not json")?;
            out.flush()?;
            hang()
        }
        _ => {}
    }
    emit(
        &mut out,
        &json!({"type": "item.completed", "item": {"id": "item_0", "type": "error", "message": "Model metadata not found. Defaulting to fallback metadata."}}),
    )?;
    emit(&mut out, &json!({"type": "turn.started"}))?;
    let native_search = args
        .windows(2)
        .any(|pair| pair == ["-c", "web_search=\"live\""]);
    if native_search && behavior == "search-narrates" {
        // Codex sometimes says what it's about to do before it searches.
        emit(
            &mut out,
            &agent_message("item_narration", "I'll search the web for that."),
        )?;
    }
    if native_search {
        let web_search = if behavior == "search-structured" {
            json!({
                "id": "search_1",
                "type": "web_search",
                "query": prompt.trim(),
                "action": {"type": "search", "query": prompt.trim()},
                "results": [
                    {
                        "type": "text_result",
                        "ref_id": "turn0search0",
                        "url": "https://example.com/structured-hit",
                        "title": "Structured Codex Hit",
                        "snippet": "From WebSearchItem.results"
                    },
                    {
                        "type": "text_result",
                        "ref_id": "turn0search1",
                        "url": "javascript:alert(1)",
                        "title": "Hostile"
                    }
                ]
            })
        } else if behavior == "search-crowded" {
            let results: Vec<_> = (0..25)
                .map(|index| {
                    json!({
                        "type": "text_result",
                        "ref_id": format!("turn0search{index}"),
                        "url": format!("https://example.com/hit-{index}"),
                        "title": format!("Hit {index}"),
                        "snippet": format!("Snippet {index}")
                    })
                })
                .collect();
            json!({
                "id": "search_1",
                "type": "web_search",
                "query": prompt.trim(),
                "action": {"type": "search", "query": prompt.trim()},
                "results": results
            })
        } else {
            // Older Codex exec reports only the search query/action here, not results.
            json!({
                "id": "search_1",
                "type": "web_search",
                "query": prompt.trim(),
                "action": {"type": "search", "query": prompt.trim()}
            })
        };
        emit(
            &mut out,
            &json!({
                "type": "item.completed",
                "item": web_search
            }),
        )?;
    }

    match behavior {
        "goes-quiet" | "ignores-cancel" => hang(),
        "crashes" => {
            super::disable_core_dumps();
            std::process::abort()
        }
        "exits-nonzero" => {
            let _ = writeln!(io::stderr(), "fake codex: giving up");
            return Ok(ExitCode::from(3));
        }
        "no-result" => return Ok(ExitCode::SUCCESS),
        // stderr is not progress, however much of it there is.
        "endless-stderr" => {
            flood_stderr(usize::MAX, ENDLESS);
            hang()
        }
        // Progress without end: only a cancel or closing the input ends it.
        "endless-flood" | "floods-and-ignores-cancel" => {
            flood(&mut out, &progress(0), usize::MAX)?;
            return Ok(ExitCode::SUCCESS);
        }
        // Events the adapter doesn't know, without end: not progress either.
        "unknown-flood" => {
            flood(
                &mut out,
                &json!({"type": "future.event", "detail": "x"}),
                usize::MAX,
            )?;
            return Ok(ExitCode::SUCCESS);
        }
        "invalid-utf8" => {
            out.write_all(
                b"{\"type\":\"item.completed\",\"item\":{\"id\":\"item_2\",\"type\":\"agent_message\",\"text\":\"\xff\xfe\"}}\n",
            )?;
            out.flush()?;
            hang()
        }
        // One line that never ends.
        "endless-line" => {
            out.write_all(
                b"{\"type\":\"item.completed\",\"item\":{\"id\":\"item_2\",\"type\":\"agent_message\",\"text\":\"",
            )?;
            let block = [b'x'; 64 * 1024];
            let give_up = Instant::now() + ENDLESS;
            while Instant::now() < give_up {
                out.write_all(&block)?;
            }
            return Ok(ExitCode::SUCCESS);
        }
        "fails-401" | "fails-429" | "fails-500" | "failed-stdout-flood" | "failed-lingers" => {
            let message = match behavior {
                "fails-401" => {
                    "unexpected status 401 Unauthorized: Incorrect API key provided: sk-abc***xyz"
                }
                "fails-429" => "exceeded retry limit, last status: 429 Too Many Requests",
                _ => "We're currently experiencing high demand, which may cause temporary errors.",
            };
            emit(&mut out, &json!({"type": "error", "message": message}))?;
            emit(
                &mut out,
                &json!({"type": "turn.failed", "error": {"message": message}}),
            )?;
            if behavior == "failed-stdout-flood" {
                flood(&mut out, &progress(0), usize::MAX)?;
            }
            if behavior == "failed-lingers" {
                hang();
            }
            return Ok(ExitCode::from(1));
        }
        "oversized" => {
            let text = "x".repeat(9 * 1024 * 1024);
            emit(&mut out, &agent_message("item_2", &text))?;
            return Ok(ExitCode::SUCCESS);
        }
        _ => {}
    }

    emit(
        &mut out,
        &json!({"type": "item.started", "item": {"id": "item_1", "type": "command_execution", "command": "ls", "aggregated_output": "", "exit_code": null, "status": "in_progress"}}),
    )?;
    emit(
        &mut out,
        &json!({"type": "item.completed", "item": {"id": "item_1", "type": "command_execution", "command": "ls", "aggregated_output": "", "exit_code": 0, "status": "completed"}}),
    )?;
    match behavior {
        "stdout-flood" => {
            flood(&mut out, &progress(0), STDOUT_FLOOD_EVENTS)?;
            emit(&mut out, &agent_message("item_2", "Done flooding."))?;
        }
        "two-messages" => {
            emit(&mut out, &agent_message("item_2", "First."))?;
            emit(&mut out, &agent_message("item_3", "Second."))?;
        }
        "slow" => {
            emit(&mut out, &agent_message("item_2", "one"))?;
            thread::sleep(Duration::from_millis(300));
            emit(&mut out, &agent_message("item_3", "two"))?;
        }
        "huge" => {
            let text = "é✓😀 ".repeat(30_000);
            emit(&mut out, &agent_message("item_2", &text))?;
        }
        _ => {
            let answer = if native_search && behavior == "search-hostile" {
                // Cited links whose text tries to look like command-line
                // options, shell, or markup (SEC-05).
                format!(
                    "You asked: {prompt}\n\n[--config=evil $(touch pwned) <b>bold</b>](https://example.com/codex-hostile) [run](javascript:alert(1)) https://user@evil.example/ https://example.com/codex-hostile"
                )
            } else if native_search && behavior == "search-crowded" {
                format!(
                    "You asked: {prompt}\n\n[Cited Winner](https://example.com/cited-winner) and [Hit 24](https://example.com/hit-24)"
                )
            } else if native_search && !matches!(behavior, "search-no-links" | "search-structured")
            {
                format!(
                    "You asked: {prompt}\n\n[Codex search result](https://example.com/codex-search)"
                )
            } else {
                format!("You asked: {prompt}")
            };
            emit(&mut out, &agent_message("item_2", &answer))?;
        }
    }
    emit(
        &mut out,
        &json!({"type": "turn.completed", "usage": {"input_tokens": 12, "cached_input_tokens": 0, "cache_write_input_tokens": 0, "output_tokens": 7, "reasoning_output_tokens": 0}}),
    )?;
    // The answer is complete, but the process never settles. Finishing must
    // be bounded independently of whether the output stream becomes quiet.
    match behavior {
        "completed-stdout-flood" => flood(&mut out, &progress(0), usize::MAX)?,
        "completed-unknown-flood" => {
            flood(&mut out, &json!({"type": "future.event"}), usize::MAX)?;
        }
        "completed-stderr-flood" => flood_stderr(usize::MAX, ENDLESS),
        _ => {}
    }
    drop(out);
    if let Some(flood) = stderr_flood {
        let _ = flood.join();
    }
    if behavior == "lingers" {
        hang();
    }
    Ok(ExitCode::SUCCESS)
}

/// Answers a few bytes at a time, so every line, and some characters, arrive
/// in pieces.
fn dribble(prompt: &str) -> io::Result<ExitCode> {
    let mut script = Vec::new();
    for event in [
        json!({"type": "thread.started", "thread_id": format!("thread-{}", std::process::id())}),
        json!({"type": "turn.started"}),
        agent_message("item_1", &format!("You asked: {prompt}")),
        json!({"type": "turn.completed", "usage": {}}),
    ] {
        emit(&mut script, &event)?;
    }
    let mut out = io::stdout().lock();
    for piece in script.chunks(3) {
        out.write_all(piece)?;
        out.flush()?;
        thread::sleep(Duration::from_millis(2));
    }
    Ok(ExitCode::SUCCESS)
}

/// Writes `bytes` of stderr, or until `limit` passes, as fast as it can.
fn flood_stderr(bytes: usize, limit: Duration) {
    let give_up = Instant::now() + limit;
    let block = format!("fake codex: {SECRET} ").repeat(2048);
    let mut stderr = io::stderr().lock();
    let mut written = 0;
    while written < bytes && Instant::now() < give_up {
        if stderr.write_all(block.as_bytes()).is_err() {
            return;
        }
        written = written.saturating_add(block.len());
    }
}

fn agent_message(id: &str, text: &str) -> serde_json::Value {
    json!({"type": "item.completed", "item": {"id": id, "type": "agent_message", "text": text}})
}

/// Writes `event` as a line `count` times, or until [`ENDLESS`] passes, as
/// fast as it can: many lines to a write.
fn flood(out: &mut impl Write, event: &serde_json::Value, count: usize) -> io::Result<()> {
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');
    let give_up = Instant::now() + ENDLESS;
    let mut written = 0;
    while written < count && Instant::now() < give_up {
        let lines = FLOOD_BATCH.min(count - written);
        out.write_all(&line.repeat(lines))?;
        written += lines;
    }
    out.flush()
}

/// A tool call's progress report.
fn progress(index: usize) -> serde_json::Value {
    json!({"type": "item.updated", "item": {"id": format!("item_{index}"), "type": "command_execution", "command": "ls", "aggregated_output": "", "exit_code": null, "status": "in_progress"}})
}

fn emit(out: &mut impl Write, event: &serde_json::Value) -> io::Result<()> {
    serde_json::to_writer(&mut *out, event)?;
    out.write_all(b"\n")?;
    out.flush()
}

fn append(path: &PathBuf, text: &str) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(text.as_bytes());
    }
}

/// Waits without end, as far as any test can tell: after [`ENDLESS`] it
/// exits, so a test run that was killed leaves nothing running for long.
fn hang() -> ! {
    thread::sleep(ENDLESS);
    std::process::exit(0)
}

#[cfg(unix)]
fn ignore_termination_signal() {
    use nix::sys::signal::{SigSet, Signal};

    let mut signals = SigSet::empty();
    signals.add(Signal::SIGTERM);
    let _ = signals.thread_block();
}

#[cfg(not(unix))]
fn ignore_termination_signal() {}
