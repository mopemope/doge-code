//! App-server progress and interactive questions. Provider question IDs never
//! come from the UI; answers are positional until this final wire conversion.
use super::*;
use dgc_protocol::model::{PermissionQuestion, QuestionOption};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Question {
    id: String,
    header: String,
    question: String,
    #[serde(default)]
    is_secret: bool,
    options: Option<Vec<QuestionOption>>,
}

pub(super) fn questions(params: &Value) -> Option<(Vec<String>, Vec<PermissionQuestion>)> {
    let input = params["questions"].as_array()?;
    if !(1..=4).contains(&input.len()) || params.to_string().len() > 16 * 1024 {
        return None;
    }
    let mut ids = Vec::new();
    let mut questions = Vec::new();
    for value in input {
        let q: Question = serde_json::from_value(value.clone()).ok()?;
        let options = q.options.unwrap_or_default();
        if q.is_secret
            || q.question.trim().is_empty()
            || q.id.trim().is_empty()
            || ids.contains(&q.id)
            || options.len() > 8
            || options.iter().enumerate().any(|(i, o)| {
                o.label.trim().is_empty() || options[..i].iter().any(|a| a.label == o.label)
            })
        {
            return None;
        }
        ids.push(q.id);
        questions.push(PermissionQuestion {
            question: q.question,
            header: q.header,
            options,
            multi_select: false,
        });
    }
    Some((ids, questions))
}

pub(super) fn reply(
    pending: &Approval,
    response: &PermissionResponse,
) -> Result<Value, ProviderError> {
    let invalid = || ProviderError::Protocol("invalid Codex answers".into());
    match (
        &pending.request,
        response.answers.as_deref(),
        response.decision,
    ) {
        (ApprovalRequest::Questions(ids), Some(values), Decision::Allow)
            if ids.len() == values.len() =>
        {
            let mut answers = json!({});
            for (id, value) in ids.iter().zip(values) {
                let answer = match (value.labels.as_slice(), value.other.as_ref()) {
                    ([label], None) | ([], Some(label)) if !label.trim().is_empty() => label,
                    _ => return Err(invalid()),
                };
                answers[id] = json!({"answers":[answer]});
            }
            Ok(json!({"id":pending.server_id,"result":{"answers":answers}}))
        }
        (ApprovalRequest::Questions(_), None, Decision::Deny) => Ok(pending.cancel()),
        (ApprovalRequest::Questions(_), _, _) | (_, Some(_), _) => Err(invalid()),
        _ => Ok(pending.answer(response.decision)),
    }
}

pub(super) fn progress(text: &str) -> Vec<ProviderEvent> {
    chunk_text(text)
        .into_iter()
        .map(|s| ProviderEvent::Event(EventKind::Progress { text: s }))
        .collect()
}

pub(super) fn plan(params: &Value) -> Vec<ProviderEvent> {
    let Some(steps) = params["plan"].as_array() else {
        return vec![];
    };
    let mut lines = vec!["## Plan".to_owned()];
    if let Some(text) = params["explanation"].as_str() {
        lines.push(truncate_summary(text));
    }
    for step in steps.iter().take(64) {
        let marker = match step["status"].as_str() {
            Some("completed") => "x",
            Some("inProgress") => ">",
            _ => " ",
        };
        if let Some(text) = step["step"].as_str() {
            lines.push(format!("- [{marker}] {}", truncate_summary(text)));
        }
    }
    progress(&lines.join("\n"))
}
