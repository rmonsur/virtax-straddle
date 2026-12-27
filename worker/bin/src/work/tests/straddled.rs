//! A machine started on two workers (Straddle): what each worker asks of its
//! vmm, and what the first asks of the second.

use vmm::share_request::Side;

use super::*;

mod bench;

use bench::{asked, lends, machine, sides, vmm_of, worker};

#[tokio::test]
async fn both_workers_make_one_side_each_of_the_same_machine() {
    let directory = tempfile::tempdir().unwrap();
    let at = directory.path().join("workers.sock");
    let (second, seconds, _) = worker(directory.path(), "worker-1", None, true);
    lends(second.shared.clone(), at.clone());
    let (first, firsts, _) = worker(directory.path(), "worker-0", Some(at), true);
    let mut orders = vmm_of(&firsts, directory.path()).await;

    let request = first
        .shared
        .on_two_servers(
            &"m".into(),
            &machine(2),
            &mut orders,
            vmm::TakeRequest::default(),
        )
        .await
        .expect("both sides");

    let (firsts, seconds) = (sides(&firsts), sides(&seconds));
    let ([(first, _)], [(second, held)]) = (firsts.as_slice(), seconds.as_slice()) else {
        panic!("one side each, not {firsts:?} and {seconds:?}");
    };
    assert_eq!((first.side(), second.side()), (Side::First, Side::Second));
    assert_eq!((first.lent_mib, first.borrow_mib), (512, 256));
    let same = |side: &vmm::ShareRequest| vmm::ShareRequest {
        side: Side::First.into(),
        ..side.clone()
    };
    assert_eq!(same(first), same(second), "they share all but their side");
    assert!(first.key.iter().any(|byte| *byte != 0), "a key");
    assert_eq!(request.machine.as_ref(), held.as_ref(), "the same machine");
}

#[tokio::test]
async fn a_machine_on_one_worker_is_taken_as_it_was_asked() {
    let directory = tempfile::tempdir().unwrap();
    let (alone, processes, _) = worker(directory.path(), "worker-0", None, true);
    let mut orders = vmm_of(&processes, directory.path()).await;
    let given = vmm::TakeRequest {
        fittings: Some(vmm::Fittings::default()),
        ..vmm::TakeRequest::default()
    };
    let taken = alone
        .shared
        .on_two_servers(&"m".into(), &machine(1), &mut orders, given.clone())
        .await
        .unwrap();
    assert_eq!(taken, given);
    assert!(sides(&processes).is_empty());
}

#[tokio::test]
async fn a_refusal_of_the_second_worker_is_told_and_leaves_no_side() {
    let directory = tempfile::tempdir().unwrap();
    let at = directory.path().join("workers.sock");
    let (second, seconds, _) = worker(directory.path(), "worker-1", None, false);
    lends(second.shared.clone(), at.clone());
    let (first, firsts, _) = worker(directory.path(), "worker-0", Some(at), true);
    let mut orders = vmm_of(&firsts, directory.path()).await;
    for (cpus, why) in [
        (1, "2 processors"),
        (2, "worker-1 does not run the machine's second side"),
    ] {
        let refused = first
            .shared
            .on_two_servers(
                &"m".into(),
                &machine(cpus),
                &mut orders,
                vmm::TakeRequest::default(),
            )
            .await
            .expect_err("no machine");
        assert!(format!("{refused:#}").contains(why), "{refused:#}");
    }
    assert!(sides(&firsts).is_empty() && sides(&seconds).is_empty());
}

#[tokio::test]
async fn a_worker_lends_nothing_to_what_makes_no_sense() {
    let directory = tempfile::tempdir().unwrap();
    let (second, processes, _) = worker(directory.path(), "worker-1", None, true);
    let wrong: [fn(&mut crate::proto::LendRequest); 4] = [
        |asked| asked.machine = "../m".into(),
        |asked| asked.nonce.truncate(3),
        |asked| asked.at = "somewhere".into(),
        |asked| asked.cpus = 3,
    ];
    for change in wrong {
        let mut asked = asked();
        change(&mut asked);
        assert!(second.shared.lend(asked).await.is_err());
    }
    assert_eq!(processes.count(), 0, "no vmm was started for them");
}

#[tokio::test]
async fn a_start_again_ends_the_vmm_of_the_last_one() {
    let directory = tempfile::tempdir().unwrap();
    let (second, processes, _) = worker(directory.path(), "worker-1", None, true);
    second.shared.lend(asked()).await.expect("a side");
    let socket = directory.path().join("worker-1/vmm/straddle/m.sock");
    assert!(socket.exists());
    second.shared.lend(asked()).await.expect("a side again");
    assert_eq!(processes.count(), 1);
    assert_eq!(processes.ended_within.lock().unwrap().len(), 1);
}
