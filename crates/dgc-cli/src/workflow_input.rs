//! One digest and request format for local workflow files in the CLI and TUI.
use dgc_protocol::{ids::ProjectId, methods::ProfileListResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};

type CliResult<T> = Result<T, Box<dyn std::error::Error>>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct File {
    pub(crate) workflows: BTreeMap<String, Definition>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Definition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cycle_check: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) steps: Vec<Step>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Step {
    pub(crate) name: String,
    pub(crate) profile: Option<String>,
    pub(crate) prompt: Option<String>,
    pub(crate) script: Option<String>,
    #[serde(default)]
    pub(crate) require_user: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) require_review: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) require_integration: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) required_checks: Vec<String>,
    #[serde(default)]
    pub(crate) depends_on: Vec<String>,
}

pub(crate) fn valid(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub(crate) fn order<'a>(plan: &'a Definition, prompt: Option<&str>) -> CliResult<Vec<&'a Step>> {
    if !(1..=32).contains(&plan.steps.len()) {
        return Err("expected 1..32 workflow steps".into());
    }
    if let Some(name) = &plan.cycle_check
        && (name.len() > 32 || !valid(name) || plan.steps.iter().any(|s| s.profile.is_none()))
    {
        return Err("cycle_check requires a script name and agent steps only".into());
    }
    let mut names = HashSet::new();
    for s in &plan.steps {
        if (!s.required_checks.is_empty() && !s.require_integration)
            || s.required_checks.len() > 32
            || s.required_checks
                .iter()
                .enumerate()
                .any(|(i, c)| c.len() > 32 || !valid(c) || s.required_checks[..i].contains(c))
            || !valid(&s.name)
            || !names.insert(&s.name)
            || [
                s.profile.is_some(),
                s.script.is_some(),
                s.require_user,
                s.require_review,
                s.require_integration,
            ]
            .into_iter()
            .filter(|v| *v)
            .count()
                != 1
            || (s.profile.is_some()
                && s.prompt
                    .as_deref()
                    .or(prompt)
                    .is_none_or(|p| p.trim().is_empty()))
            || (s.profile.is_none() && (s.prompt.is_some() || s.depends_on.is_empty()))
            || s.depends_on.len() > 32
            || s.depends_on.iter().collect::<HashSet<_>>().len() != s.depends_on.len()
            || ((s.script.is_some() || s.require_review || s.require_integration)
                && (s.depends_on.len() != 1
                    || !plan
                        .steps
                        .iter()
                        .any(|p| p.name == s.depends_on[0] && p.profile.is_some())))
        {
            return Err("invalid or duplicate workflow step, prompt or prerequisite".into());
        }
    }
    let mut result = Vec::new();
    let mut done = HashSet::new();
    while result.len() < plan.steps.len() {
        let next = plan
            .steps
            .iter()
            .find(|s| !done.contains(&s.name) && s.depends_on.iter().all(|n| done.contains(n)))
            .ok_or("unknown or cyclic workflow dependency")?;
        result.push(next);
        done.insert(&next.name);
    }
    Ok(result)
}

pub(crate) fn request(
    id: &str,
    plan: &Definition,
    prompt: &Option<String>,
    base: &str,
    project: &ProjectId,
    profiles: &ProfileListResult,
) -> CliResult<Value> {
    let steps = order(plan, prompt.as_deref())?;
    let mut providers = HashMap::new();
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&(plan, prompt, base, project))?);
    for step in &steps {
        if let Some(role) = &step.profile {
            let p = profiles
                .profiles
                .iter()
                .find(|p| p.name == *role && !p.mcp && !p.auto_approve)
                .ok_or("unknown, auto-approve or MCP workflow profile")?;
            hash.update(serde_json::to_vec(&(p.provider, &p.model, &p.mode))?);
            providers.insert(&step.name, p.provider);
        }
    }
    let digest = format!("{:x}", hash.finalize());
    let spec:Vec<_>=steps.iter().map(|s|json!({"name":s.name,"depends_on":s.depends_on,"script":s.script,"require_user":s.require_user,"require_review":s.require_review,"require_integration":s.require_integration,"required_checks":s.required_checks,"profile":s.profile,"provider":providers.get(&s.name)})).collect();
    let prompts: Vec<_> = steps
        .iter()
        .map(|s| {
            let text=s.prompt.as_ref().or(prompt.as_ref())?;
            if plan.cycle_check.is_some() {
                Some(format!("{text}\nCommit only your intended changes in this worktree. The daemon will run tests and independent review. Do not publish."))
            } else {
                Some(text.clone())
            }
        })
        .collect();
    Ok(
        json!({"action":"advance","cycle_check":plan.cycle_check,"id":id,"digest":digest,"project":project,"base":base,"steps":spec,"prompts":prompts,"confirm":[],"start_checks":false}),
    )
}
