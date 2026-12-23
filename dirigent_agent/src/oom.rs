use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const CGROUPS: &str = "/sys/fs/cgroup";
static COMMANDS: OnceLock<PathBuf> = OnceLock::new();

pub fn own_cgroup() -> Result<PathBuf> {
    let cgroups = std::fs::read_to_string("/proc/self/cgroup")?;
    let own = cgroups.lines().find_map(|line| line.strip_prefix("0::")).context("no cgroup v2 here")?;
    Ok(Path::new(CGROUPS).join(own.trim_start_matches('/')))
}

/// From now on each command runs in a cgroup of its own, which the kernel kills whole when the
/// memory for all of them is full.
pub fn isolate_commands() -> Result<()> {
    let own = own_cgroup()?;
    ensure!(own != Path::new(CGROUPS), "this process is in the root cgroup");
    // cgroup v2 lets a cgroup limit the ones inside it only while it holds no process itself.
    let root = own.parent().filter(|_| own.ends_with("service")).unwrap_or(&own);
    let (service, commands) = (root.join("service"), root.join("commands"));
    let _ = (std::fs::create_dir(&service), std::fs::create_dir(&commands));
    for pid in std::fs::read_to_string(root.join("cgroup.procs"))?.lines() {
        let _ = std::fs::write(service.join("cgroup.procs"), pid);
    }
    let meminfo = std::fs::read_to_string("/proc/meminfo")?;
    let total_kb = meminfo.lines().find_map(|line| line.strip_prefix("MemTotal:")?.trim().strip_suffix(" kB")?.parse::<u64>().ok());
    let limit = total_kb.context("no MemTotal")? * 1024 / 10 * 9;
    for (file, value) in [
        (root.join("cgroup.subtree_control"), "+memory".to_owned()),
        (commands.join("cgroup.subtree_control"), "+memory".to_owned()),
        (commands.join("memory.max"), limit.to_string()),
    ] {
        std::fs::write(&file, value).with_context(|| format!("write {}", file.display()))?;
    }
    // A kernel built without swap has no such file.
    let _ = std::fs::write(commands.join("memory.swap.max"), "0");
    let _ = COMMANDS.set(commands);
    Ok(())
}

pub(crate) fn command_cgroup(id: &str) -> Option<PathBuf> {
    let cgroup = COMMANDS.get()?.join(id);
    std::fs::create_dir(&cgroup).and_then(|()| std::fs::write(cgroup.join("memory.oom.group"), "1")).ok()?;
    Some(cgroup)
}

pub(crate) fn killed_whole(cgroup: &Path) -> Option<String> {
    let read = |file: &str| std::fs::read_to_string(cgroup.join(file)).unwrap_or_default();
    read("memory.events.local").lines().find_map(|line| line.strip_prefix("oom_kill ")).filter(|kills| *kills != "0")?;
    let peak = read("memory.peak").trim().parse().map(|bytes: f64| format!(", it used {:.1} GB", bytes / f64::from(1 << 30)));
    Some(format!(
        "Killed: out of memory{}. Nothing else was stopped. Run it again with less at once (fewer build jobs or test threads), or find \
         what makes it grow.",
        peak.unwrap_or_default()
    ))
}

/// Shell code that raises the `oom_score_adj` of the shell that runs it. The kernel counts a
/// process as using that many thousandths of the machine's memory more than it does when it
/// picks one to kill.
pub(crate) fn expendable_sh() -> Option<&'static str> {
    #[cfg(target_os = "linux")]
    {
        const ADJUST: i32 = 300;
        static SH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        SH.get_or_init(|| {
            let own: i32 = std::fs::read_to_string("/proc/self/oom_score_adj").ok()?.trim().parse().ok()?;
            Some(format!("{{ echo {} >/proc/self/oom_score_adj; }} 2>/dev/null", (own + ADJUST).min(1000)))
        })
        .as_deref()
    }
    #[cfg(not(target_os = "linux"))]
    None
}

pub(crate) fn cgroup_kills() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        static EVENTS: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
        let events = EVENTS.get_or_init(|| Some(own_cgroup().ok()?.join("memory.events")));
        let events = std::fs::read_to_string(events.as_ref()?).ok()?;
        events.lines().find_map(|line| line.strip_prefix("oom_kill "))?.trim().parse().ok()
    }
    #[cfg(not(target_os = "linux"))]
    None
}
