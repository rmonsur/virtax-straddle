//! What the cluster is told of memory that is still to come, and what this
//! worker notes before the cluster knows of it. The cluster's word decides:
//! a worker is not drained while a machine elsewhere needs memory of it.

use std::sync::Arc;
use std::time::Duration;

use super::super::module_calls::Placed;
use super::super::{Cluster, Hand, Processes, Shared, durable, lock};
use super::pulling::{End, Puller};
use super::restarted::Unfinished;
use crate::names::{MachineId, NodeName};
use crate::state::Machine;

const FIRST_GAP: Duration = Duration::from_millis(50);
const LONGEST_GAP: Duration = Duration::from_secs(5);
/// How often the cluster is looked at for whether a switch was agreed.
const LOOKS: Duration = Duration::from_millis(200);

/// What became of a switch that this worker had prepared as it stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Became {
    /// Agreed: the machine runs elsewhere and needs pages of this worker.
    Owed,
    /// Nothing is owed: it was called off, or the machine needs none now.
    Nothing,
    /// The cluster has not said yet: the switch may still be agreed.
    Unknown,
}

fn became(machine: Option<&Machine>, here: &NodeName, attempt: &str) -> Became {
    let Some(machine) = machine else {
        return Became::Nothing;
    };
    let is_it = |owed: &crate::state::Owed| owed.from == *here && owed.attempt == attempt;
    if machine.owed.as_ref().is_some_and(is_it) {
        return Became::Owed;
    }
    match machine.on.as_ref() == Some(here) && machine.moving.is_some() {
        true => Became::Unknown,
        false => Became::Nothing,
    }
}

/// Whether the cluster may still have to hear that the pages of `attempt`
/// came `here`: also before its switch is agreed, as they may come first.
fn still_to_say(machine: Option<&Machine>, here: &NodeName, attempt: &str) -> bool {
    machine.is_some_and(|machine| match machine.on.as_ref() == Some(here) {
        true => machine
            .owed
            .as_ref()
            .is_some_and(|owed| owed.attempt == attempt),
        false => machine.moving.as_ref() == Some(here),
    })
}

impl<C: Cluster, P: Processes> Hand<C, P> {
    /// Whether the cluster's rules keep who still has memory of a machine. A
    /// move does not end before its memory came where they do not.
    pub(in super::super) fn keeps_what_is_owed(&self) -> bool {
        virtax_cluster::rules::thirteenth_number(self.parts.cluster.rules())
    }

    /// Before machine `id` is held still: notes on disk that pages of it may
    /// be owed once the switch is agreed. So a worker that ends just as it is
    /// agreed still has what it owes when it starts again.
    pub(in super::super) fn prepare_to_owe(&self, id: &MachineId, late: bool) {
        self.shared.owing.forgive(&id.0);
        if late {
            let attempt = self.attempt.clone();
            self.shared
                .note_unfinished(id, Some(Unfinished::Prepared { attempt }));
            self.keep_held(durable::Keeping::Synced);
        }
    }

    /// The switch of `id` was called off: nothing of it is owed.
    pub(in super::super) fn owe_nothing(&self, id: &MachineId) {
        self.shared.owing.forgive(&id.0);
        self.shared.note_unfinished(id, None);
        self.keep_held(durable::Keeping::InHeldStill);
    }
}

impl<C: Cluster, P: Processes> Shared<C, P> {
    /// As this worker starts again after it had prepared a switch: holds what
    /// it may owe, and tells whoever asks to ask again, until the cluster
    /// says whether the switch was agreed.
    pub(super) fn owes_perhaps(
        self: &Arc<Self>,
        id: &MachineId,
        regions: Vec<Placed>,
        attempt: String,
    ) {
        self.owing.owe_unread(&id.0, &attempt);
        let (shared, id) = (Arc::clone(self), id.clone());
        tokio::spawn(async move {
            while shared.is_prepared(&id, &attempt) {
                match shared.became(&id, &attempt) {
                    Became::Unknown => tokio::time::sleep(LOOKS).await,
                    Became::Owed => {
                        tracing::info!(%id, %attempt, "the switch this worker had prepared was agreed: it owes pages of the machine");
                        let owed = Unfinished::Owed {
                            attempt: attempt.clone(),
                        };
                        shared.note_unfinished(&id, Some(owed));
                        shared.keep_held(durable::Keeping::Synced);
                        shared.owes_on(&id, regions, attempt);
                        return;
                    }
                    Became::Nothing => {
                        tracing::info!(%id, %attempt, "the switch this worker had prepared owes nothing");
                        shared.owing.forgive(&id.0);
                        shared.finished(&id);
                        return;
                    }
                }
            }
        });
    }

    fn is_prepared(&self, id: &MachineId, attempt: &str) -> bool {
        lock(&self.held).0.get(id).is_some_and(|held| {
            matches!(&held.unfinished, Some(Unfinished::Prepared { attempt: of }) if of == attempt)
        })
    }

    fn became(&self, id: &MachineId, attempt: &str) -> Became {
        if self.parts.cluster.held().is_some() {
            return Became::Unknown;
        }
        let state = self.parts.cluster.state();
        became(state.machines.get(id), &self.node(), attempt)
    }

    /// Whether the cluster has machine `id` elsewhere and no longer has pages
    /// of `attempt` as owed by this worker. The switch and what it owes are
    /// one change, so a view that has the first has the second.
    pub(super) fn is_released(&self, id: &MachineId, attempt: &str) -> bool {
        let cluster = &self.parts.cluster;
        if cluster.held().is_some() || !virtax_cluster::rules::thirteenth_number(cluster.rules()) {
            return false;
        }
        let state = cluster.state();
        let machine = state.machines.get(id);
        machine.is_some_and(|found| found.on.as_ref() != Some(&self.node()))
            && became(machine, &self.node(), attempt) == Became::Nothing
    }

    /// Tells the cluster that no page of `puller`'s machine is needed of the
    /// other worker any more, until the cluster has taken it. Lost pages are
    /// not said to have come: the cluster keeps them as owed until the
    /// machine that lacks them ends.
    pub(super) async fn say_released(&self, id: &MachineId, puller: &Puller, end: &End) {
        let needs_none = match end {
            End::AllCame => true,
            // Its memory is gone from this host, and with it the run that
            // waited. One that is being ended is told by its end.
            End::Over => !puller.stop.is_cancelled(),
            End::Lost(_) => false,
        };
        if !needs_none {
            return;
        }
        let (here, mut gap) = (self.node(), FIRST_GAP);
        loop {
            let refused = match self.parts.cluster.released(id, &puller.attempt).await {
                Ok(()) => {
                    tracing::info!(%id, attempt = %puller.attempt, "the cluster has that no page of the machine is owed any more");
                    return;
                }
                Err(refused) => refused,
            };
            let state = self.parts.cluster.state();
            let held_up = self.parts.cluster.held().is_some();
            if !held_up && !still_to_say(state.machines.get(id), &here, &puller.attempt) {
                return;
            }
            tracing::info!(%id, attempt = %puller.attempt, "the cluster is told again that every page came: {refused}");
            tokio::time::sleep(gap).await;
            gap = (gap * 2).min(LONGEST_GAP);
        }
    }
}

#[cfg(test)]
mod tests;
