//! Explicit workflow actions. Polls only inspect Git objects and run state.
//! The original TOML stays local and only a confirmed matching plan is sent.
use super::{
    Effect, RequestTag,
    input::{Key, KeyInput, LineEditor},
};
use crate::{output::escape_line, workflow_input};
use dgc_protocol::{
    ids::{ProjectId, RunId},
    methods::{ProfileListResult, WORKFLOW},
};
use serde_json::{Value, json};
use std::{io::Read, os::unix::fs::OpenOptionsExt};

#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    id: String,
    path: String,
    prompt: Option<String>,
    base: String,
    project: ProjectId,
    digest: String,
}

impl Source {
    pub(super) fn from_state(state: &Value, path: String, prompt: Option<String>) -> Option<Self> {
        Some(Self {
            id: state["id"].as_str()?.into(),
            base: state["source_base"].as_str()?.into(),
            project: serde_json::from_value(state["project"].clone()).ok()?,
            digest: state["digest"].as_str()?.into(),
            path,
            prompt,
        })
    }
    pub(super) fn prepare(&self, profiles: &ProfileListResult) -> Result<Value, &'static str> {
        const LIMIT: u64 = 1024 * 1024;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)
            .map_err(|_| "Cannot open local workflow TOML")?;
        if !file
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= LIMIT)
        {
            return Err("Select a regular TOML file up to 1 MiB");
        }
        let mut text = String::new();
        file.take(LIMIT + 1)
            .read_to_string(&mut text)
            .map_err(|_| "Cannot read TOML")?;
        if text.len() as u64 > LIMIT {
            return Err("Workflow too large");
        }
        let file: workflow_input::File =
            toml::from_str(&text).map_err(|_| "Invalid workflow TOML")?;
        let (name, _) = self.id.split_once('.').ok_or("Invalid workflow ID")?;
        let plan = file
            .workflows
            .get(name)
            .ok_or("Workflow missing from this file")?;
        let request = workflow_input::request(
            &self.id,
            plan,
            &self.prompt,
            &self.base,
            &self.project,
            profiles,
        )
        .map_err(|_| "Check the definition, profiles and fallback prompt")?;
        if request["digest"] != self.digest {
            return Err("Workflow, prompt or profile changed");
        }
        Ok(request)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Job {
    List,
    Inspect,
    Prepare,
    Submit,
    Retry,
}

#[derive(Clone, Debug, Default)]
pub struct Pane {
    pub(super) previous: Option<Box<super::workflows::Board>>,
    pub(super) list: Vec<Value>,
    pub(super) index: usize,
    pub(super) state: Value,
    pub(super) step: usize,
    pub(super) file: usize,
    pub(super) hunk: usize,
    pub(super) scroll: usize,
    pub(super) fields: [LineEditor; 3],
    pub(super) focus: usize,
    pub(super) mode: Option<&'static str>,
    pub(super) provider: String,
    pub(super) confirm: Vec<String>,
    pub(super) error: Option<String>,
    ready: Option<Value>,
    pending: Option<(RunId, Job)>,
    ticks: u8,
}

impl Pane {
    pub(super) fn for_step(board: Box<super::workflows::Board>, fx: &mut Vec<Effect>) -> Self {
        let mut pane = Self {
            list: vec![json!({"id":board.state["id"]})],
            state: board.state.clone(),
            step: board.selected,
            ..Self::default()
        };
        pane.fields[0].set_text(board.path.text());
        pane.fields[2].set_text(board.prompt.text());
        pane.previous = Some(board);
        pane.inspect(fx);
        pane
    }
    pub(super) fn new(fx: &mut Vec<Effect>) -> Self {
        let mut pane = Self::default();
        pane.send(Job::List, json!({"action":"list"}), fx);
        pane
    }

    pub(super) fn row(&self) -> &Value {
        &self.state["steps"][self.step]
    }
    pub(super) fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub(super) fn armed(&self) -> bool {
        self.ready.is_some()
    }
    pub(super) fn editor(&mut self) -> Option<&mut LineEditor> {
        if self.busy() || self.armed() || self.mode.is_none() {
            return None;
        }
        self.fields.get_mut(self.focus)
    }
    pub(super) fn review_target(&self) -> Option<String> {
        if self.mode.is_some() || self.busy() {
            return None;
        }
        self.row()["resolver"]["agent_id"]
            .as_str()
            .map(str::to_owned)
    }
    fn send(&mut self, job: Job, params: Value, fx: &mut Vec<Effect>) {
        let token = RunId::generate();
        self.pending = Some((token.clone(), job));
        self.error = None;
        self.ticks = 0;
        fx.push(Effect::Call {
            request: RequestTag::Conflict { token },
            method: WORKFLOW,
            params,
        });
    }
    // Rendering and dispatch use this same layout. Never accept y if the
    // operation, target, manual gates or script name would be clipped.
    pub(super) fn confirmation(&self, size: (u16, u16)) -> Option<Vec<String>> {
        if size.0 < 76 || size.1 < 18 {
            return None;
        }
        let width = usize::from(size.0 - 2);
        let request = self.ready.as_ref()?;
        let mode = self.mode?;
        let row = self.row();
        let mut rows = vec![];
        let mut add =
            |text: String| rows.extend(super::layout::wrap_line(&escape_line(&text), width));
        let field = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        add(format!(
            "Workflow   {}   ·   {}",
            field(&self.state["id"]),
            field(&row["name"])
        ));
        add(format!("Project    {}", field(&self.state["project"])));
        if mode != "retry" {
            add(format!("TOML       {}", self.fields[0].text()));
            add(format!(
                "Provider   {}   ·   check {}",
                self.provider,
                self.fields[1].text()
            ));
        }
        if row["resolver"]["attempt_id"].is_string() {
            add(format!(
                "Attempt    {}",
                field(&row["resolver"]["attempt_id"])
            ));
        }
        if request["resolve"]["expected_snapshot"].is_string() {
            add(format!(
                "Snapshot   {}",
                field(&request["resolve"]["expected_snapshot"])
            ));
        }
        if !self.confirm.is_empty() {
            add(format!("Confirm gates  {}", self.confirm.join(", ")));
        }
        add(String::new());
        add(match mode {
            "launch" => "Start an isolated resolver? No check or downstream launch yet.",
            "verify" => "Run this trusted check on the selected resolver snapshot?",
            "resume" => "Recheck evidence and submit this dependent step?",
            _ => "Retry the failed resolver attempt?",
        }
        .into());
        add("y confirm   Esc cancel".into());
        (rows.len() <= usize::from(size.1 - 2)).then_some(rows)
    }

    fn inspect(&mut self, fx: &mut Vec<Effect>) {
        let Some(item) = self.list.get(self.index) else {
            return;
        };
        let preview = json!({"step":self.row()["name"].as_str().unwrap_or(""),"file":self.file,"hunk":self.hunk});
        self.send(
            Job::Inspect,
            json!({"action":"inspect","id":item["id"],"preview":preview,"confirm":self.confirm}),
            fx,
        );
    }
    pub(super) fn tick(&mut self, fx: &mut Vec<Effect>) {
        if self.busy() || self.mode.is_some() || self.error.is_some() {
            return;
        }
        if matches!(
            self.row()["status"].as_str(),
            Some(
                "verifying"
                    | "resolving"
                    | "waiting_permission"
                    | "queued"
                    | "running"
                    | "starting"
                    | "awaiting_stop"
                    | "stopping"
            )
        ) {
            self.ticks += 1;
            if self.ticks >= 6 {
                self.inspect(fx);
            }
        }
    }
    pub(super) fn disconnected(&mut self) {
        self.pending = None;
        self.mode = None;
        self.ready = None;
        self.error = Some("Disconnected · R refresh before continuing".into());
    }
    pub(super) fn done(
        &mut self,
        token: RunId,
        result: Result<Value, String>,
        fx: &mut Vec<Effect>,
    ) {
        let Some((current, job)) = &self.pending else {
            return;
        };
        if *current != token {
            return;
        }
        let job = *job;
        self.pending = None;
        let value = match result {
            Ok(v) => v,
            Err(e) => {
                self.error = Some(escape_line(&e));
                return;
            }
        };
        match job {
            Job::List => {
                self.list = value["workflows"].as_array().cloned().unwrap_or_default();
                self.list
                    .sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
                self.index = 0;
            }
            Job::Inspect => {
                if value["id"] != self.list[self.index]["id"] || !value["steps"].is_array() {
                    self.error = Some("Invalid workflow response".into());
                    return;
                }
                let initial = self.state.is_null();
                let changed = self.row()["binding"].is_string()
                    && self.row()["binding"] != value["steps"][self.step]["binding"];
                let rewind = changed && (self.file != 0 || self.hunk != 0);
                if changed {
                    self.file = 0;
                    self.hunk = 0;
                    self.scroll = 0;
                }
                self.state = value;
                if rewind && self.row()["binding"].is_string() {
                    self.state["steps"][self.step]["preview"] = Value::Null;
                    self.inspect(fx);
                } else if initial {
                    let steps = self.state["steps"].as_array().into_iter().flatten();
                    self.step = steps
                        .clone()
                        .position(|s| s["conflicts"].is_array())
                        .or_else(|| {
                            steps.clone().position(|s| {
                                s["resolved_by"].is_string() || s["status"] == "needs_confirmation"
                            })
                        })
                        .unwrap_or(0);
                    if self.row()["conflicts"].is_array() {
                        self.inspect(fx);
                    }
                }
            }
            Job::Prepare => {
                let Some(mode) = self.mode else {
                    return;
                };
                let row = self.row();
                let mut request = value;
                request["confirm"] = json!(self.confirm);
                request["resolve"] = json!({"step":row["name"], "binding":row["binding"], "attempt":row["resolver"]["attempt_id"],"expected_snapshot":row["resolver"]["snapshot"],"mode":mode,"provider":self.provider,"check":self.fields[1].text()});
                self.ready = Some(request);
            }
            // A successful retry receipt may hide the attempt behind a
            // manual gate. Inspect with the selected gates again. Every
            // mutation still lists them and requires a fresh confirmation.
            Job::Retry => self.inspect(fx),
            Job::Submit => {
                let target = &value["steps"][self.step];
                let accepted = target["name"] == self.row()["name"]
                    && (target["run_id"].is_string()
                        || matches!(
                            target["status"].as_str(),
                            Some("resolving" | "verifying" | "waiting_permission")
                        ));
                if !accepted {
                    let status = target["status"].as_str().unwrap_or("unknown");
                    self.error = Some(format!(
                        "Not advanced · {} · R refresh",
                        escape_line(status)
                    ));
                    return;
                }
                self.inspect(fx);
            }
        }
    }

    fn prepare(&mut self, fx: &mut Vec<Effect>) {
        let Ok(project) = serde_json::from_value(self.state["project"].clone()) else {
            return;
        };
        let token = RunId::generate();
        self.pending = Some((token.clone(), Job::Prepare));
        self.error = None;
        fx.push(Effect::PrepareWorkflow(
            token,
            Box::new(Source {
                id: self.state["id"].as_str().unwrap_or_default().into(),
                path: self.fields[0].text().into(),
                prompt: (!self.fields[2].is_empty()).then(|| self.fields[2].text().into()),
                project,
                base: self.state["source_base"]
                    .as_str()
                    .unwrap_or_default()
                    .into(),
                digest: self.state["digest"].as_str().unwrap_or_default().into(),
            }),
        ));
    }
    fn begin(&mut self, key: char) {
        let row = self.row();
        let status = row["status"].as_str().unwrap_or_default();
        let r = &row["resolver"];
        if self.state["cycle_check"].is_string()
            || self.state["phase"] != "active"
            || !row["binding"].is_string()
        {
            return;
        }
        if key == 't' && status == "resolution_failed" && r["status"] == "failed" {
            self.ready = Some(
                json!({"action":"retry","id":self.state["id"],"step":row["name"],"attempt":r["attempt_id"],"confirm":self.confirm}),
            );
            self.mode = Some("retry");
            return;
        }
        let mode = match (key, status) {
            ('c' | 'x', "conflict") => "launch",
            ('v', "needs_verification" | "check_failed" | "check_passed") => "verify",
            ('r', "check_passed") => "resume",
            _ => return,
        };
        let check = r["check"].as_str().unwrap_or("check").to_owned();
        self.provider = r["provider"]
            .as_str()
            .unwrap_or(if key == 'c' { "claude" } else { "codex" })
            .into();
        self.fields[1].set_text(&check);
        self.focus = 0;
        self.mode = Some(mode);
    }

    pub(super) fn key(&mut self, key: KeyInput, size: (u16, u16), fx: &mut Vec<Effect>) -> bool {
        if key.key == Key::Esc {
            if self.mode.take().is_some() {
                self.ready = None;
                self.pending = None;
                self.error = None;
            } else if self.previous.is_some() {
                return true;
            } else if !self.state.is_null() {
                self.pending = None;
                self.state = Value::Null;
                self.error = None;
                self.confirm.clear();
                self.fields = Default::default();
                self.file = 0;
                self.hunk = 0;
                self.scroll = 0;
            } else {
                return true;
            }
            return false;
        }
        if self.busy() {
            return false;
        }
        if self.armed() {
            if key.printable() == Some('y')
                && self.confirmation(size).is_some()
                && let Some(request) = self.ready.take()
            {
                let job = if self.mode.take() == Some("retry") {
                    Job::Retry
                } else {
                    Job::Submit
                };
                self.send(job, request, fx);
            }
            return false;
        }
        if self.mode.is_some() {
            match key.key {
                Key::Enter => self.prepare(fx),
                Key::Tab | Key::BackTab => {
                    let step = if key.key == Key::Tab { 1 } else { 2 };
                    self.focus = (self.focus + step) % 3;
                    if self.mode != Some("launch") && self.focus == 1 {
                        self.focus = (self.focus + step) % 3;
                    }
                }
                _ => {
                    self.fields[self.focus].handle(&key);
                }
            }
            return false;
        }
        if self.state.is_null() {
            match key.key {
                Key::Up => self.index = self.index.saturating_sub(1),
                Key::Down => self.index = (self.index + 1).min(self.list.len().saturating_sub(1)),
                Key::Enter => {
                    self.fields[0].set_text("workflow.toml");
                    self.inspect(fx);
                }
                Key::Char('R') => self.send(Job::List, json!({"action":"list"}), fx),
                _ => (),
            }
            return false;
        }
        let row = self.row();
        match key.key {
            Key::Char('R') => {
                self.inspect(fx);
                return false;
            }
            Key::Up | Key::Down => {
                let last = self.state["steps"]
                    .as_array()
                    .map_or(0, |v| v.len().saturating_sub(1));
                self.step = if key.key == Key::Up {
                    self.step.saturating_sub(1)
                } else {
                    (self.step + 1).min(last)
                };
                self.file = 0;
                self.hunk = 0;
            }
            Key::Left | Key::Right => {
                let last = row["conflicts"]
                    .as_array()
                    .map_or(0, |v| v.len().saturating_sub(1));
                self.file = if key.key == Key::Left {
                    self.file.saturating_sub(1)
                } else {
                    (self.file + 1).min(last)
                };
                self.hunk = 0;
            }
            Key::Char('[' | ']') => {
                let last = row["preview"]["count"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_sub(1) as usize;
                self.hunk = if key.key == Key::Char('[') {
                    self.hunk.saturating_sub(1)
                } else {
                    (self.hunk + 1).min(last)
                };
            }
            Key::PageDown => {
                self.scroll = self.scroll.saturating_add(5);
                return false;
            }
            Key::PageUp => {
                self.scroll = self.scroll.saturating_sub(5);
                return false;
            }
            Key::Home => {
                self.scroll = 0;
                return false;
            }
            Key::Char('m')
                if matches!(
                    row["status"].as_str(),
                    Some("needs_confirmation" | "confirmed")
                ) =>
            {
                let name = row["name"].as_str().unwrap_or_default().to_owned();
                if self.confirm.contains(&name) {
                    self.confirm.retain(|n| n != &name);
                } else {
                    self.confirm.push(name);
                }
            }
            _ => {
                if self.error.is_none()
                    && let Some(c) = key.printable()
                {
                    self.begin(c);
                }
                return false;
            }
        }
        self.scroll = 0;
        if self.row().is_object() {
            self.state["steps"][self.step]["preview"] = Value::Null;
        }
        self.inspect(fx);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane() -> Pane {
        Pane {
            list: vec![json!({"id":"build.one"})],
            state: json!({"id":"build.one","phase":"active","project":ProjectId::generate(),"source_base":"main","steps":[
                {"name":"join","status":"conflict","binding":"original","conflicts":["a","b"],"preview":{"count":2,"lines":["a"]}}
            ]}),
            ..Pane::default()
        }
    }

    #[test]
    fn tui_conflict_cycle_allows_inspection_only() {
        let mut p = pane();
        p.state["cycle_check"] = json!("test");
        for key in ['c', 'x'] {
            p.begin(key);
            assert!(p.mode.is_none() && p.ready.is_none());
        }
    }

    #[test]
    fn tui_conflict_navigation_drops_stale_preview_and_old_tokens() {
        let mut p = pane();
        let mut fx = vec![];
        p.key(KeyInput::new(Key::Right), (100, 24), &mut fx);
        assert_eq!(p.file, 1);
        assert!(p.row()["preview"].is_null());
        let Some(Effect::Call {
            request: RequestTag::Conflict { token },
            params,
            ..
        }) = fx.pop()
        else {
            panic!("inspection expected")
        };
        assert_eq!(params["action"], "inspect");
        assert_eq!(params["preview"]["file"], 1);
        let mut other = pane().state;
        other["steps"][0]["binding"] = json!("changed");
        p.done(token.clone(), Ok(other), &mut fx);
        assert_eq!(p.file, 0);
        assert!(p.row()["preview"].is_null());
        assert!(p.busy());
        p.done(token, Ok(pane().state), &mut fx);
        assert_eq!(p.row()["binding"], "changed");
        p.disconnected();
        assert!(!p.busy());
        assert!(!p.armed());
    }

    #[test]
    fn tui_conflict_actions_require_visible_confirmation_and_preserve_refusal() {
        for (key, mode, status) in [
            ('c', "launch", "conflict"),
            ('x', "launch", "conflict"),
            ('v', "verify", "needs_verification"),
            ('r', "resume", "check_passed"),
        ] {
            let mut p = pane();
            let mut fx = vec![];
            let size = (100, 24);
            p.state["steps"][0]["status"] = json!(status);
            if mode != "launch" {
                p.state["steps"][0]["resolver"] = json!({"attempt_id":"attempt","snapshot":"current","provider":"claude","check":"test"});
            }
            p.key(KeyInput::char(key), size, &mut fx);
            assert!(fx.is_empty());
            p.key(KeyInput::new(Key::Enter), size, &mut fx);
            let Some(Effect::PrepareWorkflow(token, _)) = fx.pop() else {
                panic!("expected file validation")
            };
            p.done(token, Ok(json!({"action":"advance"})), &mut fx);
            assert!(p.editor().is_none());
            p.key(KeyInput::char('y'), (75, 16), &mut fx);
            assert!(fx.is_empty());
            p.confirm = vec!["gate".repeat(16); 20];
            p.key(KeyInput::char('y'), size, &mut fx);
            assert!(fx.is_empty());
            p.confirm.clear();
            p.key(KeyInput::char('y'), size, &mut fx);
            p.key(KeyInput::char('y'), size, &mut fx);
            let Some(Effect::Call {
                request: RequestTag::Conflict { token },
                params,
                ..
            }) = fx.pop()
            else {
                panic!("expected one workflow call")
            };
            assert_eq!(params["resolve"]["mode"], mode);
            assert_eq!(params["resolve"]["binding"], "original");
            assert_eq!(
                params["resolve"]["provider"],
                if key == 'x' { "codex" } else { "claude" }
            );
            if mode != "launch" {
                assert_eq!(params["resolve"]["expected_snapshot"], "current");
            }
            p.done(
                token,
                Ok(json!({"steps":[{"name":"join","status":"resolution_changed"}]})),
                &mut fx,
            );
            assert!(p.error.as_deref().unwrap().contains("resolution_changed"));
            assert!(fx.is_empty());
        }
    }

    #[test]
    fn tui_conflict_retry_through_manual_gate_refreshes_after_acceptance() {
        let mut p = pane();
        let mut fx = vec![];
        p.confirm.push("gate".into());
        p.state["steps"][0]["status"] = json!("resolution_failed");
        p.state["steps"][0]["resolver"] = json!({"status":"failed","attempt_id":"old"});
        p.key(KeyInput::char('t'), (100, 24), &mut fx);
        assert!(
            p.confirmation((100, 24))
                .unwrap()
                .join(" ")
                .contains("Confirm gates  gate")
        );
        p.key(KeyInput::char('y'), (100, 24), &mut fx);
        let Some(Effect::Call {
            request: RequestTag::Conflict { token },
            params,
            ..
        }) = fx.pop()
        else {
            panic!("retry expected")
        };
        assert_eq!(params["action"], "retry");
        p.done(
            token,
            Ok(json!({"steps":[{"name":"join","status":"blocked"}]})),
            &mut fx,
        );
        assert!(p.error.is_none() && !p.armed());
        assert!(
            matches!(&fx[..],[Effect::Call{params,..}] if params["action"]=="inspect" && params["confirm"]==json!(["gate"]))
        );
    }

    #[test]
    fn tui_conflict_inspection_never_advances_or_replays_on_reconnect() {
        let mut p = pane();
        let mut fx = vec![];
        p.state["steps"][0]["status"] = json!("verifying");
        for _ in 0..20 {
            p.tick(&mut fx);
        }
        assert!(matches!(&fx[..],[Effect::Call{params,..}] if params["action"]=="inspect"));
        p.disconnected();
        fx.clear();
        for _ in 0..20 {
            p.tick(&mut fx);
        }
        assert!(fx.is_empty());
    }
}
