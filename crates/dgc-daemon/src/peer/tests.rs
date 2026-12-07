use std::cell::Cell;
use std::collections::HashMap;

use super::*;

const DAEMON: Pid = 10;

fn process(parent: Pid, started: u64) -> ProcessInfo {
    ProcessInfo {
        parent,
        started,
        exited: false,
    }
}

#[test]
fn socket_auth_classifies_lineage() {
    let agent = AgentId::generate();
    let table = HashMap::from([
        (20, process(1, 3)), // user and their shell
        (21, process(20, 4)),
        (30, process(DAEMON, 5)), // provider and MCP
        (31, process(30, 6)),
        (40, process(DAEMON, 7)), // script and its child
        (41, process(40, 8)),
        (50, process(DAEMON, 9)), // reparented child
        (60, process(61, 10)),    // missing ancestor
        (70, process(0, 10)),     // namespace root
        (80, process(81, 10)),    // impossible parent start time
        (81, process(1, 11)),
    ]);
    let read = |pid| {
        table
            .get(&pid)
            .copied()
            .ok_or(io::ErrorKind::NotFound.into())
    };
    let provider = |pid, _| (pid == 30).then(|| agent.clone());
    for (pid, expected) in [
        (None, ConnectionContext::Restricted),
        (Some(-1), ConnectionContext::Restricted),
        (Some(0), ConnectionContext::Restricted),
        (Some(21), ConnectionContext::User),
        (Some(DAEMON), ConnectionContext::User),
        (Some(31), ConnectionContext::Agent(agent.clone())),
        (Some(30), ConnectionContext::Agent(agent.clone())),
        (Some(41), ConnectionContext::Restricted),
        (Some(50), ConnectionContext::Restricted),
        (Some(60), ConnectionContext::Restricted),
        (Some(70), ConnectionContext::User),
        (Some(80), ConnectionContext::Restricted),
    ] {
        assert_eq!(
            classify(pid, DAEMON, None, read, provider, || true),
            expected
        );
    }
}

#[test]
fn socket_auth_retries_changed_ancestry_and_rejects_unstable_or_deep_walks() {
    let reads = Cell::new(0);
    let read = |pid| {
        Ok(match pid {
            21 => process(20, 100),
            20 => {
                let n = reads.get();
                reads.set(n + 1);
                process(if n == 0 { 1 } else { DAEMON }, 20)
            }
            _ => panic!("unexpected pid"),
        })
    };
    assert_eq!(
        classify(Some(21), DAEMON, None, read, |_, _| None, || true),
        ConnectionContext::Restricted
    );
    assert!(reads.get() > 2, "ancestor change must cause a retry");

    let read = |pid: Pid| Ok(process(pid - 1, pid.cast_unsigned().into()));
    assert_eq!(
        classify(Some(200), DAEMON, None, read, |_, _| None, || true),
        ConnectionContext::Restricted
    );

    let read = |pid| {
        if pid != 21 {
            return Ok(process(1, 1));
        }
        let n = reads.get();
        reads.set(n + 1);
        Ok(process(20 + n % 2, 100))
    };
    assert_eq!(
        classify(Some(21), DAEMON, None, read, |_, _| None, || true),
        ConnectionContext::Restricted
    );
}

#[test]
fn socket_auth_fallback_requires_a_live_peer_started_by_accept() {
    let accepted = 123;
    for (started, expected) in [
        (122, ConnectionContext::User),
        (123, ConnectionContext::User),
        (124, ConnectionContext::Restricted),
    ] {
        assert_eq!(
            classify(
                Some(21),
                DAEMON,
                Some(accepted),
                |_| Ok(process(1, started)),
                |_, _| None,
                || true,
            ),
            expected,
            "peer start {started}, accept {accepted}",
        );
    }

    let reads = Cell::new(0);
    let disappears = |_| {
        let n = reads.get();
        reads.set(n + 1);
        if n == 0 {
            Ok(process(1, 122))
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    };
    for read in [
        &disappears as &dyn Fn(Pid) -> io::Result<ProcessInfo>,
        &|_| {
            Ok(ProcessInfo {
                exited: true,
                ..process(1, 122)
            })
        },
    ] {
        assert_eq!(
            classify(Some(21), DAEMON, Some(accepted), read, |_, _| None, || true),
            ConnectionContext::Restricted,
        );
    }
}

#[test]
fn socket_auth_rejects_a_reused_pid() {
    let read = |_| Ok(process(1, 123));
    assert_eq!(
        classify(Some(21), DAEMON, None, read, |_, _| None, || false),
        ConnectionContext::Restricted,
        "the original connector exited even though its numeric pid is readable"
    );
    let calls = Cell::new(100);
    let read = |_| {
        calls.set(calls.get() + 1);
        Ok(process(1, calls.get()))
    };
    assert_eq!(
        classify(Some(21), DAEMON, None, read, |_, _| None, || true),
        ConnectionContext::Restricted,
        "a different start time changes the identity even when PPid is unchanged"
    );
}
