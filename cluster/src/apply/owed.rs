//! Memory that a machine still needs of the worker it moved from.
//!
//! A machine moved before all of its memory came runs on one worker and needs
//! another. The change that agrees its switch says so, in the same step that
//! places it, so that no state has the one without the other. The worker it
//! needs is not drained until the worker it runs on says that every page came.

use super::{Answer, Applied, MachineOn, Machines, Phase, State, given, machine_at, proto};
use crate::state::MachineOwed;

/// Whether `worker` has no machine, and no memory that one elsewhere needs.
pub fn nothing_held(state: &State, worker: &str) -> bool {
    let machines = state.table::<Machines>();
    let worker = String::from(worker);
    machines.count::<MachineOn>(&worker) == 0 && machines.count::<MachineOwed>(&worker) == 0
}

/// The machines elsewhere that still need memory of `worker`, by id.
pub fn owed_by(state: &State, worker: &str) -> Vec<String> {
    let mut machines: Vec<String> = state
        .table::<Machines>()
        .on::<MachineOwed>(&String::from(worker))
        .map(|machine| machine.id.clone())
        .collect();
    machines.sort();
    machines
}

/// Forgets what is owed to a run of `machine` that is over: it stopped, or is
/// not on the worker that run was on. Nobody needs those pages any more. That
/// its old worker does not answer, or is found dead, ends nothing here: the
/// pages may still come.
pub fn settle(machine: &mut proto::Placed) {
    let Some(owed) = &machine.owed else { return };
    let runs_on = machine.on.as_ref() == Some(&owed.to)
        && matches!(machine.phase(), Phase::Running | Phase::Paused);
    if !runs_on {
        machine.owed = None;
    }
}

fn refused(release: &proto::Released, why: &str) -> super::Refusal {
    proto::NotOwed {
        machine: release.machine.clone(),
        why: String::from(why),
    }
    .into()
}

/// Every page of the machine came to the worker it runs on. That worker may
/// say so before its own switch is agreed: it is refused then and said again,
/// since the switch would otherwise owe what nobody releases any more.
pub fn released(state: &mut State, release: &proto::Released) -> Applied {
    given(&release.machine, "the machine whose memory came")?;
    given(&release.by, "the worker that has it")?;
    given(&release.attempt, "the attempt of the move")?;
    if !crate::rules::thirteenth(state) {
        return Err(refused(
            release,
            "the cluster's rules keep no memory that is owed",
        ));
    }
    let machine = machine_at(state, &release.machine)?;
    if machine.on.as_deref() != Some(release.by.as_str()) {
        return Err(refused(
            release,
            "the machine is not on the worker that says so",
        ));
    }
    match &machine.owed {
        None => return Ok(Answer::of(machine)),
        Some(owed) if owed.attempt != release.attempt => {
            return Err(refused(release, "its memory is owed under another attempt"));
        }
        Some(_) => {}
    }
    let answer = super::change_machine(state, &release.machine, |machine| {
        machine.owed = None;
        Answer::of(&*machine)
    })?;
    super::settle_drains(state);
    Ok(answer)
}
