//! What a worker keeps of a move whose pages still come, so that the move
//! goes on after either worker started again: a machine runs on through that.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::super::module_calls::Placed;
use super::super::{Cluster, HeldMachine, Processes, Shared, durable, lock, memory_name};
use super::Coming;
use crate::names::{MachineId, NodeName};

/// How long until a memory that could not be read is tried again.
const READ_AGAIN: Duration = Duration::from_secs(1);

/// A move that is not over though the machine runs, as held.json has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Unfinished {
    /// The machine runs here, and some of its pages are still on `from`.
    Comes { from: NodeName, attempt: String },
    /// The machine runs elsewhere, and some of its pages are only here.
    Owed { attempt: String },
    /// The machine is about to be switched under `attempt`, with pages still
    /// to come. Only the cluster knows whether that was agreed.
    Prepared { attempt: String },
}

fn placed(held: &HeldMachine) -> Vec<Placed> {
    held.regions
        .iter()
        .map(|region| (region.name.clone(), region.at, region.size))
        .collect()
}

/// Forgets the move `attempt` to here, if that is the one noted, and says
/// whether it was. Both under the one lock whoever calls it holds.
fn over(noted: &mut Option<Unfinished>, attempt: &str) -> bool {
    let is_it =
        matches!(noted, Some(Unfinished::Comes { attempt: of, .. }) if of.as_str() == attempt);
    if is_it {
        *noted = None;
    }
    is_it
}

impl<C: Cluster, P: Processes> Shared<C, P> {
    /// Notes in what this worker holds of machine `id` whether its move is
    /// unfinished; it is written with the next keep.
    pub(in super::super) fn note_unfinished(&self, id: &MachineId, now: Option<Unfinished>) {
        if let Some(entry) = lock(&self.held).0.get_mut(id) {
            entry.unfinished = now;
        }
    }

    /// The machine's pages all came: a worker started again asks for none.
    pub(super) fn finished(&self, id: &MachineId) {
        self.note_unfinished(id, None);
        self.keep_held(durable::Keeping::Synced);
    }

    /// As [`Self::finished`], of the move `attempt` to here: one that began
    /// since stays noted, also one that begins just now.
    pub(in super::super) fn finished_coming(&self, id: &MachineId, attempt: &str) {
        let was_noted = lock(&self.held)
            .0
            .get_mut(id)
            .is_some_and(|held| over(&mut held.unfinished, attempt));
        if was_noted {
            self.keep_held(durable::Keeping::Synced);
        }
    }

    /// As this worker starts: goes on with the moves that were unfinished as
    /// it stopped, on either side of them.
    pub(in super::super) fn go_on_unfinished(self: &Arc<Self>) {
        let unfinished: Vec<(MachineId, Vec<Placed>, Unfinished)> = lock(&self.held)
            .0
            .iter()
            .filter_map(|(id, held)| Some((id.clone(), placed(held), held.unfinished.clone()?)))
            .collect();
        for (id, regions, unfinished) in unfinished {
            match unfinished {
                Unfinished::Comes { from, attempt } => self.comes_on(&id, regions, from, attempt),
                Unfinished::Owed { attempt } => self.owes_on(&id, regions, attempt),
                Unfinished::Prepared { attempt } => self.owes_perhaps(&id, regions, attempt),
            }
        }
        self.owing.knows_all();
    }

    /// Which pages came is not known any more, so all are asked for: the host
    /// module lays only those still to come.
    fn comes_on(
        self: &Arc<Self>,
        id: &MachineId,
        regions: Vec<Placed>,
        from: NodeName,
        attempt: String,
    ) {
        let Some(pages) = self.parts.memory.late_pages() else {
            tracing::error!(%id, %from, "pages of the machine are still to come, and the host module takes none: whatever waits for one waits on");
            return;
        };
        let coming = Coming {
            attempt,
            from,
            pages,
            regions: Arc::new(regions),
            stop: CancellationToken::new(),
        };
        for (region, _, _) in coming.regions.iter() {
            if let Err(error) = coming.pages.tell_again(region) {
                tracing::warn!(%id, %region, "what the machine waits for comes only with the rest: {error:#}");
            }
        }
        let whole = coming.whole();
        self.pull(id, coming, whole);
    }

    /// Answers for the pages again; a memory that cannot be read is owed all
    /// the same, and tried until it can. One that is no more is owed no
    /// longer: the other worker hears so, and the machine there is lost.
    pub(super) fn owes_on(self: &Arc<Self>, id: &MachineId, regions: Vec<Placed>, attempt: String) {
        if self.parts.memory.is_gone(&memory_name(id)) {
            tracing::error!(%id, "the memory of a machine that moved is no more, and this worker still owed pages of it: they are lost");
            self.finished(id);
            return;
        }
        self.owing.owe_unread(&id.0, &attempt);
        if self.reads_owed(id, &regions, &attempt) {
            return;
        }
        let (shared, id) = (Arc::clone(self), id.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(READ_AGAIN).await;
                if shared.owing.all_came(&id.0).is_none()
                    || shared.reads_owed(&id, &regions, &attempt)
                {
                    return;
                }
            }
        });
    }

    fn reads_owed(&self, id: &MachineId, regions: &[Placed], attempt: &str) -> bool {
        match self.parts.memory.reading_last(&memory_name(id), regions) {
            Ok(memory) => {
                self.owing.readable(&id.0, attempt, memory);
                tracing::info!(%id, "this worker still owes pages of a machine that moved, and answers for them again");
                true
            }
            Err(error) => {
                tracing::error!(%id, "this worker cannot read the pages it still owes of a machine that moved, and tries again: {error:#}");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_move_that_is_noted_is_forgotten() {
        let comes = |attempt: &str| {
            Some(Unfinished::Comes {
                from: "one".into(),
                attempt: attempt.into(),
            })
        };
        let owed = Some(Unfinished::Owed {
            attempt: "m-1".into(),
        });
        for (noted, is_over) in [
            (comes("m-1"), true),
            (comes("m-2"), false),
            (owed, false),
            (None, false),
        ] {
            let mut left = noted.clone();
            assert_eq!(over(&mut left, "m-1"), is_over);
            assert_eq!(left, if is_over { None } else { noted });
        }
    }

    #[test]
    fn a_held_file_of_a_build_before_has_no_unfinished_move_and_one_is_read_back() {
        let before: HeldMachine =
            serde_json::from_str(r#"{"regions":[],"taps":[]}"#).expect("read");
        assert_eq!(before.unfinished, None);
        for unfinished in [
            Unfinished::Comes {
                from: "one".into(),
                attempt: "m-1".into(),
            },
            Unfinished::Owed {
                attempt: "m-1".into(),
            },
            Unfinished::Prepared {
                attempt: "m-1".into(),
            },
        ] {
            let held = HeldMachine {
                unfinished: Some(unfinished),
                ..HeldMachine::default()
            };
            let text = serde_json::to_string(&held).expect("written");
            assert_eq!(
                serde_json::from_str::<HeldMachine>(&text).expect("read"),
                held
            );
        }
    }
}
