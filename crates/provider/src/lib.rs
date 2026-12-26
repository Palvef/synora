//! Sync providers: the tools that actually move data.
//! Synora only orchestrates — rsync, two-stage-rsync, http, git, docker
//! and script do the work.
//!
//! Provider dispatch uses a concrete enum for the supported implementations.

pub mod docker;
pub mod git;
pub mod http;
pub mod rsync;
pub mod script;

use tokio::io::AsyncReadExt;

/// Spawn the child as its own process-group leader so the whole tree
/// (shell + grandchildren) can be killed on cancel.
/// Lightweight handle the engine provides; the provider attaches children.
pub trait CgroupScopeRef: Send + Sync {
    /// Open the membership file in the parent for race-free attachment
    /// before exec. Other scope implementations may attach by PID.
    fn open_procs(&self) -> Option<std::fs::File> {
        None
    }
    fn attach(&self, pid: u32);
}

/// Kills the child's process group if the owning future is dropped
/// (run timeout, task abort) — the explicit cancel paths kill and reap;
/// this guard covers every OTHER way a provider future can end, so no
/// sync process survives its run.
pub(crate) struct KillOnDrop(i32);

impl KillOnDrop {
    pub fn arm(child: &tokio::process::Child) -> Self {
        KillOnDrop(child.id().unwrap_or(0) as i32)
    }
    pub fn disarm(self) {
        std::mem::forget(self);
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.0 > 0 {
            unsafe {
                libc::kill(-self.0, libc::SIGKILL);
            }
        }
    }
}

pub(crate) fn spawn_group(
    cmd: &mut tokio::process::Command,
    ctx: &SyncContext,
) -> Result<(tokio::process::Child, KillOnDrop), ProviderError> {
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NEW_PROCESS_GROUP = 0x00000200; CREATE_BREAKAWAY_FROM_JOB =
        // 0x01000000. CREATE_BREAKAWAY_FROM_JOB alone is the safe default —
        // a new process group without a console is fine for tree killing.
        cmd.creation_flags(0x01000000);
    }
    if let Some(lock) = &ctx.storage_lock {
        use std::os::fd::AsRawFd;
        let fds: Vec<_> = lock.iter().map(AsRawFd::as_raw_fd).collect();
        // Only this run's locks survive exec. A worker crash must not unlock
        // storage while rsync or a shell child continues writing.
        unsafe {
            cmd.pre_exec(move || {
                for fd in &fds {
                    if libc::fcntl(*fd, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
    let mut attach_by_pid = ctx.cgroup.as_ref();
    #[cfg(target_os = "linux")]
    if let Some(procs) = attach_by_pid.and_then(|cg| cg.open_procs()) {
        use std::os::fd::AsRawFd;
        // The provider may fork before Command::spawn returns. Writing zero
        // moves the calling child into its scope before any provider code
        // runs. The descriptor is CLOEXEC and write(2) is async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                if libc::write(procs.as_raw_fd(), b"0".as_ptr().cast(), 1) != 1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        attach_by_pid = None;
    }
    let child = cmd
        .spawn()
        .map_err(|e| ProviderError::Spawn(e.to_string()))?;
    if let Some(pid) = child.id() {
        if let Some(cg) = attach_by_pid {
            cg.attach(pid);
        }
        if let Some(usage) = &ctx.usage {
            usage.lock().unwrap_or_else(|e| e.into_inner()).child_pgid = Some(pid);
        }
    }
    let guard = KillOnDrop::arm(&child);
    Ok((child, guard))
}

/// Kill the child's whole process tree and reap it.
/// Read one pipe to EOF, teeing into the run log. Memory keeps only the
/// last `MAX_BUF` bytes (the full stream lives in the log file).
const MAX_BUF: usize = 256 * 1024;

pub(crate) async fn read_pipe_tee(
    mut pipe: Option<tokio::process::ChildStdout>,
    log_file: &Option<std::path::PathBuf>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let Some(mut p) = pipe.take() else { return out };
    let mut buf = [0u8; 8192];
    loop {
        match p.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                tee_log(log_file, &buf[..n]).await;
                out.extend_from_slice(&buf[..n]);
                if out.len() > MAX_BUF {
                    let drop = out.len() - MAX_BUF;
                    out.drain(..drop);
                }
            }
            Err(_) => break,
        }
    }
    out
}

pub(crate) async fn read_pipe_tee_err(
    mut pipe: Option<tokio::process::ChildStderr>,
    log_file: &Option<std::path::PathBuf>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let Some(mut p) = pipe.take() else { return out };
    let mut buf = [0u8; 8192];
    loop {
        match p.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                tee_log(log_file, &buf[..n]).await;
                out.extend_from_slice(&buf[..n]);
                if out.len() > MAX_BUF {
                    let drop = out.len() - MAX_BUF;
                    out.drain(..drop);
                }
            }
            Err(_) => break,
        }
    }
    out
}

/// Append a chunk of child output to the run log (fire-and-forget; the
/// log is best-effort telemetry, not a sync point).
pub(crate) async fn tee_log(path: &Option<std::path::PathBuf>, data: &[u8]) {
    let Some(path) = path else { return };
    let path = path.clone();
    let data = data.to_vec();
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)
        {
            let _ = command_runner::log_tail::append(&mut file, &data);
        }
    })
    .await;
}

pub(crate) async fn kill_group(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id().unwrap_or(0) as i32;
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        // taskkill /T kills the tree; /F forces. Failures are fine — the
        // child may already be gone.
        let pid = child.id().unwrap_or(0);
        let _ = tokio::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await;
    }
    let _ = child.wait().await;
}

/// After `wait()` resolved: if a cancel raced us, the run is cancelled —
/// never treat a killed process as a normal exit.
pub(crate) async fn cancelled_after_wait(
    ctx: &SyncContext,
    child: &mut tokio::process::Child,
) -> Result<(), ProviderError> {
    if ctx.cancel.is_cancelled() {
        kill_group(child).await;
        return Err(ProviderError::Cancelled);
    }
    Ok(())
}

use std::path::PathBuf;
use synora_core::job::{ErrorKind, JobSpec};

/// Everything a provider needs for one run.
#[derive(Clone)]
pub struct SyncContext {
    pub storage_lock: Option<command_runner::StorageLocks>,
    pub run_id: String,
    pub job_name: String,
    pub upstream: Option<String>,
    pub storage: PathBuf,
    pub worker: Option<String>,
    /// Configured proxy and egress names, with resolved connection settings below.
    pub proxy: Option<String>,
    pub egress: Option<String>,
    /// Parsed job (provider-specific config, hooks, safety...).
    pub job: JobSpec,
    /// Cancel signal: providers must kill their child process on cancel
    /// (timeout / `synora stop`).
    pub cancel: tokio_util::sync::CancellationToken,
    /// Optional cgroup scope (user-requested resource limits): providers
    /// attach their child right after spawn.
    pub cgroup: Option<std::sync::Arc<dyn crate::CgroupScopeRef>>,
    /// Resolved proxy environment (empty = direct — mirror sync defaults to
    /// the machine's own network).
    pub proxy_env: Vec<(String, String)>,
    /// Resolved egress source bind address (rsync --address etc.).
    pub egress_address: Option<String>,
    /// Resolved address family for the connection: ipv4 | ipv6 | any.
    pub family: String,
    /// Shared usage sample sink. Every provider (docker stats, cgroup,
    /// or process sampler) writes here so the worker heartbeat and the
    /// run outcome can report live CPU / memory.
    pub usage: Option<UsageSink>,
    /// Run log file: providers tee their child's output here as it arrives
    /// (the tool's own output belongs in the run log, live).
    pub log_file: Option<std::path::PathBuf>,
    /// Image used to run git/script jobs on the worker. None/empty = native.
    pub scripts_image: Option<String>,
    /// Manager API URL as the worker sees it (`[worker].manager`).
    /// Injected as SYNORA_API; docker rewrites loopback to the bridge gateway.
    pub manager_url: Option<String>,
}

/// Live resource sample shared between a provider, the executor sampler
/// and the worker heartbeat.
#[derive(Debug, Clone, Copy, Default)]
pub struct ResourceUsage {
    pub memory_bytes: Option<u64>,
    pub cpu_seconds: Option<f64>,
    pub cpu_percent: Option<f64>,
    /// Instantaneous network bandwidth (bytes/sec). Docker NetIO, HTTP
    /// download counters, or child /proc socket bytes — never disk IO.
    pub bandwidth_bytes: Option<f64>,
    /// Process-group id of the spawned provider child (rsync/git/script).
    /// The executor sampler sums /proc RSS+CPU for this group.
    pub child_pgid: Option<u32>,
}

impl ResourceUsage {
    pub fn record(&mut self, memory_bytes: u64, cpu_seconds: f64, cpu_percent: Option<f64>) {
        self.memory_bytes = Some(self.memory_bytes.unwrap_or(0).max(memory_bytes));
        self.cpu_seconds = Some(cpu_seconds);
        if let Some(pct) = cpu_percent {
            self.cpu_percent = Some(pct);
        }
    }

    pub fn record_bandwidth(&mut self, bytes_per_sec: f64) {
        // Reject dt≈0 docker-stats spikes (TB/s). 20 GB/s is above any
        // 100GbE mirror path we run.
        if bytes_per_sec.is_finite() && (0.0..=20_000_000_000.0).contains(&bytes_per_sec) {
            self.bandwidth_bytes = Some(bytes_per_sec);
        }
    }
}

pub type UsageSink = std::sync::Arc<std::sync::Mutex<ResourceUsage>>;

/// Result of one provider run (size comes from the provider when it
/// knows it; from the script via SYNORA_SIZE=; else filesystem walk).
#[derive(Debug, Clone, Default)]
pub struct SyncResult {
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Provider-reported size in bytes (SYNORA_SIZE=, rsync --stats, ...).
    pub size_hint: Option<u64>,
    /// Provider-reported transferred bytes.
    pub bytes_transferred: Option<u64>,
    /// Human message (SYNORA_MESSAGE= or provider summary).
    pub message: Option<String>,
    /// Machine-readable status from the provider (SYNORA_STATUS=).
    /// A value other than success/success_with_warnings forces failure even with exit 0. `success` is
    /// advisory and never overrides a missing or non-zero process exit code.
    pub status: Option<String>,
}

/// Apply the common process-result contract used by script/docker providers
/// and by the engine's defensive final-status check.
///
/// Success requires both an allowed exit code and either no reported status or
/// `SYNORA_STATUS=success` / `success_with_warnings`. A status line can make an exit-0 process fail, but
/// can never turn a non-zero (or signal/no-code) exit into success.
pub fn process_result_is_success(
    exit_code: Option<i32>,
    reported_status: Option<&str>,
    allowed_nonzero_exit_codes: &[i32],
) -> bool {
    let status_ok = reported_status
        .map(|s| matches!(s, "success" | "success_with_warnings"))
        .unwrap_or(true);
    let exit_ok = match exit_code {
        Some(0) => true,
        Some(code) => allowed_nonzero_exit_codes.contains(&code),
        None => false,
    };
    status_ok && exit_ok
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("failed to start process: {0}")]
    Spawn(String),
    #[error("provider exited with {0}")]
    Exit(i32),
    #[error("provider timed out")]
    Timeout,
    #[error("cancelled by operator")]
    Cancelled,
    #[error("invalid provider config: {0}")]
    Config(String),
    #[error("provider failed: {0}")]
    Other(String),
}

impl ProviderError {
    /// Classify into the retry-relevant ErrorKind.
    pub fn kind(&self) -> ErrorKind {
        match self {
            ProviderError::Timeout => ErrorKind::Timeout,
            ProviderError::Config(_) | ProviderError::Spawn(_) => ErrorKind::ConfigError,
            _ => ErrorKind::ProviderError,
        }
    }
}

/// One of the concrete providers.
pub enum Provider {
    Rsync(rsync::RsyncProvider),
    TwoStageRsync(rsync::TwoStageRsyncProvider),
    Script(script::ScriptProvider),
    Docker(docker::DockerProvider),
    Git(git::GitProvider),
    Http(http::HttpProvider),
}

impl Provider {
    pub fn name(&self) -> &'static str {
        match self {
            Provider::Rsync(_) => "rsync",
            Provider::TwoStageRsync(_) => "two-stage-rsync",
            Provider::Script(_) => "script",
            Provider::Docker(_) => "docker",
            Provider::Git(_) => "git",
            Provider::Http(_) => "http",
        }
    }

    pub async fn sync(&self, ctx: &SyncContext) -> Result<SyncResult, ProviderError> {
        match self {
            Provider::Rsync(p) => p.sync(ctx).await,
            Provider::TwoStageRsync(p) => p.sync(ctx).await,
            Provider::Script(p) => p.sync(ctx).await,
            Provider::Docker(p) => p.sync(ctx).await,
            Provider::Git(p) => p.sync(ctx).await,
            Provider::Http(p) => p.sync(ctx).await,
        }
    }
}

/// Parse tunasync-style size lines from script output:
/// `Total size is 1.6G`, `size-sum: 12G`, `total size: 12 GiB`, `SYNORA_SIZE=123`.
pub fn parse_script_size(text: &str) -> Option<u64> {
    let mut last = None;
    for line in text.lines() {
        let raw = line.trim();
        if raw.is_empty() {
            continue;
        }
        if let Some(rest) = raw.strip_prefix("SYNORA_SIZE=") {
            if let Ok(v) = rest.trim().parse::<u64>() {
                last = Some(v);
            }
            continue;
        }
        let lower = raw.to_ascii_lowercase();
        for prefix in ["total size is", "size-sum:", "total size:"] {
            if let Some(rest) = lower.strip_prefix(prefix) {
                if let Some(v) = parse_iec_size(rest.trim()) {
                    last = Some(v);
                }
            }
        }
    }
    last
}

fn parse_iec_size(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    let mut parts = s.split_whitespace();
    let first = parts.next()?.trim();
    let tok = match parts.next() {
        Some(unit) => format!("{}{}", first, unit),
        None => first.to_string(),
    };
    let tok = tok.trim_end_matches("ib").trim_end_matches('b').to_string();
    if tok.is_empty() {
        return None;
    }
    let (num, mult) = match tok.chars().last()? {
        'k' => (&tok[..tok.len() - 1], 1024f64),
        'm' => (&tok[..tok.len() - 1], 1024f64 * 1024.0),
        'g' => (&tok[..tok.len() - 1], 1024f64 * 1024.0 * 1024.0),
        't' => (&tok[..tok.len() - 1], 1024f64 * 1024.0 * 1024.0 * 1024.0),
        'p' => (
            &tok[..tok.len() - 1],
            1024f64 * 1024.0 * 1024.0 * 1024.0 * 1024.0,
        ),
        _ => (tok.as_str(), 1.0),
    };
    let v: f64 = num.parse().ok()?;
    Some((v * mult).round() as u64)
}

/// Last `SYNORA_STATUS=` value in provider output.
pub fn parse_script_status(text: &str) -> Option<String> {
    let mut last = None;
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("SYNORA_STATUS=") {
            last = Some(rest.trim().to_string());
        }
    }
    last.filter(|s| !s.is_empty())
}

/// Phrases tunasync scripts print when the run actually failed, even if the
/// process later exited 0 (yum-sync.py used to do this).
pub fn script_reported_failure(text: &str) -> Option<&str> {
    const NEEDLES: &[&str] = &[
        "Failed YUM repos:",
        "Failed APT repos of",
        "==== SYNC yum FAILED",
        "==== SYNC docker-ce FAILED",
        "==== SYNC rustup FAILED",
        "git update failed with rc=",
        "SYNORA_STATUS=failure",
        "SYNORA_STATUS=failed",
        "local official proxy failed",
    ];
    text.lines()
        .find(|line| NEEDLES.iter().any(|needle| line.contains(needle)))
        .map(|line| {
            let line = line.trim();
            let end = line.char_indices().nth(512).map_or(line.len(), |(i, _)| i);
            &line[..end]
        })
}

/// Build the provider for a job.
pub fn build_provider(job: &JobSpec) -> Result<Provider, ProviderError> {
    match &job.provider {
        synora_core::ProviderConfig::Rsync { options, exclude } => {
            Ok(Provider::Rsync(rsync::RsyncProvider {
                options: options.clone(),
                exclude: exclude.clone(),
            }))
        }
        synora_core::ProviderConfig::Script { command, env } => {
            Ok(Provider::Script(script::ScriptProvider {
                command: command.clone(),
                env: env.clone(),
            }))
        }
        synora_core::ProviderConfig::Docker {
            image,
            options,
            env,
            volumes,
            keep_container,
            network,
            command,
        } => Ok(Provider::Docker(docker::DockerProvider {
            image: image.clone(),
            options: options.clone(),
            env: env.clone(),
            volumes: volumes.clone(),
            keep_container: *keep_container,
            network: network.clone(),
            command: command.clone(),
        })),
        synora_core::ProviderConfig::Git { branch } => Ok(Provider::Git(git::GitProvider {
            branch: branch.clone(),
        })),
        synora_core::ProviderConfig::TwoStageRsync {
            options,
            exclude,
            stage1_profile,
        } => Ok(Provider::TwoStageRsync(rsync::TwoStageRsyncProvider {
            options: options.clone(),
            exclude: exclude.clone(),
            stage1_profile: stage1_profile.clone(),
        })),
        synora_core::ProviderConfig::Http {
            parser,
            delete,
            warn_on_forbidden_files,
            threads,
            exclude,
        } => Ok(Provider::Http(http::HttpProvider {
            parser: parser.clone(),
            delete: *delete,
            warn_on_forbidden_files: *warn_on_forbidden_files,
            threads: *threads,
            exclude: exclude.clone(),
        })),
    }
}

#[cfg(test)]
mod result_tests {
    #[test]
    fn script_failure_preserves_exit_code_and_detail() {
        assert_eq!(
            super::script_reported_failure(
                "progress\ngit update failed with rc=124\n==== SYNC /data FAILED ===="
            ),
            Some("git update failed with rc=124")
        );
    }
    use super::process_result_is_success;

    #[test]
    fn reported_success_never_overrides_process_failure() {
        assert!(process_result_is_success(
            Some(0),
            Some("success_with_warnings"),
            &[]
        ));
        assert!(!process_result_is_success(
            Some(1),
            Some("success_with_warnings"),
            &[]
        ));
        assert!(!process_result_is_success(
            None,
            Some("success_with_warnings"),
            &[]
        ));
        assert!(!process_result_is_success(Some(1), Some("success"), &[]));
        assert!(!process_result_is_success(None, Some("success"), &[]));
    }

    #[test]
    fn reported_failure_overrides_exit_zero() {
        assert!(!process_result_is_success(Some(0), Some("failed"), &[]));
        assert!(process_result_is_success(Some(0), Some("success"), &[]));
        assert!(process_result_is_success(Some(0), None, &[]));
    }

    #[test]
    fn explicitly_allowed_nonzero_exit_still_requires_success_status() {
        assert!(process_result_is_success(Some(24), None, &[23, 24]));
        assert!(process_result_is_success(
            Some(24),
            Some("success"),
            &[23, 24]
        ));
        assert!(!process_result_is_success(
            Some(24),
            Some("failed"),
            &[23, 24]
        ));
    }
}
