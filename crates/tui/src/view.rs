use super::*;
use editing::sensitive;

use ratatui::widgets::{BorderType, Wrap};
use unicode_width::UnicodeWidthStr;

const ACCENT: Color = Color::Cyan;
const MUTED: Color = Color::Gray;

fn bold(color: Color) -> Style {
    Style::default().fg(color).bold()
}

pub(super) fn panel(title: &str) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(format!(" {title} "), bold(ACCENT)))
}

pub(super) fn empty(f: &mut Frame, area: Rect, title: &str, message: &str) {
    f.render_widget(
        Paragraph::new(format!("\n {message}"))
            .wrap(Wrap { trim: false })
            .block(panel(title)),
        area,
    );
}

fn table<'a>(
    title: &str,
    columns: &[(&'static str, u16)],
    rows: Vec<Row<'a>>,
    selected: Option<usize>,
) -> Table<'a> {
    let count = rows.len();
    let block = panel(title).title_bottom(
        Line::from(format!(" {}/{} ", selected.map_or(0, |i| i + 1), count)).right_aligned(),
    );
    let widths: Vec<_> = columns
        .iter()
        .map(|(_, width)| {
            if *width == 0 {
                Constraint::Fill(1)
            } else {
                Constraint::Length(*width)
            }
        })
        .collect();
    Table::new(rows, widths)
        .header(
            Row::new(columns.iter().map(|(key, _)| *key).collect::<Vec<_>>()).style(bold(MUTED)),
        )
        .block(block)
        .highlight_symbol("› ")
        .row_highlight_style(Style::default().fg(Color::Black).bg(ACCENT).bold())
}

fn short_ts(ts: Option<i64>) -> String {
    ts.and_then(|n| time::OffsetDateTime::from_unix_timestamp(n).ok())
        .map(|t| {
            format!(
                "{:02}-{:02} {:02}:{:02}",
                t.month() as u8,
                t.day(),
                t.hour(),
                t.minute()
            )
        })
        .unwrap_or_else(|| "—".into())
}

fn elapsed(secs: i64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m{:02}s", secs / 60, secs % 60),
        3600..=86399 => format!("{}h{:02}m", secs / 3600, secs / 60 % 60),
        _ if secs > 0 => format!("{}d{:02}h", secs / 86400, secs / 3600 % 24),
        _ => "—".into(),
    }
}

fn age(t: i64) -> String {
    if t <= 0 {
        return "—".into();
    }
    elapsed((time::OffsetDateTime::now_utc().unix_timestamp() - t).max(0))
}

fn duration(run: &api::RunDTO) -> String {
    if let Some(n) = run.duration_secs {
        return elapsed(n);
    }
    if let Some(start) = run.started_at {
        if let Some(end) = run.finished_at {
            return elapsed(end - start);
        }
        if Filter::Active.matches(&run.status.to_ascii_lowercase()) {
            return age(start);
        }
    }
    "—".into()
}

fn render_jobs(f: &mut Frame, app: &mut App, snap: &Snapshot, area: Rect) {
    let visible = app.visible_jobs(snap);
    let mut title = format!("Jobs  {}", app.filter.label());
    if let Some(w) = &app.worker_filter {
        title.push_str(&format!("  @{w}"));
    }
    if !app.query().is_empty() {
        title.push_str(&format!("  /{}", app.query()));
    }
    if visible.len() != snap.jobs.len() {
        title.push_str(&format!("  {} of {}", visible.len(), snap.jobs.len()));
    }
    if area.width >= 55 {
        title.push_str(&format!("   Sort · {}", app.order.label()));
    }
    if visible.is_empty() {
        let message = if let Some(error) = &snap.error {
            error.as_str()
        } else if !snap.loaded && snap.jobs.is_empty() {
            "Connecting to the manager…"
        } else if snap.jobs.is_empty() {
            "No jobs configured."
        } else {
            "No matches. Esc clears filters."
        };
        empty(f, area, &title, message);
        return;
    }
    let w = area.width;
    let mut cols = vec![("JOB", 0), ("STATUS", 11)];
    if w >= 51 {
        cols.push(("WORKER", 13));
    }
    if w >= 66 {
        cols.push(("NEXT · UTC", 11));
    }
    if w >= 78 {
        cols.push(("SIZE", 11));
    }
    if w >= 92 {
        cols.push(("LAST · UTC", 11));
    }
    if w >= 102 {
        cols.push(("ELAPSED", 8));
    }
    if w >= 118 {
        cols.push(("PROVIDER", 15));
    }
    let rows = visible
        .iter()
        .map(|j| {
            let mut cells = vec![
                j.name.clone(),
                if j.enabled {
                    status_label(&j.status)
                } else {
                    "disabled".into()
                },
            ];
            if w >= 51 {
                cells.push(job_worker(j).into());
            }
            if w >= 66 {
                cells.push(short_ts(j.next_run));
            }
            if w >= 78 {
                cells.push(fmt_size(j.size_bytes));
            }
            if w >= 92 {
                cells.push(short_ts(
                    j.last_run
                        .as_ref()
                        .map(|r| r.started_at.unwrap_or(r.created_at)),
                ));
            }
            if w >= 102 {
                cells.push(j.last_run.as_ref().map(duration).unwrap_or_default());
            }
            if w >= 118 {
                cells.push(j.provider.clone());
            }
            Row::new(cells).style(Style::default().fg(if j.enabled {
                status_color(&j.status)
            } else {
                Color::DarkGray
            }))
        })
        .collect();
    f.render_stateful_widget(
        table(&title, &cols, rows, app.jobs_state.selected()),
        area,
        &mut app.jobs_state,
    );
}

fn render_job_detail(f: &mut Frame, app: &mut App, snap: &Snapshot, area: Rect) {
    let Some(job) = app.selected_job(snap) else {
        empty(f, area, "Detail", "Job unavailable. Esc returns to jobs.");
        return;
    };
    let runs = snap.history_for(app);
    let selected = app
        .history_state
        .selected()
        .and_then(|i| runs.get(i))
        .or_else(|| {
            job.last_run
                .as_ref()
                .filter(|_| app.history_pages.is_empty())
        });
    let message = selected.and_then(|r| r.message.as_deref()).unwrap_or("");
    let height = area.height;
    let info = if height >= 15 {
        5
    } else if height >= 10 {
        3
    } else {
        1
    };
    let msg_h = if height >= 13 && !message.is_empty() {
        (height / 4).clamp(3, 6)
    } else {
        0
    };
    let [top, history, bottom] = Layout::vertical([
        Constraint::Length(info),
        Constraint::Min(0),
        Constraint::Length(msg_h),
    ])
    .areas(area);
    let title = Line::from(vec![
        Span::styled(format!(" {}  ", job.name), bold(ACCENT)),
        Span::styled(status_label(&job.status), bold(status_color(&job.status))),
        Span::raw(format!(
            "   {}   {}   {}",
            job.provider,
            job_worker(job),
            fmt_size(job.size_bytes)
        )),
    ]);
    let details = vec![
        title,
        Line::from(format!(
            " Schedule   {}    Next  {}",
            job.schedule,
            fmt_ts(job.next_run)
        )),
        Line::from(format!(" Storage    {}", job.storage_path)),
        Line::from(format!(
            " Upstream   {}",
            job.upstream.as_deref().unwrap_or("—")
        )),
        Line::from(format!(
            " Assigned   {}    Last worker  {}",
            job.configured_worker.as_deref().unwrap_or("auto"),
            job_worker(job)
        )),
    ];
    f.render_widget(Paragraph::new(details), top);
    if !message.is_empty() && msg_h > 0 {
        f.render_widget(
            Paragraph::new(message)
                .wrap(Wrap { trim: false })
                .block(panel("Run message  ·  Enter to expand")),
            bottom,
        );
    }
    app.page = usize::from(history.height.saturating_sub(3)).max(1);
    let label = match (!app.history_pages.is_empty(), snap.has_older_runs(app)) {
        (true, true) => "Run history  ·  UTC  ·  ← Newer  Older →",
        (true, false) => "Run history  ·  UTC  ·  ← Newer",
        (false, true) => "Run history  ·  UTC  ·  Older →",
        _ => "Run history  ·  UTC",
    };
    if runs.is_empty() {
        let error = snap.panel_failure(&Panel::Detail(
            job.name.clone(),
            app.history_pages.last().cloned(),
        ));
        empty(
            f,
            history,
            label,
            error.unwrap_or(if !snap.history_matches(app) {
                "Loading runs…"
            } else if app.history_pages.is_empty() {
                "No recorded runs."
            } else {
                "No earlier runs. Home returns to the latest."
            }),
        );
        return;
    }
    let w = area.width;
    let mut cols = vec![("START", 11), ("STATUS", 11), ("ELAPSED", 8)];
    if w >= 44 {
        cols.push(("EXIT", 4));
    }
    if w >= 55 {
        cols.push(("RUN ID", 8));
    }
    if w >= 66 {
        cols.push(("BYTES", 11));
    }
    if w >= 81 {
        cols.push(("WORKER", 13));
    }
    if w >= 91 {
        cols.push(("RETRIES", 7));
    }
    if w >= 106 {
        cols.push(("MESSAGE", 0));
    }
    let rows = runs
        .iter()
        .map(|r| {
            let mut cells = vec![
                short_ts(Some(r.started_at.unwrap_or(r.created_at))),
                status_label(&r.status),
                duration(r),
            ];
            if w >= 44 {
                cells.push(
                    r.exit_code
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "—".into()),
                );
            }
            if w >= 55 {
                cells.push(r.id.chars().take(8).collect());
            }
            if w >= 66 {
                cells.push(fmt_size(r.bytes_transferred));
            }
            if w >= 81 {
                cells.push(r.worker_id.clone().unwrap_or_default());
            }
            if w >= 91 {
                cells.push(r.retry_count.to_string());
            }
            if w >= 106 {
                cells.push(
                    r.message
                        .as_deref()
                        .unwrap_or("")
                        .chars()
                        .take(w as usize)
                        .collect(),
                );
            }
            Row::new(cells).style(Style::default().fg(status_color(&r.status)))
        })
        .collect();
    f.render_stateful_widget(
        table(label, &cols, rows, app.history_state.selected()),
        history,
        &mut app.history_state,
    );
}

fn render_workers(f: &mut Frame, app: &mut App, snap: &Snapshot, area: Rect) {
    if snap.workers.is_empty() {
        empty(
            f,
            area,
            "Workers",
            snap.worker_error.as_deref().unwrap_or(if snap.loaded {
                "No workers registered."
            } else {
                "Loading workers…"
            }),
        );
        return;
    }
    let width = area.width;
    let mut cols = vec![("ID", 0), ("STATUS", 10), ("SLOTS", 8)];
    if width >= 53 {
        cols.push(("HEARTBEAT", 9));
    }
    if width >= 66 {
        cols.push(("VERSION", 9));
    }
    if width >= 80 {
        cols.push(("HOST", 15));
    }
    if width >= 102 {
        cols.push(("LABELS", 20));
    }
    let rows = snap
        .workers
        .iter()
        .map(|w| {
            let capacity = w.capabilities["max_concurrency"]
                .as_u64()
                .map(|v| v.to_string())
                .unwrap_or_else(|| "—".into());
            let mut cells = vec![
                w.id.clone(),
                w.status.clone(),
                format!("{}/{capacity}", w.jobs_running),
            ];
            if width >= 53 {
                cells.push(age(w.last_heartbeat));
            }
            if width >= 66 {
                cells.push(w.version.clone());
            }
            if width >= 80 {
                cells.push(w.hostname.clone());
            }
            if width >= 102 {
                cells.push(w.labels.join(", "));
            }
            Row::new(cells).style(Style::default().fg(status_color(&w.status)))
        })
        .collect();
    f.render_stateful_widget(
        table("Workers", &cols, rows, app.workers_state.selected()),
        area,
        &mut app.workers_state,
    );
}

fn render_proxies(f: &mut Frame, app: &mut App, snap: &Snapshot, area: Rect) {
    if snap.proxies.is_empty() {
        empty(
            f,
            area,
            "Proxies",
            snap.proxy_error.as_deref().unwrap_or(if snap.proxy_loaded {
                "No proxies configured."
            } else {
                "Loading proxies…"
            }),
        );
        return;
    }
    let width = area.width;
    let mut cols = vec![("NAME", 0), ("HEALTH", 7), ("LATENCY", 8)];
    if width >= 47 {
        cols.push(("TYPE", 8));
    }
    if width >= 63 {
        cols.push(("LAST PROBE", 10));
    }
    if width >= 84 {
        cols.push(("EXPOSE", 21));
    }
    if width >= 111 {
        cols.push(("EGRESS IP", if width >= 130 { 39 } else { 20 }));
    }
    let rows = snap
        .proxies
        .iter()
        .map(|p| {
            let get = |k: &str| p[k].as_str().unwrap_or("—").to_owned();
            let probe = p["last_probe_at"].as_i64().unwrap_or(0);
            let (health, color) = match p["healthy"].as_bool() {
                Some(true) => ("UP", Color::Green),
                Some(false) if probe > 0 => ("DOWN", Color::Red),
                _ => ("UNKNOWN", Color::Yellow),
            };
            let latency = p["latency_ms"]
                .as_u64()
                .map(|v| format!("{v} ms"))
                .unwrap_or_else(|| "—".into());
            let mut cells = vec![get("name"), health.into(), latency];
            if width >= 47 {
                cells.push(get("type"));
            }
            if width >= 63 {
                cells.push(age(probe));
            }
            if width >= 84 {
                cells.push(get("expose"));
            }
            if width >= 111 {
                cells.push(get("egress_ip"));
            }
            Row::new(cells).style(Style::default().fg(color))
        })
        .collect();
    f.render_stateful_widget(
        table("Proxies", &cols, rows, app.proxies_state.selected()),
        area,
        &mut app.proxies_state,
    );
}

fn render_spec_edit(f: &mut Frame, app: &App, snap: &Snapshot, area: Rect) {
    let name = app.edit_job.as_deref().unwrap_or("—");
    let changed = app.spec_original != snap.spec_json;
    let title = format!(
        "Edit  {name}{}  {}/{}",
        if changed { " *" } else { "" },
        app.spec_field + 1,
        snap.spec_fields.len()
    );
    let height = usize::from(area.height.saturating_sub(2));
    let from = app
        .spec_field
        .saturating_sub(height / 2)
        .min(snap.spec_fields.len().saturating_sub(height));
    let items: Vec<ListItem> = snap
        .spec_fields
        .iter()
        .enumerate()
        .skip(from)
        .take(height)
        .map(|(i, (key, value))| {
            let selected = i == app.spec_field;
            let shown = if value.is_empty() || value == "[]" {
                "—"
            } else if !app.reveal && sensitive(key, value) {
                "•••  Ctrl+T to reveal"
            } else {
                value
            };
            let line = format!("{} {key:<22} {shown}", if selected { "›" } else { " " });
            let style = if selected {
                Style::default().fg(Color::Black).bg(ACCENT)
            } else {
                Style::default()
            };
            ListItem::new(line).style(style)
        })
        .collect();
    f.render_widget(List::new(items).block(panel(&title)), area);
}

fn active_line(text: &str, column: usize, width: u16) -> (&str, u16) {
    let end = char_byte(text, column);
    let x = text[..end].width();
    let start = x.saturating_sub(usize::from(width.saturating_sub(1)));
    let visible = logs::skip_columns(text, start);
    (
        visible,
        text[text.len() - visible.len()..end].width() as u16,
    )
}

fn cursor(f: &mut Frame, area: Rect, x: u16, y: u16) {
    if x < area.width && y < area.height {
        f.set_cursor_position((area.x + x, area.y + y));
    }
}

fn render_config(f: &mut Frame, app: &App, area: Rect) {
    let name = |i| {
        app.config_files
            .get(i)
            .and_then(|p: &PathBuf| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("—")
    };
    let w = if area.width >= 78 {
        (area.width / 4).min(34)
    } else {
        0
    };
    let [files, body] = Layout::horizontal([Constraint::Length(w), Constraint::Min(0)]).areas(area);
    let height = usize::from(area.height.saturating_sub(2));
    if w > 0 {
        let from = app
            .config_idx
            .saturating_sub(height / 2)
            .min(app.config_files.len().saturating_sub(height));
        let items: Vec<ListItem> = (from..app.config_files.len())
            .take(height)
            .map(|i| {
                if i == app.config_idx {
                    ListItem::new(format!("› {}", name(i))).style(bold(ACCENT))
                } else {
                    ListItem::new(format!("  {}", name(i)))
                }
            })
            .collect();
        f.render_widget(
            List::new(items).block(panel(&format!(
                "Files  {}/{}",
                app.config_idx + 1,
                app.config_files.len()
            ))),
            files,
        );
    }
    let title = format!(
        "{}{}  {}:{}",
        name(app.config_idx),
        if app.dirty { " *" } else { "" },
        app.cur_row + 1,
        app.cur_col + 1
    );
    let block = panel(&title);
    let inside = block.inner(body);
    let from = app
        .cur_row
        .saturating_sub(height / 2)
        .min(app.file_lines.len().saturating_sub(height));
    let mut x = 0;
    let rows: Vec<_> = app
        .file_lines
        .iter()
        .enumerate()
        .skip(from)
        .take(height)
        .map(|(i, line)| {
            let mut style = Style::default();
            let masked;
            let line = if let Some((key, value)) = line
                .split_once('=')
                .filter(|(k, v)| !app.reveal && sensitive(k, v))
            {
                masked = format!("{key}={}", "•".repeat(value.chars().count().min(48)));
                &masked
            } else {
                line
            };
            let shown = if i == app.cur_row {
                let (shown, col) = active_line(line, app.cur_col, inside.width.saturating_sub(2));
                x = col + 2;
                style = style.fg(ACCENT);
                shown
            } else {
                line.as_str()
            };
            Line::styled(
                format!("{} {shown}", if i == app.cur_row { "›" } else { " " }),
                style,
            )
        })
        .collect();
    f.render_widget(Paragraph::new(rows).block(block), body);
    if matches!(app.input, Input::None) {
        cursor(f, inside, x, app.cur_row.saturating_sub(from) as u16);
    }
}

fn help(app: &App) -> String {
    let mut keys = vec![
        "1–5 / F1–F5   Jobs, workers, proxies, detail, latest log",
        "Tab / Shift+Tab   Cycle views      Esc   Back / clear a filter",
        "↑ ↓  or  j k   Select     PgUp PgDn   Page     Home End   First / last",
        "R   Refresh now      ?   Toggle help      q / F10   Quit",
        "",
        "Jobs",
        "/   Filter as you type. Enter applies, Esc restores the old selection.",
        "f   Failures, warnings, cancellations and retries",
        "a   Active jobs     p   Queued / retrying     o   Cycle sort order",
        "Enter   Run history     l   Latest log     r   Run now     s   Stop",
        "D   Delete job and its history. Destructive actions need confirmation.",
        "",
        "Details and logs",
        "↑ ↓   Select run in history     Enter   Read the full run message",
        "← →   Newer / older runs       Home   Latest     /   Jump to UTC date",
        "[ ]   Previous / next job       l   Latest job log",
        "In logs, ↑ ↓ switch jobs. j k scroll a line. Space pauses or resumes.",
        "← →   Pan long lines     w   Wrap lines     /   Filter log lines",
        "Home   Oldest loaded line     End   Follow the live tail",
        "",
        "Workers",
        "Enter   Show jobs by last worker     d   Remove worker",
    ];
    if app.cfg_path.is_some() {
        keys.extend([
            "",
            "Local manager",
            "6 / F6   Edit files     n   New job     e   Edit job     w   Assign worker",
            "Proxies   a   Add proxy    w   Register WARP    e   Edit files",
            "Files   Ctrl+P   Find file    Tab / Shift+Tab   Switch    Ctrl+S   Save",
        ]);
    }
    keys.join("\n")
}

fn overlay(f: &mut Frame, title: &str, text: &str, scroll: usize, danger: bool, limit: &mut usize) {
    let full = f.area();
    let width = full.width.min(84);
    let mut lines = Vec::new();
    for line in text.lines() {
        logs::wrap_line(line, usize::from(width.saturating_sub(2)), &mut lines);
    }
    let count = lines.len();
    let para = Paragraph::new(lines.into_iter().map(Line::from).collect::<Vec<_>>());
    let height = (count.saturating_add(2).min(full.height as usize)) as u16;
    let rect = Rect::new(
        (full.width - width) / 2,
        (full.height - height) / 2,
        width,
        height,
    );
    *limit = count.saturating_sub(height.saturating_sub(2) as usize);
    let offset = scroll.min(*limit);
    let mut block = panel(title);
    if danger {
        block = block.border_style(Style::default().fg(Color::Yellow));
    }
    if count + 2 > usize::from(height) {
        block = block.title_bottom(" ↑↓ scroll   Esc close ");
    }
    f.render_widget(Clear, rect);
    f.render_widget(
        para.block(block)
            .scroll((offset.min(u16::MAX as usize) as u16, 0)),
        rect,
    );
}

fn render_input(f: &mut Frame, app: &mut App, snap: &Snapshot) {
    let mut list = Vec::new();
    let mut selected = 0;
    let (title, prompt) = match &app.input {
        Input::None => return,
        Input::Help(scroll) => {
            return overlay(
                f,
                "Shortcuts",
                &help(app),
                *scroll,
                false,
                &mut app.overlay_limit,
            )
        }
        Input::Confirm(action) => {
            let prompt = match action {
                Confirmation::Stop { name, .. } => format!("Stop the current sync for {name}?"),
                Confirmation::Remove(id) => format!("Remove worker {id} from the manager?"),
                Confirmation::Delete(name) => {
                    format!("Delete {name} from configuration and remove its history and logs?")
                }
                Confirmation::DiscardFile | Confirmation::DiscardSpec => {
                    "Discard unsaved changes?".into()
                }
                Confirmation::Warp => {
                    "Detect WARP on this host, update cf-warp and reload the manager?".into()
                }
            };
            return overlay(
                f,
                "Confirm",
                &format!(" {prompt}\n\n y  Confirm     n / Esc  Cancel"),
                0,
                true,
                &mut app.overlay_limit,
            );
        }
        Input::Run(run, scroll) => {
            let body=format!("{}\n{}    {}    {}\nStarted   {}\nFinished  {}\nExit {}    Retries {}    Received {}\n\n{}",
                run.id,status_label(&run.status),run.worker_id.as_deref().unwrap_or("—"),duration(run),
                fmt_ts(run.started_at),fmt_ts(run.finished_at),run.exit_code.map(|v|v.to_string()).unwrap_or_else(||"—".into()),
                run.retry_count,fmt_size(run.bytes_transferred),run.message.as_deref().unwrap_or("No message."));
            return overlay(
                f,
                &run.job_id,
                &body,
                *scroll,
                false,
                &mut app.overlay_limit,
            );
        }
        Input::Search => ("Find jobs", "Name"),
        Input::HistoryDate => ("Runs through date (UTC)", "YYYY-MM-DD"),
        Input::FindLog => ("Filter log", "Text"),
        Input::FindSetting => {
            let fields = app.mode == Mode::SpecEdit;
            list = app
                .matches_in_editor(snap)
                .into_iter()
                .map(|i| {
                    if fields {
                        snap.spec_fields[i].0.clone()
                    } else {
                        let path = &app.config_files[i];
                        if let Some(base) = app.config_files.first().and_then(|p| p.parent()) {
                            path.strip_prefix(base)
                                .unwrap_or(path)
                                .display()
                                .to_string()
                        } else {
                            path.display().to_string()
                        }
                    }
                })
                .collect();
            if list.is_empty() {
                list.push("No matches".into());
            }
            selected = app.match_index;
            if fields {
                ("Find field", "Field")
            } else {
                ("Find file", "File")
            }
        }
        Input::ProxyName => ("New proxy  1/3", "Name"),
        Input::ProxyUrl { .. } => ("New proxy  2/3 · http:// or socks5h://", "URL"),
        Input::ProxyExpose { .. } => ("New proxy  3/3", "Expose (optional)"),
        Input::JobName => ("New job  1/5", "Name"),
        Input::JobUpstream { provider, .. } => (
            "New job  3/5",
            match provider.as_str() {
                "docker" => "Image",
                "script" => "Command",
                _ => "Upstream",
            },
        ),
        Input::JobStorage { .. } => ("New job  4/5", "Storage path"),
        Input::SpecValue { field } => ("Edit value", field.as_str()),
        Input::WorkerSelect { job, candidates } => {
            list.clone_from(candidates);
            selected = app.input_buf.parse().unwrap_or(0);
            (job.as_str(), "Assign worker")
        }
        Input::Pick {
            title,
            options,
            idx,
            ..
        } => {
            list = options.iter().map(|(name, _)| name.clone()).collect();
            selected = *idx;
            (title.as_str(), "↑↓ select")
        }
        Input::ListEdit { field, items, idx } => {
            list.clone_from(items);
            if list.is_empty() {
                list.push("(empty)".into());
            }
            selected = *idx;
            (field.as_str(), "a add   d remove   Esc done")
        }
    };
    let full = f.area();
    let rows = list
        .len()
        .min(10)
        .min(full.height.saturating_sub(3) as usize);
    let height = (rows as u16 + 3).min(full.height);
    let rect = Rect::new(0, full.height - height, full.width, height);
    let show_input = !matches!(
        &app.input,
        Input::Pick { .. } | Input::ListEdit { .. } | Input::WorkerSelect { .. }
    );
    let hint = if matches!(app.input, Input::ListEdit { .. }) {
        ""
    } else {
        " · Enter apply   Esc cancel"
    };
    let block = panel(&format!("{title}{hint}"));
    let mut inner = block.inner(rect);
    f.render_widget(Clear, rect);
    f.render_widget(block, rect);
    let prompt = format!("{prompt}  ");
    let label = prompt.width() as u16;
    if show_input {
        let masked;
        let sensitive_input = match &app.input {
            Input::ProxyUrl { .. } => true,
            Input::SpecValue { field } => sensitive(field, &app.input_buf),
            Input::JobUpstream { provider, .. } => {
                provider == "script" || sensitive("upstream", &app.input_buf)
            }
            _ => false,
        };
        let text = if sensitive_input && !app.reveal {
            masked = "•".repeat(app.input_buf.chars().count());
            &masked
        } else {
            &app.input_buf
        };
        let (shown, x) = active_line(text, app.input_cursor, inner.width.saturating_sub(label));
        f.render_widget(
            Line::from(vec![Span::styled(prompt, bold(ACCENT)), Span::raw(shown)]),
            inner,
        );
        cursor(f, inner, x + label, 0);
    } else {
        f.render_widget(Line::from(prompt), inner);
    }
    inner.y += 1;
    inner.height = inner.height.saturating_sub(1);
    let start = selected
        .saturating_sub(rows / 2)
        .min(list.len().saturating_sub(rows));
    for (i, entry) in list.iter().enumerate().skip(start).take(rows) {
        let highlight = i == selected;
        let entry = if !app.reveal
            && matches!(&app.input,Input::ListEdit{field,..} if sensitive(field,entry))
        {
            "•••  Ctrl+T to reveal"
        } else {
            entry.as_str()
        };
        f.render_widget(
            Line::styled(
                format!("{} {entry}", if highlight { "›" } else { " " }),
                if highlight {
                    bold(ACCENT)
                } else {
                    Style::default()
                },
            ),
            inner,
        );
        inner.y += 1;
        inner.height = inner.height.saturating_sub(1);
    }
}

fn summary<'a>(snap: &'a Snapshot, w: u16, mode: Mode) -> Line<'a> {
    let mut failed = 0;
    let mut warn = 0;
    let mut active = 0;
    let mut queued = 0;
    let mut cancelled = 0;
    for j in &snap.jobs {
        let status = j.status.to_ascii_lowercase();
        match status.as_str() {
            "failed" | "lost" => failed += 1,
            "success_with_warnings" => warn += 1,
            "cancelled" => cancelled += 1,
            s if Filter::Active.matches(s) => active += 1,
            s if Filter::Waiting.matches(s) => queued += 1,
            _ => {}
        }
    }
    let mut spans = vec![Span::styled(
        " Synora ",
        Style::default().fg(Color::Black).bg(ACCENT).bold(),
    )];
    if snap.error.is_some() || (mode == Mode::Workers && snap.worker_error.is_some()) {
        spans.push(Span::styled("  OFFLINE · cached", bold(Color::LightRed)));
    }
    let mut stat = |n, key: &str, color| {
        spans.push(Span::styled(
            format!("  {n} {key}"),
            if n == 0 {
                Style::default().fg(MUTED)
            } else {
                bold(color)
            },
        ))
    };
    stat(snap.jobs.len(), "jobs", MUTED);
    stat(active, "active", Color::LightGreen);
    stat(failed, "failed", Color::LightRed);
    if w >= 51 {
        stat(warn, "warn", Color::Yellow);
    }
    if w >= 62 {
        stat(queued, "queued", Color::LightBlue);
    }
    if w >= 77 && cancelled > 0 {
        stat(cancelled, "cancelled", Color::LightMagenta);
    }
    if w >= 92 {
        stat(snap.workers.len(), "workers", MUTED);
    }
    if w >= 110 {
        spans.push(Span::styled(
            format!("   v{}  ·  2s", env!("CARGO_PKG_VERSION")),
            Style::default().fg(MUTED),
        ));
    }
    Line::from(spans)
}

fn tabs(app: &App, width: u16) -> Line<'static> {
    let mut parts = Vec::new();
    for (n, (mode, label)) in [
        (Mode::Jobs, "Jobs"),
        (Mode::Workers, "Workers"),
        (Mode::Proxies, "Proxies"),
        (Mode::JobDetail, "Detail"),
        (Mode::Logs, "Logs"),
        (Mode::Config, "Config"),
    ]
    .into_iter()
    .enumerate()
    {
        if mode == Mode::Config && app.cfg_path.is_none() {
            continue;
        }
        let active = app.mode == mode || (app.mode == Mode::SpecEdit && mode == Mode::JobDetail);
        if width < 62 && !active {
            continue;
        }
        let key = if width >= 86 {
            format!("F{}", n + 1)
        } else {
            (n + 1).to_string()
        };
        parts.push(Span::styled(
            format!(" {key} {label} "),
            if active {
                Style::default().fg(Color::Black).bg(ACCENT).bold()
            } else {
                Style::default().fg(MUTED)
            },
        ));
    }
    if width < 62 {
        parts.push(Span::raw(" Tab next "));
    }
    parts.push(Span::styled(" ? Help  q Quit", bold(MUTED)));
    Line::from(parts)
}

fn hint(app: &App, width: u16) -> &'static str {
    match app.mode {
        Mode::Jobs if width<60 => " / Find  f Issues  Enter Detail  l Logs  ? Help",
        Mode::Jobs if width<94=> " / Find  f Issues  a Active  p Queue  o Sort  Enter Detail  l Logs  r Run",
        Mode::Jobs if app.cfg_path.is_some()=> " / Find  f Issues  a Active  p Queue  o Sort  Enter Detail  l Logs  r Run  s Stop  n New  e Edit",
        Mode::Jobs=> " / Find  f Issues  a Active  p Queue  o Sort  Enter Detail  l Logs  r Run  s Stop",
        Mode::JobDetail if width<73=>" ←→ Pages  / Date  Enter View  l Log  ? Help",
        Mode::JobDetail if width<100=>" ↑↓ Run  ←→ Pages  / Date  Home Latest  Enter View  l Log  [ ] Job  ? Help",
        Mode::JobDetail if app.cfg_path.is_some()=> " ←→ Pages  / Date  Home Latest  Enter View  l Latest log  [ ] Job  r Run  s Stop  w Pin  e Edit  Esc Back",
        Mode::JobDetail=> " ←→ Pages  / Date  Home Latest  Enter View  l Latest log  [ ] Job  r Run  s Stop  Esc Back",
        Mode::SpecEdit=> " / Find field  Enter Edit  Ctrl+T Reveal  Ctrl+S Save & reload  Esc Back",
        Mode::Workers=>" ↑↓ Worker  Enter Show jobs  d Remove  Esc Back",
        Mode::Proxies if app.cfg_path.is_some()=>" ↑↓ Proxy  a Add  w Register WARP  e Config  Esc Back",
        Mode::Proxies=>" ↑↓ Proxy  R Refresh  Esc Back",
        Mode::Config if width<72=>" ^P Find  Tab Next  ^T Reveal  ^S Save  Esc Back",
        Mode::Config=>" Ctrl+P Find  Tab Next  Shift+Tab Prev  Ctrl+T Reveal  Ctrl+S Save  Esc Back",
        Mode::Logs if width<68=>" / Find  w Wrap  PgUp Scroll  End Live  Esc Back",
        Mode::Logs=>" / Find  w Wrap  ←→ Pan  PgUp/Dn Scroll  End Live  ↑↓ Job  Esc Back",
    }
}

fn note(app: &App, snap: &Snapshot) -> String {
    match app.mode {
        Mode::Workers => app
            .workers_state
            .selected()
            .and_then(|i| snap.workers.get(i))
            .map(|w| {
                format!(
                    "{}   {}   v{}   {}   {}",
                    w.id,
                    w.hostname,
                    w.version,
                    w.address,
                    w.labels.join(", ")
                )
            }),
        Mode::Proxies => app
            .proxies_state
            .selected()
            .and_then(|i| snap.proxies.get(i))
            .map(|p| {
                format!(
                    "Egress  {}    Expose  {}",
                    p["egress_ip"].as_str().unwrap_or("—"),
                    p["expose"].as_str().unwrap_or("—")
                )
            }),
        Mode::Jobs => app.selected_job(snap).map(|j| {
            let info = format!("{}   {}   {}", j.name, job_worker(j), j.provider);
            match j.last_run.as_ref() {
                Some(r) if Filter::Attention.matches(&j.status.to_ascii_lowercase()) => format!(
                    "{info}   {}",
                    r.message
                        .as_deref()
                        .unwrap_or("No message")
                        .chars()
                        .take(200)
                        .collect::<String>()
                ),
                Some(r) => format!(
                    "{info}   {}   {}   {}",
                    j.schedule,
                    fmt_ts(r.started_at.or(Some(r.created_at))),
                    duration(r)
                ),
                None => format!("{info}   {}   No runs yet", j.schedule),
            }
        }),
        _ => None,
    }
    .unwrap_or_default()
}

pub(super) fn render(f: &mut Frame, app: &mut App, snap: &Snapshot) {
    let area = f.area();
    let editing = matches!(app.mode, Mode::Config | Mode::SpecEdit);
    let has_space = area.height >= 8;
    let [top, nav, body, message, keys] = Layout::vertical([
        Constraint::Length(u16::from(has_space)),
        Constraint::Length(u16::from(!editing && area.height >= 6)),
        Constraint::Min(0),
        Constraint::Length(u16::from(has_space)),
        Constraint::Length(u16::from(area.height >= 4)),
    ])
    .areas(area);
    app.page = body
        .height
        .saturating_sub(if app.mode == Mode::Logs || editing {
            2
        } else {
            3
        })
        .max(1) as usize;
    app.log_width = body.width.saturating_sub(2) as usize;
    f.render_widget(summary(snap, area.width, app.mode), top);
    if !editing {
        f.render_widget(tabs(app, area.width), nav);
    }
    match app.mode {
        Mode::Jobs => render_jobs(f, app, snap, body),
        Mode::JobDetail => render_job_detail(f, app, snap, body),
        Mode::Workers => render_workers(f, app, snap, body),
        Mode::Proxies => render_proxies(f, app, snap, body),
        Mode::Logs => render_logs(f, app, snap, body),
        Mode::SpecEdit => render_spec_edit(f, app, snap, body),
        Mode::Config => render_config(f, app, body),
    }
    let error = match app.mode {
        Mode::Workers => snap.worker_error.as_deref(),
        Mode::Proxies => snap.proxy_error.as_deref(),
        _ => app
            .panel()
            .as_ref()
            .and_then(|p| snap.panel_failure(p))
            .or(snap.error.as_deref()),
    };
    let (value, color) = if let Some(error) = error {
        (format!("Refresh failed  {error}"), Color::LightRed)
    } else if let Some(notice) = &app.notice {
        (
            notice.clone(),
            if notice.starts_with("error") {
                Color::LightRed
            } else {
                ACCENT
            },
        )
    } else {
        (note(app, snap), MUTED)
    };
    f.render_widget(
        Line::styled(format!(" {value}"), Style::default().fg(color)),
        message,
    );
    f.render_widget(Line::styled(hint(app, area.width), bold(MUTED)), keys);
    render_input(f, app, snap);
}
