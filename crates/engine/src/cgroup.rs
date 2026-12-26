//! cgroup v2 scopes for provider subprocesses. With systemd delegation the
//! worker and its run scopes occupy separate leaves of the service cgroup.

use std::path::{Path, PathBuf};

pub struct CgroupScope {
    path: PathBuf,
}

impl CgroupScope {
    /// Create the scope. Returns None when cgroups are unavailable/not
    /// writable — limits are then simply not enforced (warned by the caller).
    pub fn create(
        base: &Path,
        job: &str,
        run_id: &str,
        memory_limit: Option<u64>,
        cpu_limit: Option<f64>,
    ) -> Option<CgroupScope> {
        if !is_cgroup_v2() {
            return None;
        }
        let short = run_id.get(..8).unwrap_or(run_id);
        let path = base.join(format!("{job}-{short}"));
        std::fs::create_dir_all(&path).ok()?;
        if let Some(mem) = memory_limit {
            if let Err(error) = std::fs::write(path.join("memory.max"), mem.to_string()) {
                tracing::warn!(job, %error, "could not apply cgroup memory limit");
            }
        }
        if let Some(cpu) = cpu_limit {
            // cpu.max: "QUOTA PERIOD" in microseconds; period fixed at 100ms.
            let quota = (cpu * 100_000.0) as u64;
            if let Err(error) = std::fs::write(path.join("cpu.max"), format!("{quota} 100000")) {
                tracing::warn!(job, %error, "could not apply cgroup CPU limit");
            }
        }
        Some(CgroupScope { path })
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    /// Move the child (and, via inheritance, everything it forks) into the
    /// scope. Must run right after spawn, before the child forks workers.
    pub fn attach(&self, pid: u32) -> std::io::Result<()> {
        std::fs::write(self.path.join("cgroup.procs"), pid.to_string())?;
        Ok(())
    }

    /// Peak memory (current usage on older kernels) and cumulative CPU seconds.
    pub fn usage(&self) -> Option<(u64, f64)> {
        let mem = std::fs::read_to_string(self.path.join("memory.peak"))
            .or_else(|_| std::fs::read_to_string(self.path.join("memory.current")))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()?;
        let cpu_usec = std::fs::read_to_string(self.path.join("cpu.stat"))
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("usage_usec "))
                    .and_then(|v| v.trim().parse::<u64>().ok())
            })
            .unwrap_or(0);
        Some((mem, cpu_usec as f64 / 1_000_000.0))
    }

    /// Remove the scope. Children must have exited; rmdir fails if busy —
    /// that is fine (a leftover scope is harmless; the next run reuses the
    /// name and overwrites limits).
    pub fn cleanup(&self) {
        let _ = std::fs::remove_dir(&self.path);
    }
}

fn is_cgroup_v2() -> bool {
    // cgroup v2 unified hierarchy: the controllers file exists at the root.
    Path::new("/sys/fs/cgroup/cgroup.controllers").exists()
}

// DelegateSubgroup puts the worker in a leaf. Its empty service parent can
// enable domain controllers for the worker and each job. Never climb out of
// a standalone process's cgroup or into a system slice.
fn scope_base(current: &Path) -> &Path {
    if current.ends_with("synora-supervisor") {
        if let Some(parent) = current
            .parent()
            .filter(|p| p.extension().is_some_and(|ext| ext == "service"))
        {
            return parent;
        }
    }
    current
}

pub fn current_cgroup_dir() -> Option<PathBuf> {
    let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let rel = text.lines().find_map(|l| l.strip_prefix("0::"))?;
    let rel = rel.trim().trim_start_matches('/');
    let dir = if rel.is_empty() {
        PathBuf::from("/sys/fs/cgroup")
    } else {
        PathBuf::from("/sys/fs/cgroup").join(rel)
    };
    let base = scope_base(&dir);
    if !base.is_dir() {
        return None;
    }
    if base != dir {
        let control = base.join("cgroup.subtree_control");
        let enabled = std::fs::read_to_string(&control).unwrap_or_default();
        for name in ["memory", "cpu"] {
            if !enabled.split_ascii_whitespace().any(|c| c == name) {
                if let Err(error) = std::fs::write(&control, format!("+{name}")) {
                    tracing::warn!(controller = name, %error, "cannot enable delegated cgroup controller");
                }
            }
        }
    }
    Some(base.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_use_the_delegated_unit_only_for_its_supervisor() {
        let unit = Path::new("/sys/fs/cgroup/system.slice/synora-worker.service");
        assert_eq!(scope_base(&unit.join("synora-supervisor")), unit);
        for path in [
            unit.to_owned(),
            unit.join("other"),
            PathBuf::from("/sys/fs/cgroup/other.slice/synora-supervisor"),
            PathBuf::from("/sys/fs/cgroup/synora-supervisor"),
        ] {
            assert_eq!(scope_base(&path), path);
        }
    }

    #[test]
    fn finished_child_reports_peak_memory_even_after_rss_is_released() {
        let dir = std::env::temp_dir().join(synora_core::RunId::new().to_string());
        std::fs::create_dir(&dir).unwrap();
        let scope = CgroupScope { path: dir.clone() };
        std::fs::write(dir.join("cpu.stat"), "usage_usec 500000\n").unwrap();
        std::fs::write(dir.join("memory.current"), "1234").unwrap();
        assert_eq!(scope.usage(), Some((1234, 0.5)));
        std::fs::write(dir.join("memory.peak"), "8192").unwrap();
        assert_eq!(scope.usage(), Some((8192, 0.5)));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
