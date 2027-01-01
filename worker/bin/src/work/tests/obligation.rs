//! A worker that stopped just as a switch was agreed, or just before: what it
//! prepared is settled by the cluster's record once it starts again.

use super::*;
use crate::proto::LateRequest;
use crate::state::Owed;
use crate::work::late::Unfinished;

const ATTEMPT: &str = "an attempt";

fn prepared() -> Unfinished {
    Unfinished::Prepared {
        attempt: ATTEMPT.into(),
    }
}

/// A bench that started again after it had prepared the switch of machine "m",
/// which runs on another worker now and needs pages of this one's if `owed`.
/// No vmm of it is here any more: what is left is its memory.
async fn moved_away(owed: bool) -> Bench {
    let bench = Bench::new().await;
    bench.local.at_the_thirteenth_rules();
    bench.create("m", "10.64.0.3").await;
    want(&bench.local, phase_of("m", Phase::Running)).await;
    stop(&bench).await;
    // What its stop still clears away would take what is put here next: a
    // worker that starts again has no such work under way.
    within_patience(|| !is_held(&bench)).await;
    let here = bench.shared.node();
    bench
        .local
        .change(|state| {
            let machine = state.machines.get_mut(&MachineId::from("m")).unwrap();
            machine.on = Some("worker-9".into());
            machine.phase = Phase::Running;
            machine.wanted = Phase::Running;
            machine.owed = owed.then(|| Owed {
                from: here,
                attempt: ATTEMPT.into(),
            });
            lock(&bench.shared.held).0.insert(
                MachineId::from("m"),
                HeldMachine {
                    unfinished: Some(prepared()),
                    ..HeldMachine::default()
                },
            );
            bench.shared.go_on_unfinished();
        })
        .unwrap();
    bench
}

async fn stop(bench: &Bench) {
    let stopped = Want::Want {
        machine: "m".into(),
        phase: Phase::Stopped,
    };
    want(&bench.local, stopped).await;
    want(&bench.local, phase_of("m", Phase::Stopped)).await;
}

fn is_held(bench: &Bench) -> bool {
    lock(&bench.shared.held)
        .0
        .contains_key(&MachineId::from("m"))
}

fn noted(bench: &Bench) -> Option<Unfinished> {
    let held = lock(&bench.shared.held);
    held.0.get(&MachineId::from("m"))?.unfinished.clone()
}

fn asks(bench: &Bench, all_came: bool) -> tonic::Code {
    let asked = LateRequest {
        machine: "m".into(),
        attempt: ATTEMPT.into(),
        runs: Vec::new(),
        all_came,
    };
    match bench.shared.owing.answer(asked) {
        Ok(_) => tonic::Code::Ok,
        Err(status) => status.code(),
    }
}

#[track_caller]
fn within_patience(until: impl Fn() -> bool) -> impl Future<Output = ()> {
    let waits = async move {
        while !until() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    async {
        tokio::time::timeout(Duration::from_secs(10), waits)
            .await
            .expect("in time")
    }
}

#[tokio::test]
async fn a_prepared_switch_that_was_agreed_is_owed_until_the_cluster_has_it_released() {
    let bench = moved_away(true).await;
    let owed = Some(Unfinished::Owed {
        attempt: ATTEMPT.into(),
    });
    within_patience(|| noted(&bench) == owed).await;
    within_patience(|| asks(&bench, false) == tonic::Code::Ok).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(noted(&bench), owed, "its memory is kept while it is owed");
    // The other worker told the cluster, and could not reach this one.
    bench
        .local
        .change(|state| {
            state.machines.get_mut(&MachineId::from("m")).unwrap().owed = None;
        })
        .unwrap();
    within_patience(|| noted(&bench).is_none()).await;
    bench.end().await;
}

#[tokio::test]
async fn a_prepared_switch_that_owes_nothing_is_forgotten() {
    let bench = moved_away(false).await;
    within_patience(|| noted(&bench).is_none()).await;
    within_patience(|| asks(&bench, false) == tonic::Code::NotFound).await;
    bench.end().await;
}

#[tokio::test]
async fn that_every_page_came_is_heard_while_the_cluster_was_not_asked_yet() {
    let bench = Bench::new().await;
    bench.shared.owing.owe_unread("m", ATTEMPT);
    assert_eq!(asks(&bench, true), tonic::Code::Ok);
    bench.shared.owing.owe_unread("m", ATTEMPT);
    let all_came = bench.shared.owing.all_came("m").expect("still owed");
    assert!(*all_came.borrow(), "not forgotten as it is owed again");
    bench.end().await;
}
