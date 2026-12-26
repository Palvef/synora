//! Send bounded live tails only when they change. Completion always sends a
//! fresh tail independently of the heartbeat cache.
use api::{JobLogSample, RunLease};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

const MAX_SAMPLES: usize = 32;
// Leave room for leases, resource samples and JSON fields below the manager's
// 2 MiB request limit, even when several busy jobs emit long lines together.
const LOG_BUDGET: usize = 1024 * 1024;

#[derive(PartialEq, Eq)]
struct Stamp {
    inode: u64,
    modified: SystemTime,
    len: u64,
}

#[derive(Default)]
pub(super) struct LiveLogs {
    sent: HashMap<String, (Stamp, Instant)>,
}

impl LiveLogs {
    pub(super) fn collect(
        &mut self,
        dir: &Path,
        runs: &[RunLease],
        jobs: &[String],
    ) -> Vec<JobLogSample> {
        // Lease tokens change on reassignment, including retries of one run.
        let mut pending = runs.iter().zip(jobs).collect::<Vec<_>>();
        self.sent
            .retain(|key, _| runs.iter().any(|r| r.lease_token == *key));
        pending.sort_by_key(|(run, _)| self.sent.get(&run.lease_token).map(|(_, t)| *t));
        let mut remaining = LOG_BUDGET;
        let mut logs = Vec::new();
        for (run, job) in pending {
            if logs.len() == MAX_SAMPLES || remaining == 0 {
                break;
            }
            let Ok(mut file) = File::open(dir.join(job).join("current.log")) else {
                continue;
            };
            let Ok(meta) = file.metadata() else { continue };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            let stamp = Stamp {
                inode: meta.ino(),
                modified,
                len: meta.len(),
            };
            // Retry periodically if a manager missed a best-effort log write.
            if self.sent.get(&run.lease_token).is_some_and(|(last, time)| {
                *last == stamp && time.elapsed() < Duration::from_secs(120)
            }) {
                continue;
            }
            let Some((content, bytes)) = read_tail(&mut file, stamp.len, 200, 256 * 1024) else {
                continue;
            };
            if bytes > remaining {
                // Oldest uploads go first on the next heartbeat.
                break;
            }
            remaining -= bytes;
            self.sent
                .insert(run.lease_token.clone(), (stamp, Instant::now()));
            logs.push(JobLogSample {
                run_id: run.run_id.clone(),
                job: job.clone(),
                content,
            });
        }
        logs
    }
}

pub(super) fn tail_run_log(path: &Path, max_lines: usize, max_bytes: usize) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    read_tail(&mut file, size, max_lines, max_bytes).map(|(content, _)| content)
}

fn read_tail(
    file: &mut File,
    size: u64,
    max_lines: usize,
    max_bytes: usize,
) -> Option<(String, usize)> {
    let want = size.min(max_bytes as u64);
    file.seek(SeekFrom::Start(size - want)).ok()?;
    let mut bytes = Vec::with_capacity(want as usize);
    file.take(want).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines().rev().take(max_lines).collect::<Vec<_>>();
    lines.reverse();
    let mut tail = lines.join("\n");

    // Control characters and invalid UTF-8 can expand on the wire. Keep the
    // newest complete characters when the escaped representation is larger.
    let mut wire_bytes = 0;
    for (offset, ch) in tail.char_indices().rev() {
        let len = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => 2,
            '\x00'..='\x1f' => 6,
            _ => ch.len_utf8(),
        };
        if wire_bytes + len > max_bytes {
            tail.drain(..offset + ch.len_utf8());
            break;
        }
        wire_bytes += len;
    }
    Some((tail, wire_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_heartbeats_skip_unchanged_logs_and_rotate_bounded_batches() {
        let dir = std::env::temp_dir().join(synora_core::RunId::new().to_string());
        std::fs::create_dir(&dir).unwrap();
        let mut runs = Vec::new();
        let mut jobs = Vec::new();
        for i in 0..40 {
            let job = format!("job-{i}");
            std::fs::create_dir(dir.join(&job)).unwrap();
            std::fs::write(dir.join(&job).join("current.log"), "start").unwrap();
            runs.push(RunLease {
                run_id: i.to_string(),
                lease_token: format!("token-{i}"),
            });
            jobs.push(job);
        }
        let mut cache = LiveLogs::default();
        assert_eq!(cache.collect(&dir, &runs, &jobs).len(), 32);
        assert_eq!(cache.collect(&dir, &runs, &jobs).len(), 8);
        assert!(cache.collect(&dir, &runs, &jobs).is_empty());
        runs[0].lease_token = "retry".into();
        let retry = cache.collect(&dir, &runs, &jobs);
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].run_id, "0");
        for job in &jobs[..8] {
            std::fs::write(dir.join(job).join("current.log"), vec![0; 256 * 1024]).unwrap();
        }
        let first = cache.collect(&dir, &runs, &jobs);
        assert_eq!(first.len(), 4);
        assert!(serde_json::to_vec(&first).unwrap().len() < 2 * 1024 * 1024);
        let second = cache.collect(&dir, &runs, &jobs);
        assert_eq!(second.len(), 4);
        assert!(first
            .iter()
            .all(|a| second.iter().all(|b| a.run_id != b.run_id)));
        cache.collect(&dir, &[], &[]);
        assert!(cache.sent.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn log_tail_preserves_recent_lines_and_bounds_json_escaping() {
        let dir = std::env::temp_dir().join(synora_core::RunId::new().to_string());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("current.log");
        std::fs::write(&path, "start\nsecond\r\nthird\n").unwrap();
        assert_eq!(tail_run_log(&path, 2, 100).unwrap(), "second\nthird");
        std::fs::write(&path, format!("{}同步完成", "\0".repeat(200))).unwrap();
        let tail = tail_run_log(&path, 200, 128).unwrap();
        assert!(tail.ends_with("同步完成"));
        assert!(serde_json::to_vec(&tail).unwrap().len() <= 128 + 2);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
