use anyhow::{Context, Result, anyhow};
use dirigent_protocol::{Vcs, workspace_name};
use std::path::Path;

/// Run a vcs command in `dir`, returning stdout on success and stderr as the error. A jj
/// workspace goes *stale* when its commit is rewritten from another workspace (a rebase in
/// the user's terminal) and every jj command in it refuses until `workspace update-stale`
/// brings its files to the new commit; that is done here, once, and the command retried,
/// so a thread's workspace follows what the user did to its history.
fn run(program: &str, dir: &Path, args: &[&str]) -> Result<String> {
    run_with(program, dir, args, &[])
}

fn run_with(program: &str, dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String> {
    match run_once_with(program, dir, args, env) {
        Err(e) if program == "jj" && e.to_string().contains("working copy is stale") => {
            run_once("jj", dir, &["workspace", "update-stale"])?;
            run_once_with(program, dir, args, env)
        }
        r => r,
    }
}

fn run_once(program: &str, dir: &Path, args: &[&str]) -> Result<String> {
    run_once_with(program, dir, args, &[])
}

fn run_once_with(program: &str, dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String> {
    let mut command = crate::platform::command(program);
    let out = command.current_dir(dir).args(args).envs(env.iter().copied()).output().with_context(|| format!("run {program}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!("{program} {}: {}", args.join(" "), err.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

// MUST KILL: rearchitect: update_stale runs a throwaway jj log to trigger run's stale retry; call workspace update-stale directly
pub fn update_stale(path: &Path) {
    let _ = run("jj", path, &["log", "-r", "@", "--no-graph", "-T", "''"]);
}

pub fn detect(path: &Path) -> Option<Vcs> {
    if !path.is_dir() {
        return None;
    }
    if run("jj", path, &["root", "--ignore-working-copy"]).is_ok() {
        return Some(Vcs::Jj);
    }
    if run("git", path, &["rev-parse", "--show-toplevel"]).is_ok() {
        return Some(Vcs::Git);
    }
    None
}

/// Whether `path` is a working copy its repo still knows. False when the directory is gone,
/// or when it outlived its registration: a forgotten jj workspace (`jj workspace forget`
/// keeps the files), a pruned git worktree (`.git` points nowhere). One `jj` / `git` call,
/// ~15 ms; `--ignore-working-copy` so a stale workspace still counts and nothing is snapshotted.
pub fn is_workspace(path: &Path) -> bool {
    if path.join(".jj").is_dir() {
        run_once("jj", path, &["log", "--ignore-working-copy", "-r", "@", "--no-graph", "-T", "''"]).is_ok()
    } else {
        path.join(".git").exists() && run_once("git", path, &["rev-parse", "--git-dir"]).is_ok()
    }
}

/// Uncommitted changes in the working copy at `path`. For jj the working copy is always a
/// commit, so "dirty" means `@` is not empty.
pub fn dirty(vcs: Vcs, path: &Path) -> Result<bool> {
    Ok(match vcs {
        Vcs::Git => !run("git", path, &["status", "--porcelain"])?.trim().is_empty(),
        Vcs::Jj => run("jj", path, &["log", "-r", "@", "--no-graph", "-T", "empty"])?.trim() != "true",
    })
}

pub fn branch(vcs: Vcs, path: &Path) -> Option<String> {
    let s = match vcs {
        Vcs::Git => run("git", path, &["branch", "--show-current"]).ok()?,
        Vcs::Jj => run("jj", path, &["log", "-r", "@", "--no-graph", "-T", "change_id.short()"]).ok()?,
    };
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

pub fn refs(vcs: Vcs, path: &Path) -> Vec<String> {
    let out = match vcs {
        Vcs::Git => run("git", path, &["for-each-ref", "--format=%(refname:short)", "refs/heads", "refs/tags"]),
        Vcs::Jj => run("jj", path, &["bookmark", "list", "--ignore-working-copy", "-T", "name ++ \"\\n\""]),
    };
    out.map(|s| s.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect()).unwrap_or_default()
}

/// Fetch what the repo's remote (`origin`) has that it doesn't, without waiting on a prompt for
/// a password or a host key.
pub fn fetch(vcs: Vcs, repo: &Path) -> Result<()> {
    let own_ssh = std::env::var_os("GIT_SSH_COMMAND").is_some() || run("git", repo, &["config", "--get", "core.sshCommand"]).is_ok();
    let mut env = vec![("GIT_TERMINAL_PROMPT", "0")];
    if !own_ssh {
        env.push(("GIT_SSH_COMMAND", "ssh -o BatchMode=yes"));
    }
    match vcs {
        Vcs::Git => run_with("git", repo, &["fetch", "origin"], &env),
        Vcs::Jj => run_with("jj", repo, &["git", "fetch"], &env),
    }
    .map(drop)
}

pub fn default_base(vcs: Vcs) -> &'static str {
    match vcs {
        Vcs::Git => "HEAD",
        Vcs::Jj => "@-",
    }
}

pub fn add_workspace(vcs: Vcs, repo: &Path, dest: &Path, thread_id: &str, base: Option<&str>) -> Result<()> {
    anyhow::ensure!(!dest.exists(), "{} already exists (a workspace kept on disk?); remove it first", dest.display());
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = workspace_name(thread_id);
    let dest_s = dest.to_string_lossy();
    let base = base.map(str::trim).filter(|b| !b.is_empty()).unwrap_or(default_base(vcs));
    // A worktree whose directory was deleted is still registered until pruned (a colocated
    // jj workspace is a git worktree too).
    let _ = run("git", repo, &["worktree", "prune"]);
    match vcs {
        Vcs::Git => {
            let exists = run("git", repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{name}")]).is_ok();
            if exists {
                run("git", repo, &["worktree", "add", &dest_s, &name])?;
            } else {
                run("git", repo, &["worktree", "add", "-b", &name, &dest_s, base])?;
            }
        }
        Vcs::Jj => {
            let _ = run("jj", repo, &["workspace", "forget", &name]);
            // jj makes the directory before it resolves `-r`: a bad base must not leave it behind.
            if let Err(e) = run("jj", repo, &["workspace", "add", "--name", &name, "-r", base, &dest_s]) {
                let _ = std::fs::remove_dir_all(dest);
                return Err(e);
            }
        }
    }
    Ok(())
}

pub fn remove_workspace(vcs: Vcs, repo: &Path, dest: &Path, thread_id: &str) -> Result<()> {
    let name = workspace_name(thread_id);
    match vcs {
        Vcs::Git => {
            let _ = run("git", repo, &["worktree", "remove", "--force", &dest.to_string_lossy()]);
        }
        Vcs::Jj => {
            let _ = run("jj", repo, &["workspace", "forget", &name]);
        }
    }
    if dest.exists() {
        std::fs::remove_dir_all(dest).with_context(|| format!("remove {}", dest.display()))?;
    }
    let _ = run("git", repo, &["worktree", "prune"]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        run("git", p, &["init", "-q", "-b", "main"]).unwrap();
        run("git", p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "init"]).unwrap();
        dir
    }

    #[test]
    fn git_workspace_lifecycle() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let repo = git_repo();
        assert_eq!(detect(repo.path()), Some(Vcs::Git));
        assert!(!dirty(Vcs::Git, repo.path()).unwrap());
        std::fs::write(repo.path().join("x"), "1").unwrap();
        assert!(dirty(Vcs::Git, repo.path()).unwrap());

        let ws = tempfile::tempdir().unwrap();
        let dest = ws.path().join("t");
        assert!(add_workspace(Vcs::Git, repo.path(), &dest, "0198-abcdef12", Some("nope")).is_err());
        assert!(!dest.exists());
        add_workspace(Vcs::Git, repo.path(), &dest, "0198-abcdef12", None).unwrap();
        assert_eq!(branch(Vcs::Git, &dest).as_deref(), Some("dirigent-abcdef12"));
        assert!(!dirty(Vcs::Git, &dest).unwrap());
        assert!(is_workspace(&dest));
        assert_eq!(refs(Vcs::Git, repo.path()), ["dirigent-abcdef12", "main"]);
        std::fs::remove_dir_all(&dest).unwrap();
        add_workspace(Vcs::Git, repo.path(), &dest, "0198-abcdef12", None).unwrap();
        assert!(dest.join(".git").exists());
        remove_workspace(Vcs::Git, repo.path(), &dest, "0198-abcdef12").unwrap();
        assert!(!dest.exists());
        assert!(run("git", repo.path(), &["rev-parse", "--verify", "refs/heads/dirigent-abcdef12"]).is_ok());
        remove_workspace(Vcs::Git, repo.path(), &dest, "0198-abcdef12").unwrap();
        assert!(!is_workspace(&dest));
        add_workspace(Vcs::Git, repo.path(), &dest, "0198-abcdef12", None).unwrap();
        std::fs::remove_file(dest.join(".git")).unwrap();
        assert!(!is_workspace(&dest));
        remove_workspace(Vcs::Git, repo.path(), &dest, "0198-abcdef12").unwrap();
        assert!(!dest.exists());
    }

    #[test]
    fn jj_workspace_lifecycle() {
        if Command::new("jj").arg("--version").output().is_err() {
            return;
        }
        let repo = git_repo();
        run("jj", repo.path(), &["git", "init", "--colocate"]).unwrap();
        assert_eq!(detect(repo.path()), Some(Vcs::Jj));
        assert!(!dirty(Vcs::Jj, repo.path()).unwrap());
        std::fs::write(repo.path().join("x"), "1").unwrap();
        assert!(dirty(Vcs::Jj, repo.path()).unwrap());

        let ws = tempfile::tempdir().unwrap();
        let dest = ws.path().join("t");
        assert!(add_workspace(Vcs::Jj, repo.path(), &dest, "0198-abcdef12", Some("nope")).is_err());
        add_workspace(Vcs::Jj, repo.path(), &dest, "0198-abcdef12", Some("main")).unwrap();
        assert!(dest.join(".jj").exists());
        assert!(!dirty(Vcs::Jj, &dest).unwrap());
        assert!(branch(Vcs::Jj, &dest).is_some());
        assert_eq!(refs(Vcs::Jj, repo.path()), ["main"]);
        std::fs::write(repo.path().join("README.md"), "moved").unwrap();
        run_once("jj", repo.path(), &["describe", "-m", "base"]).unwrap();
        run_once("jj", repo.path(), &["new"]).unwrap();
        run_once("jj", repo.path(), &["rebase", "-r", "dirigent-abcdef12@", "-d", "@-"]).unwrap();
        assert!(run_once("jj", &dest, &["log", "-r", "@", "-T", "''"]).unwrap_err().to_string().contains("stale"));
        assert!(!dirty(Vcs::Jj, &dest).unwrap());
        assert_eq!(std::fs::read_to_string(dest.join("README.md")).unwrap(), "moved");
        std::fs::remove_dir_all(&dest).unwrap();
        add_workspace(Vcs::Jj, repo.path(), &dest, "0198-abcdef12", None).unwrap();
        assert!(is_workspace(&dest));
        run_once("jj", repo.path(), &["workspace", "forget", "dirigent-abcdef12"]).unwrap();
        assert!(dest.is_dir());
        assert!(!is_workspace(&dest));
        remove_workspace(Vcs::Jj, repo.path(), &dest, "0198-abcdef12").unwrap();
        assert!(!dest.exists());
        assert!(!run("jj", repo.path(), &["workspace", "list"]).unwrap().contains("dirigent-abcdef12"));
    }

    fn clone_behind_origin() -> (tempfile::TempDir, std::path::PathBuf, String) {
        let dir = tempfile::tempdir().unwrap();
        let (origin, ours, theirs) = (dir.path().join("origin.git"), dir.path().join("ours"), dir.path().join("theirs"));
        let git = |dir: &Path, args: &[&str]| run("git", dir, &[&["-c", "user.name=t", "-c", "user.email=t@t"], args].concat()).unwrap();
        git(dir.path(), &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        git(dir.path(), &["clone", "-q", &origin.to_string_lossy(), "theirs"]);
        git(&theirs, &["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&theirs, &["push", "-q", "origin", "main"]);
        git(dir.path(), &["clone", "-q", &origin.to_string_lossy(), "ours"]);
        git(&theirs, &["commit", "-q", "--allow-empty", "-m", "for the sub-agent"]);
        git(&theirs, &["push", "-q", "origin", "HEAD:refs/heads/handoff"]);
        let commit = git(&theirs, &["rev-parse", "HEAD"]).trim().to_owned();
        (dir, ours, commit)
    }

    #[test]
    fn a_fetch_brings_a_pushed_commit_to_start_from() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let (dir, ours, commit) = clone_behind_origin();
        let dest = dir.path().join("ws");
        assert!(add_workspace(Vcs::Git, &ours, &dest, "0198-abcdef12", Some(&commit)).is_err());
        fetch(Vcs::Git, &ours).unwrap();
        add_workspace(Vcs::Git, &ours, &dest, "0198-abcdef12", Some(&commit)).unwrap();
        assert_eq!(run("git", &dest, &["rev-parse", "HEAD"]).unwrap().trim(), commit);

        if Command::new("jj").arg("--version").output().is_err() {
            return;
        }
        let (dir, ours, commit) = clone_behind_origin();
        run("jj", &ours, &["git", "init", "--colocate"]).unwrap();
        let dest = dir.path().join("ws");
        assert!(add_workspace(Vcs::Jj, &ours, &dest, "0198-abcdef12", Some(&commit)).is_err());
        fetch(Vcs::Jj, &ours).unwrap();
        add_workspace(Vcs::Jj, &ours, &dest, "0198-abcdef12", Some(&commit)).unwrap();
        assert_eq!(run("jj", &dest, &["log", "-r", "@-", "--no-graph", "-T", "commit_id"]).unwrap().trim(), commit);
    }

    #[test]
    fn not_a_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(detect(dir.path()), None);
        assert_eq!(detect(Path::new("/nonexistent/dir")), None);
        assert!(!is_workspace(dir.path()));
        assert!(!is_workspace(Path::new("/nonexistent/dir")));
    }
}
