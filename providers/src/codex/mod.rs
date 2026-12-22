//! The Codex CLI adapter: discovery and sign-in status (PRO-02), requests and
//! streaming (PRO-03), and cancellation, timeouts, and failures (PRO-04).
//!
//! A request runs `codex exec --json` in a read-only sandbox, from an empty
//! working directory, with the question on stdin. Its JSON lines become
//! runtime updates (see [`output`]). The adapter knows no conversations: a
//! persistent turn reports the Codex thread it runs in as an opaque handle,
//! and continues one it is given with `codex exec resume`.
//!
//! Before a request that asks for it, `codex login status` checks the sign-in, because a
//! signed-out `codex exec` retries the network instead of failing. Only its
//! exit status decides authentication. A bounded output prefix is examined
//! for billing-mode classification and is never logged or forwarded.
//!
//! A turn that must not use tools first asks `codex mcp list` which tool
//! servers this Codex would start, whichever configuration they come from, and
//! switches each off by name. If that can't be done, the turn doesn't run.
//!
//! Codex runs in a workspace nobody but its user can change ([`workspace`]),
//! with a minimal environment (SEC-02): the variables every provider gets
//! ([`environment::INHERITED`]), Codex's own settings, and a `PATH` that
//! starts with Codex's directory.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::{Cleanup, Exchange, Provider, Scripted, Timeouts, Update};
use seatline_core::discovery::{CachedSearchPath, FileStamp, SearchPath};
use seatline_core::exchange::SessionLoss;
use seatline_core::process::{Event, Exit, Process, ProcessSpec};
use seatline_core::prompt;
use seatline_core::protocol::Failure as ErrorBody;
use seatline_core::protocol::{
    Authentication, Availability, Capabilities, Capability, ErrorCode, ProviderState,
};
use seatline_core::search::{
    NATIVE_SEARCH_NO_SOURCES, SearchResult, SourceCollector, codex_message_sources,
};
use seatline_core::stream::{BUSY_LIMIT, LineStream, Output};
use seatline_core::telemetry::Span;
use seatline_core::turn::{
    ReasoningEffort, ServiceTier, SessionPolicy, ToolPolicy, Turn as TurnRequest,
};
use seatline_platform::discovery;
use seatline_platform::environment;
use seatline_platform::forget;
use seatline_platform::layout::Layout;
use seatline_platform::workspace;

pub mod output;

use output::Line;

pub const ID: &str = "codex";

/// The executable the adapter looks for.
const EXECUTABLE: &str = "codex";

/// Codex's own settings, passed on when set: where it keeps its settings,
/// sign-in, and state, and an extra CA certificate for its connections.
pub const CODEX_VARIABLES: &[&str] = &["CODEX_HOME", "CODEX_SQLITE_HOME", "CODEX_CA_CERTIFICATE"];

/// Longest line of Codex output. One line holds a whole answer, which can be
/// long; a line past this ends the request instead of growing memory.
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// The adapter's time limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The host's limits for each request.
    pub timeouts: Timeouts,
    /// How long `codex login status` may take before the sign-in counts as
    /// unknown.
    pub probe: Duration,
    /// How long Codex gets to save its session and exit after the turn ended.
    /// Successful ephemeral turns are reaped immediately after completion.
    pub finish: Duration,
}

/// Codex answers without token deltas, so a long silence can be a model
/// thinking; five minutes without any progress means it is stuck.
pub const LIMITS: Limits = Limits {
    timeouts: Timeouts {
        start: Duration::from_secs(60),
        idle: Duration::from_secs(300),
        max_turn: Duration::MAX,
        stop_grace: Duration::from_secs(2),
    },
    probe: Duration::from_secs(10),
    finish: Duration::from_secs(5),
};

/// What this adapter supports. Answers arrive a message at a time, not token
/// by token. Browser context is framed as untrusted reference data in the
/// prompt; attachments are not passed to Codex yet. A chosen model goes to
/// `codex exec --model`. Codex has no stable way to list its models, so the
/// adapter suggests none: any valid model ID is passed on, and Codex reports
/// one it doesn't know as a failed turn.
pub const CAPABILITIES: Capabilities = Capabilities {
    streaming: Capability::Supported,
    continuation: Capability::Supported,
    web_search: Capability::Supported,
    model_selection: Capability::Supported,
    reasoning_effort: Capability::Supported,
    service_tier: Capability::Supported,
    cancellation: Capability::Supported,
    tool_isolation: Capability::Supported,
};

const NOT_INSTALLED: ErrorBody = ErrorBody {
    code: ErrorCode::ProviderNotFound,
    reason: "EXECUTABLE_NOT_FOUND",
    retryable: false,
};

const NOT_SIGNED_IN: ErrorBody = ErrorBody {
    code: ErrorCode::ProviderNotAuthenticated,
    reason: "LOGIN_REQUIRED",
    retryable: false,
};

/// A tool-free turn was asked for, but the tool servers Codex would start
/// can't be listed, or one of them can't be switched off.
const TOOL_ISOLATION_UNAVAILABLE: ErrorBody = ErrorBody {
    code: ErrorCode::InvalidRequest,
    reason: "TOOL_ISOLATION_UNAVAILABLE",
    retryable: false,
};

const SEARCH_TOOLS_ENABLED: ErrorBody = ErrorBody {
    code: ErrorCode::SearchFailed,
    reason: "NATIVE_SEARCH_CONFIGURATION_UNSAFE",
    retryable: false,
};

const START_FAILED: ErrorBody = ErrorBody {
    code: ErrorCode::ProviderFailed,
    reason: "PROVIDER_UNAVAILABLE",
    retryable: false,
};

const NO_WORKSPACE: ErrorBody = ErrorBody {
    code: ErrorCode::ProviderFailed,
    reason: "WORKSPACE_UNAVAILABLE",
    retryable: false,
};

const PROCESS_EXITED: ErrorBody = ErrorBody {
    code: ErrorCode::ProviderFailed,
    reason: "PROCESS_EXITED",
    retryable: true,
};

const MALFORMED_OUTPUT: ErrorBody = ErrorBody {
    code: ErrorCode::ProviderFailed,
    reason: "MALFORMED_PROVIDER_OUTPUT",
    retryable: false,
};

/// How Codex processes start: where they run, and what environment they get.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Launch {
    work_dir: PathBuf,
    /// Variables copied from the host's environment.
    inherited: Vec<(OsString, OsString)>,
    /// The host's `PATH`.
    path: Option<OsString>,
}

impl Launch {
    fn new(work_dir: PathBuf, host: Vec<(OsString, OsString)>) -> Self {
        let path = environment::lookup(&host, "PATH").map(OsStr::to_os_string);
        Self {
            work_dir,
            inherited: environment::inherit(host, CODEX_VARIABLES),
            path,
        }
    }

    /// The workspace, created if needed and checked before every launch:
    /// the path Codex runs in and is pointed at.
    fn workspace(&self) -> std::io::Result<PathBuf> {
        workspace::prepare(&self.work_dir)
    }

    /// `codex` with `args`, in `workspace`, with only its environment.
    fn command<I>(&self, workspace: &Path, executable: &Path, args: I) -> ProcessSpec
    where
        I: IntoIterator,
        I::Item: Into<OsString>,
    {
        ProcessSpec::new(executable)
            .args(args)
            .envs(self.inherited.iter().cloned())
            .env(
                "PATH",
                environment::search_path_for(executable, self.path.as_deref()),
            )
            .current_dir(workspace)
    }
}

/// Version-gated Codex CLI isolation capabilities (`agents.enabled=false` from
/// `0.145+`, `--ignore-rules` from `0.122+`).
///
/// Codex `0.171+` deprecated `[features].multi_agent` and requires
/// `agents.enabled=false` so a model whose metadata selects a subagent version
/// cannot re-enable subagent tools. Older builds (`<= 0.144`) lacked that key
/// and failed TOML deserialization with the same `expected struct AgentRoleToml
/// in agents` diagnostic as a malformed user role on a newer Codex. Codex
/// `0.122+` also supports `codex exec --ignore-rules` to skip user/project
/// execpolicy `.rules` files. Gating both on `codex --version` avoids stderr
/// parsing; caching is keyed by executable path and launch-time [`FileStamp`]
/// so an in-place upgrade never inherits an older binary's answer.
struct VersionSupport {
    cached: RefCell<Option<(PathBuf, FileStamp, output::VersionCapabilities)>>,
}

impl VersionSupport {
    fn new() -> Self {
        Self {
            cached: RefCell::new(None),
        }
    }

    fn cached(
        &self,
        executable: &Path,
        stamp: Option<&FileStamp>,
    ) -> Option<output::VersionCapabilities> {
        let stamp = stamp?;
        self.cached
            .borrow()
            .as_ref()
            .and_then(|(path, cached_stamp, caps)| {
                (path == executable && cached_stamp == stamp).then_some(*caps)
            })
    }

    fn remember(
        &self,
        executable: &Path,
        launch_stamp: FileStamp,
        caps: output::VersionCapabilities,
    ) {
        // Re-verify the executable did not change while `--version` ran.
        if FileStamp::read(executable).ok().flatten().as_ref() == Some(&launch_stamp) {
            *self.cached.borrow_mut() = Some((executable.to_path_buf(), launch_stamp, caps));
        }
    }

    fn forget(&self) {
        self.cached.borrow_mut().take();
    }
}

/// The Codex CLI adapter.
pub struct Codex {
    search: CachedSearchPath,
    launch: Rc<Launch>,
    limits: Limits,
    version_support: Rc<VersionSupport>,
    skip_usage_upload: bool,
}

impl Codex {
    /// The adapter of an installed host: the platform lookup rules, and an
    /// empty workspace in the user's own cache directory.
    pub fn installed(layout: &Layout) -> Self {
        let host: Vec<_> = std::env::vars_os().collect();
        Self::new(
            discovery::installed(layout),
            layout.workspace(&host, "codex"),
        )
    }

    /// Looks for `codex` in `search`, and runs it in `work_dir`, which it
    /// creates when needed and refuses if other users could change it, with
    /// variables from the host's environment.
    pub fn new(search: SearchPath, work_dir: PathBuf) -> Self {
        Self {
            search: CachedSearchPath::new(search),
            launch: Rc::new(Launch::new(work_dir, std::env::vars_os().collect())),
            limits: LIMITS,
            version_support: Rc::new(VersionSupport::new()),
            skip_usage_upload: false,
        }
    }

    /// Takes the variables Codex gets from `host` instead of the host's own
    /// environment.
    #[must_use]
    pub fn with_environment<I>(mut self, host: I) -> Self
    where
        I: IntoIterator<Item = (OsString, OsString)>,
    {
        self.launch = Rc::new(Launch::new(
            self.launch.work_dir.clone(),
            host.into_iter().collect(),
        ));
        self
    }

    /// Starts Codex with its own usage analytics off (`analytics.enabled=false`),
    /// which it otherwise uploads after the answer and before it exits, holding
    /// up the end of the turn. Off unless asked for, which the broker does
    /// unless its owner says otherwise.
    #[must_use]
    pub fn without_usage_upload(mut self, enabled: bool) -> Self {
        self.skip_usage_upload = enabled;
        self
    }

    /// Replaces the default time limits.
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    fn executable(&self) -> Option<PathBuf> {
        self.search.find(EXECUTABLE)
    }
}

impl Provider for Codex {
    fn readiness_key(&self) -> Option<crate::readiness::Key> {
        self.launch.workspace().ok()?;
        let mut files = Vec::new();
        if let Some(home) = codex_home(&self.launch) {
            files = config_files(&home)?;
            files.extend([home.join("auth.json"), home]);
        }
        files.sort();
        files.dedup();
        crate::readiness::Key::watch(&self.executable()?, files, self.capabilities())
    }
    fn id(&self) -> &str {
        ID
    }

    fn supports_persistent_session(&self) -> bool {
        true
    }

    fn supports_preparation(&self) -> bool {
        true
    }

    fn invalidate_readiness(&self) {
        self.search.invalidate();
        self.version_support.forget();
    }

    /// Keeps the version, which holds for as long as the executable's
    /// [`FileStamp`] does: asking again would start Codex once more before the
    /// next restricted turn.
    fn refresh_readiness(&self) {
        self.search.invalidate();
    }

    fn capabilities(&self) -> Capabilities {
        CAPABILITIES
    }

    fn timeouts(&self) -> Timeouts {
        self.limits.timeouts
    }

    fn status(&self) -> Box<dyn Exchange> {
        let capabilities = self.capabilities();
        let Some(executable) = self.executable() else {
            return Box::new(Scripted::new([
                status_update(
                    Availability::NotFound,
                    Authentication::Unknown,
                    capabilities,
                    None,
                ),
                Update::Completed,
            ]));
        };
        Box::new(match probe(&self.launch, &executable) {
            Ok(process) => StatusCheck::Probing {
                process,
                give_up: after(self.limits.probe),
                capabilities,
                output: Vec::new(),
            },
            Err(_) => StatusCheck::Done(VecDeque::from([
                status_update(
                    Availability::Unavailable,
                    Authentication::Unknown,
                    capabilities,
                    None,
                ),
                Update::Completed,
            ])),
        })
    }

    fn cleanup_sessions(&self, sessions: &[String]) -> Cleanup {
        let home = codex_home(&self.launch);
        let launch = Launch::clone(&self.launch);
        let executable = self.executable();
        let limit = self.limits.probe;
        let sessions = sessions.to_vec();
        Cleanup::new(
            move || {
                let Some(home) = home else {
                    return Ok(());
                };
                // Only a directory that is certainly not there holds nothing:
                // one that can't be looked at may still hold everything.
                if !home.try_exists()? {
                    return Ok(());
                }
                // One that fails doesn't keep the others; the failure is
                // still reported, so the application's retry covers it.
                let mut result = Ok(());
                for session in &sessions {
                    let forgotten =
                        forget_thread(&launch, executable.as_deref(), limit, &home, session);
                    result = result.and(forgotten);
                }
                result
            },
            || {},
        )
    }

    fn send_approved(
        &self,
        request: TurnRequest,
        evidence: crate::readiness::Evidence,
    ) -> Box<dyn Exchange> {
        self.send_checked(request, Some(evidence))
    }

    fn send(&self, request: TurnRequest) -> Box<dyn Exchange> {
        self.send_checked(request, None)
    }
}

impl Codex {
    fn send_checked(
        &self,
        request: TurnRequest,
        evidence: Option<crate::readiness::Evidence>,
    ) -> Box<dyn Exchange> {
        let Some(executable) = self.executable() else {
            return Box::new(Scripted::failed(NOT_INSTALLED));
        };
        if request.validate().is_err() {
            return Box::new(Scripted::failed(crate::INVALID_TURN));
        }

        let restrict_tools = request.tools != ToolPolicy::ProviderDefault;

        let mut turn = Turn {
            stage: Stage::Done,
            executable,
            launch: Rc::clone(&self.launch),
            prompt: prompt::render(request.system.as_deref(), &request.messages, request.tools),
            resume: request.continuation,
            session_policy: request.session,
            finish_grace: self.limits.finish,
            probe_limit: self.limits.probe,
            // Page text and search results are attacker-controlled: a turn
            // that isn't left to the user's own configuration runs answer-only.
            restrict_tools,
            version_support: Rc::clone(&self.version_support),
            disable_agents: restrict_tools,
            ignore_rules: false,
            servers: Vec::new(),
            listed_from: None,
            server_rechecks: 0,
            evidence,
            skip_usage_upload: self.skip_usage_upload,
            version_rechecks: 0,
            context_turn: request.tools == ToolPolicy::None,
            native_search: request.tools == ToolPolicy::NativeWebSearch,
            model: request.model,
            reasoning_effort: request.reasoning_effort,
            service_tier: request.service_tier,
            queue: VecDeque::new(),
            sources: SourceCollector::new(ID),
            search_hits: Vec::new(),
            cancelled: false,
            thread_id: None,
            started: false,
            messages: 0,
            held: None,
            outcome: None,
            finish_by: None,
            result_at: None,
            probe_span: None,
        };
        let probe_began = request.check_sign_in.then(Instant::now);
        let probe = request
            .check_sign_in
            .then(|| probe(&turn.launch, &turn.executable));
        match probe {
            Some(Ok(process)) => {
                turn.probe_span = probe_began.map(Span::begin);
                turn.stage = Stage::Probing {
                    process,
                    give_up: after(self.limits.probe),
                };
            }
            // The sign-in can't be checked; the request itself will tell.
            Some(Err(_)) | None => turn.prepare_and_start(),
        }
        Box::new(turn)
    }
}

/// The configuration files in Codex's directory, there or not. `None` if they
/// can't be listed.
fn config_files(home: &Path) -> Option<Vec<PathBuf>> {
    let mut files = vec![home.join("config.toml")];
    if home.exists() {
        for (count, entry) in std::fs::read_dir(home).ok()?.enumerate() {
            if count >= 256 {
                return None;
            }
            let entry = entry.ok()?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with(".config.toml"))
            {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    Some(files)
}

/// Codex's own directory: `CODEX_HOME`, or `.codex` in the user's home.
fn codex_home(launch: &Launch) -> Option<PathBuf> {
    environment::lookup(&launch.inherited, "CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| environment::home_dir(&launch.inherited).map(|home| home.join(".codex")))
}

fn status_update(
    availability: Availability,
    authentication: Authentication,
    capabilities: Capabilities,
    sign_in: Option<seatline_core::turn::SignInClassification>,
) -> Update {
    Update::Status {
        provider_id: ID.to_owned(),
        status: ProviderState {
            availability,
            authentication,
            capabilities,
            models: Cow::Borrowed(&[]),
            sign_in,
            readiness: None,
        },
    }
}

/// `codex login status`: exit status 0 means signed in, 1 signed out.
fn probe(launch: &Launch, executable: &Path) -> std::io::Result<Process> {
    let workspace = launch.workspace()?;
    let mut process = Process::spawn(&launch.command(&workspace, executable, ["login", "status"]))?;
    process.close_stdin();
    Ok(process)
}

fn signed_in(exit: &Exit) -> Authentication {
    match exit.status.and_then(|status| status.code()) {
        Some(0) => Authentication::Authenticated,
        Some(1) => Authentication::Unauthenticated,
        _ => Authentication::Unknown,
    }
}

fn after(duration: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(duration).unwrap_or(now)
}

/// Removes what Codex keeps of `thread`, if Codex ran it for this application.
///
/// The conversation is in two places: `rollout-…-<thread>.jsonl` files, and
/// Codex's own databases, which hold the whole prompt and answer. Only Codex
/// can remove the second, with `codex delete`, so that runs first and a failure
/// leaves the rollouts as they are, for a retry to find. A Codex that isn't
/// installed any more, or is too old to have the command, leaves only the
/// rollouts to remove.
fn forget_thread(
    launch: &Launch,
    executable: Option<&Path>,
    limit: Duration,
    home: &Path,
    thread: &str,
) -> io::Result<()> {
    // The ID becomes an argument.
    if !output::is_thread_id(thread) {
        return Ok(());
    }
    let (ours, foreign) = rollouts(home, &launch.work_dir, thread)?;
    // Without a rollout nothing shows the conversation was this application's,
    // and a deletion can't be undone.
    if ours.is_empty() {
        return Ok(());
    }
    // `codex delete` goes by ID alone, so it is not used on an ID that something
    // other than this application also ran.
    if let (Some(executable), true) = (executable, foreign == 0) {
        match delete_thread(launch, executable, limit, thread)? {
            Deletion::Done | Deletion::Unsupported => {}
            Deletion::Failed => {
                return Err(io::Error::other("Codex did not delete the conversation"));
            }
        }
    }
    for path in ours {
        forget::remove(&path)?;
    }
    Ok(())
}

enum Deletion {
    Done,
    /// This Codex has no `delete` command.
    Unsupported,
    Failed,
}

/// `codex delete --force <thread>`: exit status 0 means deleted, 2 that the
/// command line wasn't understood.
fn delete_thread(
    launch: &Launch,
    executable: &Path,
    limit: Duration,
    thread: &str,
) -> io::Result<Deletion> {
    let workspace = launch.workspace()?;
    let args = [
        "-c",
        "features.daemon_auto_start=false",
        "delete",
        "--force",
        thread,
    ];
    let mut process = Process::spawn(&launch.command(&workspace, executable, args))?;
    process.close_stdin();
    let give_up = after(limit);
    loop {
        match process.next_event(give_up) {
            Some(Event::Exited(exit)) => {
                return Ok(match exit.status.and_then(|status| status.code()) {
                    Some(0) => Deletion::Done,
                    Some(2) => Deletion::Unsupported,
                    _ => Deletion::Failed,
                });
            }
            // Never read: it can name the user's files.
            Some(Event::Stdout(_) | Event::Stderr(_)) if Instant::now() < give_up => {}
            _ => {
                process.kill();
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
    }
}

/// Codex's saved sessions of `thread`:
/// `sessions/YYYY/MM/DD/rollout-…-<thread>.jsonl` and
/// `archived_sessions/rollout-…-<thread>.jsonl`. Returns those whose
/// `session_meta` names the thread and records the application's workspace as
/// where it ran, and how many others there are. One whose owner can't be told is
/// an error: it may be the application's.
fn rollouts(home: &Path, workspace: &Path, thread: &str) -> io::Result<(Vec<PathBuf>, usize)> {
    let suffix = format!("-{thread}.jsonl");
    let (mut ours, mut foreign) = (Vec::new(), 0);
    // Each directory with how many levels of directories may lie below it.
    let mut pending = vec![
        (home.join("sessions"), 3),
        (home.join("archived_sessions"), 0),
    ];
    while let Some((dir, depth)) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                if depth > 0 {
                    pending.push((path, depth - 1));
                }
            } else if kind.is_file()
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(&suffix))
            {
                if rollout_written_for_workspace(&path, thread, workspace)? {
                    ours.push(path);
                } else {
                    foreign += 1;
                }
            }
        }
    }
    Ok((ours, foreign))
}

fn rollout_written_for_workspace(path: &Path, thread: &str, workspace: &Path) -> io::Result<bool> {
    let Some(lines) = forget::head_lines(path)? else {
        return Ok(false);
    };
    let meta = lines
        .iter()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|record| {
            record.get("type").and_then(serde_json::Value::as_str) == Some("session_meta")
        })
        .and_then(|record| record.get("payload").cloned())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "a saved session does not say whose it is",
            )
        })?;
    Ok(
        meta.get("id").and_then(serde_json::Value::as_str) == Some(thread)
            && meta
                .get("cwd")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|cwd| forget::same_directory(cwd, workspace)),
    )
}

/// The settings that leave a restricted turn without Codex's own tools.
///
/// Page text is attacker-controlled. A context turn is deliberately
/// answer-only: no local shell/image/sleep tools, goals, apps/plugins/hooks,
/// web search, orchestrator MCP, code-mode host, or subagents. Configured MCP
/// servers have no such gate: each is switched off by name
/// ([`Turn::list_servers`]).
fn isolation_settings(disable_agents: bool, context_turn: bool) -> Vec<OsString> {
    let mut settings = vec![
        "features.shell_tool=false",
        "features.view_image=false",
        "features.image_generation=false",
        "features.sleep_tool=false",
        // A goal makes Codex go on by itself after the answer, one model
        // request after another, and stays in the conversation.
        "features.goals=false",
        "features.apps=false",
        "features.plugins=false",
        "features.hooks=false",
        "features.multi_agent=false",
        "features.multi_agent_v2=false",
        "features.standalone_web_search=false",
        "features.daemon_auto_start=false",
        "features.skill_search=false",
        "features.code_mode_host=false",
        "orchestrator.mcp.enabled=false",
    ];
    if disable_agents {
        // Codex 0.149+ / 0.171+: `[features].multi_agent` is deprecated and
        // `[agents].enabled = false` is required so model metadata cannot
        // re-enable subagents.
        settings.push("agents.enabled=false");
    }
    if context_turn {
        // Older Codex builds also honor these gates. Keep them for
        // attacker-controlled page-context turns as defense in depth.
        settings.extend([
            "features.web_search_request=false",
            "features.web_search_cached=false",
        ]);
    }
    settings
        .into_iter()
        .flat_map(|setting| ["-c".into(), setting.into()])
        .collect()
}

/// The `codex exec` command line for one turn. The question itself goes on
/// stdin (`-`). `--model` is a global `exec` option, so it applies to
/// `resume` too; it is one `--model=<id>` argument, so the ID can never be
/// read as an option of its own.
#[cfg(test)]
fn exec_args(
    workspace: &Path,
    restrict_tools: bool,
    context_turn: bool,
    native_search: bool,
    resume: Option<&str>,
    model: Option<&str>,
) -> Vec<OsString> {
    exec_args_for_session(
        workspace,
        seatline_core::turn::SessionPolicy::Persistent,
        restrict_tools,
        restrict_tools,
        restrict_tools,
        context_turn,
        native_search,
        resume,
        model,
    )
}

#[allow(clippy::too_many_arguments)]
fn exec_args_for_session(
    workspace: &Path,
    session_policy: seatline_core::turn::SessionPolicy,
    restrict_tools: bool,
    disable_agents: bool,
    ignore_rules: bool,
    context_turn: bool,
    native_search: bool,
    resume: Option<&str>,
    model: Option<&str>,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "exec",
        "--json",
        "--skip-git-repo-check",
        "--sandbox",
        "read-only",
    ]
    .map(OsString::from)
    .into();
    if session_policy == seatline_core::turn::SessionPolicy::Ephemeral {
        args.push("--ephemeral".into());
    }
    if restrict_tools {
        if ignore_rules {
            // Codex 0.122+: skip user and project execpolicy `.rules` files so
            // pre-approved shell rules never apply on tool-restricted turns.
            args.push("--ignore-rules".into());
        }
        args.extend(isolation_settings(disable_agents, context_turn));
    }
    // Search is explicit. Plain and context turns never inherit
    // Codex's cached-search default.
    args.extend([
        "-c".into(),
        if native_search && !context_turn {
            "web_search=\"live\"".into()
        } else {
            "web_search=\"disabled\"".into()
        },
    ]);
    if let Some(model) = model {
        args.push(format!("--model={model}").into());
    }
    args.push("-C".into());
    args.push(workspace.as_os_str().to_owned());
    if let Some(thread_id) = resume {
        args.extend(["resume", thread_id].map(OsString::from));
    }
    args.push("-".into());
    args
}

/// The `provider.status` check.
enum StatusCheck {
    Probing {
        process: Process,
        give_up: Instant,
        capabilities: Capabilities,
        output: Vec<u8>,
    },
    Done(VecDeque<Update>),
}

impl Exchange for StatusCheck {
    fn next(&mut self, deadline: Instant) -> Option<Update> {
        let busy_until = deadline.max(after(BUSY_LIMIT));
        loop {
            let authentication = match self {
                Self::Done(updates) => return updates.pop_front(),
                // Checked first, so output that keeps coming can't put it off.
                Self::Probing {
                    process,
                    give_up,
                    capabilities: _,
                    output: _,
                } if Instant::now() >= *give_up => {
                    process.kill();
                    Authentication::Unknown
                }
                Self::Probing {
                    process,
                    give_up,
                    capabilities: _,
                    output,
                } => {
                    match process.next_event(deadline.min(*give_up)) {
                        Some(Event::Exited(exit)) => signed_in(&exit),
                        // Keep only a bounded probe prefix for billing-mode
                        // classification; it is never logged or forwarded.
                        Some(Event::Stdout(bytes) | Event::Stderr(bytes)) => {
                            crate::keep_bounded_output(output, &bytes, STATUS_OUTPUT_BYTES);
                            if Instant::now() >= busy_until {
                                return None;
                            }
                            continue;
                        }
                        None if Instant::now() >= *give_up => continue,
                        None => return None,
                    }
                }
            };
            let (capabilities, sign_in) = match self {
                Self::Probing {
                    capabilities,
                    output,
                    ..
                } => (*capabilities, classify_sign_in(authentication, output)),
                Self::Done(_) => unreachable!("handled above"),
            };
            *self = Self::Done(VecDeque::from([
                status_update(
                    Availability::Available,
                    authentication,
                    capabilities,
                    sign_in,
                ),
                Update::Completed,
            ]));
        }
    }

    fn cancel(&mut self, _grace: Duration) {
        *self = Self::Done(VecDeque::from([Update::Stopped]));
    }
}

const STATUS_OUTPUT_BYTES: usize = 4096;

/// Longest `codex mcp list --json` output accepted.
const SERVER_LIST_BYTES: usize = 1024 * 1024;

fn classify_sign_in(
    authentication: Authentication,
    output: &[u8],
) -> Option<seatline_core::turn::SignInClassification> {
    if authentication != Authentication::Authenticated {
        return None;
    }
    let text = String::from_utf8_lossy(output).to_ascii_lowercase();
    Some(
        if text.lines().any(|line| {
            let line = line.trim();
            line.starts_with("logged in using an api key")
                || line.starts_with("logged in using api key")
                || line.starts_with("api key configured")
        }) {
            seatline_core::turn::SignInClassification::ApiKey
        } else if text
            .lines()
            .any(|line| line.trim().starts_with("logged in using chatgpt"))
        {
            seatline_core::turn::SignInClassification::Subscription
        } else if text
            .lines()
            .any(|line| line.trim().starts_with("logged in using amazon bedrock"))
        {
            seatline_core::turn::SignInClassification::Cloud
        } else {
            seatline_core::turn::SignInClassification::Unknown
        },
    )
}

/// One `conversation.send`: optional sign-in probe; for a restricted turn, the
/// version check and the list of tool servers; then the `codex exec` turn.
struct Turn {
    stage: Stage,
    executable: PathBuf,
    launch: Rc<Launch>,
    prompt: String,
    /// The Codex thread to resume.
    resume: Option<String>,
    session_policy: SessionPolicy,
    finish_grace: Duration,
    probe_limit: Duration,
    /// Browser context or native search requires all unrelated Codex tool
    /// surfaces to be disabled.
    restrict_tools: bool,
    version_support: Rc<VersionSupport>,
    /// Whether `codex exec` will pass `-c agents.enabled=false`.
    disable_agents: bool,
    /// Whether `codex exec` will pass `--ignore-rules` (`0.122+`).
    ignore_rules: bool,
    /// The tool servers Codex would start, each switched off for this turn.
    servers: Vec<String>,
    /// The configuration `servers` was listed from.
    listed_from: Option<crate::readiness::Key>,
    server_rechecks: u8,
    /// What a readiness check approved this turn on.
    evidence: Option<crate::readiness::Evidence>,
    skip_usage_upload: bool,
    /// Bounds re-checking `--version` if the executable is replaced mid-probe.
    version_rechecks: u8,
    /// Whether untrusted browser context is attached to this turn.
    context_turn: bool,
    /// Whether this same Codex turn may use its authenticated web search.
    native_search: bool,
    /// The model to answer with, or `None` for Codex's own default.
    model: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
    service_tier: Option<ServiceTier>,
    /// Updates produced but not yet returned.
    queue: VecDeque<Update>,
    sources: SourceCollector,
    /// Structured `WebSearchItem.results` buffered until the answer's cited
    /// links have been emitted, so raw search hits never crowd citations out of
    /// `MAX_SOURCES_PER_TURN`.
    search_hits: Vec<SearchResult>,
    cancelled: bool,
    thread_id: Option<String>,
    started: bool,
    messages: usize,
    /// In a search turn, the latest message, held until Codex's next event
    /// shows whether a web search follows it. One that does is narration
    /// ("I'll look that up"), not answer, and is dropped.
    held: Option<String>,
    /// How the turn ended, once Codex said so.
    outcome: Option<Result<(), ErrorBody>>,
    /// When to stop waiting for Codex to exit after the turn ended.
    finish_by: Option<Instant>,
    /// When Codex's final turn event was read: for telemetry.
    result_at: Option<Instant>,
    /// The sign-in probe, when the request asked for one: for telemetry.
    probe_span: Option<Span>,
}

const MAX_BUFFERED_SEARCH_HITS: usize = 256;

enum Stage {
    Probing {
        process: Process,
        give_up: Instant,
    },
    CheckingVersion {
        process: Process,
        stamp: Option<FileStamp>,
        give_up: Instant,
        output: Vec<u8>,
    },
    ListingServers {
        process: Process,
        give_up: Instant,
        output: Vec<u8>,
    },
    Running(LineStream),
    /// Finished: any process has been dropped, which reaps it.
    Done,
}

impl Turn {
    fn apply_version_caps(&mut self, caps: output::VersionCapabilities) {
        self.disable_agents = caps.agents_enabled;
        self.ignore_rules = caps.ignore_rules;
    }

    /// The configuration Codex would list its tool servers from now. `None` if
    /// it can't be fingerprinted, which can't show a change either.
    fn server_configuration(&self) -> Option<crate::readiness::Key> {
        let mut files = match codex_home(&self.launch) {
            Some(home) => config_files(&home)?,
            None => Vec::new(),
        };
        if cfg!(unix) {
            files.extend(
                ["config.toml", "managed_config.toml"]
                    .map(|name| Path::new("/etc/codex").join(name)),
            );
        }
        crate::readiness::Key::of_files(files, CAPABILITIES)
    }

    /// Codex named its tool servers. If its configuration changed while it did,
    /// the list may be short of one, so it is asked again, once.
    fn servers_listed(&mut self, servers: Vec<String>) {
        if self.server_configuration() != self.listed_from {
            if self.server_rechecks > 0 {
                return self.end(Update::Failed(self.tools_unsafe()));
            }
            self.server_rechecks += 1;
            return self.list_servers();
        }
        self.servers = servers;
        self.start();
    }

    /// Checks cached or live `codex --version` for restricted turns so
    /// `-c agents.enabled=false` (`0.145+`) and `--ignore-rules` (`0.122+`)
    /// match the installed executable, then starts `codex exec`.
    fn prepare_and_start(&mut self) {
        self.probe_over();
        if !self.restrict_tools {
            self.disable_agents = false;
            self.ignore_rules = false;
            return self.start();
        }
        let stamp = FileStamp::read(&self.executable).ok().flatten();
        if let Some(caps) = self
            .version_support
            .cached(&self.executable, stamp.as_ref())
        {
            self.apply_version_caps(caps);
            return self.list_servers();
        }
        let Ok(workspace) = self.launch.workspace() else {
            return self.end(Update::Failed(NO_WORKSPACE));
        };
        match Process::spawn(
            &self
                .launch
                .command(&workspace, &self.executable, ["--version"]),
        ) {
            Ok(mut process) => {
                process.close_stdin();
                self.stage = Stage::CheckingVersion {
                    process,
                    stamp,
                    give_up: after(self.probe_limit),
                    output: Vec::new(),
                };
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.end(Update::Failed(NOT_INSTALLED))
            }
            Err(_) => self.end(Update::Failed(START_FAILED)),
        }
    }

    /// Asks Codex which tool servers it would start, with the settings the turn
    /// itself gets, so that [`Turn::start`] can switch each one off. Servers
    /// come from the user's configuration, the machine's (`/etc/codex`) and an
    /// organization's; only Codex knows them all. Asked before every restricted
    /// turn: nothing short of asking shows that none was added.
    fn list_servers(&mut self) {
        let Ok(workspace) = self.launch.workspace() else {
            return self.end(Update::Failed(NO_WORKSPACE));
        };
        let mut args = isolation_settings(self.disable_agents, self.context_turn);
        args.extend(["mcp", "list", "--json"].map(OsString::from));
        self.listed_from = self.server_configuration();
        match Process::spawn(&self.launch.command(&workspace, &self.executable, args)) {
            Ok(mut process) => {
                process.close_stdin();
                self.stage = Stage::ListingServers {
                    process,
                    give_up: after(self.probe_limit),
                    output: Vec::new(),
                };
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.end(Update::Failed(NOT_INSTALLED))
            }
            Err(_) => self.end(Update::Failed(START_FAILED)),
        }
    }

    fn tools_unsafe(&self) -> ErrorBody {
        if self.native_search {
            SEARCH_TOOLS_ENABLED
        } else {
            TOOL_ISOLATION_UNAVAILABLE
        }
    }

    /// Starts `codex exec` and hands it the question.
    fn start(&mut self) {
        self.probe_over();
        let Ok(workspace) = self.launch.workspace() else {
            return self.end(Update::Failed(NO_WORKSPACE));
        };
        let mut args = exec_args_for_session(
            &workspace,
            self.session_policy,
            self.restrict_tools,
            self.disable_agents,
            self.ignore_rules,
            self.context_turn,
            self.native_search,
            self.resume.as_deref(),
            self.model.as_deref(),
        );
        if self.skip_usage_upload {
            args.splice(1..1, ["-c".into(), "analytics.enabled=false".into()]);
        }
        for server in &self.servers {
            let setting = format!("mcp_servers.{server}.enabled=false");
            args.splice(1..1, ["-c".into(), setting.into()]);
        }
        if let Some(effort) = self.reasoning_effort {
            // Static enum values go directly to argv, never through a shell.
            // This override belongs to this invocation, not the user's config.
            args.splice(
                1..1,
                [
                    OsString::from("-c"),
                    OsString::from(format!("model_reasoning_effort=\"{}\"", effort.as_str())),
                ],
            );
        }
        if let Some(tier) = self.service_tier {
            // Codex's explicit Standard request is `default`; omission can
            // inherit Fast or Ultrafast from the user's config. Fast and
            // Ultrafast have independent feature gates in Codex 0.171+, so set
            // both explicitly for every requested tier.
            let (value, fast, ultrafast) = match tier {
                ServiceTier::Standard => ("default", false, false),
                ServiceTier::Fast => ("fast", true, false),
                ServiceTier::Ultrafast => ("ultrafast", false, true),
            };
            args.splice(
                1..1,
                [
                    OsString::from("-c"),
                    OsString::from(format!("service_tier=\"{value}\"")),
                    OsString::from("-c"),
                    OsString::from(format!("features.fast_mode={fast}")),
                    OsString::from("-c"),
                    OsString::from(format!("features.ultrafast_mode={ultrafast}")),
                ],
            );
        }
        // Other launches may have come first (its version, its tool servers), and
        // the account or its configuration may have changed meanwhile.
        if self
            .evidence
            .take()
            .is_some_and(|evidence| !evidence.holds())
        {
            return self.end(Update::Failed(crate::readiness::CHANGED));
        }
        match Process::spawn(&self.launch.command(&workspace, &self.executable, args)) {
            Ok(mut process) => {
                // The question goes on stdin: it can exceed the size one
                // argument may have, and no shell ever sees it. Drop the buffer
                // immediately once written.
                let _ = process.write(std::mem::take(&mut self.prompt).as_bytes());
                process.close_stdin();
                self.queue.push_back(Update::Launched);
                self.stage = Stage::Running(LineStream::new(process, MAX_LINE_BYTES));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.end(Update::Failed(NOT_INSTALLED))
            }
            Err(_) => self.end(Update::Failed(START_FAILED)),
        }
    }

    /// Queues the terminal update and drops any process, which reaps it.
    fn end(&mut self, update: Update) {
        self.probe_over();
        self.queue.push_back(update);
        self.stage = Stage::Done;
    }

    /// The sign-in probe, if there was one, is over: it exited, timed out, or
    /// the request ended while it ran.
    fn probe_over(&mut self) {
        if let Some(span) = self.probe_span.as_mut() {
            span.finish(Instant::now());
        }
    }

    /// Acts on one line of Codex output.
    fn on_line(&mut self, line: &str) {
        if self.cancelled || self.outcome.is_some() {
            return;
        }
        match output::parse(line) {
            Err(_) => self.end(Update::Failed(MALFORMED_OUTPUT)),
            Ok(Line::ThreadStarted(thread_id)) => self.thread_id = Some(thread_id),
            Ok(Line::TurnStarted) => self.turn_started(),
            Ok(Line::AgentMessage(text)) => {
                if !self.started {
                    return self.end(Update::Failed(MALFORMED_OUTPUT));
                }
                if self.native_search {
                    self.flush_held();
                    self.held = Some(text);
                } else {
                    self.show_message(text);
                }
            }
            Ok(Line::WebSearch(results)) => {
                // What came before a search was narration.
                self.held = None;
                if self.native_search {
                    for result in results {
                        if self.search_hits.len() >= MAX_BUFFERED_SEARCH_HITS {
                            break;
                        }
                        if !self.search_hits.iter().any(|hit| hit.url == result.url) {
                            self.search_hits.push(result);
                        }
                    }
                }
                self.queue.push_back(Update::Activity);
            }
            Ok(Line::Progress) => self.queue.push_back(Update::Activity),
            Ok(Line::TurnCompleted(_)) if !self.started => {
                self.end(Update::Failed(MALFORMED_OUTPUT))
            }
            Ok(Line::TurnCompleted(usage)) => {
                self.flush_held();
                if self.native_search {
                    for hit in std::mem::take(&mut self.search_hits) {
                        if let Some(source) = self.sources.push(hit) {
                            self.queue.push_back(Update::Source(source));
                        }
                    }
                }
                if usage.input_tokens.is_some() || usage.output_tokens.is_some() {
                    self.queue.push_back(Update::Usage(usage));
                }
                self.turn_ended(Ok(()));
            }
            Ok(Line::TurnFailed(message)) => {
                self.flush_held();
                self.search_hits.clear();
                self.turn_ended(Err(output::turn_failure(&message)));
            }
            Ok(Line::Ignored) => {}
        }
    }

    fn flush_held(&mut self) {
        if let Some(text) = self.held.take() {
            self.show_message(text);
        }
    }

    /// One message of the answer. In a search turn, links cited in the answer
    /// are emitted ahead of uncited raw search hits so raw hits cannot crowd
    /// citations out of the `MAX_SOURCES_PER_TURN` budget; matching buffered
    /// structured hits enrich the cited entry with snippet/metadata.
    fn show_message(&mut self, text: String) {
        if self.native_search {
            for mut result in codex_message_sources(&text) {
                if let Some(hit) = self.search_hits.iter().find(|hit| hit.url == result.url) {
                    if result.snippet.is_empty() {
                        result.snippet = hit.snippet.clone();
                    }
                    if result.source_name.is_none() {
                        result.source_name = hit.source_name.clone();
                    }
                    if result.age.is_none() {
                        result.age = hit.age.clone();
                    }
                }
                if let Some(source) = self.sources.push(result) {
                    self.queue.push_back(Update::Source(source));
                }
            }
        }
        if !text.is_empty() {
            // Later messages continue the answer after a blank line.
            let text = if self.messages == 0 {
                text
            } else {
                format!("\n\n{text}")
            };
            self.messages += 1;
            self.queue.push_back(Update::Delta(text));
        }
    }

    fn turn_started(&mut self) {
        if self.started {
            return;
        }
        let Some(thread_id) = self.thread_id.clone() else {
            return self.end(Update::Failed(MALFORMED_OUTPUT));
        };
        self.started = true;
        if self.session_policy == SessionPolicy::Persistent {
            self.queue.push_back(Update::Session(thread_id));
        }
        self.queue.push_back(Update::Started);
    }

    fn turn_ended(&mut self, outcome: Result<(), ErrorBody>) {
        let outcome = if outcome.is_ok() && self.native_search && self.sources.count() == 0 {
            Err(NATIVE_SEARCH_NO_SOURCES)
        } else {
            outcome
        };
        // Successful ephemeral turns have no session to save. Once the
        // provider has reported completion, stop and reap promptly instead
        // of granting the persistent-session exit grace. Terminal delivery
        // still follows reaping, so cancellation and scheduler slots retain
        // their existing ownership rules.
        let finish = if outcome.is_ok() && self.session_policy == SessionPolicy::Ephemeral {
            Duration::ZERO
        } else {
            self.finish_grace
        };
        self.result_at.get_or_insert_with(Instant::now);
        self.outcome = Some(outcome);
        self.finish_by = Some(after(finish));
    }

    /// The terminal update once the process has exited.
    fn exited(&mut self, exit: &Exit) -> Update {
        match self.outcome.take() {
            Some(Ok(())) => Update::Completed,
            Some(Err(error)) => Update::Failed(error),
            // The process ended without finishing the turn.
            None if exit.status.is_some_and(|status| status.success()) => {
                Update::Failed(MALFORMED_OUTPUT)
            }
            None => Update::Failed(PROCESS_EXITED),
        }
    }
}

impl Exchange for Turn {
    fn probe_span(&self) -> Option<Span> {
        self.probe_span
    }

    fn result_at(&self) -> Option<Instant> {
        self.result_at
    }

    fn next(&mut self, deadline: Instant) -> Option<Update> {
        let busy_until = deadline.max(after(BUSY_LIMIT));
        loop {
            if let Some(update) = self.queue.pop_front() {
                return Some(update);
            }
            // Output that keeps coming without an update, such as lines the
            // adapter ignores, gives the caller its turn back.
            if Instant::now() >= busy_until {
                return None;
            }
            match &mut self.stage {
                Stage::Done => return None,
                // Checked first, so output that keeps coming can't put it off.
                Stage::Probing { process, give_up } if Instant::now() >= *give_up => {
                    process.kill();
                    self.prepare_and_start();
                }
                Stage::Probing { process, give_up } => {
                    match process.next_event(deadline.min(*give_up)) {
                        Some(Event::Exited(exit)) => match signed_in(&exit) {
                            Authentication::Unauthenticated => {
                                self.end(Update::Failed(NOT_SIGNED_IN));
                            }
                            _ => self.prepare_and_start(),
                        },
                        // The probe's output names the account: never read.
                        Some(Event::Stdout(_) | Event::Stderr(_)) => {}
                        // Its time is up: the arm above stops it.
                        None if Instant::now() >= *give_up => {}
                        None => return None,
                    }
                }
                Stage::CheckingVersion {
                    process, give_up, ..
                } if Instant::now() >= *give_up => {
                    process.kill();
                    // Fail closed on timeout without caching.
                    self.apply_version_caps(output::VersionCapabilities::FAIL_CLOSED_UNKNOWN);
                    self.list_servers();
                }
                Stage::CheckingVersion {
                    process,
                    stamp,
                    give_up,
                    output,
                } => match process.next_event(deadline.min(*give_up)) {
                    Some(Event::Exited(exit)) => {
                        let launch_stamp = stamp.take();
                        let parsed = exit
                            .status
                            .is_some_and(|status| status.success())
                            .then(|| output::parse_version_capabilities(output))
                            .flatten();
                        let current_stamp = FileStamp::read(&self.executable).ok().flatten();
                        if current_stamp != launch_stamp {
                            // The binary changed while `--version` ran. Never
                            // attribute the old binary's answer to the new one.
                            if self.version_rechecks == 0 {
                                self.version_rechecks += 1;
                                self.prepare_and_start();
                            } else {
                                self.apply_version_caps(
                                    output::VersionCapabilities::FAIL_CLOSED_UNKNOWN,
                                );
                                self.list_servers();
                            }
                        } else if let Some(caps) = parsed {
                            if let Some(launch_stamp) = launch_stamp {
                                self.version_support
                                    .remember(&self.executable, launch_stamp, caps);
                            }
                            self.apply_version_caps(caps);
                            self.list_servers();
                        } else {
                            // Fail closed when `--version` fails or is
                            // unparseable, without caching the failure.
                            self.apply_version_caps(
                                output::VersionCapabilities::FAIL_CLOSED_UNKNOWN,
                            );
                            self.list_servers();
                        }
                    }
                    Some(Event::Stdout(bytes)) => {
                        crate::keep_bounded_output(output, &bytes, STATUS_OUTPUT_BYTES);
                    }
                    Some(Event::Stderr(_)) => {}
                    None if Instant::now() >= *give_up => {}
                    None => return None,
                },
                Stage::ListingServers {
                    process, give_up, ..
                } if Instant::now() >= *give_up => {
                    process.kill();
                    self.end(Update::Failed(self.tools_unsafe()));
                }
                Stage::ListingServers {
                    process,
                    give_up,
                    output,
                } => match process.next_event(deadline.min(*give_up)) {
                    Some(Event::Exited(exit)) => {
                        let listed = exit
                            .status
                            .is_some_and(|status| status.success())
                            .then(|| output::parse_servers(output))
                            .flatten();
                        if let Some(servers) = listed {
                            self.servers_listed(servers);
                        } else {
                            self.end(Update::Failed(self.tools_unsafe()));
                        }
                    }
                    Some(Event::Stdout(bytes)) => {
                        // A list cut short doesn't parse, so it is refused.
                        crate::keep_bounded_output(output, &bytes, SERVER_LIST_BYTES);
                    }
                    Some(Event::Stderr(_)) => {}
                    None if Instant::now() >= *give_up => {}
                    None => return None,
                },
                Stage::Running(stream) => {
                    // A finished turn has a fixed exit budget, even when
                    // stdout keeps arriving after its terminal provider event.
                    if self
                        .finish_by
                        .is_some_and(|finish_by| Instant::now() >= finish_by)
                    {
                        self.finish_by = None;
                        // Stop the child without marking the turn cancelled,
                        // so exited() preserves the stored terminal outcome.
                        stream.cancel(Duration::ZERO);
                    }
                    let wait = self
                        .finish_by
                        .map_or(deadline, |finish_by| deadline.min(finish_by));
                    match stream.next(wait) {
                        Some(Output::Line(line)) => self.on_line(&line),
                        Some(Output::Final(exit) | Output::Stopped(exit)) => {
                            let lost = !self.cancelled && !self.started && self.resume.is_some();
                            let update = if self.cancelled {
                                Update::Stopped
                            } else {
                                self.exited(&exit)
                            };
                            if lost && matches!(update, Update::Failed(_)) {
                                // A resumed run that ended before the turn began:
                                // the thread may be gone, or Codex may have crashed.
                                self.queue
                                    .push_back(Update::SessionLost(SessionLoss::Suspected));
                            }
                            self.end(update);
                        }
                        Some(Output::Error(_)) => {
                            let update = if self.cancelled {
                                Update::Stopped
                            } else {
                                Update::Failed(MALFORMED_OUTPUT)
                            };
                            self.end(update);
                        }
                        None => match self.finish_by {
                            // The turn is over but Codex hasn't exited.
                            Some(finish_by) if Instant::now() >= finish_by => {
                                self.finish_by = None;
                                stream.cancel(Duration::ZERO);
                            }
                            _ => return None,
                        },
                    }
                }
            }
        }
    }

    fn cancel(&mut self, grace: Duration) {
        if self.cancelled {
            return;
        }
        self.cancelled = true;
        let finished = self.queue.iter().any(Update::is_terminal);
        self.queue.clear();
        match &mut self.stage {
            Stage::Running(stream) => stream.cancel(grace),
            // Probes are harmless to kill, and nothing has started.
            Stage::Probing { .. }
            | Stage::CheckingVersion { .. }
            | Stage::ListingServers { .. } => self.end(Update::Stopped),
            Stage::Done if finished => self.queue.push_back(Update::Stopped),
            Stage::Done => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_is_one_argument_that_applies_to_resumed_threads_too() {
        let workspace = Path::new("/tmp/my-app-workspace");
        let args = exec_args(
            workspace,
            false,
            false,
            false,
            Some("thread-1"),
            Some("gpt-5-codex"),
        );
        let args: Vec<&str> = args.iter().map(|arg| arg.to_str().unwrap()).collect();
        let model = args
            .iter()
            .position(|arg| *arg == "--model=gpt-5-codex")
            .unwrap();
        let resume = args.iter().position(|arg| *arg == "resume").unwrap();
        assert!(model < resume, "--model is an exec option: {args:?}");
        assert_eq!(&args[resume..], ["resume", "thread-1", "-"]);

        let default = exec_args(workspace, true, false, false, None, None);
        assert!(
            !default
                .iter()
                .any(|arg| arg.to_string_lossy().starts_with("--model"))
        );
        assert_eq!(default.last().unwrap(), "-");
    }

    #[test]
    fn ephemeral_turns_disable_codex_session_persistence() {
        let args = exec_args_for_session(
            Path::new("/tmp/my-app-workspace"),
            seatline_core::turn::SessionPolicy::Ephemeral,
            false,
            false,
            false,
            false,
            false,
            None,
            None,
        );
        assert!(args.iter().any(|arg| arg == "--ephemeral"));
    }

    #[test]
    fn version_support_caches_per_executable_stamp_until_forgotten() {
        let executable = std::env::current_exe().unwrap();
        let stamp = FileStamp::read(&executable).unwrap().unwrap();
        let support = VersionSupport::new();
        let caps = output::VersionCapabilities {
            agents_enabled: false,
            ignore_rules: true,
        };
        assert_eq!(support.cached(&executable, Some(&stamp)), None);
        support.remember(&executable, stamp.clone(), caps);
        assert_eq!(support.cached(&executable, Some(&stamp)), Some(caps));
        assert_eq!(
            support.cached(&executable.with_extension("other"), Some(&stamp)),
            None
        );
        assert_eq!(support.cached(&executable, None), None);
        support.forget();
        assert_eq!(support.cached(&executable, Some(&stamp)), None);
    }

    #[test]
    fn codex_0_171_sign_in_phrases_classify_without_false_matches() {
        use seatline_core::turn::SignInClassification;
        assert_eq!(
            classify_sign_in(
                Authentication::Authenticated,
                b"API key configured - sk-proj***1234\n"
            ),
            Some(SignInClassification::ApiKey)
        );
        assert_eq!(
            classify_sign_in(
                Authentication::Authenticated,
                b"Logged in using Amazon Bedrock AWS access keys\n"
            ),
            Some(SignInClassification::Cloud)
        );
        assert_eq!(
            classify_sign_in(
                Authentication::Authenticated,
                b"Logged in using workload identity\n"
            ),
            Some(SignInClassification::Unknown)
        );
    }

    #[test]
    fn codex_s_directory_comes_first_on_its_path() {
        let (codex, inherited) = if cfg!(unix) {
            ("/opt/codex/bin/codex", "/usr/bin:/bin")
        } else {
            (r"C:\npm\codex.cmd", r"C:\Windows;C:\bin")
        };
        let path = environment::search_path_for(Path::new(codex), Some(OsStr::new(inherited)));
        let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
        assert_eq!(dirs[0], Path::new(codex).parent().unwrap());
        assert_eq!(dirs.len(), 3);
        let alone = environment::search_path_for(Path::new(codex), None);
        assert_eq!(
            std::env::split_paths(&alone).collect::<Vec<_>>(),
            [Path::new(codex).parent().unwrap()]
        );
    }
}
