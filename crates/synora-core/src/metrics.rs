//! Prometheus text-format registry for manager and standalone metrics.

use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricType {
    Gauge,
    Counter,
}

impl MetricType {
    fn as_str(&self) -> &'static str {
        match self {
            MetricType::Gauge => "gauge",
            MetricType::Counter => "counter",
        }
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Labels(Vec<(String, String)>);

impl Labels {
    fn new(labels: &[(&str, &str)]) -> Self {
        let mut sorted: Vec<_> = labels
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        sorted.sort_unstable();
        Self(sorted)
    }

    fn has(&self, label: &str, value: &str) -> bool {
        self.0.iter().any(|(k, v)| k == label && v == value)
    }

    fn render(&self, out: &mut String) {
        if self.0.is_empty() {
            return;
        }
        out.push('{');
        for (i, (k, v)) in self.0.iter().enumerate() {
            if i != 0 {
                out.push(',');
            }
            out.push_str(k);
            out.push_str("=\"");
            for ch in v.chars() {
                match ch {
                    '\\' => out.push_str("\\\\"),
                    '"' => out.push_str("\\\""),
                    '\n' => out.push_str("\\n"),
                    _ => out.push(ch),
                }
            }
            out.push('"');
        }
        out.push('}');
    }
}

struct Entry {
    kind: MetricType,
    value: f64,
}

type Series = BTreeMap<Labels, Entry>;

/// Group by metric so heartbeat cleanup and job status changes only visit
/// the affected series. Both levels stay ordered for direct exposition.
#[derive(Default)]
pub struct Metrics {
    entries: std::sync::Mutex<BTreeMap<String, Series>>,
}

impl Metrics {
    pub fn new() -> Self {
        Self::default()
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Series>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_gauge(&self, name: &str, labels: &[(&str, &str)], value: f64) {
        let labels = Labels::new(labels);
        self.entries().entry(name.to_owned()).or_default().insert(
            labels,
            Entry {
                kind: MetricType::Gauge,
                value,
            },
        );
    }

    /// Replace all samples of this gauge for the job, including any stale
    /// worker labels left over from a previous assignment.
    pub fn set_job_gauge(&self, name: &str, job: &str, labels: &[(&str, &str)], value: f64) {
        let labels = Labels::new(labels);
        let mut entries = self.entries();
        let series = entries.entry(name.to_owned()).or_default();
        series.retain(|key, _| !key.has("job", job));
        series.insert(
            labels,
            Entry {
                kind: MetricType::Gauge,
                value,
            },
        );
    }

    pub fn remove_job_metric(&self, name: &str, job: &str) {
        if let Some(series) = self.entries().get_mut(name) {
            series.retain(|key, _| !key.has("job", job));
        }
    }

    pub fn remove_job_worker_metric(&self, name: &str, job: &str, worker: &str) {
        if let Some(series) = self.entries().get_mut(name) {
            series.retain(|key, _| !(key.has("job", job) && key.has("worker", worker)));
        }
    }

    /// A heartbeat is authoritative for this worker's run-scoped gauges.
    pub fn remove_worker_metrics(&self, names: &[&str], worker: &str) {
        let mut entries = self.entries();
        for &name in names {
            if let Some(series) = entries.get_mut(name) {
                series.retain(|key, _| !key.has("worker", worker));
            }
        }
    }

    pub fn inc_counter(&self, name: &str, labels: &[(&str, &str)], delta: f64) {
        let labels = Labels::new(labels);
        self.entries()
            .entry(name.to_owned())
            .or_default()
            .entry(labels)
            .or_insert(Entry {
                kind: MetricType::Counter,
                value: 0.0,
            })
            .value += delta;
    }

    pub fn remove_job(&self, job: &str) {
        for series in self.entries().values_mut() {
            series.retain(|key, _| !key.has("job", job));
        }
    }

    /// Prometheus exposition format (one TYPE line per metric, then samples).
    pub fn render(&self) -> String {
        use std::fmt::Write;
        let entries = self.entries();
        let mut out = String::with_capacity(entries.values().map(Series::len).sum::<usize>() * 80);
        for (name, series) in entries.iter() {
            let Some((_, first)) = series.first_key_value() else {
                continue;
            };
            let _ = writeln!(out, "# TYPE {name} {}", first.kind.as_str());
            for (labels, entry) in series {
                out.push_str(name);
                labels.render(&mut out);
                let _ = writeln!(out, " {}", entry.value);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_is_prometheus_text() {
        let m = Metrics::new();
        m.set_gauge(
            "synora_job_status",
            &[("job", "ubuntu"), ("worker", "local")],
            1.0,
        );
        m.inc_counter("synora_job_runs_total", &[("job", "ubuntu")], 2.0);
        let out = m.render();
        assert!(out.contains("# TYPE synora_job_status gauge"), "{out}");
        assert!(
            out.contains("synora_job_status{job=\"ubuntu\",worker=\"local\"} 1"),
            "{out}"
        );
        assert!(
            out.contains("# TYPE synora_job_runs_total counter"),
            "{out}"
        );
        assert!(
            out.contains("synora_job_runs_total{job=\"ubuntu\"} 2"),
            "{out}"
        );
    }

    #[test]
    fn labels_sorted_for_identity() {
        let m = Metrics::new();
        m.set_gauge("x", &[("a", "1"), ("b", "2")], 1.0);
        m.set_gauge("x", &[("b", "2"), ("a", "1")], 3.0); // same identity, overwrites
        let out = m.render();
        assert_eq!(out.matches("x{").count(), 1); // one sample (TYPE lines have no braces)
        assert!(out.contains("x{a=\"1\",b=\"2\"} 3"), "{out}");
    }

    #[test]
    fn label_escaping() {
        let m = Metrics::new();
        m.set_gauge("x", &[("k", "a\"b\\c")], 1.0);
        let out = m.render();
        assert!(out.contains("x{k=\"a\\\"b\\\\c\"} 1"), "{out}");
    }

    #[test]
    fn remove_job_drops_labeled_samples() {
        let m = Metrics::new();
        m.set_gauge(
            "synora_job_status",
            &[("job", "gone"), ("worker", "w")],
            3.0,
        );
        m.set_gauge(
            "synora_job_status",
            &[("job", "keep"), ("worker", "w")],
            5.0,
        );
        m.inc_counter("synora_job_runs_total", &[("job", "gone")], 1.0);
        m.remove_job("gone");
        let out = m.render();
        assert!(!out.contains("gone"), "{out}");
        assert!(out.contains("job=\"keep\""), "{out}");
    }

    #[test]
    fn set_job_gauge_replaces_stale_worker_series() {
        let m = Metrics::new();
        m.set_job_gauge(
            "synora_job_status",
            "rustup",
            &[("job", "rustup"), ("worker", "local")],
            6.0,
        );
        m.set_job_gauge(
            "synora_job_status",
            "rustup",
            &[("job", "rustup"), ("worker", "mirror-zfs")],
            4.0,
        );
        let out = m.render();
        assert!(!out.contains("worker=\"local\""), "{out}");
        assert!(out.contains("worker=\"mirror-zfs\""), "{out}");
        assert_eq!(out.matches("synora_job_status{").count(), 1, "{out}");
        assert!(out.contains("} 4"), "{out}");
    }

    #[test]
    fn scoped_cleanup_keeps_other_jobs_workers_and_counters() {
        let m = Metrics::new();
        for (job, worker) in [("a", "w1"), ("a", "w2"), ("b", "w1")] {
            m.set_gauge("memory", &[("job", job), ("worker", worker)], 12.0);
            m.inc_counter("runs", &[("job", job)], 1.0);
        }
        m.remove_job_worker_metric("memory", "a", "w1");
        assert_eq!(
            m.render(),
            concat!(
                "# TYPE memory gauge\n",
                "memory{job=\"a\",worker=\"w2\"} 12\n",
                "memory{job=\"b\",worker=\"w1\"} 12\n",
                "# TYPE runs counter\n",
                "runs{job=\"a\"} 2\n",
                "runs{job=\"b\"} 1\n"
            )
        );
        m.remove_job_metric("memory", "b");
        m.remove_worker_metrics(&["memory"], "w2");
        m.remove_job("a");
        assert_eq!(m.render(), "# TYPE runs counter\nruns{job=\"b\"} 1\n");
    }

    #[test]
    fn run_scoped_metrics_can_be_cleared_by_worker() {
        let m = Metrics::new();
        m.set_gauge(
            "synora_job_memory_bytes",
            &[("job", "done"), ("worker", "w1")],
            1024.0,
        );
        m.set_gauge(
            "synora_job_memory_bytes",
            &[("job", "running"), ("worker", "w2")],
            2048.0,
        );
        m.remove_worker_metrics(&["synora_job_memory_bytes"], "w1");
        let out = m.render();
        assert!(!out.contains("job=\"done\""), "{out}");
        assert!(out.contains("job=\"running\""), "{out}");
    }
}
