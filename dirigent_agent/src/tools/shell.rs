use super::Env;
use crate::desktop::DesktopEnv;
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::watch;

#[cfg(unix)]
const STOP_GRACE: Duration = Duration::from_secs(2);
#[cfg(unix)]
const STOP_POLL: Duration = Duration::from_millis(50);
const STOP_LIMIT: Duration = Duration::from_secs(5);
const TIMED_OUT_EXIT_CODE: i32 = 124;
const TAIL_LINES: usize = 30;
const TAIL_CHARS: usize = 4000;
const TAIL_BYTES: u64 = 64 * 1024;
pub const CGROUP_OOM_NOTE: &str = "The kernel killed a process for lack of memory (OOM) while this ran, in the cgroup this command shares \
                                   with what the other agents here run. If it was this command's, run it again with less at once (fewer \
                                   build jobs or test threads).";

const STILL_RUNS_NOTE: &str = "It could not be stopped and still runs, likely because it runs as another user (sudo).";

#[derive(Debug, Clone, PartialEq)]
struct Shell {
    program: PathBuf,
    args: Vec<&'static str>,
    /// The command goes in on stdin, not as an argument (the old WSL launcher mangles arguments).
    stdin: bool,
}

fn shell() -> Result<Shell> {
    static SHELL: OnceLock<Shell> = OnceLock::new();
    if let Some(shell) = SHELL.get() {
        return Ok(shell.clone());
    }
    let shell = find_shell()?;
    Ok(SHELL.get_or_init(|| shell).clone())
}

fn find_shell() -> Result<Shell> {
    let on_path = |name: &str| {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path).map(|dir| dir.join(name)).find(|p| p.is_file())
    };
    let arg = |program: PathBuf| Shell { program, args: vec!["-c"], stdin: false };
    if !cfg!(windows) {
        let bash = Some(PathBuf::from("/bin/bash")).filter(|p| p.exists()).or_else(|| on_path("bash"));
        return Ok(arg(bash.unwrap_or_else(|| "sh".into())));
    }
    let installed = ["ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|dir| PathBuf::from(dir).join("Git").join("bin").join("bash.exe"))
        .find(|p| p.exists());
    // Before any `bash.exe` on PATH: System32's, the WSL launcher, most often comes first.
    let bash = installed.or_else(|| on_path("git.exe").and_then(|git| git_bash(&git))).or_else(|| on_path("bash.exe"));
    let Some(bash) = bash else {
        bail!("No bash shell found. Install Git for Windows (https://git-scm.com/download/win), or add your bash (Cygwin, MSYS2) to PATH.");
    };
    // `System32\bash.exe` is the WSL launcher.
    let wsl =
        bash.parent().and_then(Path::file_name).is_some_and(|d| d.eq_ignore_ascii_case("System32") || d.eq_ignore_ascii_case("Sysnative"));
    Ok(if wsl { Shell { program: bash, args: vec!["-s"], stdin: true } } else { arg(bash) })
}

/// Git for Windows names its shell in `GIT_SHELL_PATH` from 2.46 on.
fn git_bash(git: &Path) -> Option<PathBuf> {
    let mut cmd = std::process::Command::new(git);
    cmd.args(["var", "GIT_SHELL_PATH"]).stdin(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    let output = cmd.output().ok().filter(|output| output.status.success())?;
    let bash = bash_beside(String::from_utf8_lossy(&output.stdout).trim())?;
    bash.exists().then_some(bash)
}

/// `<root>\bin\bash.exe` of Git's `<root>\usr\bin\sh.exe`: that launcher sets up the PATH
/// that has `ls` and its like, which the shell itself goes without.
fn bash_beside(git_shell: &str) -> Option<PathBuf> {
    const SHELL: &str = "\\usr\\bin\\sh.exe";
    let git_shell = git_shell.replace('/', "\\");
    let root = git_shell.len().checked_sub(SHELL.len()).and_then(|at| {
        let (root, shell) = (git_shell.get(..at)?, git_shell.get(at..)?);
        shell.eq_ignore_ascii_case(SHELL).then_some(root)
    })?;
    Some(PathBuf::from(format!("{root}\\bin\\bash.exe")))
}

#[derive(Debug)]
pub struct Job {
    pub id: String,
    pub command: String,
    pub log: PathBuf,
    pid: Option<u32>,
    pub started: i64,
    pub timeout: Option<Duration>,
    exit: watch::Receiver<Option<i32>>,
    cgroup: Option<PathBuf>,
    cgroup_oom_kills_at_start: Option<u64>,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    ended: Option<i64>,
    cgroup_oom_killed: bool,
    killed_whole: Option<String>,
    killed: bool,
    timed_out: bool,
    outlived_its_timeout: bool,
    tell: Option<Tell>,
}

impl Job {
    fn spawn(env: &Env, desktop: Option<&DesktopEnv>, command: &str, cwd: &Path, timeout: Option<Duration>) -> Result<Arc<Job>> {
        let shell = shell()?;
        if !cwd.exists() {
            bail!("Working directory does not exist: {}\nCannot execute bash commands.", cwd.display());
        }
        let id = crate::short_id(6);
        let dir = env.dirs.data.join("jobs").join(&env.thread_id);
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let log = dir.join(format!("{id}.log"));
        let out = std::fs::File::create(&log).with_context(|| format!("create {}", log.display()))?;
        let mut cmd = tokio::process::Command::new(&shell.program);
        cmd.args(&shell.args).current_dir(cwd).stdout(Stdio::from(out.try_clone()?)).stderr(Stdio::from(out));
        cmd.envs(env.shell_env.read().unwrap().iter()).env("DIRIGENT_THREAD_ID", &env.thread_id);
        if let Some(desktop) = desktop {
            desktop.lead(&mut cmd);
        }
        let cgroup = crate::oom::command_cgroup(&id);
        if shell.stdin {
            cmd.stdin(Stdio::piped());
        } else if let Some(expendable) = crate::oom::expendable_sh() {
            // Not a `pre_exec`: with one, std forks the whole service for every command.
            let enter =
                cgroup.as_ref().map(|dir| format!("{{ echo 0 >'{}/cgroup.procs'; }} 2>/dev/null; ", dir.display())).unwrap_or_default();
            cmd.arg(format!("{enter}{expendable}; exec \"$0\" -c \"$1\"")).arg(&shell.program).arg(command).stdin(Stdio::null());
        } else {
            cmd.arg(command).stdin(Stdio::null());
        }
        #[cfg(unix)]
        cmd.process_group(0);
        // No console window for it, or for the console programs it starts.
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let mut child = cmd.spawn().with_context(|| format!("start {}", shell.program.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            let command = command.to_owned();
            tokio::spawn(async move {
                let _ = tokio::io::AsyncWriteExt::write_all(&mut stdin, command.as_bytes()).await;
            });
        }
        let cgroup_oom_kills_at_start = crate::oom::cgroup_kills();
        let (ended, exit) = watch::channel(None);
        let job = Arc::new(Job {
            id,
            command: command.to_owned(),
            log,
            pid: child.id(),
            started: crate::unix_ms(),
            timeout,
            exit,
            cgroup: cgroup.clone(),
            cgroup_oom_kills_at_start,
            state: Mutex::default(),
        });
        let this = job.clone();
        tokio::spawn(async move {
            let deadline = async {
                match timeout {
                    Some(timeout) => tokio::time::sleep(timeout).await,
                    None => std::future::pending().await,
                }
            };
            let code = tokio::select! {
                status = child.wait() => status.map_or(127, exit_code),
                _ = deadline => {
                    this.state.lock().unwrap().timed_out = true;
                    this.stop();
                    let stopped = tokio::time::timeout(STOP_LIMIT, child.wait()).await.is_ok();
                    this.state.lock().unwrap().outlived_its_timeout = !stopped;
                    TIMED_OUT_EXIT_CODE
                }
            };
            let cgroup_oom_killed =
                this.cgroup_oom_kills_at_start.zip(crate::oom::cgroup_kills()).is_some_and(|(before, now)| now > before);
            {
                let mut state = this.state.lock().unwrap();
                (state.ended, state.cgroup_oom_killed) = (Some(crate::unix_ms()), cgroup_oom_killed);
                state.killed_whole = this.cgroup.as_deref().and_then(crate::oom::killed_whole);
            }
            let _ = ended.send(Some(code));
            drop(this);
            let Some(cgroup) = cgroup else { return };
            // The kernel removes no cgroup that has processes, and a command may leave some behind.
            while std::fs::remove_dir(&cgroup).is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound) {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        Ok(job)
    }

    pub fn exit(&self) -> Option<i32> {
        *self.exit.borrow()
    }

    pub async fn exited(&self) -> i32 {
        let mut exit = self.exit.clone();
        loop {
            if let Some(code) = *exit.borrow_and_update() {
                return code;
            }
            if exit.changed().await.is_err() {
                return 127;
            }
        }
    }

    pub fn killed(&self) -> bool {
        self.state.lock().unwrap().killed
    }

    pub fn timed_out(&self) -> bool {
        self.state.lock().unwrap().timed_out
    }

    pub fn note(&self) -> Option<String> {
        let failed = self.exit().is_some_and(|code| code != 0);
        let state = self.state.lock().unwrap();
        if state.outlived_its_timeout {
            return Some(STILL_RUNS_NOTE.to_owned());
        }
        let shared = state.cgroup_oom_killed.then(|| CGROUP_OOM_NOTE.to_owned());
        state.killed_whole.clone().or(shared).filter(|_| failed && !state.killed)
    }

    pub fn background(&self, tell: Tell) {
        self.state.lock().unwrap().tell = Some(tell);
    }

    fn tell(&self) -> Option<Tell> {
        self.state.lock().unwrap().tell
    }

    pub fn duration_ms(&self) -> i64 {
        self.state.lock().unwrap().ended.unwrap_or_else(crate::unix_ms) - self.started
    }

    pub fn kill(&self) {
        self.state.lock().unwrap().killed = true;
        self.stop();
    }

    pub fn kill_now(&self) {
        self.state.lock().unwrap().killed = true;
        let Some(pid) = self.pid.filter(|_| self.exit().is_none()) else { return };
        #[cfg(unix)]
        signal(pid, libc::SIGKILL);
        #[cfg(windows)]
        taskkill(pid);
    }

    /// On Windows `taskkill /T /F` ends the whole tree at once: console programs have no gentler
    /// stop to send them.
    pub fn stop(&self) {
        let Some(pid) = self.pid.filter(|_| self.exit().is_none()) else { return };
        #[cfg(unix)]
        {
            signal(pid, libc::SIGTERM);
            // The group has to be gone, not only its shell: one that dies of the signal
            // leaves the children that ignore it. Looked at often, and no more once it is
            // empty: from then on its id can come to be another group's.
            tokio::spawn(async move {
                let grace_ends = tokio::time::Instant::now() + STOP_GRACE;
                while signal(pid, 0) {
                    if tokio::time::Instant::now() >= grace_ends {
                        signal(pid, libc::SIGKILL);
                        break;
                    }
                    tokio::time::sleep(STOP_POLL).await;
                }
            });
        }
        #[cfg(windows)]
        taskkill(pid);
    }

    pub fn describe(&self, with_tail: bool) -> String {
        let ran = duration(self.duration_ms());
        let head = match self.exit() {
            None => format!("job {} running for {ran}: `{}`", self.id, self.command),
            Some(code) => {
                let how = match code {
                    _ if self.killed() => "was killed".to_owned(),
                    _ if self.timed_out() => "timed out".to_owned(),
                    0 => "succeeded".to_owned(),
                    code => format!("failed with exit {code}"),
                };
                format!("job {} {how} after {ran}: `{}`", self.id, self.command)
            }
        };
        if !with_tail {
            return head;
        }
        let described = match tail(&self.log) {
            tail if tail.is_empty() => format!("{head}\nlog: {}\n(no output)", self.log.display()),
            tail => format!("{head}\nlog: {}\nlast lines:\n{tail}", self.log.display()),
        };
        match self.note() {
            Some(why) => format!("{described}\n\n{why}"),
            None => described,
        }
    }
}

fn tail(log: &Path) -> String {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(log)?;
        let from = file.metadata()?.len().saturating_sub(TAIL_BYTES);
        file.seek(std::io::SeekFrom::Start(from))?;
        let mut end = vec![];
        file.take(TAIL_BYTES).read_to_end(&mut end)?;
        Ok(end)
    };
    let bytes = read().unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let tail = lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n");
    match tail.len() {
        len if len > TAIL_CHARS => format!("…{}", &tail[tail.ceil_char_boundary(len - TAIL_CHARS)..]),
        _ => tail,
    }
}

#[cfg(unix)]
fn signal(pid: u32, sig: libc::c_int) -> bool {
    // SAFETY: `killpg` only sends a signal; a group that is gone is an error it returns.
    unsafe { libc::killpg(pid as libc::pid_t, sig) == 0 }
}

#[cfg(windows)]
fn taskkill(pid: u32) {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let taskkill = PathBuf::from(root).join("System32").join("taskkill.exe");
    let mut cmd = std::process::Command::new(taskkill);
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    let _ = cmd.args(["/T", "/F", "/PID", &pid.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
}

/// A shell killed by a signal has no exit code: 128 + the signal, as shells say it.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128 + signal;
    }
    status.code().unwrap_or(1)
}

pub fn duration(ms: i64) -> String {
    let s = (ms as f64 / 1000.).round() as i64;
    if s < 60 { format!("{s}s") } else { format!("{}m {:02}s", s / 60, s % 60) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tell {
    Asap,
    WhenIdle,
    Never,
}

#[derive(Default)]
pub struct Jobs {
    jobs: Mutex<Table>,
}

#[derive(Default)]
struct Table {
    by_id: HashMap<String, Arc<Job>>,
    closed: bool,
}

impl Jobs {
    pub(crate) fn spawn(
        &self,
        env: &Env,
        desktop: Option<&DesktopEnv>,
        command: &str,
        cwd: &Path,
        timeout: Option<Duration>,
    ) -> Result<Arc<Job>> {
        let job = Job::spawn(env, desktop, command, cwd, timeout)?;
        let mut jobs = self.jobs.lock().unwrap();
        if jobs.closed {
            job.kill_now();
            bail!("the thread was unloaded");
        }
        jobs.by_id.insert(job.id.clone(), job.clone());
        Ok(job)
    }

    pub fn forget(&self, job: &Job) {
        self.jobs.lock().unwrap().by_id.remove(&job.id);
    }

    fn in_background(&self) -> Vec<(Arc<Job>, Tell)> {
        self.jobs.lock().unwrap().by_id.values().filter_map(|job| Some((job.clone(), job.tell()?))).collect()
    }

    pub fn get(&self, id: &str) -> Option<Arc<Job>> {
        self.jobs.lock().unwrap().by_id.get(id).filter(|job| job.tell().is_some()).cloned()
    }

    pub fn all(&self) -> Vec<Arc<Job>> {
        let mut jobs: Vec<Arc<Job>> = self.in_background().into_iter().map(|(job, _)| job).collect();
        jobs.sort_by_key(|j| j.started);
        jobs
    }

    pub fn awaited(&self) -> Vec<Arc<Job>> {
        let running = |(job, tell): (Arc<Job>, Tell)| (job.exit().is_none() && !job.killed() && tell != Tell::Never).then_some(job);
        let mut awaited: Vec<Arc<Job>> = self.in_background().into_iter().filter_map(running).collect();
        awaited.sort_by_key(|j| j.started);
        awaited
    }

    pub fn running(&self) -> (u32, u32) {
        let jobs = self.in_background();
        let live = jobs.iter().filter(|(job, _)| job.exit().is_none() && !job.killed());
        live.fold((0, 0), |(awaited, free), (_, tell)| if *tell == Tell::Never { (awaited, free + 1) } else { (awaited + 1, free) })
    }

    pub fn kill(&self, awaited_only: bool) {
        for job in self.jobs.lock().unwrap().by_id.values() {
            if job.exit().is_none() && !(awaited_only && job.tell() == Some(Tell::Never)) {
                job.kill();
            }
        }
    }

    pub fn kill_now(&self) {
        let mut jobs = self.jobs.lock().unwrap();
        jobs.closed = true;
        jobs.by_id.values().for_each(|job| job.kill_now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_log_is_described_by_its_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("job.log");
        let lines: Vec<String> = (1..=20_000).map(|n| format!("line {n}")).collect();
        std::fs::write(&log, lines.join("\n") + "\n").unwrap();
        assert_eq!(tail(&log), lines[lines.len() - TAIL_LINES..].join("\n"));
        std::fs::write(&log, "x".repeat(3 * TAIL_BYTES as usize) + "y\n").unwrap();
        assert_eq!(tail(&log), format!("…{}y", "x".repeat(TAIL_CHARS - 1)));
    }

    #[test]
    fn gits_shell_leads_to_the_bash_beside_it() {
        let bash = |root: &str| Some(PathBuf::from(format!("{root}\\bin\\bash.exe")));
        assert_eq!(
            bash_beside("C:/Users/me/AppData/Local/Programs/Git/usr/bin/sh.exe"),
            bash("C:\\Users\\me\\AppData\\Local\\Programs\\Git")
        );
        assert_eq!(bash_beside("D:\\scoop\\apps\\git\\current\\USR\\BIN\\SH.EXE"), bash("D:\\scoop\\apps\\git\\current"));
        assert_eq!(bash_beside("C:\\tools\\msys64\\usr\\bin\\bash.exe"), None);
        assert_eq!(bash_beside("sh.exe"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_job_that_cannot_be_stopped_ends_at_its_timeout_all_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let leave_the_group = "import os, time; os.setpgid(0, os.getpgid(os.getppid())); print('left', flush=True); time.sleep(12)";
        let command = format!("exec python3 -c \"{leave_the_group}\"");
        let timeout = Some(Duration::from_secs(2));
        let job = Jobs::default().spawn(&Env::test(dir.path()), None, &command, dir.path(), timeout).unwrap();
        tokio::time::timeout(Duration::from_secs(10), job.exited()).await.expect("the job holds its thread");
        let said = job.describe(true);
        assert!(said.contains(" timed out after ") && said.contains("\nleft\n") && said.ends_with(STILL_RUNS_NOTE), "{said}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stopped_job_takes_what_ignores_the_signal_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = Jobs::default();
        let command = "(trap '' TERM; for i in $(seq 100); do echo $i; sleep 0.1; done) & wait";
        let job = jobs.spawn(&Env::test(dir.path()), None, command, dir.path(), None).unwrap();
        let written = || std::fs::metadata(&job.log).unwrap().len();
        while written() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        job.stop();
        assert_eq!(job.exited().await, 128 + libc::SIGTERM);
        tokio::time::sleep(STOP_GRACE + Duration::from_millis(300)).await;
        let at_the_kill = written();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(written(), at_the_kill, "the child still writes");
    }
}
