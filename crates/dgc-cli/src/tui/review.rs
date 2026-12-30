//! Local line drafts stay with the displayed snapshot until explicit send.
use super::{
    Effect, RequestTag,
    input::{Key, KeyInput, LineEditor},
    runs::Browser,
};
use crate::output::{escape_line, review_summary};
use dgc_protocol::{
    ids::RunId,
    methods::{REVIEW_DIFF, REVIEW_REQUEST, REVIEW_SEND, REVIEW_STATUS, REVIEW_VERIFY},
    review::{Note, Review, Section},
};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub(super) struct Row {
    pub text: String,
    anchor: Option<(Section, usize)>,
}

#[derive(Debug, Clone)]
pub(super) enum Mode {
    Browse,
    Comment(LineEditor),
    Verify(LineEditor),
    Message(LineEditor),
    Request(&'static str),
    Send,
    Discard,
}

#[derive(Debug, Clone)]
pub struct Pane {
    pub(super) previous: Option<Box<Browser>>,
    pub(super) target: String,
    pub(super) rows: Vec<Row>,
    pub(super) selected: usize,
    pub(super) notes: Vec<Note>,
    pub(super) mode: Mode,
    pub(super) notice: Option<String>,
    pub(super) offset: usize,
    pub(super) pending: Option<RunId>,
    // Retain the submitted text on uncertain delivery. Only an explicit
    // edit and Enter can send it again, and never against another target.
    draft: Option<LineEditor>,
    snapshot: Option<String>,
    can_act: bool,
    untracked: std::collections::BTreeMap<usize, String>,
    page: usize,
    pages: usize,
}

impl Pane {
    pub(super) fn new(
        target: String,
        previous: Option<Box<Browser>>,
        fx: &mut Vec<Effect>,
    ) -> Self {
        let mut pane = Self {
            target,
            previous,
            rows: vec![],
            selected: 0,
            notes: vec![],
            mode: Mode::Browse,
            notice: None,
            pending: None,
            draft: None,
            snapshot: None,
            can_act: false,
            untracked: Default::default(),
            page: 1,
            pages: 1,
            offset: 0,
        };
        pane.load(fx);
        pane
    }

    fn call(&mut self, method: &'static str, params: Value, fx: &mut Vec<Effect>) {
        let token = RunId::generate();
        self.pending = Some(token.clone());
        fx.push(Effect::Call {
            request: RequestTag::Review { token, method },
            method,
            params,
        });
    }

    fn load(&mut self, fx: &mut Vec<Effect>) {
        self.call(REVIEW_DIFF, json!({"target":self.target}), fx);
    }

    pub(super) fn done(&mut self, token: RunId, method: &str, result: Result<Value, String>) {
        if self.pending.as_ref() != Some(&token) {
            return;
        }
        self.pending = None;
        let result = result.and_then(|value| {
            match method {
                REVIEW_DIFF => {
                    let report: Review = serde_json::from_value(value)
                        .map_err(|_| "Invalid review response".to_owned())?;
                    if !self.notes.is_empty() && self.snapshot != report.diff.snapshot {
                        self.can_act = false;
                        return Err("Changed. Old drafts kept. Undo with u, then reload R.".into());
                    }
                    self.rows = review_summary(&report)
                        .into_iter()
                        .map(|text| Row { text, anchor: None })
                        .collect();
                    let d = report.diff;
                    self.rows.push(Row {
                        text: format!(
                            "Files on page · {} committed · {} staged · {} unstaged · {} untracked",
                            d.committed.matches("diff --git ").count(),
                            d.staged.matches("diff --git ").count(),
                            d.unstaged.matches("diff --git ").count(),
                            d.untracked.len()
                        ),
                        anchor: None,
                    });
                    self.untracked.clear();
                    self.rows.push(Row {
                        text: format!("Base {} → {}", escape_line(&d.base), escape_line(&d.head)),
                        anchor: None,
                    });
                    self.page = d.page;
                    self.pages = d.pages;
                    for (idx, section) in Section::ALL.into_iter().enumerate() {
                        self.rows.push(Row {
                            text: format!("── {} ──", section.label()),
                            anchor: None,
                        });
                        if section == Section::Untracked {
                            for (i, path) in d.untracked.iter().enumerate() {
                                self.untracked.insert(self.rows.len() + i, path.clone());
                            }
                        }
                        self.rows
                            .extend(d.lines(section).enumerate().map(|(i, text)| Row {
                                text: escape_line(text),
                                anchor: Some((section, i + d.first_rows[idx])),
                            }));
                    }
                    if let Some(body) = &d.preview {
                        self.rows.push(Row {
                            text: "── Untracked preview ──".into(),
                            anchor: None,
                        });
                        self.rows.extend(body.lines().map(|line| Row {
                            text: format!("+{}", escape_line(line)),
                            anchor: None,
                        }));
                    }
                    self.can_act = report.turn_id.is_some() && d.snapshot.is_some();
                    self.snapshot = d.snapshot;
                    self.selected = 0;
                    self.offset = 0;
                    self.notice = None;
                }
                REVIEW_REQUEST if value["agent_id"].is_string() => {
                    self.notice = Some(format!(
                        "Review started {} · t status",
                        escape_line(value["agent_id"].as_str().unwrap_or(""))
                    ));
                }
                REVIEW_STATUS => {
                    let status: dgc_protocol::review::ReviewStatus = serde_json::from_value(value)
                        .map_err(|_| "Invalid review status".to_owned())?;
                    if status.snapshot != self.snapshot || status.agent_id.as_str() != self.target {
                        return Err("Changed. R reload".into());
                    }
                    self.notice = Some(if status.reviews_incomplete {
                        "Incomplete review history · request a new review · R diff".into()
                    } else {
                        format!("{} open findings · R diff", status.open_findings)
                    });
                    self.rows.clear();
                    self.untracked.clear();
                    self.selected = 0;
                    self.offset = 0;
                    self.page = 1;
                    self.pages = 1;
                    for (index, r) in status.reviews.into_iter().enumerate() {
                        let current = if status.reviews_incomplete || index > 0 {
                            "history"
                        } else if r.matches_snapshot {
                            "current"
                        } else {
                            "stale"
                        };
                        self.rows.push(Row {
                            text: format!(
                                "{} {:?} {} {}",
                                r.agent_id,
                                r.state,
                                current,
                                escape_line(&r.verdict)
                            ),
                            anchor: None,
                        });
                        self.rows.extend(r.issues.iter().map(|issue| Row {
                            text: escape_line(&issue.note()),
                            anchor: None,
                        }));
                    }
                    if self.rows.is_empty() {
                        self.rows.push(Row {
                            text: "No review results".into(),
                            anchor: None,
                        });
                    }
                }
                REVIEW_SEND if value["sent"] == true => {
                    self.notes.clear();
                    self.draft = None;
                    self.can_act = false;
                    self.notice = Some("Feedback sent. R reload".into());
                }
                REVIEW_VERIFY if value["started"] == true => {
                    self.can_act = false;
                    self.notice = Some("Verification started. R reload evidence".into());
                }
                _ => return Err("Unknown delivery. Check logs before retry.".into()),
            }
            Ok(())
        });
        if let Err(e) = result {
            self.can_act = false;
            self.notice = Some(if self.draft.is_some() {
                format!(
                    "Draft kept · check logs before retry · m edit · {}",
                    escape_line(&e)
                )
            } else {
                escape_line(&e)
            });
        }
    }

    pub(super) fn editor(&mut self) -> Option<&mut LineEditor> {
        match &mut self.mode {
            Mode::Comment(e) | Mode::Verify(e) | Mode::Message(e) => Some(e),
            _ => None,
        }
    }

    pub(super) fn key(&mut self, key: KeyInput, fx: &mut Vec<Effect>) -> bool {
        if self.pending.is_some() {
            return key.key == Key::Esc && self.notes.is_empty() && self.draft.is_none();
        }
        if key.key == Key::Esc {
            if matches!(self.mode, Mode::Send) {
                self.offset = 0;
            }
            self.mode = match self.mode {
                Mode::Browse if self.notes.is_empty() && self.draft.is_none() => return true,
                Mode::Browse => Mode::Discard,
                _ => Mode::Browse,
            };
            return false;
        }
        if key.key == Key::Enter {
            match &mut self.mode {
                Mode::Comment(e) if !e.text().trim().is_empty() => {
                    if let Some((section, row)) = self.rows[self.selected].anchor {
                        self.notes.push(Note {
                            section,
                            row,
                            text: e.take(),
                        });
                    }
                    self.mode = Mode::Browse;
                }
                Mode::Verify(e) if !e.text().trim().is_empty() => {
                    let script = e.take();
                    self.call(
                        REVIEW_VERIFY,
                        json!({"agent_id":self.target,"snapshot":self.snapshot,"script":script}),
                        fx,
                    );
                    self.mode = Mode::Browse;
                }
                Mode::Request(provider) => {
                    let provider = *provider;
                    self.call(REVIEW_REQUEST,json!({"agent_id":self.target,"provider":provider,"snapshot":self.snapshot}),fx);
                    self.mode = Mode::Browse;
                }
                Mode::Message(e) if !e.text().trim().is_empty() => {
                    let message = e.text().to_owned();
                    self.draft = Some(std::mem::take(e));
                    self.call(REVIEW_SEND,json!({"agent_id":self.target,"message":message,"snapshot":self.snapshot,"notes":[]}),fx);
                    self.mode = Mode::Browse;
                }
                Mode::Send => {
                    self.offset = 0;
                    self.call(
                        REVIEW_SEND,
                        json!({"agent_id":self.target,"snapshot":self.snapshot,"notes":self.notes}),
                        fx,
                    );
                    self.mode = Mode::Browse;
                }
                Mode::Discard => return true,
                _ => {}
            }
            return false;
        }
        if let Some(editor) = self.editor() {
            editor.handle(&key);
            return false;
        }
        if key.ctrl || key.alt {
            return false;
        }
        if matches!(self.mode, Mode::Send) {
            match key.key {
                Key::Up => self.offset = self.offset.saturating_sub(1),
                Key::Down => self.offset = self.offset.saturating_add(1),
                _ => {}
            }
            return false;
        }
        if !matches!(self.mode, Mode::Browse) {
            return false;
        }
        let last = self.rows.len().saturating_sub(1);
        match key.key {
            Key::Up => self.selected = self.selected.saturating_sub(1),
            Key::Down => self.selected = (self.selected + 1).min(last),
            Key::PageUp => self.selected = self.selected.saturating_sub(10),
            Key::PageDown => self.selected = (self.selected + 10).min(last),
            Key::Home => self.selected = 0,
            Key::End => self.selected = last,
            Key::Left => self.offset = self.offset.saturating_sub(20),
            Key::Right => self.offset = self.offset.saturating_add(20),
            Key::Char('R') => self.load(fx),
            Key::Char('f') if self.snapshot.is_some() => {
                if let Some(path) = self.untracked.get(&self.selected) {
                    self.call(
                        REVIEW_DIFF,
                        json!({"target":self.target,"snapshot":self.snapshot,"file":path}),
                        fx,
                    );
                }
            }
            Key::Char('m') if (self.can_act || self.draft.is_some()) && self.notes.is_empty() => {
                self.mode = Mode::Message(self.draft.take().unwrap_or_default())
            }
            Key::Char('C') if self.can_act => self.mode = Mode::Request("codex"),
            Key::Char('L') if self.can_act => self.mode = Mode::Request("claude"),
            Key::Char('t') if self.can_act => {
                self.call(REVIEW_STATUS, json!({"id":self.target}), fx)
            }
            Key::Char(c @ ('[' | ']')) => {
                let page = if c == '[' {
                    self.page - 1
                } else {
                    self.page + 1
                };
                if (1..=self.pages).contains(&page) {
                    self.call(
                        REVIEW_DIFF,
                        json!({"target":self.target,"page":page,"snapshot":self.snapshot}),
                        fx,
                    );
                }
            }
            Key::Char('u') => {
                self.notes.pop();
            }
            Key::Char('c')
                if self.draft.is_none()
                    && self.can_act
                    && self.rows[self.selected].anchor.is_some() =>
            {
                self.mode = Mode::Comment(LineEditor::default())
            }
            Key::Char('v') if self.can_act => self.mode = Mode::Verify(LineEditor::default()),
            Key::Char('s') if self.can_act && !self.notes.is_empty() => {
                self.offset = 0;
                self.mode = Mode::Send;
            }
            _ => {}
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delivery_review_missing_latest_is_never_shown_as_current() {
        use dgc_protocol::ids::{AgentId, TurnId};
        let id = AgentId::generate();
        let turn = TurnId::generate();
        let mut pane = Pane::new(id.to_string(), None, &mut vec![]);
        pane.snapshot = Some("snapshot".into());
        let row = json!({"verdict":"approved","issues":[],"agent_id":AgentId::generate(),"target_id":id,"target_turn_id":turn,"reviewer_turn_id":TurnId::generate(),"provider":"codex","state":"stopped","snapshot":"snapshot","matches_snapshot":true,"outcome":"succeeded"});
        for incomplete in [true, false] {
            let token = RunId::generate();
            pane.pending = Some(token.clone());
            pane.done(token,REVIEW_STATUS,Ok(json!({"agent_id":id,"turn_id":turn,"latest_turn":turn,"latest_outcome":"succeeded","snapshot":"snapshot","reviews":[row,row],"reviews_incomplete":incomplete,"open_findings":0,"checks":[]})));
            assert_eq!(
                pane.rows
                    .iter()
                    .filter(|r| r.text.contains("current approved"))
                    .count(),
                usize::from(!incomplete)
            );
            assert_eq!(
                pane.notice.as_deref().unwrap().contains("Incomplete"),
                incomplete
            );
        }
    }
    #[test]
    fn delivery_review_failed_message_keeps_draft_without_resending() {
        let mut fx = vec![];
        let mut pane = Pane::new("agent".into(), None, &mut fx);
        fx.clear();
        pane.pending = None;
        pane.can_act = true;
        pane.snapshot = Some("initial".into());
        for k in [Key::Char('m'), Key::Char('x'), Key::Enter] {
            pane.key(KeyInput::new(k), &mut fx);
        }
        assert_eq!(fx.len(), 1);
        assert!(!pane.key(KeyInput::new(Key::Esc), &mut fx));
        pane.done(
            pane.pending.clone().unwrap(),
            REVIEW_SEND,
            Err("changed".into()),
        );
        pane.key(KeyInput::new(Key::Enter), &mut fx);
        assert_eq!(fx.len(), 1);
        pane.key(KeyInput::new(Key::Char('m')), &mut fx);
        assert_eq!(pane.editor().unwrap().text(), "x");
    }
    #[test]
    fn m18_review_request_needs_confirmation() {
        let mut fx = vec![];
        let mut pane = Pane::new("original".into(), None, &mut fx);
        fx.clear();
        pane.pending = None;
        pane.can_act = true;
        pane.snapshot = Some("current".into());
        for key in [Key::Char('C'), Key::Esc, Key::Char('L')] {
            pane.key(KeyInput::new(key), &mut fx);
        }
        assert!(fx.is_empty());
        pane.key(KeyInput::new(Key::Enter), &mut fx);
        let [
            Effect::Call {
                method: REVIEW_REQUEST,
                params,
                ..
            },
        ] = fx.as_slice()
        else {
            panic!("expected review")
        };
        assert_eq!(
            *params,
            json!({"agent_id":"original","snapshot":"current","provider":"claude"})
        );
    }
    #[test]
    fn run_review_draft_waits_for_explicit_send_and_stays_on_original_snapshot() {
        let mut fx = Vec::new();
        let mut pane = Pane::new("original".into(), None, &mut fx);
        fx.clear();
        pane.pending = None;
        pane.snapshot = Some("before".into());
        pane.can_act = true;
        pane.rows.push(Row {
            text: "+line".into(),
            anchor: Some((Section::Staged, 7)),
        });
        for key in [
            Key::Char('c'),
            Key::Char('s'),
            Key::Enter,
            Key::Char('s'),
            Key::Esc,
        ] {
            assert!(!pane.key(KeyInput::new(key), &mut fx));
        }
        assert!(fx.is_empty());
        assert_eq!(pane.notes[0].text, "s");
        pane.key(KeyInput::new(Key::Char('s')), &mut fx);
        pane.key(KeyInput::new(Key::Enter), &mut fx);
        let [
            Effect::Call {
                method: REVIEW_SEND,
                params,
                ..
            },
        ] = fx.as_slice()
        else {
            panic!("expected one explicit send")
        };
        assert_eq!(params["snapshot"], "before");
        assert_eq!(params["agent_id"], "original");
        assert_eq!(params["notes"][0]["row"], 7);
        pane.done(
            pane.pending.clone().unwrap(),
            REVIEW_SEND,
            Err("changed".into()),
        );
        fx.clear();
        pane.key(KeyInput::new(Key::Char('s')), &mut fx);
        pane.key(KeyInput::new(Key::Enter), &mut fx);
        assert!(fx.is_empty());
        assert_eq!(pane.notes.len(), 1);
    }
}
