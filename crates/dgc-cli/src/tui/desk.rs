//! Small tree actions. Bind targets at open time, including filtered results.
use super::{
    Effect, RequestTag,
    input::{Key, KeyInput, LineEditor},
    state::{AppState, Dialog, NodeId},
};
use crate::output::escape_line;
use dgc_protocol::{
    ids::{AgentId, ProjectId, RunId, WorkspaceId},
    methods::{PROJECT_ADD, RUN_START, SCRIPT_LOGS},
};
use serde_json::{Value, json};

const ACTIONS: &[(char, &str)] = &[
    ('N', "New development task"),
    ('P', "Register project"),
    ('/', "Search tasks"),
    ('D', "Diff and checks · v verify · C/L review"),
    ('l', "Script output"),
    ('g', "Fold tool calls"),
    ('B', "Browse runs"),
    ('!', "Attention"),
    ('i', "Conversation input"),
    ('w', "New workspace"),
    ('n', "New agent"),
    ('H', "Handoff"),
    ('z', "Zoom"),
    ('R', "Refresh"),
    ('r', "Resume agent"),
    ('A', "Archive agent"),
];
#[derive(Debug, Clone)]
pub(super) enum Action {
    Project,
    Task(ProjectId),
    Logs(WorkspaceId),
    Results(Vec<String>),
    Search(Vec<(AgentId, String)>),
    Palette(Option<NodeId>),
}
#[derive(Debug, Clone)]
pub struct Desk {
    pub(super) action: Action,
    pub(super) input: LineEditor,
    pub(super) selected: usize,
    pub(super) offset: usize,
    pub(super) claude: bool,
    pub(super) pending: Option<RunId>,
    pub(super) notice: Option<String>,
}
impl Desk {
    pub(super) fn new(action: Action) -> Self {
        Self {
            action,
            input: Default::default(),
            selected: 0,
            offset: 0,
            claude: false,
            pending: None,
            notice: None,
        }
    }
    pub(super) fn editor(&mut self) -> Option<&mut LineEditor> {
        (self.pending.is_none() && !matches!(self.action, Action::Results(_)))
            .then_some(&mut self.input)
    }
    pub(super) fn rows(&self) -> Vec<(usize, String)> {
        let query = self.input.text().to_lowercase();
        let include = |s: &str| s.to_lowercase().contains(&query);
        match &self.action {
            Action::Search(all) => all
                .iter()
                .enumerate()
                .filter(|(_, (_, s))| include(s))
                .map(|(i, (_, s))| (i, s.clone()))
                .collect(),
            Action::Palette(_) => ACTIONS
                .iter()
                .enumerate()
                .filter(|(_, (_, s))| include(s))
                .map(|(i, (k, s))| (i, format!("{k}  {s}")))
                .collect(),
            Action::Results(lines) => lines.iter().cloned().enumerate().collect(),
            _ => vec![],
        }
    }
    pub(super) fn label(&self) -> String {
        match &self.action {
            Action::Project => "Register project · absolute local path".into(),
            Action::Task(id) => format!(
                "New task · {} · HEAD · check · Tab provider · {id}",
                if self.claude { "Claude" } else { "Codex" }
            ),
            Action::Logs(_) => "Script output · type script name".into(),
            Action::Results(_) => "Script output · ↑↓ PgUp/PgDn · ←→ columns".into(),
            Action::Search(_) => "Search by agent title, ID or branch".into(),
            Action::Palette(_) => "Commands · filter and select".into(),
        }
    }
}

pub(super) fn key(state: &mut AppState, key: KeyInput, fx: &mut Vec<Effect>) {
    let Some(Dialog::Desk(form)) = &mut state.dialog else {
        return;
    };
    if key.key == Key::Esc {
        state.close_dialog();
        return;
    }
    if form.pending.is_some() {
        return;
    }
    let rows = form.rows();
    match key.key {
        Key::Left | Key::Right if matches!(form.action, Action::Results(_)) => {
            form.offset = if key.key == Key::Left {
                form.offset.saturating_sub(1)
            } else {
                (form.offset + 1).min(
                    rows.iter()
                        .map(|(_, s)| s.chars().count())
                        .max()
                        .unwrap_or(0),
                )
            };
        }
        Key::Tab => form.claude = !form.claude,
        Key::Up | Key::PageUp => {
            form.selected = form
                .selected
                .saturating_sub(if key.key == Key::Up { 1 } else { 10 })
        }
        Key::Down | Key::PageDown => {
            form.selected = (form.selected + if key.key == Key::Down { 1 } else { 10 })
                .min(rows.len().saturating_sub(1))
        }
        Key::Enter if !key.ctrl && !key.alt => {
            let text = form.input.text();
            let token = RunId::generate();
            let (method, params) = match &form.action {
                Action::Search(all) => {
                    if let Some((i, _)) = rows.get(form.selected) {
                        let id = all[*i].0.clone();
                        state.close_dialog();
                        if state.tree.agent(&id).is_some() {
                            state.tree.reveal(&NodeId::Agent(id));
                        }
                    }
                    return;
                }
                Action::Palette(original) => {
                    if original.as_ref() != state.tree.cursor() {
                        form.notice = Some("Selection changed. Reopen commands.".into());
                        return;
                    }
                    if let Some((i, _)) = rows.get(form.selected) {
                        let k = ACTIONS[*i].0;
                        state.close_dialog();
                        super::update::tree_char(state, k, fx);
                    }
                    return;
                }
                Action::Project
                    if std::path::Path::new(text).is_absolute() && !crate::endpoint::remote() =>
                {
                    (PROJECT_ADD, json!({"path":text}))
                }
                Action::Task(id) if !text.trim().is_empty() => (
                    RUN_START,
                    json!({"request_id":token,"project_id":id,"base":"HEAD","provider":if form.claude{"claude"}else{"codex"},"tasks":[text],"development":{"checks":["check"],"plan":false}}),
                ),
                Action::Logs(id) if !text.is_empty() => {
                    (SCRIPT_LOGS, json!({"workspace_id":id,"name":text}))
                }
                _ => {
                    form.notice = Some("Enter a valid value".into());
                    return;
                }
            };
            form.pending = Some(token.clone());
            fx.push(Effect::Call {
                request: RequestTag::Desk { token, method },
                method,
                params,
            });
        }
        _ => {
            if let Some(input) = form.editor() {
                input.handle(&key);
                form.selected = 0;
            }
        }
    }
}
pub(super) fn done(
    state: &mut AppState,
    token: RunId,
    method: &str,
    result: Result<Value, String>,
    fx: &mut Vec<Effect>,
) {
    let Some(Dialog::Desk(form)) = &mut state.dialog else {
        return;
    };
    if form.pending.as_ref() != Some(&token) {
        return;
    }
    form.pending = None;
    match result {
        Ok(v) if method == SCRIPT_LOGS => {
            let lines: Vec<_> = v["data"]
                .as_str()
                .unwrap_or("")
                .lines()
                .map(escape_line)
                .collect();
            form.selected = lines.len().saturating_sub(1);
            form.action = Action::Results(lines);
            form.notice = None;
        }
        Ok(v) if v["id"].is_string() => {
            state.close_dialog();
            state.set_notice(&format!(
                "Created {}",
                escape_line(v["id"].as_str().unwrap_or(""))
            ));
            super::update::request_snapshot(state, fx, false);
        }
        _ => form.notice = Some("Inspect runs or projects before retrying. Esc closes.".into()),
    }
}
