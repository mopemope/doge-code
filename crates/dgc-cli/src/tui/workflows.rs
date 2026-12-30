//! Create a file-backed workflow and drive explicitly confirmed waves while
//! this screen stays open. Background refresh is always an inspection.
mod builder;
#[cfg(test)]
mod tests;
mod view;

use super::{
    Effect, RequestTag,
    conflicts::Source,
    files,
    input::{Key, KeyInput, LineEditor},
};
use crate::output::escape_line;
use builder::Draft;
use dgc_protocol::{
    ids::{ProjectId, RunId},
    methods::{PROFILE_LIST, WORKFLOW},
};
use serde_json::{Value, json};
use std::{io::Write, path::Path};

pub(super) fn save(path: &str, text: &str) -> Result<(), &'static str> {
    let mut f = files::new_workflow(Path::new(path))
        .map_err(|_| "Need a new .toml path · no overwrite, symlinks or parent traversal")?;
    f.write_all(text.as_bytes())
        .and_then(|_| f.sync_all())
        .map_err(|_| "Cannot save TOML · inspect partial file")
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Page {
    List,
    Setup,
    Tasks,
    Edit,
    Delete,
    Discard,
    Review,
    Progress,
    Attach,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Job {
    List,
    Profiles,
    Capabilities,
    Save,
    Attach,
    Inspect,
    Advance,
}

pub(super) enum Navigation {
    Stay,
    Close,
    Step,
}

#[derive(Debug, Clone)]
pub struct Board {
    project: Option<ProjectId>,
    list: Vec<Value>,
    supported: bool,
    page: Page,
    draft: Option<Draft>,
    pub(super) selected: usize,
    pub(super) state: Value,
    pub(super) path: LineEditor,
    pub(super) prompt: LineEditor,
    focus: usize,
    pending: Option<(RunId, Job)>,
    error: Option<String>,
    warning: Option<String>,
    ticks: u8,
    review_offset: usize,
    review_size: (u16, u16),
    proposal: Option<Value>,
    // Only installed by an explicit confirmation. Never restored on reconnect.
    drive: Option<Value>,
}

impl Board {
    pub(super) fn new(project: Option<ProjectId>, fx: &mut Vec<Effect>) -> Self {
        let mut b = Self {
            project,
            list: vec![],
            supported: false,
            page: Page::List,
            draft: None,
            selected: 0,
            state: Value::Null,
            path: Default::default(),
            prompt: Default::default(),
            focus: 0,
            pending: None,
            error: None,
            warning: None,
            ticks: 0,
            review_offset: 0,
            review_size: (0, 0),
            proposal: None,
            drive: None,
        };
        b.refresh(fx);
        b
    }
    pub(super) fn editor(&mut self) -> Option<&mut LineEditor> {
        if self.pending.is_some() {
            return None;
        }
        match (self.page, self.focus) {
            (Page::Setup, 0) => Some(&mut self.draft.as_mut()?.name),
            (Page::Setup, 1) => Some(&mut self.draft.as_mut()?.base),
            (Page::Setup, 2) | (Page::Attach, 0) => Some(&mut self.path),
            (Page::Attach, 1) => Some(&mut self.prompt),
            (Page::Edit, 0) => Some(&mut self.draft.as_mut()?.edit.name),
            (Page::Edit, 1) => Some(&mut self.draft.as_mut()?.edit.prompt),
            _ => None,
        }
    }
    fn send(&mut self, job: Job, params: Value, fx: &mut Vec<Effect>) {
        let token = RunId::generate();
        self.pending = Some((token.clone(), job));
        self.error = None;
        self.ticks = 0;
        fx.push(Effect::Call {
            request: RequestTag::Conflict { token },
            method: if job == Job::Profiles {
                PROFILE_LIST
            } else {
                WORKFLOW
            },
            params,
        });
    }
    pub(super) fn refresh(&mut self, fx: &mut Vec<Effect>) {
        if self.page == Page::List {
            self.send(Job::List, json!({"action":"list"}), fx);
        } else if self.page == Page::Progress {
            self.send(Job::Inspect,json!({"action":"inspect","id":self.state["id"],"preview":{"step":"","file":0,"hunk":0}}),fx);
        }
    }
    pub(super) fn disconnected(&mut self) {
        self.pending = None;
        self.drive = None;
        self.proposal = None;
        self.supported = false;
        self.warning = None;
        if self.draft.is_some() {
            if self.page == Page::Review {
                self.page = Page::Tasks;
            }
            self.error =
                Some("Disconnected · draft retained · review again after reconnect".into());
            return;
        }
        self.page = Page::List;
        self.selected = 0;
        self.list.clear();
        self.error = Some("Disconnected · R reload workflows · check any submitted runs".into());
    }
    pub(super) fn tick(&mut self, fx: &mut Vec<Effect>) {
        if self.page != Page::Progress || self.pending.is_some() || self.error.is_some() {
            return;
        }
        self.ticks += 1;
        if self.ticks >= 6 {
            self.refresh(fx);
        }
    }
    fn advance(&mut self, fx: &mut Vec<Effect>) {
        if let Some(mut req) = self.drive.clone() {
            req["continuous"] = json!(true);
            self.send(Job::Advance, req, fx);
        }
    }
    fn observe(&mut self, value: Value, job: Job, fx: &mut Vec<Effect>) -> Result<(), String> {
        if value["id"] != self.state["id"] || !value["steps"].is_array() {
            return Err("Workflow identity changed · refresh".into());
        }
        let previous = self.state["steps"]
            .as_array()
            .and_then(|r| r.get(self.selected))
            .map(|r| r["name"].clone());
        self.state = value;
        let rows = self.state["steps"].as_array().ok_or("Missing steps")?;
        self.selected = rows
            .iter()
            .position(|s| Some(&s["name"]) == previous.as_ref())
            .unwrap_or(0);
        if let Some(plan) = &self.drive {
            if self.state["digest"] != plan["digest"] {
                return Err("Definition changed · inspect before running".into());
            }
            // Never retry a failed wave, skip a checkpoint or spin on a blocked
            // receipt. The daemon repeats this guard under the workflow lock.
            let ready = can_advance(&self.state);
            if ready && job == Job::Inspect {
                self.advance(fx);
            } else if self.state["reason"] != "running" && !ready {
                self.drive = None;
            }
        }
        Ok(())
    }
    pub(super) fn done(
        &mut self,
        token: RunId,
        result: Result<Value, String>,
        fx: &mut Vec<Effect>,
    ) {
        let Some((expected, job)) = &self.pending else {
            return;
        };
        if expected != &token {
            return;
        }
        let job = *job;
        self.pending = None;
        if let Err(e) = result.and_then(|value| self.accept(job, value, fx)) {
            self.drive = None;
            self.error = Some(escape_line(&e));
            if job == Job::Advance {
                // An earlier reservation may have succeeded. Reconcile read-only,
                // never resend on an ambiguous transport or application failure.
                self.warning = Some(format!("Some tasks may have started · {}", escape_line(&e)));
                self.refresh(fx);
            } else if job == Job::Inspect && self.warning.is_some() {
                self.error = Some("Some tasks may have started · R to retry inspection".into());
            } else if job == Job::Save {
                self.page = Page::Setup;
                self.focus = 2;
                self.proposal = None;
            }
        }
    }
    fn accept(&mut self, job: Job, value: Value, fx: &mut Vec<Effect>) -> Result<(), String> {
        match job {
            Job::List => {
                self.supported = value["guarded_turns"] == true;
                self.list = value["workflows"].as_array().cloned().unwrap_or_default();
                self.list
                    .sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
                self.selected = self
                    .list
                    .iter()
                    .position(|s| s["id"] == self.state["id"])
                    .unwrap_or(0);
            }
            Job::Capabilities => {
                if value["guarded_turns"] != true {
                    return Err("Update and restart the daemon before running".into());
                }
                self.send(Job::Profiles, json!({}), fx);
            }
            Job::Profiles => {
                let profiles = serde_json::from_value(value).map_err(|_| "Cannot list profiles")?;
                let fresh = Draft::new(self.project.clone().ok_or("Select a project")?, profiles)?;
                if let Some(d) = &mut self.draft {
                    // Never silently repoint a task by its old profile slot.
                    let indices = d.tasks.iter().map(|task| {
                        let original = &d.profiles.profiles[task.profile];
                        fresh.profiles.profiles.iter().position(|p| p.name == original.name)
                            .ok_or("Profile unavailable · change the task profile or restore the profile")
                    }).collect::<Result<Vec<_>,_>>()?;
                    let changed = d.tasks.iter().zip(&indices).any(|(task, i)| {
                        d.profiles.profiles[task.profile] != fresh.profiles.profiles[*i]
                    });
                    for (t, i) in d.tasks.iter_mut().zip(indices) {
                        t.profile = i;
                    }
                    d.profiles = fresh.profiles;
                    self.supported = true;
                    if changed {
                        return Err(
                            "Profile settings changed · check tasks and press g again".into()
                        );
                    }
                    self.review_draft()?;
                    return Ok(());
                }
                self.draft = Some(fresh);
                self.page = Page::Setup;
                self.path = LineEditor::default();
                self.prompt = LineEditor::default();
                self.focus = 0;
                self.selected = 0;
            }
            Job::Save => {
                let request = self.proposal.take().ok_or("No confirmed workflow")?;
                self.state = json!({"id":request["id"],"project":request["project"],"source_base":request["base"],"digest":request["digest"]});
                self.draft = None;
                self.page = Page::Progress;
                self.selected = 0;
                self.drive = Some(request);
                self.advance(fx);
            }
            Job::Attach => {
                self.proposal = Some(value);
                self.page = Page::Review;
                self.review_offset = 0;
                self.review_size = (0, 0);
            }
            Job::Advance | Job::Inspect => {
                self.observe(value, job, fx)?;
                if job == Job::Advance {
                    self.refresh(fx);
                }
            }
        }
        Ok(())
    }

    fn review_draft(&mut self) -> Result<(), &'static str> {
        let d = self.draft.as_ref().ok_or("Missing draft")?;
        d.validate(self.path.text())?;
        self.proposal = Some(d.compile()?.0);
        self.review_size = (0, 0);
        self.review_offset = 0;
        self.page = Page::Review;
        Ok(())
    }

    fn back(&mut self, fx: &mut Vec<Effect>) -> Navigation {
        self.error = None;
        self.warning = None;
        self.pending = None;
        self.drive = None;
        self.page = match self.page {
            Page::List => return Navigation::Close,
            Page::Edit | Page::Delete | Page::Discard => Page::Tasks,
            Page::Tasks => Page::Discard,
            Page::Setup if self.draft.as_ref().is_some_and(|d| !d.tasks.is_empty()) => Page::Tasks,
            Page::Setup | Page::Progress => {
                self.draft = None;
                self.page = Page::List;
                self.refresh(fx);
                Page::List
            }
            Page::Attach => Page::Progress,
            Page::Review => {
                self.proposal = None;
                if self.draft.is_some() {
                    Page::Tasks
                } else {
                    Page::Attach
                }
            }
        };
        Navigation::Stay
    }
    pub(super) fn key(
        &mut self,
        key: KeyInput,
        size: (u16, u16),
        fx: &mut Vec<Effect>,
    ) -> Navigation {
        if key.key == Key::Esc {
            return self.back(fx);
        }
        if self.page == Page::Progress && key.printable() == Some('s') {
            self.drive = None;
            return Navigation::Stay;
        }
        if self.pending.is_some() || size.0 < 76 || size.1 < 18 {
            return Navigation::Stay;
        }
        self.error = None;
        match self.handle(key, size, fx) {
            Ok(nav) => nav,
            Err(e) => {
                self.error = Some(e.into());
                Navigation::Stay
            }
        }
    }
    fn handle(
        &mut self,
        key: KeyInput,
        size: (u16, u16),
        fx: &mut Vec<Effect>,
    ) -> Result<Navigation, &'static str> {
        let c = key.printable();
        match self.page {
            Page::List => {
                select(&mut self.selected, self.list.len(), key.key);
                if c == Some('R') {
                    self.refresh(fx);
                } else if c == Some('n') {
                    if !self.supported {
                        return Err("Update and restart the daemon, then refresh");
                    }
                    if self.project.is_none() {
                        return Err("Select a project in the tree first");
                    }
                    self.send(Job::Profiles, json!({}), fx);
                } else if key.key == Key::Enter
                    && let Some(item) = self.list.get(self.selected)
                {
                    if self.state["id"] != item["id"] {
                        self.path.set_text("workflow.toml");
                        self.prompt.set_text("");
                    }
                    self.state = item.clone();
                    self.selected = 0;
                    self.page = Page::Progress;
                    self.refresh(fx);
                }
            }
            Page::Progress => {
                let rows = self.state["steps"].as_array();
                select(&mut self.selected, rows.map_or(0, Vec::len), key.key);
                if c == Some('R') {
                    self.warning = None;
                    self.refresh(fx);
                } else if key.key == Key::Enter && rows.is_some_and(|r| !r.is_empty()) {
                    self.drive = None;
                    return Ok(Navigation::Step);
                } else if c == Some('g') && self.drive.is_none() {
                    if !self.supported
                        || self.state["phase"] != "active"
                        || self.state["complete"] == true
                    {
                        return Err("Only an active, unfinished workflow can advance");
                    }
                    if self.state["reason"] != "running" && !can_advance(&self.state) {
                        return Err(
                            "Not ready · inspect steps with Enter or handle gates in the CLI",
                        );
                    }
                    self.warning = None;
                    self.focus = 0;
                    self.page = Page::Attach;
                }
            }
            Page::Tasks => {
                let d = self.draft.as_mut().ok_or("Missing draft")?;
                select(&mut self.selected, d.tasks.len(), key.key);
                match c {
                    Some('n' | 'e') => {
                        let slot = if c == Some('n') {
                            d.tasks.len()
                        } else {
                            self.selected
                        };
                        if slot >= 32 {
                            return Err("At most 32 tasks");
                        }
                        d.open(slot);
                        self.focus = 0;
                        self.page = Page::Edit;
                    }
                    Some('d') if !d.tasks.is_empty() => self.page = Page::Delete,
                    Some('h') => {
                        self.focus = 0;
                        self.page = Page::Setup;
                    }
                    Some('g') => {
                        if !self.supported {
                            self.send(Job::Capabilities, json!({"action":"capabilities"}), fx);
                        } else {
                            self.review_draft()?;
                        }
                    }
                    _ => (),
                }
            }
            Page::Discard if c == Some('y') => {
                self.draft = None;
                self.page = Page::List;
                self.refresh(fx);
            }
            Page::Delete if c == Some('y') => {
                let d = self.draft.as_mut().ok_or("Missing draft")?;
                self.page = Page::Tasks;
                d.remove(self.selected)?;
                self.selected = self.selected.min(d.tasks.len().saturating_sub(1));
            }
            Page::Discard | Page::Delete => (),
            Page::Review => self.review_key(key, size, fx)?,
            Page::Edit | Page::Attach | Page::Setup => self.form(key, fx)?,
        }
        Ok(Navigation::Stay)
    }
    fn form(&mut self, key: KeyInput, fx: &mut Vec<Effect>) -> Result<(), &'static str> {
        let n = match self.page {
            Page::Edit => 4,
            Page::Setup => 3,
            _ => 2,
        };
        if matches!(key.key, Key::Tab | Key::BackTab) {
            self.focus = (self.focus + if key.key == Key::Tab { 1 } else { n - 1 }) % n;
        } else if key.key == Key::Enter {
            if self.page == Page::Attach {
                let source = Source::from_state(
                    &self.state,
                    self.path.text().into(),
                    (!self.prompt.is_empty()).then(|| self.prompt.text().into()),
                )
                .ok_or("Refresh the workflow first")?;
                let token = RunId::generate();
                self.pending = Some((token.clone(), Job::Attach));
                fx.push(Effect::PrepareWorkflow(token, Box::new(source)));
            } else {
                let d = self.draft.as_mut().ok_or("Missing draft")?;
                if self.page == Page::Setup {
                    d.validate(self.path.text())?;
                    self.page = Page::Tasks;
                } else {
                    d.apply()?;
                    self.selected = d.slot;
                    self.page = Page::Tasks;
                }
            }
        } else if let Some(editor) = self.editor() {
            editor.handle(&key);
        } else if let Some(d) = &mut self.draft {
            let forward = matches!(key.key, Key::Down | Key::Right);
            if forward || matches!(key.key, Key::Up | Key::Left) {
                if self.focus == 2 {
                    let n = d.profiles.profiles.len();
                    d.edit.profile = (d.edit.profile + if forward { 1 } else { n - 1 }) % n;
                } else {
                    d.move_dependency(forward);
                }
            } else if self.focus == 3 && key.printable() == Some(' ') {
                d.toggle();
            }
        }
        Ok(())
    }
    fn review_key(
        &mut self,
        key: KeyInput,
        size: (u16, u16),
        fx: &mut Vec<Effect>,
    ) -> Result<(), &'static str> {
        let height = usize::from(size.1 - 6);
        let rows = self.review_lines(size.0).len();
        let end = rows.saturating_sub(height);
        if self.review_size != size {
            self.review_size = size;
            self.review_offset = 0;
        }
        match key.key {
            Key::PageDown => self.review_offset = (self.review_offset + height).min(end),
            Key::PageUp => self.review_offset = self.review_offset.saturating_sub(height),
            Key::Char('y') if key.printable().is_some() && self.review_offset >= end => {
                if let Some(d) = &self.draft {
                    let (request, text) = d.compile()?;
                    if self.proposal.as_ref() != Some(&request) {
                        return Err("Draft changed · review again");
                    }
                    let token = RunId::generate();
                    self.pending = Some((token.clone(), Job::Save));
                    fx.push(Effect::SaveWorkflow(token, self.path.text().into(), text));
                } else {
                    self.drive = self.proposal.take();
                    self.page = Page::Progress;
                    self.advance(fx);
                }
            }
            _ => (),
        }
        Ok(())
    }
}

fn select(selected: &mut usize, count: usize, key: Key) {
    match key {
        Key::Up => *selected = selected.saturating_sub(1),
        Key::Down => *selected = (*selected + 1).min(count.saturating_sub(1)),
        _ => (),
    }
}

fn can_advance(state: &Value) -> bool {
    state["reason"] == "action_required"
        && state["steps"].as_array().is_some_and(|rows| {
            rows.iter().any(|s| s["status"] == "ready")
                && rows.iter().all(|s| {
                    matches!(
                        s["status"].as_str(),
                        Some("ready" | "blocked" | "succeeded")
                    )
                })
        })
}
