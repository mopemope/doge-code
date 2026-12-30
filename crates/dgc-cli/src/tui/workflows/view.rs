use super::*;
use crate::{
    output::provider_name,
    tui::{
        layout::{truncate_cols, wrap_line},
        render::field_line,
    },
};
use ratatui::{
    Frame,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};

fn field(v: &Value) -> String {
    escape_line(v.as_str().unwrap_or("—"))
}
fn dependencies(step: &Value) -> String {
    let names = step["depends_on"]
        .as_array()
        .into_iter()
        .flatten()
        .map(field)
        .collect::<Vec<_>>();
    if names.is_empty() {
        "root".into()
    } else {
        names.join(" + ")
    }
}
fn phase(step: &Value) -> &str {
    if step["stale_dependencies"] == true {
        "stale"
    } else if step["eligible"] == false {
        "ineligible"
    } else {
        step["status"].as_str().unwrap_or("unknown")
    }
}
fn color(status: &str) -> Color {
    match status {
        "succeeded" | "passed" | "confirmed" | "approved" => Color::Green,
        "testing"
        | "reviewing"
        | "fixing"
        | "running"
        | "starting"
        | "verifying"
        | "resolving"
        | "verification_started" => Color::Cyan,
        "failed" | "check_failed" | "resolution_failed" | "stale" | "interrupted" => {
            Color::LightRed
        }
        "blocked" | "queued" => Color::Gray,
        _ => Color::Yellow,
    }
}
fn accent() -> Style {
    Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD)
}
fn hint(text: impl Into<String>) -> Line<'static> {
    Line::styled(text.into(), Style::default().fg(Color::Gray))
}
fn label(text: impl Into<String>) -> Line<'static> {
    Line::styled(text.into(), accent())
}
fn selected(active: bool) -> Style {
    if active {
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    }
}
fn window(cursor: usize, room: usize) -> usize {
    (cursor + 1).saturating_sub(room)
}
fn item(active: bool, text: String) -> Line<'static> {
    Line::styled(
        format!("{} {}", if active { "›" } else { " " }, text),
        selected(active),
    )
}

impl Board {
    pub(super) fn review_lines(&self, columns: u16) -> Vec<String> {
        let Some(req) = &self.proposal else {
            return vec![];
        };
        let width = usize::from(columns.saturating_sub(2));
        let mut lines = Vec::new();
        let mut add = |text: String| lines.extend(wrap_line(&text, width));
        add(format!(
            "{}   ·   base {}",
            field(&req["id"]),
            field(&req["base"])
        ));
        add(format!("Project   {}", field(&req["project"])));
        add(format!(
            "{}   {}",
            if self.draft.is_some() {
                "New local TOML with prompts"
            } else {
                "Local TOML"
            },
            escape_line(self.path.text())
        ));
        if let Some(check) = req["cycle_check"].as_str() {
            add(format!(
                "Cycle · trusted {} → other provider review → up to 2 fixes per task → retest → integrate in a new worktree and retest",
                escape_line(check)
            ));
        }
        for (i, step) in req["steps"].as_array().into_iter().flatten().enumerate() {
            add(format!(
                "{:02}  {}   ·   {} / {}   ←   {}",
                i + 1,
                field(&step["name"]),
                field(&step["provider"]),
                field(&step["profile"]),
                dependencies(step)
            ));
            if let Some(prompt) = req["prompts"][i].as_str() {
                add(format!("    {}", escape_line(prompt)));
            }
        }
        lines
    }

    pub(in crate::tui) fn draw(&self, frame: &mut Frame) {
        let area = frame.area();
        let title = match self.page {
            Page::List => " Workflows ",
            Page::Setup | Page::Tasks | Page::Discard | Page::Delete => " Workflow builder ",
            Page::Edit => " Task & dependencies ",
            Page::Progress => " Workflow progress ",
            Page::Review => " Review execution ",
            Page::Attach => " Continue workflow ",
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(accent())
            .title(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if area.width < 76 || area.height < 18 {
            frame.render_widget(Paragraph::new("Enlarge to 76 × 18 · Esc back"), inner);
            return;
        }
        let w = inner.width as usize;
        let h = inner.height as usize;
        let mut lines = vec![];
        let mut cursor = None;
        let mut editor = |lines: &mut Vec<Line<'static>>,
                          idx: usize,
                          name: &str,
                          input: &LineEditor,
                          placeholder: &str| {
            let focused = self.pending.is_none() && self.focus == idx;
            let (line, col) = field_line(name, input, focused, placeholder, w);
            if focused {
                cursor = Some((lines.len(), col));
            }
            lines.push(line);
        };
        match self.page {
            Page::List => {
                lines.push(label(
                    "n new workflow   ↑↓ select   Enter progress   R refresh   Esc close",
                ));
                lines.push(hint(format!(
                    "New tasks use project  {}",
                    self.project
                        .as_ref()
                        .map_or("select in tree".into(), ToString::to_string)
                )));
                lines.push(Line::default());
                if self.list.is_empty() && self.pending.is_none() {
                    lines.push(hint("No saved workflows · press n to begin"));
                }
                let room = h - 5;
                for (i, v) in self
                    .list
                    .iter()
                    .enumerate()
                    .skip(window(self.selected, room))
                    .take(room)
                {
                    lines.push(item(
                        i == self.selected,
                        format!(
                            "{:<10} {} {:>2} steps   {}",
                            field(&v["phase"]),
                            if v["auto_advance"] == true {
                                "AUTO"
                            } else {
                                "    "
                            },
                            v["steps"],
                            field(&v["id"])
                        ),
                    ));
                }
                if let Some(row) = self.list.get(self.selected) {
                    lines.push(hint(format!("Project   {}", field(&row["project"]))));
                }
            }
            Page::Progress => self.progress(&mut lines, w, h),
            Page::Review => {
                let rows = self.review_lines(area.width);
                let offset = if self.review_size == (area.width, area.height) {
                    self.review_offset
                } else {
                    0
                };
                let room = h - 4;
                let last = (offset + room).min(rows.len());
                lines.push(label(
                    "Daemon saves prompts and advances after TUI exit and daemon restart.",
                ));
                lines.push(hint(
                    "Commit prerequisite edits. Press s in progress to stop auto-advance.",
                ));
                lines.extend(rows.iter().skip(offset).take(room).cloned().map(Line::from));
                lines.push(hint(format!(
                    "{}–{} / {}   PgUp/Dn review   Esc back",
                    offset + 1,
                    last,
                    rows.len()
                )));
                if last == rows.len() && self.pending.is_none() {
                    lines.push(label(if self.draft.is_some() {
                        "y save new TOML and run"
                    } else {
                        "y continue this workflow"
                    }));
                }
            }
            Page::Attach => {
                lines.push(label(field(&self.state["id"])));
                lines.push(hint(
                    "Verify the original file and any fallback prompt before continuing.",
                ));
                editor(&mut lines, 0, "TOML", &self.path, "local .toml path");
                editor(
                    &mut lines,
                    1,
                    "Prompt",
                    &self.prompt,
                    "optional original --prompt",
                );
                lines.push(hint("Tab field   Enter review   Esc back"));
            }
            _ => {
                if let Some(d) = &self.draft {
                    match self.page {
                        Page::Setup => {
                            lines.push(label(format!("Project   {}", d.project)));
                            lines.push(hint(
                                "Choose a new local TOML file. It includes the task prompts.",
                            ));
                            lines.push(Line::default());
                            editor(&mut lines, 0, "Name", &d.name, "workflow name");
                            editor(&mut lines, 1, "Base", &d.base, "branch or commit");
                            editor(
                                &mut lines,
                                2,
                                "TOML",
                                &self.path,
                                "new file in an existing directory",
                            );
                            editor(
                                &mut lines,
                                3,
                                "Cycle",
                                &d.check,
                                "optional trusted test script name",
                            );
                            lines.push(hint(
                                "Cycle enables cross-review, fixes, retesting and integration.",
                            ));
                            lines.push(hint("Tab field   Enter tasks   Esc back"));
                        }
                        Page::Tasks | Page::Delete | Page::Discard => {
                            lines.push(label(format!(
                                "{}   ·   {} tasks   ·   {}",
                                escape_line(d.name.text()),
                                d.tasks.len(),
                                escape_line(d.base.text())
                            )));
                            lines.push(hint("n add   e edit   d delete   h settings   g review & run   Esc back"));
                            lines.push(Line::default());
                            if d.tasks.is_empty() {
                                lines.push(hint("Press n to add the first task."));
                            }
                            let room = h - 7;
                            for (i, t) in d
                                .tasks
                                .iter()
                                .enumerate()
                                .skip(window(self.selected, room))
                                .take(room)
                            {
                                let deps = t
                                    .deps
                                    .iter()
                                    .map(|j| escape_line(d.tasks[*j].name.text()))
                                    .collect::<Vec<_>>();
                                lines.push(item(
                                    i == self.selected,
                                    format!(
                                        "{:02}  {:20} {:15} ← {}",
                                        i + 1,
                                        truncate_cols(&escape_line(t.name.text()), 20),
                                        truncate_cols(
                                            &escape_line(&d.profiles.profiles[t.profile].name),
                                            15
                                        ),
                                        if deps.is_empty() {
                                            "root".into()
                                        } else {
                                            deps.join(" + ")
                                        }
                                    ),
                                ));
                            }
                            if let Some(t) = d.tasks.get(self.selected) {
                                lines.push(Line::default());
                                lines.push(hint(escape_line(t.prompt.text())));
                            }
                            if self.page == Page::Delete {
                                lines.push(label("Delete selected task?   y delete   Esc cancel"));
                            }
                            if self.page == Page::Discard {
                                lines.push(label(
                                    "Discard unsaved workflow?   y discard   Esc cancel",
                                ));
                            }
                        }
                        Page::Edit => {
                            lines.push(label(format!(
                                "{}   ·   task {}",
                                escape_line(d.name.text()),
                                d.slot + 1
                            )));
                            lines.push(hint("Tab field   ←→ profile   ↑↓ dependency   Space toggle   Enter save task"));
                            lines.push(Line::default());
                            editor(&mut lines, 0, "Name", &d.edit.name, "unique task name");
                            editor(
                                &mut lines,
                                1,
                                "Prompt",
                                &d.edit.prompt,
                                "what should the agent do?",
                            );
                            let profile = &d.profiles.profiles[d.edit.profile];
                            lines.push(item(
                                self.focus == 2,
                                format!(
                                    "Profile  ‹ {} ›  ·  {}",
                                    escape_line(&profile.name),
                                    provider_name(profile.provider)
                                ),
                            ));
                            lines.push(Line::default());
                            lines.push(item(
                                self.focus == 3,
                                format!(
                                    "Depends on   {} selected   ·   empty runs in parallel",
                                    d.edit.deps.len()
                                ),
                            ));
                            let room = h - 9;
                            let cursor = d
                                .dependency
                                .saturating_sub(usize::from(d.slot < d.dependency));
                            for (i, t) in d
                                .tasks
                                .iter()
                                .enumerate()
                                .filter(|(i, _)| *i != d.slot)
                                .skip(window(cursor, room))
                                .take(room)
                            {
                                lines.push(item(
                                    self.focus == 3 && d.dependency == i,
                                    format!(
                                        "[{}] {}",
                                        if d.edit.deps.contains(&i) { "x" } else { " " },
                                        escape_line(t.name.text())
                                    ),
                                ));
                            }
                        }
                        _ => (),
                    }
                }
            }
        }
        if let Some(error) = self.error.as_ref().or(self.warning.as_ref()) {
            lines.truncate(h - 1);
            lines.push(Line::styled(
                error.clone(),
                Style::default().fg(Color::LightRed),
            ));
        } else if self.pending.is_some() && !matches!(self.pending, Some((_, Job::Inspect))) {
            lines.push(hint("Working…"));
        }
        frame.render_widget(Paragraph::new(lines), inner);
        if let Some((y, x)) = cursor
            && y < h
        {
            frame.set_cursor_position((inner.x + x.min(w - 1) as u16, inner.y + y as u16));
        }
    }

    fn progress(&self, lines: &mut Vec<Line<'static>>, w: usize, h: usize) {
        let rows = self.state["steps"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let done = rows
            .iter()
            .filter(|r| matches!(phase(r), "succeeded" | "passed" | "approved" | "confirmed"))
            .count();
        let active = rows
            .iter()
            .filter(|r| color(phase(r)) == Color::Cyan)
            .count();
        let filled = done * 20 / rows.len().max(1);
        lines.push(label(format!(
            "{}   ·   {}",
            field(&self.state["id"]),
            field(&self.state["reason"])
        )));
        lines.push(Line::from(vec![
            Span::styled("━".repeat(filled), Style::default().fg(Color::Green)),
            Span::styled(
                "─".repeat(20 - filled),
                Style::default().fg(Color::DarkGray),
            ),
            Span::raw(format!("  {done}/{} done   {active} active   ", rows.len())),
            Span::styled(
                if self.automatic() {
                    if self.state["phase"] == "paused" {
                        "DAEMON PAUSED"
                    } else {
                        "DAEMON AUTO"
                    }
                } else {
                    "OBSERVE"
                },
                accent(),
            ),
        ]));
        lines.push(hint(if self.automatic() {
            "↑↓ select  s stop auto  Enter inspect  Esc leave · daemon keeps running"
        } else if self.state["delivery"].is_object() {
            // Only the original CLI request can authorize publication again.
            if self.state["complete"] == true {
                "↑↓ select   Enter step   R refresh   Esc back"
            } else {
                "↑↓ select   Enter step   R refresh   Esc back · continue from the CLI"
            }
        } else {
            "↑↓ select   Enter step / conflicts   g continue   R refresh   Esc back"
        }));
        let delivery = &self.state["delivery"];
        if delivery.is_object()
            && delivery["status"] != "local"
            && delivery["status"] != "repairing"
        {
            lines.push(label(format!(
                "GitHub {} #{} · {} · repairs {}  {}",
                field(&delivery["repo"]),
                delivery["pr"]
                    .as_u64()
                    .map_or_else(|| "-".to_owned(), |n| n.to_string()),
                field(&delivery["status"]),
                delivery["repairs"],
                field(&delivery["detail"])
            )));
        } else if self.state["integration"]["status"] == "merge_unavailable" {
            lines.push(hint(
                "Integration blocked · check Git conflicts and start a new workflow",
            ));
        } else if self.state["auto_stop"].is_string()
            && self.state["auto_stop"] != "complete"
            && self.state["integration"]["workspace_id"].is_null()
        {
            lines.push(hint(format!(
                "Auto-advance stopped · {}",
                field(&self.state["auto_stop"])
            )));
        } else if self.state["cycle_check"].is_string() {
            lines.push(label(format!(
                "Test {} · integration {}  {}",
                field(&self.state["cycle_check"]),
                field(&self.state["integration"]["status"]),
                field(&self.state["integration"]["workspace_id"])
            )));
        } else {
            lines.push(Line::default());
        }
        let name = (w / 4).clamp(14, 28);
        lines.push(hint(format!(
            "     {:name$} {:20} {:9}  {}",
            "TASK", "STATUS", "PROVIDER", "DEPENDS ON"
        )));
        let room = h - 11;
        for (i, row) in rows
            .iter()
            .enumerate()
            .skip(window(self.selected, room))
            .take(room)
        {
            let status = phase(row);
            let line = Line::from(vec![
                Span::raw(format!(
                    "{} {:02} {:name$} ",
                    if self.selected == i { "›" } else { " " },
                    i + 1,
                    truncate_cols(&field(&row["name"]), name)
                )),
                Span::styled(
                    format!("{:20} ", truncate_cols(&escape_line(status), 20)),
                    Style::default().fg(color(status)),
                ),
                Span::raw(format!(
                    "{:9}  {}",
                    field(&row["provider"]),
                    dependencies(row)
                )),
            ]);
            lines.push(line.style(selected(self.selected == i)));
        }
        if let Some(row) = rows.get(self.selected) {
            lines.push(Line::default());
            lines.push(label(format!(
                "{}   ·   {}   ·   {}",
                field(&row["name"]),
                field(&row["profile"]),
                escape_line(phase(row))
            )));
            lines.push(hint(format!("Needs   {}", dependencies(row))));
            if row["agent_id"].is_string() {
                lines.push(hint(format!("Agent   {}", field(&row["agent_id"]))));
            }
            if row["fixes"].is_number()
                && !matches!(
                    phase(row),
                    "waiting_permission"
                        | "uncommitted"
                        | "conflict"
                        | "manual_conflict"
                        | "review_script_trust"
                )
            {
                lines.push(hint(format!(
                    "Fixes {}/2   Reviewer {}",
                    row["fixes"],
                    field(&row["reviewer"])
                )));
            } else {
                lines.push(hint(match phase(row) {
                    "review_script_trust" => "Inspect dgc.json and trust it before continuing.",
                    "uncommitted" => "Review and commit your task edits before continuing.",
                    "conflict" | "manual_conflict" if self.state["cycle_check"].is_string() => {
                        "Inspect with Enter · resolve manually and start a new workflow."
                    }
                    "prerequisite_unavailable" => {
                        "Commit changes and stop prerequisite agents, then press g."
                    }
                    "waiting_permission" => {
                        "Esc to tree · p review permission. No automatic approval."
                    }
                    "conflict" | "manual_conflict" => {
                        "Enter to inspect the original merge and resolution options."
                    }
                    "stale" => "Prerequisites changed · use a new workflow.",
                    _ if self.state["complete"] == true => "All steps complete.",
                    _ => "Independent tasks share the daemon's execution slots.",
                }));
            }
        }
    }
}
