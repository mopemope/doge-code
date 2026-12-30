use super::*;
use crate::workflow_input;
use std::os::unix::fs::{PermissionsExt, symlink};

fn draft() -> Draft {
    let profiles = serde_json::from_value(json!({"profiles":[
        {"name":"b","provider":"codex","auto_approve":false},
        {"name":"a","provider":"claude","auto_approve":false},
        {"name":"m","provider":"codex","auto_approve":false,"mcp":true},
        {"name":"auto","provider":"claude","auto_approve":true}
    ]}))
    .unwrap();
    let mut d = Draft::new(ProjectId::generate(), profiles).unwrap();
    d.name.set_text("graph");
    for (i, name) in ["left", "right", "join"].iter().enumerate() {
        d.open(i);
        d.edit.name.set_text(name);
        d.edit.prompt.set_text(&format!("task {name}"));
        d.edit.profile = i % 2;
        if i == 2 {
            d.toggle();
            d.move_dependency(true);
            d.toggle();
        }
        d.apply().unwrap();
    }
    d
}

#[test]
fn workflow_builder_preserves_edges_and_rejects_cycles() {
    let mut d = draft();
    assert_eq!(d.profiles.profiles.len(), 2);
    d.open(0);
    d.dependency = 2;
    d.toggle();
    assert!(d.apply().is_err());
    assert!(d.remove(1).is_err());
    d.open(0);
    d.edit.name.set_text("right");
    assert!(d.apply().is_err());
    d.edit.name.set_text("renamed");
    d.apply().unwrap();
    let (req, text) = d.compile().unwrap();
    assert_eq!(req["steps"][2]["depends_on"], json!(["renamed", "right"]));
    let file: workflow_input::File = toml::from_str(&text).unwrap();
    assert_eq!(
        workflow_input::request(
            &d.id(),
            &file.workflows["graph"],
            &None,
            "HEAD",
            &d.project,
            &d.profiles
        )
        .unwrap(),
        req
    );
    d.open(2);
    d.toggle();
    d.apply().unwrap();
    d.remove(0).unwrap();
    assert_eq!(
        d.compile().unwrap().0["steps"][1]["depends_on"],
        json!(["right"])
    );
}

#[test]
fn workflow_file_is_private_and_exclusive() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let path = root.join("graph.toml");
    save(path.to_str().unwrap(), "safe").unwrap();
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert!(save(path.to_str().unwrap(), "overwrite").is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "safe");
    symlink(&root, root.join("link")).unwrap();
    assert!(save(root.join("link/new.toml").to_str().unwrap(), "prompt").is_err());
    assert!(!root.join("new.toml").exists());
}

#[test]
fn workflow_drive_advances_only_after_confirmed_clean_wave() {
    let d = draft();
    let req = d.compile().unwrap().0;
    let mut fx = vec![];
    let mut b = Board::new(None, &mut vec![]);
    b.pending = None;
    b.page = Page::Progress;
    let ready = json!({"id":req["id"],"digest":req["digest"],"reason":"action_required",
        "steps":[{"name":"left","status":"succeeded"},{"name":"right","status":"succeeded"},{"name":"join","status":"ready"}]});
    b.state = ready.clone();
    b.observe(ready.clone(), Job::Inspect, &mut fx).unwrap();
    assert!(fx.is_empty());
    b.drive = Some(req.clone());
    b.observe(ready.clone(), Job::Inspect, &mut fx).unwrap();
    assert!(
        matches!(fx.pop(),Some(Effect::Call{params,..}) if params["continuous"]==true && params["id"]==req["id"])
    );
    for reason in [
        "waiting_permission",
        "failed",
        "conflict",
        "needs_review",
        "paused",
    ] {
        b.drive = Some(req.clone());
        let mut blocked = ready.clone();
        blocked["reason"] = json!(reason);
        b.observe(blocked, Job::Inspect, &mut fx).unwrap();
        assert!(b.drive.is_none() && fx.is_empty());
    }
    b.drive = Some(req);
    b.disconnected();
    assert!(b.drive.is_none());
}

fn board() -> Board {
    let draft = draft();
    let mut b = Board::new(Some(draft.project.clone()), &mut vec![]);
    b.pending = None;
    b.supported = true;
    b.page = Page::Tasks;
    b.draft = Some(draft);
    b.path.set_text("graph.toml");
    b
}

fn press(b: &mut Board, key: Key) -> Vec<Effect> {
    let mut fx = vec![];
    b.key(KeyInput::new(key), (110, 26), &mut fx);
    fx
}

fn reply(b: &mut Board, result: Result<Value, String>) -> Vec<Effect> {
    let mut fx = vec![];
    b.done(b.pending.clone().unwrap().0, result, &mut fx);
    fx
}

#[test]
fn workflow_setup_escape_cannot_bypass_review_validation() {
    let mut b = board();
    press(&mut b, Key::Char('h'));
    b.draft.as_mut().unwrap().name.set_text("bad.name");
    press(&mut b, Key::Esc);
    assert!(press(&mut b, Key::Char('g')).is_empty());
    assert!(b.error.is_some() && b.proposal.is_none());
    assert_eq!(b.page, Page::Tasks);
}

#[test]
fn workflow_disconnect_keeps_draft_but_invalidates_confirmation() {
    let mut b = board();
    press(&mut b, Key::Char('g'));
    assert_eq!(b.page, Page::Review);
    b.disconnected();
    assert!(b.proposal.is_none());
    assert!(press(&mut b, Key::Char('y')).is_empty());
    assert_eq!(b.page, Page::Tasks);
    let draft = b.draft.as_ref().unwrap();
    assert_eq!(draft.tasks[2].deps, vec![0, 1]);
    let mut profiles = draft.profiles.clone();
    profiles.profiles[0].name = "missing".into();
    press(&mut b, Key::Char('g'));
    reply(&mut b, Ok(json!({"guarded_turns":true})));
    reply(&mut b, Ok(json!(profiles)));
    assert!(b.error.is_some() && b.proposal.is_none());
    profiles.profiles[0].name = "a".into();
    profiles.profiles.reverse();
    press(&mut b, Key::Char('g'));
    reply(&mut b, Ok(json!({"guarded_turns":true})));
    reply(&mut b, Ok(json!(profiles)));
    assert_eq!(b.page, Page::Review);
    assert_eq!(b.proposal.as_ref().unwrap()["steps"][0]["profile"], "a");
    assert!(b.drive.is_none());
}

#[test]
fn workflow_advance_error_reconciles_without_resubmit() {
    let mut b = board();
    press(&mut b, Key::Char('g'));
    let req = b.proposal.clone().unwrap();
    assert!(matches!(
        press(&mut b, Key::Char('y')).as_slice(),
        [Effect::SaveWorkflow(_, _, _)]
    ));
    assert!(
        matches!(reply(&mut b,Ok(Value::Null)).as_slice(),[Effect::Call{params,..}] if params["action"]=="advance")
    );
    assert!(
        matches!(reply(&mut b,Err("reservation failed".into())).as_slice(),[Effect::Call{params,..}] if params["action"]=="inspect")
    );
    let state = json!({"id":req["id"],"digest":req["digest"],"reason":"action_required","phase":"active",
        "steps":[{"name":"left","status":"succeeded"},{"name":"right","status":"ready"}]});
    assert!(reply(&mut b, Ok(state)).is_empty());
    assert!(b.warning.as_ref().unwrap().contains("reservation failed"));
    assert_eq!(b.state["steps"][0]["status"], "succeeded");
    assert!(b.drive.is_none());
    b.state["steps"][0]["status"] = json!("passed");
    press(&mut b, Key::Char('g'));
    assert_eq!(b.page, Page::Progress);
    assert!(b.error.as_ref().unwrap().contains("gates"));
    b.state["steps"][0]["status"] = json!("succeeded");
    press(&mut b, Key::Char('g'));
    assert_eq!(b.page, Page::Attach);
    assert!(b.warning.is_none());
}

#[test]
fn workflow_review_requires_full_size_last_page_and_successful_save() {
    let mut b = board();
    b.draft.as_mut().unwrap().tasks[0]
        .prompt
        .set_text(&"abc ".repeat(500));
    press(&mut b, Key::Char('g'));
    assert!(press(&mut b, Key::Char('y')).is_empty());
    for _ in 0..5 {
        press(&mut b, Key::PageDown);
    }
    b.key(KeyInput::char('y'), (72, 16), &mut vec![]);
    assert!(b.pending.is_none());
    press(&mut b, Key::Char('y'));
    let stale = b.pending.clone().unwrap().0;
    assert!(reply(&mut b, Err("exists".into())).is_empty());
    assert_eq!(b.page, Page::Setup);
    let mut fx = vec![];
    b.done(stale, Ok(Value::Null), &mut fx);
    assert!(b.draft.is_some() && b.drive.is_none() && fx.is_empty());
}
