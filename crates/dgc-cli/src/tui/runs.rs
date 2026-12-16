//! User-run browser. A refresh never changes the identity of a pending action.
use super::{
    Effect, RequestTag,
    input::{Key, KeyInput, LineEditor},
};
use dgc_protocol::{
    ids::{ProjectId, RunId},
    methods::{RUN_LIST, RUN_RETRY, RUN_START, RUN_STOP},
    run::{AttemptStatus, RunAction, RunPage},
};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub(super) struct Form {
    pub fields: [LineEditor; 3],
    pub focus: usize,
    pub codex: bool,
    request_id: RunId,
}

#[derive(Debug, Clone)]
pub struct Browser {
    pub(super) project: Option<ProjectId>,
    pub(super) page: Option<RunPage>,
    pub(super) selected: usize,
    pub(super) form: Option<Form>,
    pub(super) error: Option<String>,
    pub(super) confirmation: Option<(&'static str, RunAction)>,
    pending: Option<RunId>,
    ticks: u8,
}

impl Browser {
    pub(super) fn new(project: Option<ProjectId>, fx: &mut Vec<Effect>) -> Self {
        let mut browser = Self {
            project,
            page: None,
            selected: 0,
            form: None,
            error: None,
            confirmation: None,
            pending: None,
            ticks: 0,
        };
        browser.load(None, fx);
        browser
    }

    fn send(&mut self, method: &'static str, params: Value, fx: &mut Vec<Effect>) {
        let token = RunId::generate();
        self.pending = Some(token.clone());
        fx.push(Effect::Call {
            request: RequestTag::Runs {
                token,
                mutation: method != RUN_LIST,
            },
            method,
            params,
        });
    }

    fn load(&mut self, id: Option<RunId>, fx: &mut Vec<Effect>) {
        self.ticks = 0;
        self.send(RUN_LIST, json!({"id":id}), fx);
    }

    pub(super) fn tick(&mut self, fx: &mut Vec<Effect>) {
        if self.pending.is_none() && self.form.is_none() && self.confirmation.is_none() {
            self.ticks += 1;
            if self.ticks >= 5 {
                self.load(
                    self.page
                        .as_ref()
                        .and_then(|p| p.run.as_ref())
                        .map(|r| r.id.clone()),
                    fx,
                );
            }
        }
    }

    pub(super) fn done(
        &mut self,
        token: RunId,
        mutation: bool,
        value: Result<Value, String>,
        fx: &mut Vec<Effect>,
    ) {
        if self.pending.as_ref() != Some(&token) {
            return;
        }
        self.pending = None;
        let result = value.and_then(|v| {
            if mutation {
                let id = serde_json::from_value(v["id"].clone())
                    .map_err(|_| "invalid run receipt".to_owned())?;
                self.form = None;
                self.error = None;
                self.page = None;
                self.selected = 0;
                self.load(Some(id), fx);
            } else {
                let page: RunPage =
                    serde_json::from_value(v).map_err(|_| "invalid run page".to_owned())?;
                // Another terminal can append a retry before the selected row.
                if let Some(old) = self.page.as_ref().and_then(|p| p.run.as_ref())
                    && let Some(new) = &page.run
                    && old.id == new.id
                    && let Some(row) = old
                        .tasks
                        .iter()
                        .flat_map(|t| &t.attempts)
                        .nth(self.selected)
                {
                    self.selected = new
                        .tasks
                        .iter()
                        .flat_map(|t| &t.attempts)
                        .position(|a| a.attempt.id == row.attempt.id)
                        .unwrap_or(0);
                }
                if self.page.is_none() {
                    self.error = None;
                }
                self.page = Some(page);
            }
            Ok(())
        });
        if let Err(error) = result {
            if !mutation {
                self.page = None;
            }
            self.error = Some(crate::output::escape_line(&error));
        }
    }

    pub(super) fn review_target(&self) -> Option<String> {
        if self.pending.is_some() || self.form.is_some() || self.confirmation.is_some() {
            return None;
        }
        let run = self.page.as_ref()?.run.as_ref()?;
        Some(
            run.tasks
                .iter()
                .flat_map(|task| &task.attempts)
                .nth(self.selected)?
                .attempt
                .agent_id
                .to_string(),
        )
    }

    pub(super) fn editor(&mut self) -> Option<&mut LineEditor> {
        if self.pending.is_some() {
            return None;
        }
        let f = self.form.as_mut()?;
        f.fields.get_mut(f.focus)
    }

    /// Return true to close the browser.
    pub(super) fn key(&mut self, key: KeyInput, fx: &mut Vec<Effect>) -> bool {
        if key.key == Key::Esc {
            return self.confirmation.take().is_none()
                && (self.pending.is_some() || self.form.take().is_none());
        }
        if self.pending.is_some() {
            return false;
        }
        self.error = None;
        if let Some((method, action)) = &self.confirmation {
            if key.key == Key::Enter {
                self.send(method, json!(action), fx);
                self.confirmation = None;
            }
            return false;
        }
        if let Some(f) = &mut self.form {
            match key.key {
                Key::Tab | Key::Down => f.focus = (f.focus + 1) % 4,
                Key::BackTab | Key::Up => f.focus = (f.focus + 3) % 4,
                Key::Left | Key::Right | Key::Char(' ') if f.focus == 3 => f.codex = !f.codex,
                Key::Enter if f.focus != 3 => f.focus += 1,
                Key::Enter => {
                    let params = json!({"request_id":f.request_id,"project_id":self.project,"base":f.fields[0].text(),
                        "provider":if f.codex{"codex"}else{"claude"},"tasks":[f.fields[1].text(),f.fields[2].text()]});
                    self.send(RUN_START, params, fx);
                }
                _ => {
                    if let Some(editor) = self.editor() {
                        editor.handle(&key);
                    }
                }
            }
            return false;
        }
        if key.ctrl || key.alt {
            return false;
        }
        if key.key == Key::Char('n') && self.project.is_some() {
            self.form = Some(Form {
                fields: Default::default(),
                focus: 0,
                codex: false,
                request_id: RunId::generate(),
            });
            return false;
        }
        let Some(page) = &self.page else {
            return false;
        };
        let Some(run) = &page.run else {
            return false;
        };
        let mut attempts = run.tasks.iter().flat_map(|t| &t.attempts);
        match key.key {
            Key::Home => self.selected = 0,
            Key::Up => self.selected = self.selected.saturating_sub(1),
            Key::Down => {
                self.selected = (self.selected + 1).min(attempts.count().saturating_sub(1))
            }
            Key::Left | Key::Right => {
                let next = if key.key == Key::Left {
                    &page.older
                } else {
                    &page.newer
                };
                if let Some(id) = next {
                    self.selected = 0;
                    self.load(Some(id.clone()), fx);
                }
            }
            Key::Char('x' | 'r') => {
                if let Some(view) = attempts.nth(self.selected) {
                    let method = match (key.key, view.status) {
                        (Key::Char('r'), AttemptStatus::Failed) => RUN_RETRY,
                        (
                            Key::Char('x'),
                            AttemptStatus::Queued
                            | AttemptStatus::Starting
                            | AttemptStatus::Running
                            | AttemptStatus::WaitingPermission,
                        ) => RUN_STOP,
                        _ => {
                            self.error = Some("Action unavailable for this attempt".into());
                            return false;
                        }
                    };
                    self.confirmation = Some((
                        method,
                        RunAction {
                            id: run.id.clone(),
                            attempt: view.attempt.id.clone(),
                        },
                    ));
                }
            }
            _ => {}
        }
        false
    }
}
