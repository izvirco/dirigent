use super::shell::{Job, Tell};
use super::truncate;
use crate::session::{Counted, Session};
use crate::tool::{Call, Tool, ToolOutput, ToolSpec};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use dirigent_protocol::Notify;
use dirigent_protocol::transcript::{DEFAULT_BASH_TIMEOUT_S, DEFAULT_WAIT_TIMEOUT_S, Notice};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{Read, Seek};
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const START_GRACE: Duration = Duration::from_millis(250);
const START_GRACE_WHEN_NOBODY_HEARS_OF_ITS_END: Duration = Duration::from_secs(2);
const BASH_GRACE: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 10_000 });
const MAX_TIMEOUT_S: f64 = 2_147_483.647;
const SCRIPT_OUTPUT_BYTES: u64 = 1024 * 1024;

fn session(weak: &Weak<Session>) -> Result<Arc<Session>> {
    weak.upgrade().ok_or_else(|| anyhow!("the thread was unloaded"))
}

fn valid_timeout(seconds: f64) -> Result<Duration> {
    if !seconds.is_finite() || seconds <= 0. {
        bail!("Invalid timeout: must be a finite number of seconds");
    }
    if seconds > MAX_TIMEOUT_S {
        bail!("Invalid timeout: maximum is {MAX_TIMEOUT_S} seconds");
    }
    Ok(Duration::from_secs_f64(seconds))
}

pub struct Bash {
    session: Weak<Session>,
}

impl Bash {
    pub fn new(session: Weak<Session>) -> Self {
        Self { session }
    }
}

#[derive(Deserialize)]
struct BashInput {
    command: String,
    timeout: Option<f64>,
}

#[async_trait]
impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            snippet: Some("Execute bash commands (ls, grep, find, etc.)".into()),
            returns: Some(
                "{ output: string; truncated: boolean; full_output_path?: string; exit_code: number; wall_time_seconds: number }".into(),
            ),
            ..ToolSpec::new(
                "bash",
                &format!(
                    "Execute a bash command in the current working directory. Returns stdout and stderr. Output is truncated to last \
                     {} lines or {}KB (whichever is hit first). If truncated, full output is saved to a temp file. A command still \
                     running after `timeout` seconds is stopped: give a slow build or test a longer one than the default.",
                    truncate::MAX_LINES,
                    truncate::MAX_BYTES / 1024
                ),
                json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Shell command to execute" },
                        "timeout": { "type": "number", "description": format!("Timeout in seconds (default {DEFAULT_BASH_TIMEOUT_S})") },
                    },
                    "required": ["command"],
                }),
            )
        }
    }

    async fn call(&self, input: Value, call: &Call) -> Result<ToolOutput> {
        let input: BashInput = serde_json::from_value(input)?;
        let session = session(&self.session)?;
        let timeout = valid_timeout(input.timeout.unwrap_or(DEFAULT_BASH_TIMEOUT_S))?;
        let may_background = timeout > BASH_GRACE && !call.script && session.is_on("async_bash") && session.is_on("bash_background");
        let _may_leave_work = may_background.then(|| Counted::new(&session.may_leave_work));
        let job = session.spawn(&input.command, Some(timeout), &call.cancel).await?;
        let grace = async {
            match may_background {
                true => tokio::time::sleep(BASH_GRACE).await,
                false => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = job.exited() => {}
            _ = call.cancel.cancelled() => {
                job.kill();
                job.exited().await;
            }
            _ = grace => {
                job.background(Tell::Asap);
                session.report_jobs();
                let text = format!(
                    "Still running after {}s, so it moved to the background as job {} (log: {}). You will be told when it ends, \
                     with its output; `async_bash wait` if you have nothing else to do. Its timeout stops it {}s after its start. \
                     A server or watcher you leave running belongs in async_bash with `notify: \"never\"`, which has none.",
                    BASH_GRACE.as_secs(), job.id, job.log.display(), timeout.as_secs_f64()
                );
                let session = session.clone();
                tokio::spawn(async move {
                    job.exited().await;
                    if !job.killed() {
                        let output = match finish(&job, false, true) {
                            Ok(output) => output.as_text(),
                            Err(e) => e.to_string(),
                        };
                        session.deliver(job_notice(&job, format!("{}\n{output}", job.describe(false))), Notify::Asap);
                    }
                    session.report_jobs();
                });
                return Ok(ToolOutput::text(text));
            }
        }
        session.jobs.forget(&job);
        finish(&job, call.script, false)
    }
}

fn finish(job: &Job, script: bool, keep_log: bool) -> Result<ToolOutput> {
    let output = Output::read(&job.log).with_context(|| format!("read {}", job.log.display()))?;
    let cut = &output.tail;
    let mut text = cut.text.clone();
    if let Some(by) = cut.by {
        let (first, last) = (cut.total_lines - cut.lines + 1, cut.total_lines);
        let log = job.log.display();
        text.push_str(&match (cut.first_line_cut, by) {
            (true, _) => format!(
                "\n\n[Showing last {} of line {first} (line is {}). Full output: {log}]",
                truncate::size(cut.text.split('\n').next().unwrap_or_default().len()),
                truncate::size(output.last_nonblank_line_bytes)
            ),
            (_, truncate::By::Lines) => format!("\n\n[Showing lines {first}-{last} of {last}. Full output: {log}]"),
            (_, truncate::By::Bytes) => {
                format!("\n\n[Showing lines {first}-{last} of {last} ({} limit). Full output: {log}]", truncate::size(truncate::MAX_BYTES))
            }
        });
    }
    let status = |text: String, status: String| if text.is_empty() { status } else { format!("{text}\n\n{status}") };
    let value = |code: i32| -> Result<Option<Value>> {
        if !script {
            return Ok(None);
        }
        let (mut full, truncated) = output.for_script(&job.log)?;
        full.extend(job.note().map(|note| format!("\n\n{note}")));
        let mut value = json!({
            "output": full, "truncated": truncated, "exit_code": code,
            "wall_time_seconds": (job.duration_ms() as f64 / 100.).round() / 10.,
        });
        if truncated {
            value["full_output_path"] = job.log.to_string_lossy().into();
        }
        Ok(Some(value))
    };
    let with_note = |said: String| match job.note() {
        Some(note) => format!("{said}\n{note}"),
        None => said,
    };
    let result = match job.exit().unwrap_or(-1) {
        _ if job.killed() => Err(anyhow!(status(text, "Command aborted".into()))),
        _ if job.timed_out() => {
            let after = job.timeout.unwrap_or_default().as_secs_f64();
            Err(anyhow!(status(text, with_note(format!("Command timed out after {after} seconds")))))
        }
        0 => Ok(ToolOutput { value: value(0)?, ..ToolOutput::text(if text.is_empty() { "(no output)".into() } else { text }) }),
        code => {
            let text = if text.is_empty() { "(no output)".into() } else { text };
            Ok(ToolOutput { value: value(code)?, ..ToolOutput::error(status(text, with_note(format!("Command exited with code {code}")))) })
        }
    };
    if cut.by.is_none() && !keep_log {
        let _ = std::fs::remove_file(&job.log);
    }
    result
}

struct Output {
    tail: truncate::Truncated,
    bytes: u64,
    last_nonblank_line_bytes: usize,
}

impl Output {
    fn read(log: &Path) -> std::io::Result<Self> {
        let mut file = std::fs::File::open(log)?;
        let bytes = file.metadata()?.len();
        let (mut newlines, mut line_bytes, mut blank, mut last_nonblank_line_bytes) = (0usize, 0usize, true, 0usize);
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = file.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            for piece in chunk[..n].split_inclusive(|b| *b == b'\n') {
                let (line, ended) = match piece.split_last() {
                    Some((b'\n', line)) => (line, true),
                    _ => (piece, false),
                };
                line_bytes += line.len();
                blank &= truncate::blank(line);
                if ended {
                    newlines += 1;
                    if !blank {
                        last_nonblank_line_bytes = line_bytes;
                    }
                    (line_bytes, blank) = (0, true);
                }
            }
        }
        if !blank {
            last_nonblank_line_bytes = line_bytes;
        }
        let total_lines = newlines + usize::from(line_bytes > 0);
        let window = (2 * truncate::MAX_BYTES as u64).min(bytes);
        file.seek(std::io::SeekFrom::Start(bytes - window))?;
        let mut end = vec![];
        file.read_to_end(&mut end)?;
        let mut tail = truncate::tail(&String::from_utf8_lossy(&end));
        tail.total_lines = total_lines;
        Ok(Self { tail, bytes, last_nonblank_line_bytes })
    }

    fn for_script(&self, log: &Path) -> Result<(String, bool)> {
        let mut file = std::fs::File::open(log)?;
        if self.bytes <= SCRIPT_OUTPUT_BYTES {
            let mut all = vec![];
            file.read_to_end(&mut all)?;
            return Ok((String::from_utf8_lossy(&all).into_owned(), false));
        }
        let half = SCRIPT_OUTPUT_BYTES / 2;
        let (mut head, mut tail) = (vec![0u8; half as usize], vec![]);
        file.read_exact(&mut head)?;
        file.seek(std::io::SeekFrom::Start(self.bytes - half))?;
        file.read_to_end(&mut tail)?;
        let (head, tail) = (String::from_utf8_lossy(&head), String::from_utf8_lossy(&tail));
        Ok((format!("{head}\n\n[... {} bytes omitted ...]\n\n{tail}", self.bytes - 2 * half), true))
    }
}

fn job_notice(job: &Job, text: String) -> Notice {
    Notice::Job {
        text,
        job_id: job.id.clone(),
        command: job.command.clone(),
        exit_code: job.exit().unwrap_or(-1),
        duration_ms: job.duration_ms(),
        log: job.log.to_string_lossy().into_owned(),
    }
}

pub struct AsyncBash {
    session: Weak<Session>,
}

impl AsyncBash {
    pub fn new(session: Weak<Session>) -> Self {
        Self { session }
    }
}

#[derive(Deserialize)]
struct AsyncBashInput {
    action: Option<String>,
    command: Option<String>,
    job_id: Option<String>,
    notify: Option<String>,
    timeout: Option<f64>,
}

#[async_trait]
impl Tool for AsyncBash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            snippet: Some("Run commands in the background while you keep working, or leave servers and watchers running".into()),
            guidelines: vec![
                "If a bash call returns a job id instead of output, the command moved to the background: its output comes in a message when it ends.".into(),
                "To wait for async_bash jobs or sub-agents, call async_bash `wait` instead of `sleep` / polling: it returns the moment one ends.".into(),
            ],
            ..ToolSpec::new(
                "async_bash",
                "Run a command in the background and keep working; a message tells you when it ends. Every command needs a `timeout`, \
                 but for a server or watcher you leave running: start that with `notify: \"never\"`. Use `bash` when you'd only wait \
                 for the output. When you have nothing left to do but wait for jobs or sub-agents, use `wait`; never `sleep` or poll \
                 `status`.",
                json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["start", "status", "kill", "wait"],
                            "description": "\"start\" (default) runs `command`; \"status\" reports on `job_id` (or all jobs); \"kill\" stops \
                                            `job_id`; \"wait\" blocks until one of your jobs or sub-agents ends (whatever its `notify`, bar \
                                            \"never\") or a message comes in, then says what woke it (in full in the next message).",
                        },
                        "command": { "type": "string", "description": "Bash command to run in the background." },
                        "job_id": { "type": "string", "description": "The job to report on or kill." },
                        "notify": {
                            "type": "string",
                            "enum": ["asap", "when_idle", "never"],
                            "description": "start: when its end reaches you: \"asap\" (default) after your current tool calls, \"when_idle\" \
                                            once your turn has ended, \"never\" for a server or watcher you leave running (nothing tells \
                                            you it ended, and your thread doesn't wait on it).",
                        },
                        "timeout": {
                            "type": "number",
                            "description": format!(
                                "start: stop the command after this many seconds (required, unless `notify` is \"never\"): well over what \
                                 it should take. wait: give up after this many seconds (default {DEFAULT_WAIT_TIMEOUT_S})."
                            ),
                        },
                    },
                }),
            )
        }
    }

    async fn call(&self, input: Value, call: &Call) -> Result<ToolOutput> {
        let input: AsyncBashInput = serde_json::from_value(input)?;
        let session = session(&self.session)?;
        let job = |id: &Option<String>| -> Result<Arc<Job>> {
            let id = id.as_deref().ok_or_else(|| anyhow!("`job_id` is required"))?;
            session.jobs.get(id).ok_or_else(|| anyhow!("no job {id} in this thread"))
        };
        let text = match input.action.as_deref().unwrap_or("start") {
            "start" => {
                let command = input
                    .command
                    .as_deref()
                    .filter(|c| !c.trim().is_empty())
                    .ok_or_else(|| anyhow!("`command` is required to start a job"))?;
                let tell = match input.notify.as_deref().unwrap_or("asap") {
                    "asap" => Tell::Asap,
                    "when_idle" => Tell::WhenIdle,
                    "never" => Tell::Never,
                    other => bail!("`notify` is \"asap\", \"when_idle\" or \"never\", not \"{other}\""),
                };
                if input.timeout.is_none() && tell != Tell::Never {
                    bail!(
                        "`timeout` is required to start a job: the seconds after which it is stopped, well over what it should take. \
                         Only a server or watcher you leave running goes without: start it with `notify: \"never\"`."
                    );
                }
                let timeout = input.timeout.map(valid_timeout).transpose()?;
                start(&session, command, tell, timeout, &call.cancel).await?
            }
            "wait" => {
                let seconds = input.timeout.unwrap_or(DEFAULT_WAIT_TIMEOUT_S).clamp(0., MAX_TIMEOUT_S);
                session.wait(Duration::from_secs_f64(seconds), &call.cancel).await
            }
            "kill" => {
                let job = job(&input.job_id)?;
                match job.exit() {
                    Some(code) => format!("job {} already ended with exit {code}", job.id),
                    None => {
                        job.kill();
                        session.report_jobs();
                        format!("job {} killed", job.id)
                    }
                }
            }
            "status" if input.job_id.is_some() => job(&input.job_id)?.describe(true),
            "status" => match session.jobs.all() {
                jobs if jobs.is_empty() => "no jobs".into(),
                jobs => jobs.iter().map(|j| j.describe(false)).collect::<Vec<_>>().join("\n"),
            },
            other => bail!("`action` is \"start\", \"status\", \"kill\" or \"wait\", not \"{other}\""),
        };
        Ok(ToolOutput::text(text))
    }
}

async fn start(session: &Arc<Session>, command: &str, tell: Tell, timeout: Option<Duration>, cancel: &CancellationToken) -> Result<String> {
    let _may_leave_work = Counted::new(&session.may_leave_work);
    let job = session.spawn(command, timeout, cancel).await?;
    let grace = if tell == Tell::Never { START_GRACE_WHEN_NOBODY_HEARS_OF_ITS_END } else { START_GRACE };
    tokio::select! {
        _ = job.exited() => {}
        _ = cancel.cancelled() => {
            job.kill();
            job.exited().await;
        }
        _ = tokio::time::sleep(grace) => {}
    }
    if job.exit().is_some() {
        session.jobs.forget(&job);
        return Ok(job.describe(true));
    }
    job.background(tell);
    session.report_jobs();
    let then = match (tell, timeout) {
        (Tell::Never, None) => "It runs on until killed; you won't be told when it ends.".to_owned(),
        (Tell::Never, Some(timeout)) => {
            format!("Its timeout stops it {}s after its start; you won't be told when it ends.", timeout.as_secs_f64())
        }
        _ => "You will be told when it ends; `wait` if you have nothing else to do.".to_owned(),
    };
    let text = format!("job {} started: `{command}`\nlog: {}\n{then}", job.id, job.log.display());
    let session = session.clone();
    tokio::spawn(async move {
        job.exited().await;
        let when = match tell {
            Tell::Asap => Some(Notify::Asap),
            Tell::WhenIdle => Some(Notify::WhenIdle),
            Tell::Never => None,
        };
        if let Some(when) = when.filter(|_| !job.killed()) {
            session.deliver(job_notice(&job, job.describe(true)), when);
        }
        session.report_jobs();
    });
    Ok(text)
}

pub struct AskUser {
    session: Weak<Session>,
}

impl AskUser {
    pub fn new(session: Weak<Session>) -> Self {
        Self { session }
    }
}

#[derive(Deserialize)]
struct AskInput {
    questions: Vec<dirigent_protocol::Question>,
}

#[async_trait]
impl Tool for AskUser {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            snippet: Some(
                "Ask the user questions in a form, when you're blocked on their decisions (several questions, or a choice between options)"
                    .into(),
            ),
            ..ToolSpec::new(
                "ask_user",
                "Ask the user questions. Use it when you're blocked, or have any open questions on a plan or design (anything you'd \
                 otherwise list as questions in your reply). Tool runs async, so use it before your final reply, don't repeat \
                 questions in prose. Not for offers to do more (Want me to fix it?), ask those in your reply.",
                json!({
                    "type": "object",
                    "properties": {
                        "questions": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "text": { "type": "string", "description": "The question." },
                                    "options": {
                                        "type": "array",
                                        "items": { "type": "string" },
                                        "description": "Choices to pick from. Omit for a free-text answer.",
                                    },
                                    "allow_custom": { "type": "boolean", "description": "Also allow a typed answer next to the options. Default false." },
                                    "multi": { "type": "boolean", "description": "Several options may be picked. Default false." },
                                },
                                "required": ["text"],
                            },
                        },
                    },
                    "required": ["questions"],
                }),
            )
        }
    }

    async fn call(&self, input: Value, _call: &Call) -> Result<ToolOutput> {
        let input: AskInput = serde_json::from_value(input)?;
        if input.questions.is_empty() {
            bail!("`questions` needs at least one question");
        }
        let session = session(&self.session)?;
        let id = crate::short_id(6);
        session.emit(crate::Out::Ask(dirigent_protocol::Ask { id: id.clone(), questions: input.questions }));
        Ok(ToolOutput::text(format!(
            "Asked the user (ask {id}). Their answers arrive as a message; continue with other work or end your turn to wait."
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Script, Step, call, prompt, session, text};

    async fn bash(session: &Arc<Session>, input: Value, cancel: CancellationToken) -> Result<ToolOutput> {
        Bash::new(Arc::downgrade(session)).call(input, &Call { id: "c".into(), cancel, script: false }).await
    }

    #[tokio::test]
    async fn a_command_gives_the_end_of_its_output_and_keeps_the_rest_in_its_log() {
        let dir = tempfile::tempdir().unwrap();
        let (_, session) = session(dir.path(), Script::new(vec![]));
        let logs = || std::fs::read_dir(dir.path().join("data/jobs/thread")).map_or(0, |d| d.count());
        let short = bash(&session, json!({"command": "echo out; echo err >&2"}), CancellationToken::new()).await.unwrap();
        assert_eq!((short.as_text().as_str(), short.is_error, logs()), ("out\nerr\n", false, 0));
        let long = bash(&session, json!({"command": "seq 1 3000"}), CancellationToken::new()).await.unwrap().as_text();
        let (shown, note) = long.split_once("\n\n[").unwrap();
        assert!(shown.starts_with("1001\n") && shown.ends_with("\n3000"));
        assert!(note.starts_with("Showing lines 1001-3000 of 3000. Full output: ") && logs() == 1, "{note}");
    }

    #[tokio::test]
    async fn output_that_ends_in_a_line_too_long_to_show_gives_that_lines_end() {
        let dir = tempfile::tempdir().unwrap();
        let (_, session) = session(dir.path(), Script::new(vec![]));
        for (command, kept, size) in [
            ("echo a; head -c 150000 /dev/zero | tr '\\0' x; echo", "50.0KB", "146.5KB"),
            ("echo a; head -c 60000 /dev/zero | tr '\\0' x; printf '\\n\\n'", "50.0KB", "58.6KB"),
            ("echo a; head -c 60000 /dev/zero | tr '\\0' x; echo; yes '' | head -n 1000", "49.0KB", "58.6KB"),
        ] {
            let out = bash(&session, json!({ "command": command }), CancellationToken::new()).await.unwrap().as_text();
            let (shown, note) = out.split_once("\n\n[").unwrap();
            assert!(shown.trim_end().len() > 50_000 && shown.trim_end().chars().all(|c| c == 'x'), "{command}: {note}");
            let said = format!("Showing last {kept} of line 2 (line is {size}). Full output: ");
            assert!(note.starts_with(&said), "{command}: {note}");
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_kernel_out_of_memory_takes_a_command_before_the_service() {
        let dir = tempfile::tempdir().unwrap();
        let (_, session) = session(dir.path(), Script::new(vec![]));
        let score = |text: String| text.trim().parse::<i32>().unwrap();
        let ours = score(std::fs::read_to_string("/proc/self/oom_score_adj").unwrap());
        let out = bash(&session, json!({"command": "cat /proc/self/oom_score_adj"}), CancellationToken::new()).await.unwrap();
        assert_eq!(score(out.as_text()), (ours + 300).min(1000));
    }

    /// Needs a cgroup with a memory limit around the test, so that the kernel kills in it. Once
    /// the tests are built (`--no-run`: under the limit, rustc is what gets killed):
    /// `systemd-run --user --scope -p MemoryMax=400M -p MemorySwapMax=0 -p OOMPolicy=continue \
    ///  cargo test -p dirigent_agent --lib -- --ignored out_of_memory`
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore]
    async fn a_command_that_failed_out_of_memory_is_told_so() {
        let dir = tempfile::tempdir().unwrap();
        let (_, session) = session(dir.path(), Script::new(vec![]));
        let hog = r#"bash -c 'x=$(head -c 600000000 /dev/zero | tr "\0" x)'; echo "child $?"; exit 3"#;
        let out = bash(&session, json!({ "command": hog }), CancellationToken::new()).await.unwrap();
        let said = format!("\nchild 137\n\n\nCommand exited with code 3\n{}", super::super::shell::CGROUP_OOM_NOTE);
        assert!(out.as_text().ends_with(&said) && out.is_error, "{}", out.as_text());
        let fine = bash(&session, json!({"command": "exit 3"}), CancellationToken::new()).await.unwrap();
        assert_eq!(fine.as_text(), "(no output)\n\nCommand exited with code 3");
    }

    #[tokio::test]
    async fn a_command_ends_at_its_timeout_or_when_the_run_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let (_, session) = session(dir.path(), Script::new(vec![]));
        let started = std::time::Instant::now();
        let timed_out = bash(&session, json!({"command": "echo first; sleep 30", "timeout": 0.2}), CancellationToken::new()).await;
        assert_eq!(timed_out.unwrap_err().to_string(), "first\n\n\nCommand timed out after 0.2 seconds");
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            stop.cancel();
        });
        assert_eq!(bash(&session, json!({"command": "sleep 30"}), cancel).await.unwrap_err().to_string(), "Command aborted");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(bash(&session, json!({"command": "true", "timeout": -1}), CancellationToken::new()).await.is_err());
    }

    #[tokio::test]
    async fn a_command_that_is_slow_to_stop_at_its_timeout_does_not_move_to_the_background() {
        let dir = tempfile::tempdir().unwrap();
        let (_, session) = session(dir.path(), Script::new(vec![]));
        session.state.lock().unwrap().switches = vec!["async_bash".into(), "bash_background".into()];
        let input = json!({"command": "trap '' TERM; echo first; sleep 30", "timeout": BASH_GRACE.as_secs_f64()});
        let ended = bash(&session, input, CancellationToken::new()).await;
        assert_eq!(ended.unwrap_err().to_string(), "first\n\n\nCommand timed out after 0.3 seconds");
    }

    #[tokio::test]
    async fn a_job_just_started_ends_with_the_run_that_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(vec![Step::Say(vec![call("c1", "async_bash", json!({"command": "sleep 30", "notify": "never"}))])]);
        let (host, session) = session(dir.path(), script);
        session.prompt(prompt("go")).await.unwrap();
        host.until(|outs| outs.iter().any(|o| matches!(o, crate::Out::Event(dirigent_protocol::transcript::Event::ToolStart { .. }))))
            .await;
        session.abort();
        host.settled(1).await;
        let result = &host.transcript()[2];
        assert!(result.starts_with("result: job ") && result.contains(" was killed after "), "{result}");
        assert!(session.jobs.all().is_empty() && !session.busy());
    }

    #[tokio::test]
    async fn a_command_that_moved_to_the_background_keeps_its_log() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(vec![
            Step::Say(vec![call("c1", "bash", json!({"command": "sleep 1; echo late"}))]),
            Step::Say(vec![text("waiting")]),
            Step::Say(vec![text("done")]),
        ]);
        let (host, session) = session(dir.path(), script);
        let tools = Some(vec!["async_bash".into(), "bash_background".into()]);
        session.prompt(crate::session::Prompt { tools, ..prompt("go") }).await.unwrap();
        host.settled(2).await;
        let transcript = host.transcript();
        let log = transcript[2].split_once("(log: ").and_then(|(_, rest)| rest.split_once(')')).expect("no log named").0;
        assert!(transcript[2].contains("timeout stops it 600s after its start"), "{}", transcript[2]);
        assert!(transcript[4].starts_with("notice: job ") && transcript[4].ends_with("\nlate\n"), "{transcript:#?}");
        assert_eq!(std::fs::read_to_string(log).unwrap(), "late\n");
    }

    #[tokio::test]
    async fn a_command_in_the_background_ends_at_its_timeout_and_the_model_hears_of_it() {
        let moved = call("c1", "bash", json!({"command": "echo first; sleep 30", "timeout": 1}));
        let started = call("c1", "async_bash", json!({"command": "echo first; sleep 30", "timeout": 2.5}));
        for call in [moved, started] {
            let dir = tempfile::tempdir().unwrap();
            let script = Script::new(vec![Step::Say(vec![call]), Step::Say(vec![text("waiting")]), Step::Say(vec![text("done")])]);
            let (host, session) = session(dir.path(), script);
            let tools = Some(vec!["async_bash".into(), "bash_background".into()]);
            session.prompt(crate::session::Prompt { tools, ..prompt("go") }).await.unwrap();
            host.settled(2).await;
            let transcript = host.transcript();
            let notice = &transcript[4];
            assert!(notice.starts_with("notice: job ") && notice.contains(" timed out after "), "{transcript:#?}");
            assert!(notice.contains("\nfirst"), "{notice}");
            assert!(!session.busy());
        }
    }

    #[tokio::test]
    async fn only_a_job_left_running_starts_without_a_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let (_, session) = session(dir.path(), Script::new(vec![]));
        let start = |input: Value| {
            let tool = AsyncBash::new(Arc::downgrade(&session));
            async move { tool.call(input, &Call { id: "c".into(), cancel: CancellationToken::new(), script: false }).await }
        };
        let refused = start(json!({"command": "touch ran; sleep 30"})).await.unwrap_err().to_string();
        assert!(refused.starts_with("`timeout` is required"), "{refused}");
        assert!(!dir.path().join("ran").exists());
        let left_running = start(json!({"command": "sleep 30", "notify": "never"})).await.unwrap().as_text();
        assert!(left_running.contains("It runs on until killed"), "{left_running}");
        assert_eq!(session.jobs.running(), (0, 1));
        let limited = start(json!({"command": "sleep 30", "notify": "never", "timeout": 60})).await.unwrap().as_text();
        assert!(limited.contains("Its timeout stops it 60s after its start"), "{limited}");
        session.jobs.kill_now();
    }

    #[tokio::test]
    async fn a_job_holds_the_model_up_only_when_it_would_not_hear_of_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let (_, session) = session(dir.path(), Script::new(vec![]));
        let start = |notify: &str| {
            let tool = AsyncBash::new(Arc::downgrade(&session));
            let input = json!({"command": "sleep 1; exit 3", "notify": notify, "timeout": 60});
            async move { tool.call(input, &Call { id: "c".into(), cancel: CancellationToken::new(), script: false }).await }
        };
        let told_later = start("asap").await.unwrap().as_text();
        assert!(told_later.contains(" started: "), "{told_later}");
        let told_now = start("never").await.unwrap().as_text();
        assert!(told_now.contains(" failed with exit 3 after "), "{told_now}");
    }

    #[tokio::test]
    async fn a_wait_called_beside_the_command_it_is_for_waits_for_it() {
        let started = call("c1", "async_bash", json!({"command": "sleep 3; echo late", "timeout": 60}));
        let moved = call("c1", "bash", json!({"command": "sleep 1; echo late"}));
        for command in [started, moved] {
            let dir = tempfile::tempdir().unwrap();
            let wait = call("c2", "async_bash", json!({"action": "wait"}));
            let script = Script::new(vec![Step::Say(vec![command, wait]), Step::Say(vec![text("done")])]);
            let (host, session) = session(dir.path(), script);
            let tools = Some(vec!["async_bash".into(), "bash_background".into()]);
            session.prompt(crate::session::Prompt { tools, ..prompt("go") }).await.unwrap();
            host.settled(1).await;
            let transcript = host.transcript();
            assert!(transcript[3].starts_with("result: Woke after "), "{transcript:#?}");
            assert!(transcript[4].starts_with("notice: job ") && transcript[4].trim_end().ends_with("\nlate"), "{transcript:#?}");
            assert_eq!(transcript[5..], ["assistant: done"]);
        }
    }

    #[tokio::test]
    async fn a_background_job_tells_of_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(vec![
            Step::Say(vec![call("c1", "async_bash", json!({"command": "sleep 2.3; echo late", "timeout": 60}))]),
            Step::Say(vec![call("c2", "async_bash", json!({"action": "wait"}))]),
            Step::Say(vec![text("done")]),
        ]);
        let (host, session) = session(dir.path(), script);
        session.prompt(prompt("go")).await.unwrap();
        host.settled(1).await;
        let transcript = host.transcript();
        assert_eq!(transcript.len(), 7, "{transcript:#?}");
        assert!(transcript[2].starts_with("result: job ") && transcript[2].contains(" started: `sleep 2.3; echo late`\nlog: "));
        assert!(transcript[4].starts_with("result: Woke after ") && transcript[4].contains("in full in the next message):\njob "));
        assert!(
            transcript[5].starts_with("notice: job ")
                && transcript[5].contains(" succeeded after ")
                && transcript[5].ends_with("last lines:\nlate")
        );
        let jobs: Vec<u32> = host
            .outs
            .lock()
            .unwrap()
            .iter()
            .filter_map(|o| if let crate::Out::Jobs { running, .. } = o { Some(*running) } else { None })
            .collect();
        assert_eq!(jobs, [1, 0]);
    }
}
