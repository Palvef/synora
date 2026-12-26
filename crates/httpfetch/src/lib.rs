//! HTTP mirror sync: diff an upstream directory listing against
//! local storage by size (mtime as a tiebreaker when the listing carries
//! timestamps), download what changed, optionally delete what vanished
//! upstream. Planning is parser-driven ([`parser`] crate) and yields a
//! [`Plan`]; [`Fetcher::execute`] runs it concurrently with a cancel token.
//!
//! Missing downloaded files are warnings; other transfer errors fail the run. Incomplete
//! listings also fail the run; destructive deletes are suppressed after any
//! transfer/planning failure. Successful files are retained for the next retry.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};

use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

/// Upper bound on index entries visited while planning, so a hostile or
/// runaway index can't spin the planner forever.
// Large upstreams such as download.postgresql.org exceed 200k entries. Keep
// a defensive ceiling, but high enough to finish a real distribution tree.
const MAX_ENTRIES: usize = 1_000_000;
// Cap each directory index before parsing, including chunked responses. Package
// payloads are streamed to disk independently and do not have this limit.
const MAX_LISTING_BYTES: usize = 64 * 1024 * 1024;
const METADATA_BATCH: usize = 256;
/// Hard cap on recursion depth even when the caller asks for more.
const MAX_DEPTH: u32 = 16;
/// Default max concurrent downloads during [`Fetcher::execute`]; override
/// per fetcher via [`Fetcher::with_threads`] (tunasync
/// `TUNASYNC_TSUMUGU_THREADS`).
pub const DEFAULT_THREADS: usize = 5;
/// Connection and idle-read timeouts. A total 30-second request deadline made
/// every large package fail even while bytes were still arriving.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Live progress lines are appended at most this often (per-run log noise cap).
const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

fn synora_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

fn synora_rate(bytes: u64, elapsed_secs: f64) -> String {
    let bytes_per_second = if elapsed_secs > 0.0 {
        bytes as f64 / elapsed_secs
    } else {
        0.0
    };
    format!("{}/s", synora_size(bytes_per_second.max(0.0) as u64))
}

/// Append a progress line to the run log (fire-and-forget; best-effort).
fn append_log(log_file: Option<&std::path::Path>, line: &str) {
    let Some(path) = log_file else { return };
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let remaining = (16 * 1024 * 1024u64)
            .saturating_sub(f.metadata().map(|m| m.len()).unwrap_or(u64::MAX))
            as usize;
        let text = format!("{line}\n");
        let _ = f.write_all(&text.as_bytes()[..text.len().min(remaining)]);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("http error: {0}")]
    Http(String),
    #[error("http status {0}")]
    HttpStatus(u16),
    #[error("io error: {0}")]
    Io(String),
    #[error("cancelled")]
    Cancelled,
}

impl From<reqwest::Error> for FetchError {
    fn from(e: reqwest::Error) -> Self {
        match e.status() {
            Some(status) => FetchError::HttpStatus(status.as_u16()),
            None => FetchError::Http(e.to_string()),
        }
    }
}

impl From<std::io::Error> for FetchError {
    fn from(e: std::io::Error) -> Self {
        FetchError::Io(e.to_string())
    }
}

#[derive(Debug, Clone, Default)]
pub struct FetchStats {
    pub downloaded_bytes: u64,
    pub files_downloaded: u32,
    pub files_deleted: u32,
    /// Local symlinks created (or left in place because they already
    /// pointed at the right target).
    pub files_symlinked: u32,
    /// Files skipped after a per-file failure (download error, timeout,
    /// failed delete). Each increments `files_failed` or `files_warned`.
    pub files_skipped: u32,
    /// Fatal transfer, listing, or local filesystem errors.
    pub files_failed: u32,
    /// Downloaded files missing upstream (404/410), without a fatal error.
    pub files_warned: u32,
    /// Bounded diagnostic paths, independent of rolling progress log lines.
    pub warning_paths: Vec<String>,
    /// Sum of remote sizes of every regular file in the listing (the
    /// repository size), whether or not it needs downloading. `None` when
    /// any remote file's size was unknown.
    pub total_size_hint: Option<u64>,
    /// Per-file detail lines (downloaded/skipped/deleted) for run logs.
    pub log_lines: Vec<String>,
}

impl FetchStats {
    fn record_log(&mut self, line: String) {
        if self.log_lines.len() < 2048 {
            self.log_lines.push(line);
        }
    }
}

/// A planned sync: what to download (url → destination), what to delete,
/// and which local symlinks to (re)create (destination → link target).
#[derive(Debug, Default)]
pub struct Plan {
    pub downloads: Vec<(String, PathBuf)>,
    pub deletes: Vec<PathBuf>,
    delete_dirs: Vec<PathBuf>,
    pub symlinks: Vec<(PathBuf, String)>,
    /// Exact RPM manifests fetched while planning, published only after payloads succeed.
    manifests: Vec<(PathBuf, Vec<u8>)>,
    // Planning internals feeding `total_size_hint`; not part of the public
    // shape so users can't fake a hint.
    size_sum: u64,
    size_unknown: bool,
    total_size_hint: Option<u64>,
    /// True when the listing was truncated or a subdirectory failed — deletes
    /// must not run against a partial remote set.
    incomplete: bool,
}

#[derive(Debug)]
struct DirectoryWork {
    url: String,
    rel: String,
    depth: u32,
    root: bool,
}

type DownloadSuccess = (u64, String, PathBuf, std::time::Duration);
type DownloadFailure = (FetchError, String, PathBuf, std::time::Duration);

struct ExcludePattern {
    prefix: String,
    glob: Option<glob::Pattern>,
}

/// HTTP fetcher: a reqwest client with rustls, redirects followed (max 10),
/// no proxy by default, a 30 s connect timeout plus 120 s idle-read timeout,
/// and up to `threads` concurrent downloads.
pub struct Fetcher {
    client: reqwest::Client,
    threads: usize,
    /// Root-relative path prefixes that are neither crawled/downloaded nor
    /// considered by `delete`. Leading/trailing slashes are ignored.
    excludes: Vec<ExcludePattern>,
    warn_on_forbidden_files: bool,
    byte_counter: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
}

impl Fetcher {
    pub fn new() -> Result<Self, FetchError> {
        Self::with_proxy(None)
    }

    /// Build a client with an explicit proxy URL (`http://[user:pass@]host:port`)
    /// when given — the manager-dispatched egress path — and no proxy otherwise.
    pub fn with_proxy(proxy: Option<&str>) -> Result<Self, FetchError> {
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(10))
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT);
        builder = match proxy {
            Some(url) if url.to_ascii_lowercase().starts_with("socks") => {
                return Err(FetchError::Http(
                    "SOCKS proxies are not supported by the HTTP provider; the manager must dispatch the HTTP CONNECT expose (cf-warp)".into(),
                ));
            }
            Some(url) => builder
                .proxy(reqwest::Proxy::all(url).map_err(|e| FetchError::Http(e.to_string()))?),
            None => builder.no_proxy(),
        };
        Ok(Self {
            client: builder.build()?,
            threads: DEFAULT_THREADS,
            excludes: Vec::new(),
            warn_on_forbidden_files: false,
            byte_counter: None,
        })
    }

    /// Override max concurrent downloads (tunasync `TUNASYNC_TSUMUGU_THREADS`).
    /// `0` is clamped to 1 — a zero-permit semaphore would deadlock.
    pub fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads.max(1);
        self
    }

    /// Exclude root-relative path prefixes or glob patterns from traversal and deletion.
    /// Globs match complete path components; matching a directory excludes descendants.
    /// `/repos/yum/` and `repos/yum` are equivalent and match the directory
    /// itself plus every descendant.
    pub fn with_excludes(mut self, excludes: Vec<String>) -> Self {
        self.excludes = excludes
            .into_iter()
            .map(|value| value.trim_matches('/').to_string())
            .filter(|value| !value.is_empty())
            .map(|prefix| ExcludePattern {
                glob: glob::Pattern::new(&prefix).ok(),
                prefix,
            })
            .collect();
        self
    }

    /// Treat an inaccessible noncritical payload as a warning, never a failed listing.
    pub fn with_forbidden_file_warnings(mut self, enabled: bool) -> Self {
        self.warn_on_forbidden_files = enabled;
        self
    }

    /// Live downloaded-byte counter for the worker bandwidth sampler.
    pub fn with_byte_counter(
        mut self,
        counter: std::sync::Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        self.byte_counter = Some(counter);
        self
    }

    /// Recursively fetch the index from `base_url` with the given parser and
    /// compare each remote entry against local files by size (mtime when the
    /// parser provided `modified` and the local mtime matches it — size-only
    /// is the documented lazy default). Missing/size-changed files are
    /// planned for download; when `delete` is true, local files absent from
    /// the index are planned for deletion. Dir entries recurse by appending
    /// the entry path to `base_url`. Fails only if the base index itself is
    /// unreachable; a broken subdirectory listing is warned about and
    /// skipped.
    pub async fn plan(
        &self,
        base_url: &str,
        parser_name: &str,
        storage: &Path,
        delete: bool,
        depth: u32,
        log_file: Option<&Path>,
    ) -> Result<Plan, FetchError> {
        self.plan_inner(
            base_url,
            parser_name,
            storage,
            delete,
            depth,
            log_file,
            &CancellationToken::new(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn plan_inner(
        &self,
        base_url: &str,
        parser_name: &str,
        storage: &Path,
        delete: bool,
        depth: u32,
        log_file: Option<&Path>,
        cancel: &CancellationToken,
    ) -> Result<Plan, FetchError> {
        let parser: Box<dyn parser::IndexParser> = parser::parser_for(parser_name)
            .ok_or_else(|| FetchError::Http(format!("unknown index parser `{parser_name}`")))?;
        let mut plan = Plan::default();
        let mut remote = HashSet::new();
        let mut pending = VecDeque::from([DirectoryWork {
            url: base_url.to_string(),
            rel: String::new(),
            depth: depth.min(MAX_DEPTH),
            root: true,
        }]);
        let mut listings = tokio::task::JoinSet::new();
        let listing_concurrency = self.threads.clamp(1, 64);
        let mut seen = 0usize;
        let mut dirs = 0usize;
        let mut listing_failed = false;
        let mut entry_cap_reached = false;
        let started = tokio::time::Instant::now();
        let mut last_report = started;

        loop {
            while listings.len() < listing_concurrency {
                let Some(work) = pending.pop_front() else {
                    break;
                };
                let client = self.client.clone();
                let task_cancel = cancel.clone();
                listings.spawn(async move {
                    let manifest = work.url.trim_end_matches('/').ends_with("/repodata");
                    let fetch_url = if manifest {
                        join_slash(&work.url, "repomd.xml")
                            .trim_end_matches('/')
                            .to_string()
                    } else {
                        work.url.clone()
                    };
                    let result = get_listing(&client, &fetch_url, &task_cancel).await;
                    (work, result)
                });
            }
            if listings.is_empty() {
                break;
            }
            let joined = tokio::select! {
                joined = listings.join_next() => joined,
                _ = cancel.cancelled() => {
                    listings.abort_all();
                    return Err(FetchError::Cancelled);
                }
            };
            let Some(joined) = joined else { break };
            let (work, body) = match joined {
                Ok(result) => result,
                Err(e) => {
                    listing_failed = true;
                    plan.incomplete = true;
                    tracing::warn!("listing task failed: {e}");
                    continue;
                }
            };
            dirs += 1;
            let body = match body {
                Ok(body) => body,
                Err(FetchError::Cancelled) => {
                    listings.abort_all();
                    return Err(FetchError::Cancelled);
                }
                Err(e) if work.root => {
                    listings.abort_all();
                    return Err(e);
                }
                Err(e) => {
                    tracing::warn!("listing {} failed: {e}", work.url);
                    append_log(
                        log_file,
                        &format!("planning: listing {} failed: {e}", work.url),
                    );
                    listing_failed = true;
                    plan.incomplete = true;
                    continue;
                }
            };

            let entries = if work.url.trim_end_matches('/').ends_with("/repodata") {
                let entries = rpm_manifest_entries(&body)?;
                let rel = if work.rel.is_empty() {
                    "repomd.xml".to_string()
                } else {
                    format!("{}/repomd.xml", work.rel.trim_end_matches('/'))
                };
                plan.manifests.push((storage.join(&rel), body));
                remote.insert(rel.into_boxed_str());
                append_log(
                    log_file,
                    &format!(
                        "planning: {} uses repomd.xml ({} current metadata files)",
                        work.url,
                        entries.len()
                    ),
                );
                entries
            } else {
                let entries = parser.parse(&body);
                drop(body);
                entries
            };
            let mut files = Vec::new();
            for entry in entries {
                if seen >= MAX_ENTRIES {
                    tracing::warn!("index entry cap ({MAX_ENTRIES}) reached at {}", work.url);
                    append_log(
                        log_file,
                        &format!("planning: entry cap {MAX_ENTRIES} reached at {}", work.url),
                    );
                    plan.incomplete = true;
                    pending.clear();
                    listings.abort_all();
                    entry_cap_reached = true;
                    break;
                }
                if !is_safe_rel(&entry.path) {
                    tracing::warn!(
                        "skipping unsafe entry path `{}` at {}",
                        entry.path,
                        work.url
                    );
                    continue;
                }
                let rel = if work.rel.is_empty() {
                    entry.path.clone()
                } else {
                    format!("{}/{}", work.rel, entry.path)
                };
                let rel_key = rel.trim_end_matches('/');
                if is_excluded(rel_key, &self.excludes) {
                    continue;
                }
                seen += 1;
                // Some upstream index builders repeat anchors for the same file.
                // Scheduling both races on the shared .partial destination.
                if !remote.insert(Box::from(rel_key)) {
                    continue;
                }
                match entry.kind {
                    parser::EntryKind::Dir => {
                        if work.depth == 0 {
                            plan.incomplete = true;
                            continue;
                        }
                        pending.push_back(DirectoryWork {
                            url: join_slash(&work.url, &entry.path),
                            rel: rel_key.to_owned(),
                            depth: work.depth - 1,
                            root: false,
                        });
                    }
                    parser::EntryKind::File => {
                        match entry.size {
                            Some(size) => plan.size_sum += size,
                            None => plan.size_unknown = true,
                        }
                        files.push((entry, storage.join(rel)));
                        if files.len() == METADATA_BATCH {
                            plan_files(&mut plan, &work.url, std::mem::take(&mut files), cancel)
                                .await?;
                        }
                    }
                    parser::EntryKind::Symlink => {
                        let target = match entry.symlink_target.as_deref() {
                            Some(target) if is_safe_rel(target) => target.to_string(),
                            _ => entry.path.trim_end_matches('/').to_string(),
                        };
                        plan.symlinks.push((storage.join(rel_key), target));
                    }
                }
            }
            if !files.is_empty() {
                plan_files(&mut plan, &work.url, files, cancel).await?;
            }

            if entry_cap_reached {
                break;
            }

            if last_report.elapsed() >= PROGRESS_INTERVAL {
                last_report = tokio::time::Instant::now();
                let elapsed = started.elapsed().as_secs_f64().max(0.001);
                append_log(
                    log_file,
                    &format!(
                        "planning: {dirs} directories, {seen} entries, {} downloads in {:.1}s ({:.0} entries/s, {} active, {} queued; last {})",
                        plan.downloads.len(),
                        elapsed,
                        seen as f64 / elapsed,
                        listings.len(),
                        pending.len(),
                        work.url
                    ),
                );
            }
        }
        append_log(
            log_file,
            &format!(
                "planning complete: {dirs} directories, {seen} entries, {} downloads in {:.1}s",
                plan.downloads.len(),
                started.elapsed().as_secs_f64()
            ),
        );
        if delete && listing_failed {
            return Err(FetchError::Http(
                "subdirectory listing failed; refusing delete to avoid wiping the mirror".into(),
            ));
        }
        if delete && plan.incomplete {
            tracing::warn!(
                "listing incomplete (entry/depth cap); skipping deletes for {}",
                storage.display()
            );
        } else if delete {
            (plan.deletes, plan.delete_dirs) =
                local_extras(storage, &remote, &self.excludes).await?;
        }
        plan.total_size_hint = if plan.size_unknown {
            None
        } else {
            Some(plan.size_sum)
        };
        Ok(plan)
    }

    /// Execute a plan concurrently (up to `self.threads` in-flight) with a
    /// cancel token. Each file downloads to
    /// `dest.partial` then renames into place. Missing optional files produce
    /// warnings; transfer, integrity, and listing failures are recorded separately
    /// for the provider verdict. Incomplete transfers suppress cleanup. Symlinks
    /// are applied after downloads; cancellation aborts execution.
    pub async fn execute(
        &self,
        plan: &Plan,
        cancel: &CancellationToken,
        log_file: Option<&std::path::Path>,
    ) -> Result<FetchStats, FetchError> {
        if cancel.is_cancelled() {
            return Err(FetchError::Cancelled);
        }
        let mut stats = FetchStats {
            total_size_hint: plan.total_size_hint,
            files_failed: u32::from(plan.incomplete),
            ..FetchStats::default()
        };
        if plan.incomplete {
            let line = "ERROR incomplete directory listing; mirror integrity cannot be established";
            append_log(log_file, line);
            stats.record_log(line.into());
        }
        let transfer_counter = self
            .byte_counter
            .clone()
            .unwrap_or_else(|| std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)));
        transfer_counter.store(0, std::sync::atomic::Ordering::Relaxed);
        let transfer_started = tokio::time::Instant::now();
        let mut last_report_at = transfer_started;
        let mut last_report_bytes = 0u64;
        let mut progress_tick = tokio::time::interval(PROGRESS_INTERVAL);
        progress_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        progress_tick.tick().await;
        append_log(
            log_file,
            &format!(
                "transfer starting: {} downloads, {} deletes, {} symlinks, {} concurrent requests",
                plan.downloads.len(),
                plan.deletes.len(),
                plan.symlinks.len(),
                self.threads
            ),
        );
        let mut remaining = plan.downloads.iter().cloned();
        let mut in_flight: tokio::task::JoinSet<Result<DownloadSuccess, DownloadFailure>> =
            tokio::task::JoinSet::new();
        let spawn_one = |set: &mut tokio::task::JoinSet<_>, url: String, dest: PathBuf| {
            append_log(
                log_file,
                &format!("downloading {url} -> {}", dest.display()),
            );
            let client = self.client.clone();
            let cancel = cancel.clone();
            let counter = transfer_counter.clone();
            set.spawn(async move {
                let started = std::time::Instant::now();
                match download_one(&client, &url, &dest, &cancel, Some(counter.as_ref())).await {
                    Ok(bytes) => Ok((bytes, url, dest, started.elapsed())),
                    Err(error) => Err((error, url, dest, started.elapsed())),
                }
            });
        };
        for _ in 0..self.threads {
            match remaining.next() {
                Some((url, dest)) => spawn_one(&mut in_flight, url, dest),
                None => break,
            }
        }
        // Single-file failures must not sink the whole sync: warn (done in
        // download_one) and carry on; only cancellation aborts. At most
        // `threads` tasks exist at once (not one task per file).
        let mut cancelled = false;
        while !in_flight.is_empty() {
            let joined = tokio::select! {
                joined = in_flight.join_next() => joined,
                _ = progress_tick.tick() => {
                    let now = tokio::time::Instant::now();
                    let live_bytes = transfer_counter.load(std::sync::atomic::Ordering::Relaxed);
                    let interval = now.duration_since(last_report_at).as_secs_f64().max(0.001);
                    let interval_bytes = live_bytes.saturating_sub(last_report_bytes);
                    append_log(
                        log_file,
                        &format!(
                            "transfer progress: {} complete, {} active, {} queued; {} received, current {}, average {}; {} failed",
                            stats.files_downloaded,
                            in_flight.len(),
                            remaining.len(),
                            synora_size(live_bytes),
                            synora_rate(interval_bytes, interval),
                            synora_rate(live_bytes, transfer_started.elapsed().as_secs_f64()),
                            stats.files_failed
                        ),
                    );
                    last_report_at = now;
                    last_report_bytes = live_bytes;
                    continue;
                }
                _ = cancel.cancelled(), if !cancelled => {
                    cancelled = true;
                    continue;
                }
            };
            let Some(joined) = joined else { break };
            match joined {
                Ok(Ok((bytes, url, dest, elapsed))) => {
                    stats.downloaded_bytes += bytes;
                    stats.files_downloaded += 1;
                    let line = format!(
                        "downloaded {url} -> {} ({}, {:.2}s, {})",
                        dest.display(),
                        synora_size(bytes),
                        elapsed.as_secs_f64(),
                        synora_rate(bytes, elapsed.as_secs_f64())
                    );
                    append_log(log_file, &line);
                    stats.record_log(line);
                }
                Ok(Err((FetchError::Cancelled, _, _, _))) => cancelled = true,
                Ok(Err((e, url, dest, elapsed))) => {
                    stats.files_skipped += 1;
                    let critical = is_critical_metadata(&dest);
                    let warning = !critical
                        && (matches!(e, FetchError::HttpStatus(404 | 410))
                            || (self.warn_on_forbidden_files
                                && matches!(e, FetchError::HttpStatus(403))));
                    if warning {
                        stats.files_warned += 1;
                        if stats.warning_paths.len() < 100 {
                            stats.warning_paths.push(dest.display().to_string());
                        }
                    } else {
                        stats.files_failed += 1;
                    }
                    let line = format!(
                        "{} {url} -> {} after {:.2}s: {e}",
                        if warning {
                            "WARNING unavailable file"
                        } else {
                            "ERROR skipped file"
                        },
                        dest.display(),
                        elapsed.as_secs_f64()
                    );
                    append_log(log_file, &line);
                    stats.record_log(line);
                }
                Err(_) if cancelled => {}
                Err(error) => {
                    tracing::warn!("download task panicked");
                    stats.files_skipped += 1;
                    stats.files_failed += 1;
                    append_log(
                        log_file,
                        &format!("skipped download: worker task failed: {error}"),
                    );
                }
            }
            if stats.log_lines.len() > 256 {
                let drop_n = stats.log_lines.len() - 256;
                stats.log_lines.drain(0..drop_n);
            }
            if !cancelled {
                if let Some((url, dest)) = remaining.next() {
                    spawn_one(&mut in_flight, url, dest);
                }
            }
        }
        let live_bytes = transfer_counter.load(std::sync::atomic::Ordering::Relaxed);
        append_log(
            log_file,
            &format!(
                "transfer complete: {} files, {} stored, {} received in {:.1}s (average {}), {} failed",
                stats.files_downloaded,
                synora_size(stats.downloaded_bytes),
                synora_size(live_bytes),
                transfer_started.elapsed().as_secs_f64(),
                synora_rate(live_bytes, transfer_started.elapsed().as_secs_f64()),
                stats.files_failed
            ),
        );
        if cancelled {
            return Err(FetchError::Cancelled);
        }
        // Never re-fetch repomd here: the upstream may have changed since planning.
        // Publish the exact generation whose referenced metadata was downloaded.
        if stats.files_failed == 0 && stats.files_warned == 0 {
            for (dest, body) in &plan.manifests {
                if cancel.is_cancelled() {
                    return Err(FetchError::Cancelled);
                }
                if has_symlink_ancestor(dest) {
                    return Err(FetchError::Io("manifest path contains symlink".into()));
                }
                if let Some(parent) = dest.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                let temporary = dest.with_extension("xml.partial");
                tokio::fs::write(&temporary, body).await?;
                tokio::fs::rename(&temporary, dest).await?;
                stats.files_downloaded += 1;
                stats.downloaded_bytes += body.len() as u64;
            }
        }
        let allow_deletes = stats.files_failed == 0 && stats.files_warned == 0;
        for path in plan.deletes.iter().filter(|_| allow_deletes) {
            if cancel.is_cancelled() {
                return Err(FetchError::Cancelled);
            }
            if let Err(e) = tokio::fs::remove_file(path).await {
                tracing::warn!(
                    "skipping failed delete of {}: {}",
                    path.display(),
                    error_chain(&e)
                );
                stats.files_skipped += 1;
                stats.files_failed += 1;
                stats.record_log(format!(
                    "skipped delete of {}: {}",
                    path.display(),
                    error_chain(&e)
                ));
                continue;
            }
            stats.files_deleted += 1;
            stats.record_log(format!("deleted {}", path.display()));
        }
        for path in plan.delete_dirs.iter().filter(|_| allow_deletes) {
            if cancel.is_cancelled() {
                return Err(FetchError::Cancelled);
            }
            // Never recursively remove a directory: concurrent or protected content survives.
            if has_symlink_ancestor(path) {
                continue;
            }
            match tokio::fs::remove_dir(path).await {
                Ok(()) => stats.record_log(format!("deleted empty directory {}", path.display())),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(error) => {
                    stats.files_failed += 1;
                    stats.record_log(format!(
                        "failed deleting directory {}: {error}",
                        path.display()
                    ));
                }
            }
        }
        // Symlink entries are mirrored after downloads and deletes so a
        // stale regular file at the same path is gone before the link goes
        // in. Idempotent: a local link already pointing at the target is
        // left untouched.
        #[cfg(unix)]
        for (dest, target) in &plan.symlinks {
            if cancel.is_cancelled() {
                return Err(FetchError::Cancelled);
            }
            match ensure_symlink(dest, target).await {
                Ok(true) => {
                    stats.files_symlinked += 1;
                    stats.record_log(format!("symlinked {} -> {target}", dest.display()));
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!("skipping symlink {}: {}", dest.display(), error_chain(&e));
                    stats.files_skipped += 1;
                    stats.files_failed += 1;
                    stats.record_log(format!(
                        "skipped symlink {}: {}",
                        dest.display(),
                        error_chain(&e)
                    ));
                }
            }
        }
        #[cfg(not(unix))]
        if !plan.symlinks.is_empty() {
            tracing::warn!(
                "skipping {} symlink entries (symlinks unsupported on this platform)",
                plan.symlinks.len()
            );
        }
        let summary = format!(
            "sync result: {} fatal errors, {} missing-file warnings; paths: {}{}",
            stats.files_failed,
            stats.files_warned,
            stats.warning_paths.join(", "),
            if stats.files_warned as usize > stats.warning_paths.len() {
                "; additional paths in run log"
            } else {
                ""
            }
        );
        append_log(log_file, &summary);
        stats.record_log(summary);
        Ok(stats)
    }

    /// Convenience: [`Fetcher::plan`] then [`Fetcher::execute`].
    /// `log_file`, when given, receives live progress lines (best-effort).
    #[allow(clippy::too_many_arguments)]
    pub async fn sync(
        &self,
        base_url: &str,
        parser_name: &str,
        storage: &Path,
        delete: bool,
        depth: u32,
        cancel: &CancellationToken,
        log_file: Option<&Path>,
    ) -> Result<FetchStats, FetchError> {
        let plan = self
            .plan_inner(
                base_url,
                parser_name,
                storage,
                delete,
                depth,
                log_file,
                cancel,
            )
            .await?;
        self.execute(&plan, cancel, log_file).await
    }
}

impl Default for Fetcher {
    fn default() -> Self {
        Self::new().expect("reqwest client with default TLS setup cannot fail to build")
    }
}

/// RPM directory HTML can lag behind the object store by a full generation.
/// Only the manifest defines which content-addressed metadata is current.
fn rpm_manifest_entries(body: &[u8]) -> Result<Vec<parser::Entry>, FetchError> {
    let text = std::str::from_utf8(body).map_err(|e| FetchError::Http(e.to_string()))?;
    let doc = roxmltree::Document::parse(text).map_err(|e| FetchError::Http(e.to_string()))?;
    let root = doc.root_element();
    if root.tag_name().name() != "repomd" {
        return Err(FetchError::Http("invalid RPM manifest".into()));
    }
    let mut entries = Vec::new();
    let mut primary = false;
    for data in root.children().filter(|n| n.has_tag_name("data")) {
        primary |= data.attribute("type") == Some("primary");
        let href = data
            .children()
            .find(|n| n.has_tag_name("location"))
            .and_then(|n| n.attribute("href"))
            .ok_or_else(|| FetchError::Http("RPM location missing".into()))?;
        let name = href
            .strip_prefix("repodata/")
            .filter(|p| !p.contains('/') && is_safe_rel(p))
            .ok_or_else(|| FetchError::Http("unsafe RPM metadata path".into()))?;
        if name == "repomd.xml" {
            return Err(FetchError::Http("recursive RPM manifest".into()));
        }
        let size = data
            .children()
            .find(|n| n.has_tag_name("size"))
            .and_then(|n| n.text())
            .and_then(|s| s.parse().ok());
        entries.push(parser::Entry {
            path: name.into(),
            size,
            modified: None,
            kind: parser::EntryKind::File,
            symlink_target: None,
        });
    }
    if !primary || entries.is_empty() {
        return Err(FetchError::Http("RPM primary metadata missing".into()));
    }
    Ok(entries)
}

async fn read_listing(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, FetchError> {
    let too_large = || FetchError::Http(format!("directory listing exceeds {limit} bytes"));
    let len = response.content_length().unwrap_or_default();
    if len > limit as u64 {
        return Err(too_large());
    }
    let mut body = Vec::with_capacity((len as usize).min(1024 * 1024));
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > limit - body.len() {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn get_listing(
    client: &reqwest::Client,
    url: &str,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, FetchError> {
    let mut last = FetchError::Http(format!("GET {url} failed"));
    for attempt in 1..=4u32 {
        let sent = tokio::select! {
            result = client.get(url).send() => result,
            _ = cancel.cancelled() => return Err(FetchError::Cancelled),
        };
        match sent {
            Ok(resp) => match resp.error_for_status() {
                Ok(ok) => {
                    let body = tokio::select! {
                        result = read_listing(ok, MAX_LISTING_BYTES) => result,
                        _ = cancel.cancelled() => return Err(FetchError::Cancelled),
                    };
                    match body {
                        Ok(body) => return Ok(body),
                        Err(e) => last = e,
                    }
                }
                Err(e) => last = e.into(),
            },
            Err(e) => last = e.into(),
        }
        if attempt == 4 || !listing_error_transient(&last) {
            return Err(last);
        }
        tracing::warn!("listing {url} attempt {attempt} failed: {last}; retrying");
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(300 * u64::from(attempt).pow(2))) => {},
            _ = cancel.cancelled() => return Err(FetchError::Cancelled),
        }
    }
    Err(last)
}

fn listing_error_transient(err: &FetchError) -> bool {
    let s = err.to_string().to_ascii_lowercase();
    s.contains("timeout")
        || s.contains("timed out")
        || s.contains("connection")
        || s.contains("reset")
        || s.contains("refused")
        || s.contains("proxy")
        || s.contains("error sending request")
        || s.contains("502")
        || s.contains("503")
        || s.contains("504")
        || s.contains("522")
        || s.contains("523")
        || s.contains("524")
}

// One blocking-pool handoff per batch instead of one per inode. Return only
// changed paths, keeping the original ordering even across batch boundaries.
async fn plan_files(
    plan: &mut Plan,
    base: &str,
    files: Vec<(parser::Entry, PathBuf)>,
    cancel: &CancellationToken,
) -> Result<(), FetchError> {
    let check = tokio::task::spawn_blocking(move || {
        files
            .into_iter()
            .filter(|(entry, dest)| !local_matches(dest, entry))
            .collect::<Vec<_>>()
    });
    let changed = tokio::select! {
        result = check => result.map_err(|e| FetchError::Io(format!("local metadata check failed: {e}")))?,
        _ = cancel.cancelled() => return Err(FetchError::Cancelled),
    };
    plan.downloads.extend(
        changed
            .into_iter()
            .map(|(entry, dest)| (join(base, &entry.path), dest)),
    );
    Ok(())
}

/// Compare a remote file against local state: same size → unchanged (the
/// documented lazy default); otherwise, when the parser provided `modified`
/// and the local mtime matches it, treat as unchanged too. A local symlink
/// counts as "in place" (tsumugu: symlinks are ignored during
/// syncing) — never downloaded into, never replaced.
fn local_matches(dest: &Path, entry: &parser::Entry) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(dest) else {
        return false;
    };
    if !meta.file_type().is_file() {
        // Symlink (or other non-regular file): left alone, treated as a
        // match so the planner never plans a download for it.
        return true;
    }
    // Size is authoritative when the listing carries it. Same mtime with a
    // different size is a change (OR-ing the two skipped real updates).
    match entry.size {
        Some(remote_size) => remote_size == meta.len(),
        None => {
            let Some(remote) = entry.modified else {
                return false;
            };
            let Ok(local_sys) = meta.modified() else {
                return false;
            };
            let local = time::OffsetDateTime::from(local_sys);
            time::PrimitiveDateTime::new(local.date(), local.time()) == remote
        }
    }
}

/// Walk the local mirror; anything not present in the remote index is
/// planned for deletion — regular files and symlinks alike (a stale
/// symlink is unlinked, its target untouched). Obsolete directories are
/// removed bottom-up, only when empty. DirEntry::file_type does not follow symlinks, so the walk
/// never recurses through one.
async fn local_extras(
    storage: &Path,
    remote: &HashSet<Box<str>>,
    excludes: &[ExcludePattern],
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), FetchError> {
    let mut deletes = Vec::new();
    let mut directories = Vec::new();
    let mut stack = vec![storage.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut rd = tokio::fs::read_dir(&dir).await?;
        while let Some(entry) = rd.next_entry().await? {
            let ft = entry.file_type().await?;
            if ft.is_dir() {
                let path = entry.path();
                let rel = path
                    .strip_prefix(storage)
                    .map_err(|_| FetchError::Io("storage walk escaped its root".to_string()))?;
                if !is_excluded(rel.to_str().unwrap_or_default(), excludes) {
                    if !remote.contains(rel.to_str().unwrap_or_default()) {
                        directories.push(path.clone());
                    }
                    stack.push(path);
                }
            } else if ft.is_file() || ft.is_symlink() {
                let path = entry.path();
                let rel = path
                    .strip_prefix(storage)
                    .map_err(|_| FetchError::Io("storage walk escaped its root".to_string()))?;
                let rel = rel.to_str().unwrap_or_default();
                if !is_excluded(rel, excludes) && !remote.contains(rel) {
                    deletes.push(path);
                }
            }
        }
    }
    directories.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    Ok((deletes, directories))
}

fn is_critical_metadata(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    path.components().any(|part| part.as_os_str() == "repodata")
        || matches!(
            name,
            "Release" | "Release.gpg" | "InRelease" | "repomd.xml" | "index.html"
        )
        || matches!(name.split('.').next(), Some("Packages" | "Sources"))
}

fn is_excluded(rel: &str, excludes: &[ExcludePattern]) -> bool {
    let rel = rel.trim_matches('/');
    let options = glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: false,
    };
    excludes.iter().any(|excluded| {
        rel == excluded.prefix
            || rel
                .strip_prefix(&excluded.prefix)
                .is_some_and(|rest| rest.starts_with('/'))
            || excluded.glob.as_ref().is_some_and(|pattern| {
                rel.match_indices('/')
                    .map(|(index, _)| index)
                    .chain(std::iter::once(rel.len()))
                    .any(|end| pattern.matches_with(&rel[..end], options))
            })
    })
}

/// Download one file to `dest.partial`, then rename over `dest`. Any
/// failure — including cancellation — removes the partial. Logs every
/// outcome (debug on success with url/dest/size, warn with the full error
/// chain on failure).
async fn download_one(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    cancel: &CancellationToken,
    byte_counter: Option<&std::sync::atomic::AtomicU64>,
) -> Result<u64, FetchError> {
    let result = fetch_to_partial(client, url, dest, cancel, byte_counter).await;
    match &result {
        Ok(n) => tracing::debug!("downloaded {url} -> {} ({n} bytes)", dest.display()),
        Err(e) => tracing::warn!(
            "download failed (url={url}, dest={}): {}",
            dest.display(),
            error_chain(e)
        ),
    }
    result
}

async fn fetch_to_partial(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    cancel: &CancellationToken,
    byte_counter: Option<&std::sync::atomic::AtomicU64>,
) -> Result<u64, FetchError> {
    if cancel.is_cancelled() {
        return Err(FetchError::Cancelled);
    }
    let resp = tokio::select! {
        r = client.get(url).send() => r?,
        _ = cancel.cancelled() => return Err(FetchError::Cancelled),
    };
    let mut resp = resp.error_for_status()?;
    if has_symlink_ancestor(dest) {
        return Err(FetchError::Io(format!(
            "refusing to write through a symlink: {}",
            dest.display()
        )));
    }
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let partial = partial_path(dest);
    // Drop any stale (or hostile) leftover partial first — remove_file
    // unlinks a symlink rather than following it.
    let _ = tokio::fs::remove_file(&partial).await;
    let mut out = tokio::fs::File::create(&partial).await?;
    let mut n = 0u64;
    let result = loop {
        let chunk = tokio::select! {
            r = resp.chunk() => match r {
                Ok(chunk) => chunk,
                Err(e) => break Err(FetchError::Http(e.to_string())),
            },
            _ = cancel.cancelled() => break Err(FetchError::Cancelled),
        };
        let Some(chunk) = chunk else { break Ok(()) };
        if let Err(e) = out.write_all(&chunk).await {
            break Err(FetchError::Io(e.to_string()));
        }
        n += chunk.len() as u64;
        if let Some(counter) = byte_counter {
            counter.fetch_add(chunk.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
    };
    drop(out);
    match result {
        Ok(()) => {
            if cancel.is_cancelled() {
                let _ = tokio::fs::remove_file(&partial).await;
                return Err(FetchError::Cancelled);
            }
            tokio::fs::rename(&partial, dest).await.inspect_err(|_| {
                let _ = std::fs::remove_file(&partial);
            })?;
            Ok(n)
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&partial).await;
            Err(e)
        }
    }
}

/// `dest.partial`: the in-flight file lives next to its final destination so
/// the rename is atomic on the same filesystem.
fn partial_path(dest: &Path) -> PathBuf {
    PathBuf::from(format!("{}.partial", dest.display()))
}

/// Create a symlink at `dest` pointing to `target` (unix). Idempotent:
/// when `dest` is already a symlink with the same target, it is left as-is
/// (returns false). Anything else already at `dest` is left alone — never
/// clobber existing data (tsumugu's "skip symlink creation when the path
/// exists" behavior).
#[cfg(unix)]
async fn ensure_symlink(dest: &Path, target: &str) -> Result<bool, FetchError> {
    if let Ok(meta) = tokio::fs::symlink_metadata(dest).await {
        if meta.file_type().is_symlink()
            && tokio::fs::read_link(dest)
                .await
                .map(|cur| cur == Path::new(target))
                .unwrap_or(false)
        {
            return Ok(false);
        }
        tracing::warn!(
            "skipping symlink creation at {}: path exists and is not the expected symlink -> {target}",
            dest.display()
        );
        return Ok(false);
    }
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    std::os::unix::fs::symlink(target, dest)?;
    Ok(true)
}

/// True when any component of `dest`'s parent chain is a symlink. Writing
/// through a symlink would escape the mirror root, so such files are
/// refused (and skipped by the caller).
fn has_symlink_ancestor(dest: &Path) -> bool {
    let mut p = dest.parent();
    while let Some(dir) = p {
        if std::fs::symlink_metadata(dir)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return true;
        }
        p = dir.parent();
    }
    false
}

/// Display the error plus its full source chain ("a: b: c").
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut msg = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        msg.push_str(&format!(": {s}"));
        src = s.source();
    }
    msg
}

/// Join a URL and a listing-relative path with exactly one slash.
fn join(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

/// Like [`join`], but guarantees a trailing slash (directory indexes).
fn join_slash(base: &str, path: &str) -> String {
    let mut url = join(base, path);
    if !url.ends_with('/') {
        url.push('/');
    }
    url
}

/// Spec §103: entry paths must stay inside the mirror — relative only, no
/// `..` segments, no absolute paths. (Symlinks are additionally never
/// followed at compare/download time.)
fn is_safe_rel(path: &str) -> bool {
    !path.is_empty()
        && path != "."
        && !path.starts_with('/')
        && !path.split('/').any(|seg| seg == "..")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::{OriginalUri, State};
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::Router;
    use std::collections::{BTreeMap, HashMap};

    // --- local test server -------------------------------------------

    /// In-memory mirror served by the test axum listener: rel path → bytes,
    /// dirs implicit, listing HTML generated on the fly.
    #[derive(Clone)]
    struct TestMirror {
        files: BTreeMap<String, Vec<u8>>,
        /// Pre-baked HTML served verbatim for a directory (hostile listings).
        raw: HashMap<String, String>,
        statuses: HashMap<String, StatusCode>,
        /// Per-file-request delay in ms (cancellation test).
        delay_ms: u64,
        /// Per-directory-listing delay and concurrency counters.
        listing_delay_ms: u64,
        listing_active: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        listing_peak: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl TestMirror {
        fn new(files: &[(&str, &str)]) -> Self {
            TestMirror {
                files: files
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.as_bytes().to_vec()))
                    .collect(),
                raw: HashMap::new(),
                statuses: HashMap::new(),
                delay_ms: 0,
                listing_delay_ms: 0,
                listing_active: Default::default(),
                listing_peak: Default::default(),
            }
        }
    }

    fn listing_html(mirror: &TestMirror, dir: &str) -> String {
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let mut html = format!(
            "<html><head><title>Index of /{dir}</title></head><body>\n\
             <h1>Index of /{dir}</h1><hr><pre>\n"
        );
        let mut dirs: Vec<String> = Vec::new();
        for (key, bytes) in &mirror.files {
            let Some(rest) = key.strip_prefix(&prefix) else {
                continue;
            };
            let rest = rest.trim_end_matches('/');
            if rest.is_empty() {
                continue;
            }
            if let Some((sub, _)) = rest.split_once('/') {
                if !dirs.iter().any(|d| d == sub) {
                    dirs.push(sub.to_string());
                }
            } else {
                html.push_str(&format!(
                    "<a href=\"{rest}\">{rest}</a>  16-Aug-2026 10:00  {}\n",
                    bytes.len()
                ));
            }
        }
        for d in dirs {
            html.push_str(&format!(
                "<a href=\"{d}/\">{d}/</a>  16-Aug-2026 10:00  -\n"
            ));
        }
        html.push_str("</pre><hr></body></html>");
        html
    }

    #[tokio::test]
    async fn rpm_manifest_is_published_only_after_current_metadata_downloads() {
        let xml = r#"<repomd xmlns="http://linux.duke.edu/metadata/repo"><data type="primary"><location href="repodata/current.xml"/><size>7</size></data></repomd>"#;
        for missing in [false, true] {
            let files = if missing {
                vec![("repodata/repomd.xml", xml)]
            } else {
                vec![
                    ("repodata/repomd.xml", xml),
                    ("repodata/current.xml", "payload"),
                ]
            };
            let mut mirror = TestMirror::new(&files);
            mirror.raw.insert(
                "repodata/".into(),
                "<pre><a href=\"obsolete.xml\">obsolete.xml</a> 16-Aug-2026 10:00 7</pre>".into(),
            );
            let base = spawn_server(mirror);
            let storage = unique_dir();
            std::fs::create_dir_all(storage.join("repodata")).unwrap();
            std::fs::write(storage.join("repodata/repomd.xml"), "old manifest").unwrap();
            std::fs::write(storage.join("repodata/stale.xml"), "old").unwrap();
            let stats = Fetcher::new()
                .unwrap()
                .sync(
                    &base,
                    "nginx",
                    &storage,
                    true,
                    4,
                    &CancellationToken::new(),
                    None,
                )
                .await
                .unwrap();
            if missing {
                assert_eq!(stats.files_failed, 1);
                assert_eq!(stats.files_warned, 0);
                assert_eq!(
                    std::fs::read_to_string(storage.join("repodata/repomd.xml")).unwrap(),
                    "old manifest"
                );
                assert!(storage.join("repodata/stale.xml").exists());
            } else {
                assert_eq!(stats.files_failed, 0);
                assert_eq!(
                    std::fs::read_to_string(storage.join("repodata/repomd.xml")).unwrap(),
                    xml
                );
                assert!(!storage.join("repodata/stale.xml").exists());
            }
        }
    }

    #[tokio::test]
    async fn listing_limit_handles_chunked_and_known_lengths_without_truncation() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (body, limit, valid) in [
            ("Content-Length: 5\r\n\r\nabcde", 5, true),
            ("Content-Length: 5\r\n\r\nabcde", 4, false),
            (
                "Transfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n",
                4,
                false,
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                sock.readable().await.unwrap();
                let mut buf = [0; 4096];
                let _ = sock.read(&mut buf).await.unwrap();
                sock.write_all(format!("HTTP/1.1 200 OK\r\n{body}").as_bytes())
                    .await
                    .unwrap();
            });
            let response = reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(url)
                .send()
                .await
                .unwrap();
            let result = read_listing(response, limit).await;
            if valid {
                assert_eq!(result.unwrap(), b"abcde");
            } else {
                assert!(
                    matches!(result, Err(FetchError::Http(reason)) if reason.contains("exceeds"))
                );
            }
        }
    }

    #[tokio::test]
    async fn planning_across_file_batches_preserves_order_and_ignores_duplicates() {
        let mut mirror = TestMirror::new(&[]);
        let storage = unique_dir();
        let mut entries = String::new();
        let mut expected = Vec::new();
        for n in (0..530).chain([0, 257, 529]) {
            let file = format!("p{n:04}.deb");
            entries.push_str(&format!(
                "<a href=\"{file}\">{file}</a> 16-Aug-2026 10:00 5\n"
            ));
            if n % 2 == 0 {
                std::fs::write(storage.join(file), "bytes").unwrap();
            } else if expected.len() < 265 {
                expected.push(storage.join(file));
            }
        }
        mirror.raw.insert("".into(), entries);
        let base = spawn_server(mirror);
        let plan = Fetcher::new()
            .unwrap()
            .plan(&base, "nginx", &storage, true, 2, None)
            .await
            .unwrap();
        assert_eq!(plan.total_size_hint, Some(530 * 5));
        assert!(plan.deletes.is_empty());
        assert_eq!(
            plan.downloads
                .into_iter()
                .map(|(_, dest)| dest)
                .collect::<Vec<_>>(),
            expected
        );
        std::fs::remove_dir_all(storage).unwrap();
    }

    #[tokio::test]
    async fn repeated_listing_anchors_download_each_destination_once() {
        let mut mirror = TestMirror::new(&[("file.bin", "payload")]);
        mirror.raw.insert("".into(), "<pre><a href=\"file.bin\">file.bin</a> 16-Aug-2026 10:00 7\n<a href=\"file.bin\">file.bin</a> 16-Aug-2026 10:00 7</pre>".into());
        let base = spawn_server(mirror);
        let stats = Fetcher::new()
            .unwrap()
            .sync(
                &base,
                "nginx",
                &unique_dir(),
                false,
                2,
                &CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(stats.files_downloaded, 1);
        assert_eq!(stats.files_failed, 0);
    }

    #[test]
    fn rpm_manifest_uses_current_generation_and_rejects_unsafe_paths() {
        let xml = br#"<repomd xmlns="http://linux.duke.edu/metadata/repo"><data type="primary"><location href="repodata/current-primary.xml.zst"/><size>12</size></data></repomd>"#;
        let entries = rpm_manifest_entries(xml).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "current-primary.xml.zst");
        assert_eq!(entries[0].size, Some(12));
        assert!(rpm_manifest_entries(b"<html>login</html>").is_err());
        assert!(rpm_manifest_entries(br#"<repomd><data type="primary"><location href="repodata/../../escape"/></data></repomd>"#).is_err());
    }

    fn spawn_server(mirror: TestMirror) -> String {
        let app = Router::new()
            .route("/{*path}", get(handler))
            .fallback(get(handler))
            .with_state(mirror);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("test server");
        });
        format!("http://{addr}")
    }

    async fn handler(uri: OriginalUri, State(mirror): State<TestMirror>) -> (StatusCode, Body) {
        let path = uri.path().trim_matches('/').to_string();
        if let Some(status) = mirror.statuses.get(&path) {
            return (*status, Body::empty());
        }
        if mirror.delay_ms > 0 && mirror.files.contains_key(&path) {
            tokio::time::sleep(std::time::Duration::from_millis(mirror.delay_ms)).await;
        }
        if let Some(bytes) = mirror.files.get(&path) {
            return (StatusCode::OK, Body::from(bytes.clone()));
        }
        if mirror.listing_delay_ms > 0 {
            let active = mirror
                .listing_active
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            mirror
                .listing_peak
                .fetch_max(active, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(mirror.listing_delay_ms)).await;
            mirror
                .listing_active
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
        if let Some(html) = mirror.raw.get(&path) {
            return (StatusCode::OK, Body::from(html.clone()));
        }
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{path}/")
        };
        if mirror.files.keys().any(|k| k.starts_with(&prefix)) {
            return (StatusCode::OK, Body::from(listing_html(&mirror, &path)));
        }
        (StatusCode::NOT_FOUND, Body::from("not found"))
    }

    // --- helpers ------------------------------------------------------

    fn unique_dir() -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("synora-httpfetch-test-{}", std::process::id()));
        let dir = root.join(format!(
            "{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn listing_date() -> time::PrimitiveDateTime {
        time::PrimitiveDateTime::parse(
            "2026-08-16 10:00:00",
            &time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second]"),
        )
        .unwrap()
    }

    fn set_mtime(p: &Path, dt: time::PrimitiveDateTime) {
        let sys: std::time::SystemTime = dt.assume_utc().into();
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(sys)
            .unwrap();
    }

    // --- tests --------------------------------------------------------

    #[test]
    fn with_proxy_rejects_socks() {
        let err = match Fetcher::with_proxy(Some("socks5h://127.0.0.1:40000")) {
            Ok(_) => panic!("expected SOCKS proxy to be rejected"),
            Err(e) => e,
        };
        let msg = err.to_string();
        assert!(msg.contains("SOCKS"), "{msg}");
        assert!(msg.contains("HTTP CONNECT"), "{msg}");
    }

    #[test]
    fn listing_error_classifies_proxy_blips() {
        assert!(listing_error_transient(&FetchError::Http(
            "error sending request for url (https://example/)".into(),
        )));
        assert!(listing_error_transient(&FetchError::Http(
            "http error: connection refused".into(),
        )));
        assert!(!listing_error_transient(&FetchError::Http(
            "404 Not Found".into()
        )));
    }

    #[tokio::test]
    async fn sync_downloads_full_tree() {
        let mirror = TestMirror::new(&[
            ("hello.txt", "hello"),
            ("sub/world.txt", "world"),
            ("sub/deep/notes.md", "note!"),
        ]);
        let base = spawn_server(mirror);
        let storage = unique_dir();
        let fetcher = Fetcher::new().unwrap();
        let cancel = CancellationToken::new();
        let stats = fetcher
            .sync(&base, "nginx", &storage, false, 3, &cancel, None)
            .await
            .unwrap();
        assert_eq!(stats.files_downloaded, 3);
        assert_eq!(stats.downloaded_bytes, 15);
        assert_eq!(stats.files_deleted, 0);
        assert_eq!(stats.files_skipped, 0);
        assert_eq!(stats.total_size_hint, Some(15));
        for (rel, want) in [
            ("hello.txt", "hello"),
            ("sub/world.txt", "world"),
            ("sub/deep/notes.md", "note!"),
        ] {
            let got = tokio::fs::read_to_string(storage.join(rel)).await.unwrap();
            assert_eq!(got, want, "{rel}");
        }
        // downloaded via dest.partial → rename; nothing left behind
        assert!(!storage.join("hello.txt.partial").exists());
        assert!(!storage.join("sub/world.txt.partial").exists());
    }

    #[tokio::test]
    async fn planning_fetches_directory_indexes_concurrently() {
        let mut mirror = TestMirror::new(&[
            ("a/file", "a"),
            ("b/file", "b"),
            ("c/file", "c"),
            ("d/file", "d"),
        ]);
        mirror.listing_delay_ms = 50;
        let peak = mirror.listing_peak.clone();
        let base = spawn_server(mirror);
        let storage = unique_dir();
        let plan = Fetcher::new()
            .unwrap()
            .with_threads(4)
            .plan(&base, "nginx", &storage, false, 2, None)
            .await
            .unwrap();
        assert_eq!(plan.downloads.len(), 4);
        assert!(
            peak.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "directory listings did not overlap"
        );
    }

    #[tokio::test]
    async fn excludes_skip_remote_subtree_and_protect_local_files_from_delete() {
        let mirror = TestMirror::new(&[("keep.txt", "new"), ("excluded/remote.txt", "remote")]);
        let base = spawn_server(mirror);
        let storage = unique_dir();
        tokio::fs::create_dir_all(storage.join("excluded"))
            .await
            .unwrap();
        tokio::fs::write(storage.join("excluded/local.txt"), "local")
            .await
            .unwrap();
        tokio::fs::write(storage.join("stale.txt"), "stale")
            .await
            .unwrap();

        let stats = Fetcher::new()
            .unwrap()
            .with_excludes(vec!["/excluded/".into()])
            .sync(
                &base,
                "nginx",
                &storage,
                true,
                3,
                &CancellationToken::new(),
                None,
            )
            .await
            .unwrap();

        assert_eq!(stats.files_downloaded, 1);
        assert!(storage.join("keep.txt").exists());
        assert!(!storage.join("excluded/remote.txt").exists());
        assert!(storage.join("excluded/local.txt").exists());
        assert!(!storage.join("stale.txt").exists());
    }

    #[tokio::test]
    async fn delete_removes_obsolete_directories_but_preserves_remote_and_excluded_dirs() {
        let base = spawn_server(TestMirror::new(&[("current/file", "new")]));
        let storage = unique_dir();
        for dir in ["obsolete/nested", "excluded/empty", "current"] {
            tokio::fs::create_dir_all(storage.join(dir)).await.unwrap();
        }
        tokio::fs::write(storage.join("obsolete/nested/old"), "old")
            .await
            .unwrap();
        Fetcher::new()
            .unwrap()
            .with_excludes(vec!["excluded".into()])
            .sync(
                &base,
                "nginx",
                &storage,
                true,
                4,
                &CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        assert!(!storage.join("obsolete").exists());
        assert!(storage.join("excluded/empty").is_dir());
        assert!(storage.join("current/file").is_file());
    }

    #[tokio::test]
    async fn glob_excludes_keep_only_stable_python_architectures() {
        let mirror = TestMirror::new(&[
            ("3.13.0/amd64/core.msi", "stable"),
            ("doc/3.8.2/index.html", "stable docs"),
            ("doc/3.8.2rc2/index.html", "rc docs"),
            ("3.13.0/Python-3.13.0b2.tar.xz", "beta source"),
            ("3.13.0/arm64/core.msi", "stable"),
            ("3.13.0/win32/core.msi", "stable"),
            ("3.13.0/Python.tar.xz", "source"),
            ("3.13.0/amd64b2/core.msi", "beta"),
            ("3.13.0/arm64rc1/core.msi", "rc"),
            ("3.13.0/win32a1/core.msi", "alpha"),
        ]);
        let base = spawn_server(mirror);
        let storage = unique_dir();
        let plan = Fetcher::new()
            .unwrap()
            .with_excludes(vec![
                "*/amd64?*".into(),
                "*/arm64?*".into(),
                "*/win32?*".into(),
                "**/*[0-9]rc[0-9]*".into(),
                "**/*[0-9]b[0-9]*".into(),
            ])
            .plan(&base, "nginx", &storage, false, 2, None)
            .await
            .unwrap();
        assert_eq!(plan.downloads.len(), 5);
    }

    #[tokio::test]
    async fn transfer_log_names_files_and_reports_speed_live() {
        let payload = "x".repeat(128 * 1024);
        let mirror = TestMirror::new(&[("blob.bin", payload.as_str())]);
        let base = spawn_server(mirror);
        let storage = unique_dir();
        let log = storage.join("run.log");
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let cancel = CancellationToken::new();
        let stats = Fetcher::new()
            .unwrap()
            .with_byte_counter(counter.clone())
            .sync(&base, "nginx", &storage, false, 2, &cancel, Some(&log))
            .await
            .unwrap();
        assert_eq!(stats.downloaded_bytes, payload.len() as u64);
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::Relaxed),
            payload.len() as u64
        );
        let text = std::fs::read_to_string(log).unwrap();
        assert!(text.contains("downloading "), "{text}");
        assert!(text.contains("blob.bin"), "{text}");
        assert!(text.contains("downloaded "), "{text}");
        assert!(text.contains("/s)"), "{text}");
        assert!(text.contains("transfer complete:"), "{text}");
    }

    #[tokio::test]
    async fn plan_skips_unchanged_by_size_and_mtime() {
        let mirror = TestMirror::new(&[
            ("hello.txt", "hello"),
            ("sub/world.txt", "world"),
            ("sub/deep/notes.md", "note!"),
        ]);
        let base = spawn_server(mirror);
        let storage = unique_dir();
        std::fs::create_dir_all(storage.join("sub/deep")).unwrap();
        // Same size, different content, different mtime → skipped by size.
        std::fs::write(storage.join("hello.txt"), "HOLA!").unwrap();
        // Different size, different mtime → downloaded.
        std::fs::write(storage.join("sub/world.txt"), "world!").unwrap();
        // Different size, even if mtime matches the listing date → download.
        std::fs::write(storage.join("sub/deep/notes.md"), "LOCAL-NOTES").unwrap();
        set_mtime(&storage.join("sub/deep/notes.md"), listing_date());
        let fetcher = Fetcher::new().unwrap();
        let cancel = CancellationToken::new();
        let stats = fetcher
            .sync(&base, "nginx", &storage, false, 3, &cancel, None)
            .await
            .unwrap();
        assert_eq!(stats.files_downloaded, 2);
        assert_eq!(stats.total_size_hint, Some(15));
        assert_eq!(
            tokio::fs::read_to_string(storage.join("hello.txt"))
                .await
                .unwrap(),
            "HOLA!"
        );
        assert_eq!(
            tokio::fs::read_to_string(storage.join("sub/world.txt"))
                .await
                .unwrap(),
            "world"
        );
        assert_eq!(
            tokio::fs::read_to_string(storage.join("sub/deep/notes.md"))
                .await
                .unwrap(),
            "note!"
        );
    }

    #[tokio::test]
    async fn delete_removes_local_extras() {
        let mirror = TestMirror::new(&[("hello.txt", "hello")]);
        let base = spawn_server(mirror);
        let storage = unique_dir();
        std::fs::write(storage.join("hello.txt"), "hello").unwrap();
        std::fs::write(storage.join("stale.txt"), "stale").unwrap();
        let fetcher = Fetcher::new().unwrap();
        let cancel = CancellationToken::new();
        // delete=false: extras stay.
        let stats = fetcher
            .sync(&base, "nginx", &storage, false, 2, &cancel, None)
            .await
            .unwrap();
        assert_eq!(stats.files_deleted, 0);
        assert!(storage.join("stale.txt").exists());
        // delete=true: stale.txt is gone, hello.txt (still upstream) stays.
        let stats = fetcher
            .sync(&base, "nginx", &storage, true, 2, &cancel, None)
            .await
            .unwrap();
        assert_eq!(stats.files_deleted, 1);
        assert!(!storage.join("stale.txt").exists());
        assert!(storage.join("hello.txt").exists());
    }

    #[tokio::test]
    async fn failed_single_file_never_aborts_sync() {
        // The listing advertises broken.bin, but the server 404s it:
        // that file is skipped, the rest of the mirror still syncs.
        let mut mirror = TestMirror::new(&[("ok.txt", "ok!")]);
        mirror.raw.insert(
            String::new(),
            "<pre>\n<a href=\"ok.txt\">ok.txt</a>  16-Aug-2026 10:00  3\n\
             <a href=\"broken.bin\">broken.bin</a>  16-Aug-2026 10:00  10\n</pre>"
                .to_string(),
        );
        let base = spawn_server(mirror);
        let storage = unique_dir();
        let fetcher = Fetcher::new().unwrap();
        let cancel = CancellationToken::new();
        let stats = fetcher
            .sync(&base, "nginx", &storage, false, 2, &cancel, None)
            .await
            .unwrap();
        assert_eq!(stats.files_downloaded, 1);
        assert_eq!(stats.files_skipped, 1);
        assert_eq!(
            tokio::fs::read_to_string(storage.join("ok.txt"))
                .await
                .unwrap(),
            "ok!"
        );
        assert!(!storage.join("broken.bin").exists());
        assert!(!storage.join("broken.bin.partial").exists());
    }

    #[tokio::test]
    async fn missing_downloads_warn_but_listing_fails() {
        for (path, fatal) in [
            ("payload.rpm", false),
            ("InRelease", true),
            ("Packages.xz", true),
            ("repodata/abc-primary.xml.gz", true),
            ("index.html", true),
        ] {
            let base = spawn_server(TestMirror::new(&[]));
            let storage = unique_dir();
            let stale = storage.join("keep-me");
            std::fs::write(&stale, "old").unwrap();
            let plan = Plan {
                downloads: vec![(format!("{base}/{path}"), storage.join(path))],
                deletes: vec![stale.clone()],
                ..Plan::default()
            };
            let log = storage.join("run.log");
            let stats = Fetcher::new()
                .unwrap()
                .execute(&plan, &CancellationToken::new(), Some(&log))
                .await
                .unwrap();
            assert_eq!(stats.files_failed, u32::from(fatal), "{path}");
            assert_eq!(stats.files_warned, u32::from(!fatal), "{path}");
            assert!(std::fs::read_to_string(log).unwrap().contains(path));
            assert!(stale.exists(), "missing files must suppress deletes");
        }
        let plan = Plan {
            incomplete: true,
            ..Plan::default()
        };
        let stats = Fetcher::new()
            .unwrap()
            .execute(&plan, &CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(stats.files_failed, 1);
        assert_eq!(stats.files_warned, 0);
    }

    #[tokio::test]
    async fn forbidden_payload_warnings_are_opt_in_and_never_hide_metadata_or_listing_errors() {
        for (path, fatal) in [
            ("payload.bin", false),
            ("InRelease", true),
            ("repodata/primary.xml.gz", true),
        ] {
            let mut mirror = TestMirror::new(&[]);
            mirror.statuses.insert(path.into(), StatusCode::FORBIDDEN);
            let base = spawn_server(mirror);
            let storage = unique_dir();
            let stale = storage.join("old");
            std::fs::write(&stale, "old").unwrap();
            let plan = Plan {
                downloads: vec![(format!("{base}/{path}"), storage.join(path))],
                deletes: vec![stale.clone()],
                ..Plan::default()
            };
            let stats = Fetcher::new()
                .unwrap()
                .with_forbidden_file_warnings(true)
                .execute(&plan, &CancellationToken::new(), None)
                .await
                .unwrap();
            assert_eq!(stats.files_failed, u32::from(fatal));
            assert_eq!(stats.files_warned, u32::from(!fatal));
            assert!(stale.exists());
        }
        let mut mirror = TestMirror::new(&[]);
        mirror.statuses.insert(String::new(), StatusCode::FORBIDDEN);
        let base = spawn_server(mirror);
        assert!(Fetcher::new()
            .unwrap()
            .with_forbidden_file_warnings(true)
            .plan(&base, "nginx", &unique_dir(), true, 2, None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn only_missing_http_statuses_warn_and_listing_404_is_fatal() {
        for code in [403, 404, 410, 500] {
            let mut mirror = TestMirror::new(&[]);
            mirror
                .statuses
                .insert("payload.bin".into(), StatusCode::from_u16(code).unwrap());
            let base = spawn_server(mirror);
            let storage = unique_dir();
            let plan = Plan {
                downloads: vec![(format!("{base}/payload.bin"), storage.join("payload.bin"))],
                ..Plan::default()
            };
            let stats = Fetcher::new()
                .unwrap()
                .execute(&plan, &CancellationToken::new(), None)
                .await
                .unwrap();
            let warning = matches!(code, 404 | 410);
            assert_eq!(stats.files_warned, u32::from(warning));
            assert_eq!(stats.files_failed, u32::from(!warning));
        }
        let mut mirror = TestMirror::new(&[("ok.txt", "ok")]);
        mirror.raw.insert(
            String::new(),
            "<pre><a href=\"missing/\">missing/</a> 16-Aug-2026 10:00 -</pre>".into(),
        );
        let base = spawn_server(mirror);
        let stats = Fetcher::new()
            .unwrap()
            .sync(
                &base,
                "nginx",
                &unique_dir(),
                false,
                2,
                &CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        assert!(stats.files_failed > 0);
        assert_eq!(stats.files_warned, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_symlinks_are_left_alone_and_strays_deleted() {
        let mirror = TestMirror::new(&[("lnk.txt", "remote-content")]);
        let base = spawn_server(mirror);
        let storage = unique_dir();
        let outside = unique_dir();
        let target = outside.join("target.txt");
        std::fs::write(&target, "TARGET-CONTENT").unwrap();
        // lnk.txt is a symlink pointing outside the mirror: it must NOT be
        // downloaded into or replaced (tsumugu: symlinks are ignored).
        std::os::unix::fs::symlink(&target, storage.join("lnk.txt")).unwrap();
        // stray.lnk is a symlink absent from the index: with delete=true it
        // is unlinked (its target is never touched).
        std::os::unix::fs::symlink(&target, storage.join("stray.lnk")).unwrap();
        let fetcher = Fetcher::new().unwrap();
        let cancel = CancellationToken::new();
        let stats = fetcher
            .sync(&base, "nginx", &storage, true, 2, &cancel, None)
            .await
            .unwrap();
        assert_eq!(stats.files_downloaded, 0);
        assert_eq!(stats.files_deleted, 1);
        // lnk.txt is still the symlink (same target, untouched).
        assert_eq!(std::fs::read_link(storage.join("lnk.txt")).unwrap(), target);
        // The symlink target was never touched; the stray symlink is gone.
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "TARGET-CONTENT");
        assert!(std::fs::symlink_metadata(storage.join("stray.lnk")).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_entries_are_planned_and_created() {
        // fancyindex listing: `latest@/` is a symlink (dir target unknown).
        let mut mirror = TestMirror::new(&[("v18.6/readme.txt", "18.6")]);
        mirror.raw.insert(
            String::new(),
            "<table class=\"fancy\">\n\
             <tr><td class=\"n\"><a href=\"v18.6/\">v18.6/</a></td><td class=\"m\">2026-08-11 18:42</td><td class=\"s\">-</td></tr>\n\
             <tr><td class=\"n\"><a href=\"latest\">latest@/</a></td><td class=\"m\">2026-08-13 12:53</td><td class=\"s\">-</td></tr>\n\
             <tr><td class=\"n\"><a href=\"README\">README</a></td><td class=\"m\">2026-08-13 12:53</td><td class=\"s\">1731</td></tr>\n\
             </table>"
                .to_string(),
        );
        let base = spawn_server(mirror);
        let storage = unique_dir();
        let fetcher = Fetcher::new().unwrap();
        let cancel = CancellationToken::new();
        // Symlink entry goes into plan.symlinks, never into downloads.
        let plan = fetcher
            .plan(&base, "nginx", &storage, false, 2, None)
            .await
            .unwrap();
        assert_eq!(
            plan.symlinks,
            vec![(storage.join("latest"), "latest".to_string())]
        );
        assert!(plan
            .downloads
            .iter()
            .all(|(url, _)| !url.contains("latest")));
        let stats = fetcher.execute(&plan, &cancel, None).await.unwrap();
        assert_eq!(stats.files_symlinked, 1);
        assert_eq!(
            std::fs::read_link(storage.join("latest")).unwrap(),
            PathBuf::from("latest")
        );
        // Second run: same-target link is left in place (idempotent).
        let plan = fetcher
            .plan(&base, "nginx", &storage, false, 2, None)
            .await
            .unwrap();
        let stats = fetcher.execute(&plan, &cancel, None).await.unwrap();
        assert_eq!(stats.files_symlinked, 0);
        assert_eq!(
            std::fs::read_link(storage.join("latest")).unwrap(),
            PathBuf::from("latest")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_entry_never_clobbers_existing_path() {
        let mut mirror = TestMirror::new(&[("v18.6/readme.txt", "18.6")]);
        mirror.raw.insert(
            String::new(),
            "<table class=\"fancy\">\n\
             <tr><td class=\"n\"><a href=\"latest\">latest@/</a></td><td class=\"m\">2026-08-13 12:53</td><td class=\"s\">-</td></tr>\n\
             </table>"
                .to_string(),
        );
        let base = spawn_server(mirror);
        let storage = unique_dir();
        // A regular file squatting on the symlink's path is kept (warned
        // about), never replaced — data safety over mirror fidelity.
        std::fs::write(storage.join("latest"), "keep me").unwrap();
        let fetcher = Fetcher::new().unwrap();
        let cancel = CancellationToken::new();
        let stats = fetcher
            .sync(&base, "nginx", &storage, false, 2, &cancel, None)
            .await
            .unwrap();
        assert_eq!(stats.files_symlinked, 0);
        assert_eq!(
            tokio::fs::read_to_string(storage.join("latest"))
                .await
                .unwrap(),
            "keep me"
        );
    }

    #[tokio::test]
    async fn same_size_local_file_is_not_planned_for_download() {
        let mirror = TestMirror::new(&[("hello.txt", "hello"), ("sub/world.txt", "world")]);
        let base = spawn_server(mirror);
        let storage = unique_dir();
        std::fs::create_dir_all(storage.join("sub")).unwrap();
        // Identical size (different content is irrelevant — size is the
        // documented lazy compare).
        std::fs::write(storage.join("hello.txt"), "HELLO").unwrap();
        std::fs::write(storage.join("sub/world.txt"), "WORLD").unwrap();
        let fetcher = Fetcher::new().unwrap();
        let plan = fetcher
            .plan(&base, "nginx", &storage, false, 2, None)
            .await
            .unwrap();
        assert!(
            plan.downloads.is_empty(),
            "size-identical files must not enter the downloads list: {:?}",
            plan.downloads
        );
    }

    #[tokio::test]
    async fn threads_zero_is_clamped_and_sync_still_works() {
        let mirror = TestMirror::new(&[("a.txt", "a"), ("b.txt", "b")]);
        let base = spawn_server(mirror);
        let storage = unique_dir();
        // A 0-permit semaphore would deadlock; with_threads clamps to 1.
        let fetcher = Fetcher::new().unwrap().with_threads(0);
        assert_eq!(fetcher.threads, 1);
        let cancel = CancellationToken::new();
        let stats = fetcher
            .sync(&base, "nginx", &storage, false, 2, &cancel, None)
            .await
            .unwrap();
        assert_eq!(stats.files_downloaded, 2);
        // threads = 1 works too.
        let storage2 = unique_dir();
        let stats = Fetcher::new()
            .unwrap()
            .with_threads(1)
            .sync(&base, "nginx", &storage2, false, 2, &cancel, None)
            .await
            .unwrap();
        assert_eq!(stats.files_downloaded, 2);
        // Default stays DEFAULT_THREADS.
        assert_eq!(Fetcher::new().unwrap().threads, DEFAULT_THREADS);
    }

    #[tokio::test]
    async fn unsafe_entry_paths_are_skipped() {
        let mut mirror = TestMirror::new(&[("fine.txt", "fine")]);
        mirror.raw.insert(
            String::new(),
            "<pre>\n<a href=\"/etc/passwd\">/etc/passwd</a>  16-Aug-2026 10:00  1\n\
             <a href=\"../../evil\">../../evil</a>  16-Aug-2026 10:00  1\n\
             <a href=\"fine.txt\">fine.txt</a>  16-Aug-2026 10:00  4\n</pre>"
                .to_string(),
        );
        let base = spawn_server(mirror);
        let storage = unique_dir();
        let fetcher = Fetcher::new().unwrap();
        let plan = fetcher
            .plan(&base, "nginx", &storage, false, 2, None)
            .await
            .unwrap();
        assert_eq!(plan.downloads.len(), 1);
        assert_eq!(plan.downloads[0].0, format!("{base}/fine.txt"));
        assert_eq!(plan.downloads[0].1, storage.join("fine.txt"));
    }

    #[tokio::test]
    async fn missing_subdirectory_listing_is_nonfatal() {
        let mut mirror = TestMirror::new(&[("ok.txt", "ok!")]);
        mirror.raw.insert(
            String::new(),
            "<pre>\n<a href=\"ok.txt\">ok.txt</a>  16-Aug-2026 10:00  3\n\
             <a href=\"gone/\">gone/</a>  16-Aug-2026 10:00  -\n</pre>"
                .to_string(),
        );
        let base = spawn_server(mirror);
        let storage = unique_dir();
        let fetcher = Fetcher::new().unwrap();
        let plan = fetcher
            .plan(&base, "nginx", &storage, false, 2, None)
            .await
            .unwrap();
        assert_eq!(plan.downloads.len(), 1);
        assert_eq!(plan.downloads[0].0, format!("{base}/ok.txt"));
        // delete=true must refuse rather than treat missing children as extras.
        let err = fetcher
            .plan(&base, "nginx", &storage, true, 2, None)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("refusing delete") || msg.contains("listing failed"),
            "unexpected error: {msg}"
        );
    }

    #[tokio::test]
    async fn depth_zero_does_not_recurse() {
        let mirror = TestMirror::new(&[("hello.txt", "hello"), ("sub/world.txt", "world")]);
        let base = spawn_server(mirror);
        let storage = unique_dir();
        let fetcher = Fetcher::new().unwrap();
        let plan = fetcher
            .plan(&base, "nginx", &storage, false, 0, None)
            .await
            .unwrap();
        assert_eq!(plan.downloads.len(), 1);
        assert_eq!(plan.downloads[0].0, format!("{base}/hello.txt"));
    }

    #[tokio::test]
    async fn cancel_mid_download_returns_cancelled() {
        let mut mirror = TestMirror::new(&[("big.bin", &"x".repeat(8 * 1024 * 1024))]);
        mirror.delay_ms = 1000;
        let base = spawn_server(mirror);
        let storage = unique_dir();
        let fetcher = Fetcher::new().unwrap();
        let cancel = CancellationToken::new();
        let plan = fetcher
            .plan(&base, "nginx", &storage, false, 2, None)
            .await
            .unwrap();
        assert_eq!(plan.downloads.len(), 1);
        let cancel2 = cancel.clone();
        let handle =
            tokio::spawn(
                async move { Fetcher::new().unwrap().execute(&plan, &cancel2, None).await },
            );
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        cancel.cancel();
        let result = handle.await.unwrap();
        assert!(matches!(result, Err(FetchError::Cancelled)), "{result:?}");
        // partial is cleaned up, nothing half-renamed in place
        assert!(!storage.join("big.bin.partial").exists());
        assert!(!storage.join("big.bin").exists());
    }

    #[tokio::test]
    async fn unknown_parser_is_an_error() {
        let fetcher = Fetcher::new().unwrap();
        let cancel = CancellationToken::new();
        let err = fetcher
            .sync(
                "http://127.0.0.1:1",
                "bogus",
                &unique_dir(),
                false,
                1,
                &cancel,
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, FetchError::Http(_)), "{err:?}");
    }
}
