//! A drain waits for memory that a moved machine still needs of the worker.

use super::*;
use crate::apply::owed;

const ATTEMPT: &str = "m1-attempt-1";

fn late_switch() -> proto::Switch {
    proto::Switch {
        owes: String::from(ATTEMPT),
        ..switch(&[7, 9])
    }
}

/// m1 switched to w2 before all of its memory came, with w1 draining.
fn owing(rules: u32) -> State {
    let mut state = moving();
    state.set_rules(rules);
    drain(&mut state, "w1");
    done(apply(&mut state, change(Change::Switch(late_switch()))));
    state
}

fn drain(state: &mut State, node: &str) {
    let node = String::from(node);
    done(apply(
        state,
        change(Change::Drain(proto::DrainNode { node })),
    ));
}

fn is(state: &State, node: &str) -> proto::Membership {
    let members = state.table::<Members>();
    members
        .get(&String::from(node))
        .expect("a member")
        .membership()
}

fn release(by: &str, attempt: &str) -> proto::Change {
    change(Change::Released(proto::Released {
        machine: String::from("m1"),
        by: String::from(by),
        attempt: String::from(attempt),
    }))
}

fn phase_said(to: Phase) -> proto::Change {
    change(Change::Reported(proto::Reported {
        reported: Some(Reported::Transition(proto::Transition {
            machine: String::from("m1"),
            to: to as i32,
            on: String::from("w2"),
        })),
        ..Default::default()
    }))
}

fn found(state: &mut State, node: &str, found: proto::Found) {
    let health = proto::FoundHealth {
        node: String::from(node),
        found: found as i32,
    };
    done(apply(state, change(Change::Health(health))));
}

fn leaves(node: &str) -> proto::Change {
    let node = String::from(node);
    change(Change::Leave(proto::LeaveNode { node }))
}

#[track_caller]
fn refused_as_not_owed(state: &mut State, release: proto::Change) {
    let before = state.clone();
    match apply(state, release) {
        Outcome::Refused(refusal) => assert_eq!(refusal.detail_type, "virtax.cluster.NotOwed"),
        Outcome::Done(_) => panic!("it is taken"),
    }
    assert!(*state == before, "and changes nothing");
}

#[test]
fn a_drain_waits_for_the_memory_and_names_the_machine() {
    let mut state = owing(13);
    assert_eq!(held::machine(&state, 0).on.as_deref(), Some("w2"));
    done(apply(&mut state, phase_said(Phase::Running)));
    assert_eq!(held::machine(&state, 0).arriving, None, "it runs there");
    assert_eq!(is(&state, "w1"), proto::Membership::Draining);
    assert_eq!(owed::owed_by(&state, "w1"), ["m1"]);
    assert!(
        matches!(apply(&mut state, leaves("w1")), Outcome::Refused(_)),
        "nor may the worker leave the cluster"
    );
}

#[test]
fn the_release_ends_it_and_one_said_again_changes_nothing() {
    let mut state = owing(13);
    done(apply(&mut state, phase_said(Phase::Running)));
    done(apply(&mut state, release("w2", ATTEMPT)));
    assert_eq!(is(&state, "w1"), proto::Membership::Drained);
    assert!(owed::owed_by(&state, "w1").is_empty());
    let after = state.clone();
    done(apply(&mut state, release("w2", ATTEMPT)));
    assert!(state == after);
}

#[test]
fn only_the_worker_it_runs_on_releases_it_and_only_that_attempt() {
    let mut state = owing(13);
    for wrong in [
        release("w1", ATTEMPT),
        release("w3", ATTEMPT),
        release("w2", "m1-attempt-0"),
    ] {
        refused_as_not_owed(&mut state, wrong);
    }
    assert_eq!(is(&state, "w1"), proto::Membership::Draining);
}

#[test]
fn a_release_said_before_the_switch_is_agreed_is_refused_to_be_said_again() {
    let mut state = moving();
    state.set_rules(13);
    refused_as_not_owed(&mut state, release("w2", ATTEMPT));
    done(apply(&mut state, change(Change::Switch(late_switch()))));
    done(apply(&mut state, release("w2", ATTEMPT)));
    assert_eq!(held::machine(&state, 0).owed, None);
}

#[test]
fn a_drain_asked_for_after_the_switch_waits_too() {
    let mut state = moving();
    state.set_rules(13);
    done(apply(&mut state, change(Change::Switch(late_switch()))));
    drain(&mut state, "w1");
    assert_eq!(is(&state, "w1"), proto::Membership::Draining);
}

#[test]
fn a_worker_that_is_found_dead_or_silent_releases_nothing() {
    for silent in ["w1", "w2"] {
        let mut state = owing(13);
        found(&mut state, silent, proto::Found::Dead);
        assert_eq!(
            is(&state, "w1"),
            proto::Membership::Draining,
            "{silent} dead"
        );
        found(&mut state, silent, proto::Found::Alive);
        assert_eq!(owed::owed_by(&state, "w1"), ["m1"], "{silent} back");
        done(apply(&mut state, release("w2", ATTEMPT)));
        assert_eq!(is(&state, "w1"), proto::Membership::Drained);
    }
}

#[test]
fn a_control_node_that_reads_the_state_again_still_has_it() {
    let mut state = State::decode(&owing(13).encode()).expect("read");
    assert_eq!(owed::owed_by(&state, "w1"), ["m1"]);
    assert_eq!(is(&state, "w1"), proto::Membership::Draining);
    done(apply(&mut state, release("w2", ATTEMPT)));
    assert_eq!(is(&state, "w1"), proto::Membership::Drained);
}

#[test]
fn of_two_machines_each_holds_the_drain_until_its_own_release() {
    let mut state = owing(13);
    let second = proto::Placed {
        id: String::from("m2"),
        ..held::machine(&state, 0).clone()
    };
    let Ok(_) = state.put::<Machines>(second);
    done(apply(&mut state, release("w2", ATTEMPT)));
    assert_eq!(owed::owed_by(&state, "w1"), ["m2"]);
    assert_eq!(is(&state, "w1"), proto::Membership::Draining);
}

#[test]
fn nobody_needs_the_memory_of_a_machine_that_stopped_or_was_brought_back() {
    let mut stopped = owing(13);
    done(apply(&mut stopped, phase_said(Phase::Running)));
    done(apply(
        &mut stopped,
        change(Change::StopMachine(proto::StopMachine {
            machine: String::from("m1"),
            ..Default::default()
        })),
    ));
    assert_eq!(
        is(&stopped, "w1"),
        proto::Membership::Draining,
        "it still runs"
    );
    done(apply(&mut stopped, phase_said(Phase::Stopped)));
    assert_eq!(is(&stopped, "w1"), proto::Membership::Drained);

    let mut back = owing(13);
    done(apply(&mut back, back_naming("w1", "w2")));
    assert_eq!(held::machine(&back, 0).owed, None);
    assert_eq!(
        is(&back, "w1"),
        proto::Membership::Draining,
        "it is on w1 again"
    );
}

#[test]
fn a_machine_does_not_move_on_before_its_memory_came() {
    let mut state = owing(13);
    done(apply(&mut state, phase_said(Phase::Running)));
    let on = |to: &str| {
        change(Change::MoveMachine(proto::MoveMachine {
            machine: String::from("m1"),
            to: String::from(to),
            held_still_at_most: None,
            draining: String::new(),
        }))
    };
    assert!(matches!(apply(&mut state, on("w1")), Outcome::Refused(_)));
}

#[test]
fn a_switch_that_owes_nothing_drains_at_once_as_before() {
    let mut state = moving();
    state.set_rules(13);
    drain(&mut state, "w1");
    done(apply(&mut state, change(Change::Switch(switch(&[7, 9])))));
    assert_eq!(is(&state, "w1"), proto::Membership::Drained);
}

/// The gap these rules close: under those of virtax 0.1.23 the worker is
/// drained while the machine still needs it.
#[test]
fn below_the_thirteenth_rules_the_drain_ends_too_early_and_nothing_is_kept() {
    let mut state = owing(12);
    assert_eq!(is(&state, "w1"), proto::Membership::Drained);
    assert_eq!(held::machine(&state, 0).owed, None);
    refused_as_not_owed(&mut state, release("w2", ATTEMPT));
}
