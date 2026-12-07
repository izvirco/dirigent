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
        let events = EVENTS.get_or_init(|| {
            let cgroups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
            let own = cgroups.lines().find_map(|line| line.strip_prefix("0::"))?;
            Some(std::path::Path::new("/sys/fs/cgroup").join(own.trim_start_matches('/')).join("memory.events"))
        });
        let events = std::fs::read_to_string(events.as_ref()?).ok()?;
        events.lines().find_map(|line| line.strip_prefix("oom_kill "))?.trim().parse().ok()
    }
    #[cfg(not(target_os = "linux"))]
    None
}
