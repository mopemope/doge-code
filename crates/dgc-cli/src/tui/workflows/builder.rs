//! Task edges refer to slots while editing. Resolve names only when compiling.
use super::*;
use crate::workflow_input::{self, Definition, Step};
use dgc_protocol::methods::ProfileListResult;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default)]
pub(super) struct Task {
    pub name: LineEditor,
    pub prompt: LineEditor,
    pub profile: usize,
    pub deps: Vec<usize>,
}

#[derive(Clone, Debug)]
pub(super) struct Draft {
    pub name: LineEditor,
    pub base: LineEditor,
    pub check: LineEditor,
    pub project: ProjectId,
    pub profiles: ProfileListResult,
    pub tasks: Vec<Task>,
    pub edit: Task,
    pub slot: usize,
    pub dependency: usize,
    pub request: RunId,
}

impl Draft {
    pub fn new(project: ProjectId, mut profiles: ProfileListResult) -> Result<Self, &'static str> {
        profiles.profiles.retain(|p| !p.auto_approve && !p.mcp);
        profiles.profiles.sort_by(|a, b| a.name.cmp(&b.name));
        if profiles.profiles.is_empty() {
            return Err("Configure a workflow profile without MCP or auto-approval");
        }
        let mut base = LineEditor::default();
        base.set_text("HEAD");
        Ok(Self {
            name: Default::default(),
            base,
            check: Default::default(),
            project,
            profiles,
            tasks: vec![],
            edit: Task::default(),
            slot: 0,
            dependency: 0,
            request: RunId::generate(),
        })
    }
    pub fn validate(&self, path: &str) -> Result<(), &'static str> {
        if !workflow_input::valid(self.name.text())
            || self.base.text().trim().is_empty()
            || self.base.text().len() > 1024
        {
            return Err("Enter a name (1–64 ASCII letters, digits, _ or -) and Git base");
        }
        if !self.check.is_empty()
            && (!workflow_input::valid(self.check.text()) || self.check.text().len() > 32)
        {
            return Err("Cycle check must be a script name (1–32 letters, digits, _ or -)");
        }
        if !path.ends_with(".toml") || escape_line(path) != path {
            return Err("Enter a new local .toml file path");
        }
        Ok(())
    }
    pub fn id(&self) -> String {
        format!("{}.{}", self.name.text(), self.request)
    }

    pub fn open(&mut self, slot: usize) {
        self.slot = slot;
        self.edit = self.tasks.get(slot).cloned().unwrap_or_default();
        self.dependency = usize::from(slot == 0);
    }
    pub fn move_dependency(&mut self, forward: bool) {
        let n = self.tasks.len();
        if n == 0 {
            return;
        }
        for _ in 0..n {
            self.dependency = (self.dependency + if forward { 1 } else { n - 1 }) % n;
            if self.dependency != self.slot {
                break;
            }
        }
    }
    pub fn toggle(&mut self) {
        let i = self.dependency;
        if i >= self.tasks.len() || i == self.slot {
            return;
        }
        if self.edit.deps.contains(&i) {
            self.edit.deps.retain(|d| *d != i);
        } else {
            self.edit.deps.push(i);
        }
    }
    pub fn remove(&mut self, index: usize) -> Result<(), &'static str> {
        if self.tasks.iter().any(|t| t.deps.contains(&index)) {
            return Err("Remove dependencies on this task first");
        }
        self.tasks.remove(index);
        for d in self.tasks.iter_mut().flat_map(|t| &mut t.deps) {
            if *d > index {
                *d -= 1;
            }
        }
        Ok(())
    }
    pub fn apply(&mut self) -> Result<(), &'static str> {
        if !workflow_input::valid(self.edit.name.text())
            || self.edit.prompt.text().trim().is_empty()
        {
            return Err("Provide a task name (1–64 letters, digits, _ or -) and prompt");
        }
        if self
            .tasks
            .iter()
            .enumerate()
            .any(|(i, t)| i != self.slot && t.name.text() == self.edit.name.text())
        {
            return Err("Task names must be unique");
        }
        let mut next = self.tasks.clone();
        if self.slot == next.len() {
            next.push(self.edit.clone());
        } else {
            next[self.slot] = self.edit.clone();
        }
        workflow_input::order(&self.definition(&next), None)
            .map_err(|_| "Dependency cycle or more than 32 tasks")?;
        self.tasks = next;
        Ok(())
    }
    fn definition(&self, tasks: &[Task]) -> Definition {
        let steps = tasks
            .iter()
            .map(|t| Step {
                name: t.name.text().into(),
                profile: Some(self.profiles.profiles[t.profile].name.clone()),
                prompt: Some(t.prompt.text().into()),
                depends_on: t
                    .deps
                    .iter()
                    .map(|i| tasks[*i].name.text().into())
                    .collect(),
                script: None,
                require_user: false,
                require_review: false,
                require_integration: false,
                required_checks: vec![],
            })
            .collect();
        Definition {
            cycle_check: (!self.check.is_empty()).then(|| self.check.text().to_owned()),
            description: None,
            steps,
        }
    }
    pub fn compile(&self) -> Result<(Value, String), &'static str> {
        let plan = self.definition(&self.tasks);
        let request = workflow_input::request(
            &self.id(),
            &plan,
            &None,
            self.base.text(),
            &self.project,
            &self.profiles,
        )
        .map_err(|_| "Add 1–32 valid tasks before running")?;
        let file = workflow_input::File {
            workflows: BTreeMap::from([(self.name.text().into(), plan)]),
        };
        let text = toml::to_string(&file).map_err(|_| "Cannot encode workflow TOML")?;
        if text.len() > 1024 * 1024
            || request.to_string().len() > dgc_protocol::MAX_MESSAGE_BYTES - 4096
        {
            return Err("Workflow too large");
        }
        Ok((request, text))
    }
}
