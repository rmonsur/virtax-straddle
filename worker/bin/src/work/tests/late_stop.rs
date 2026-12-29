//! Machines whose last pages never come, since the host that had them was
//! switched off. KVM ends no machine while something in the kernel waits for
//! one of its pages, so a stop gives the pages up first.

use super::*;
use crate::memory::late::{Awaited, LatePages, NotLaid};
use crate::proto::LateRequest;
use crate::work::late::{Coming, Unfinished};

const GRACE: Duration = Duration::from_secs(1);

/// The late pages of a machine: notes how many orders to stop its vmm had had
/// as they were given up.
struct NeverCome {
    power_buttons: PowerButtons,
    given_up_after: Arc<Mutex<Option<usize>>>,
}

impl LatePages for NeverCome {
    fn late(&self, _: &RegionName, _: &[(u64, u64)]) -> anyhow::Result<()> {
        Ok(())
    }

    fn lost(&self, _: &RegionName) -> anyhow::Result<()> {
        let orders = self.power_buttons.lock().unwrap().len();
        self.given_up_after.lock().unwrap().get_or_insert(orders);
        Ok(())
    }

    fn tell_again(&self, _: &RegionName) -> anyhow::Result<()> {
        Ok(())
    }

    fn arrive(&self, _: &RegionName, _: u64, _: &[u8]) -> Result<(), NotLaid> {
        Ok(())
    }

    fn arrive_zeros(&self, _: &RegionName, _: u64, _: u64) -> Result<(), NotLaid> {
        Ok(())
    }

    fn awaited(&self, _: &RegionName, _: Duration) -> anyhow::Result<Option<Awaited>> {
        Ok(Some(Awaited::default()))
    }
}

/// A bench whose machine "m" runs with pages still to come, and after how
/// many orders to its vmm they were given up.
async fn with_pages_to_come() -> (Bench, Arc<Mutex<Option<usize>>>) {
    let bench = Bench::new().await;
    bench.create("m", "10.64.0.3").await;
    want(&bench.local, phase_of("m", Phase::Running)).await;
    let given_up_after: Arc<Mutex<Option<usize>>> = Arc::default();
    let pages = NeverCome {
        power_buttons: Arc::clone(&bench.processes.power_buttons),
        given_up_after: Arc::clone(&given_up_after),
    };
    lock(&bench.shared.coming_late).insert(
        MachineId::from("m"),
        Coming::of("worker-1".into(), Arc::new(pages)),
    );
    (bench, given_up_after)
}

fn stop(bench: &Bench, grace: Option<Duration>) {
    bench
        .local
        .change(|state| {
            if let Some(found) = state.machines.get_mut(&MachineId::from("m")) {
                found.wanted = Phase::Stopped;
                found.gently = grace;
            }
        })
        .unwrap();
}

#[tokio::test]
async fn a_machine_ended_at_once_waits_for_no_page_that_is_still_to_come() {
    let (bench, given_up_after) = with_pages_to_come().await;
    stop(&bench, None);
    want(&bench.local, phase_of("m", Phase::Stopped)).await;
    assert_eq!(
        *given_up_after.lock().unwrap(),
        Some(0),
        "its pages are given up before its vmm is told to end it"
    );
    bench.end().await;
}

#[tokio::test]
async fn a_machine_that_did_not_shut_down_within_its_grace_waits_for_no_page_either() {
    let (bench, given_up_after) = with_pages_to_come().await;
    *bench.processes.stop_takes.lock().unwrap() = 2 * GRACE;
    stop(&bench, Some(GRACE));
    tokio::time::sleep(GRACE / 2).await;
    assert_eq!(
        *given_up_after.lock().unwrap(),
        None,
        "within its grace it still gets its pages, to shut down with"
    );
    tokio::time::sleep(GRACE).await;
    assert!(
        given_up_after.lock().unwrap().is_some(),
        "its vmm, which is still ending it, is not left to wait for them"
    );
    want(&bench.local, phase_of("m", Phase::Stopped)).await;
    bench.end().await;
}

/// What a worker started again answers for the pages it still owed of "m".
async fn answers_after_a_start(gone: bool) -> (tonic::Code, Option<Unfinished>) {
    let bench = Bench::new().await;
    let (id, attempt) = (MachineId::from("m"), String::from("an attempt"));
    let owed = Unfinished::Owed {
        attempt: attempt.clone(),
    };
    lock(&bench.shared.held).0.insert(
        id.clone(),
        HeldMachine {
            unfinished: Some(owed),
            ..HeldMachine::default()
        },
    );
    bench.memory.0.lock().unwrap().gone = gone;
    bench.shared.go_on_unfinished();
    let asked = LateRequest {
        machine: id.0.clone(),
        attempt,
        runs: Vec::new(),
        all_came: false,
    };
    let code = match bench.shared.owing.answer(asked) {
        Ok(_) => tonic::Code::Ok,
        Err(status) => status.code(),
    };
    let noted = lock(&bench.shared.held)
        .0
        .get(&id)
        .and_then(|held| held.unfinished.clone());
    bench.end().await;
    (code, noted)
}

#[tokio::test]
async fn a_worker_whose_host_started_again_says_that_the_pages_it_owed_are_lost() {
    assert_eq!(
        answers_after_a_start(true).await,
        (tonic::Code::NotFound, None),
        "the machine is told, and nothing waits for this worker any more"
    );
    let (code, noted) = answers_after_a_start(false).await;
    assert_eq!(
        code,
        tonic::Code::Ok,
        "a memory that is still there is read"
    );
    assert!(noted.is_some());
}

#[tokio::test]
async fn the_end_of_one_move_leaves_the_note_of_the_next_alone() {
    let bench = Bench::new().await;
    let id = MachineId::from("m");
    let notes = |unfinished: Option<Unfinished>| {
        lock(&bench.shared.held).0.insert(
            id.clone(),
            HeldMachine {
                unfinished,
                ..HeldMachine::default()
            },
        );
        bench.shared.finished_coming(&id, "the first");
        lock(&bench.shared.held)
            .0
            .get(&id)
            .and_then(|held| held.unfinished.clone())
    };
    let first = Unfinished::Comes {
        from: "worker-1".into(),
        attempt: "the first".into(),
    };
    let next = Unfinished::Owed {
        attempt: "the next".into(),
    };
    assert_eq!(notes(Some(first)), None);
    assert_eq!(notes(Some(next.clone())), Some(next));
    bench.end().await;
}
