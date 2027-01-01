use super::*;
use crate::state::{Boot, Owed, Phase, Shape};

const ATTEMPT: &str = "m-1";

/// A machine on `on`, as the cluster's record has it.
fn machine(on: &str, moving: Option<&str>, owed: Option<(&str, &str)>) -> Machine {
    Machine {
        interrupt_controller: crate::state::InterruptController::GicV3,
        most: None,
        shape: Shape {
            cpus: 1,
            memory: 1 << 20,
            boot: "root".into(),
            nets: Vec::new(),
        },
        boot: Boot::Kernel {
            kernel: "/kernel".into(),
            command_line: String::new(),
            assets: None,
        },
        disks: Vec::new(),
        on: Some(on.into()),
        phase: Phase::Running,
        wanted: Phase::Running,
        from: None,
        begin: None,
        regions: Vec::new(),
        moving: moving.map(NodeName::from),
        gently: None,
        held_still_at_most: None,
        ended: None,
        arriving: None,
        owed: owed.map(|(from, attempt)| Owed {
            from: from.into(),
            attempt: attempt.into(),
        }),
    }
}

#[test]
fn only_the_cluster_says_what_became_of_a_prepared_switch() {
    let here = NodeName::from("one");
    for (found, expected) in [
        (None, Became::Nothing),
        // Not agreed as far as this worker knows: it may still be.
        (Some(machine("one", Some("two"), None)), Became::Unknown),
        // Called off.
        (Some(machine("one", None, None)), Became::Nothing),
        // Agreed, also when the machine came back in another move since.
        (
            Some(machine("two", None, Some(("one", ATTEMPT)))),
            Became::Owed,
        ),
        // Agreed, and every page came.
        (Some(machine("two", None, None)), Became::Nothing),
        // What another attempt or another worker owes is not this.
        (
            Some(machine("two", None, Some(("one", "m-2")))),
            Became::Nothing,
        ),
        (
            Some(machine("two", None, Some(("three", ATTEMPT)))),
            Became::Nothing,
        ),
    ] {
        assert_eq!(
            became(found.as_ref(), &here, ATTEMPT),
            expected,
            "{found:?}"
        );
    }
}

#[test]
fn a_release_is_said_again_for_as_long_as_the_cluster_may_still_need_it() {
    let here = NodeName::from("two");
    for (found, expected) in [
        (None, false),
        // The pages came before the switch was agreed.
        (Some(machine("one", Some("two"), None)), true),
        (Some(machine("one", None, None)), false),
        (Some(machine("two", None, Some(("one", ATTEMPT)))), true),
        (Some(machine("two", None, Some(("one", "m-2")))), false),
        (Some(machine("two", None, None)), false),
        (Some(machine("three", None, Some(("one", ATTEMPT)))), false),
    ] {
        assert_eq!(
            still_to_say(found.as_ref(), &here, ATTEMPT),
            expected,
            "{found:?}"
        );
    }
}
