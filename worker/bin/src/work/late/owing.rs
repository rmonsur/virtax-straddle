//! The worker a machine moved from: it holds the machine still, its memory
//! unchanged, and answers for the pages the other worker still lacks.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::{mpsc, watch};
use tonic::Status;

use super::super::straight::{self, Carried, Packer, Run};
use crate::memory::PagesOut;
use crate::proto::{LateRequest, PageChunk};

const PAGE: u64 = 4096;
/// The most one call may ask for.
const MOST_ASKED: u64 = 64 << 20;
/// Chunks read ahead of the connection.
const AHEAD: usize = 2;

type Chunks = mpsc::Receiver<Result<PageChunk, Status>>;

/// The machines this worker still owes pages of. "Not found" ends the machine
/// where it runs, so it is said only once this worker knows all it owes, and
/// never of a memory it owes and cannot read just now.
#[derive(Clone, Default)]
pub struct Owing(Arc<Mutex<Debts>>);

#[derive(Default)]
struct Debts {
    /// What this worker owed as it last stopped is in `owed` again.
    known: bool,
    owed: HashMap<String, Owed>,
}

struct Owed {
    attempt: String,
    /// None while it cannot be read.
    memory: Option<Arc<dyn PagesOut>>,
    all_came: watch::Sender<bool>,
}

impl Owing {
    fn debts(&self) -> MutexGuard<'_, Debts> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Answers for the pages of `machine` out of `memory`, to the worker that
    /// takes it under `attempt`, until they are forgiven.
    pub fn owe(&self, machine: &str, attempt: &str, memory: Arc<dyn PagesOut>) {
        self.owe_perhaps(machine, attempt, Some(memory));
    }

    /// As [`Owing::owe`], of a memory that cannot be read yet: whoever asks
    /// for its pages is told to ask again.
    /// Owed already under that attempt, it stays as it is: that every page
    /// came may have been said meanwhile.
    pub fn owe_unread(&self, machine: &str, attempt: &str) {
        if self.attempt(machine).as_deref() != Some(attempt) {
            self.owe_perhaps(machine, attempt, None);
        }
    }

    fn owe_perhaps(&self, machine: &str, attempt: &str, memory: Option<Arc<dyn PagesOut>>) {
        self.debts().owed.insert(
            machine.to_owned(),
            Owed {
                attempt: attempt.to_owned(),
                memory,
                all_came: watch::Sender::new(false),
            },
        );
    }

    /// The memory of `machine` can be read after all; false when its pages
    /// are not owed any more.
    pub fn readable(&self, machine: &str, attempt: &str, memory: Arc<dyn PagesOut>) -> bool {
        let mut debts = self.debts();
        let owed = debts.owed.get_mut(machine);
        let Some(owed) = owed.filter(|owed| owed.attempt == attempt) else {
            return false;
        };
        owed.memory = Some(memory);
        true
    }

    /// Whatever this worker owed as it last stopped is owed again: from now
    /// on what is not here is owed no more.
    pub fn knows_all(&self) {
        self.debts().known = true;
    }

    /// Answers no more for `machine`: its pages came, or it never left.
    pub fn forgive(&self, machine: &str) {
        let owed = self.debts().owed.remove(machine);
        drop(owed);
    }

    /// Whether every page of `machine` came, to be waited for; none when
    /// nothing is owed.
    pub fn all_came(&self, machine: &str) -> Option<watch::Receiver<bool>> {
        self.debts()
            .owed
            .get(machine)
            .map(|owed| owed.all_came.subscribe())
    }

    /// The attempt to move `machine` under which its pages are owed.
    pub fn attempt(&self, machine: &str) -> Option<String> {
        self.debts()
            .owed
            .get(machine)
            .map(|owed| owed.attempt.clone())
    }

    /// Answers one call of the other worker.
    pub fn answer(&self, asked: LateRequest) -> Result<Chunks, Status> {
        let runs = asked_runs(&asked)?;
        let (chunks, answer) = mpsc::channel(AHEAD);
        let memory = {
            let debts = self.debts();
            let found = debts
                .owed
                .get(&asked.machine)
                .filter(|owed| owed.attempt == asked.attempt)
                .ok_or_else(|| debts.nothing_of(&asked.machine))?;
            if asked.all_came {
                found.all_came.send_replace(true);
                return Ok(answer);
            }
            found.memory.clone().ok_or_else(|| {
                Status::unavailable("the memory cannot be read just now: ask again")
            })?
        };
        tokio::task::spawn_blocking(move || {
            if let Err(error) = send(memory.as_ref(), &runs, &chunks) {
                let _ = chunks.blocking_send(Err(Status::unavailable(format!(
                    "the pages cannot be read: {error:#}"
                ))));
            }
        });
        Ok(answer)
    }
}

impl Debts {
    fn nothing_of(&self, machine: &str) -> Status {
        match self.known {
            true => Status::not_found(format!(
                "this worker holds no memory of machine {machine} for that move"
            )),
            false => Status::unavailable(
                "this worker started just now and does not know yet what it owes: ask again",
            ),
        }
    }
}

fn asked_runs(asked: &LateRequest) -> Result<Vec<Run>, Status> {
    let paged = |of: u64| of.is_multiple_of(PAGE);
    let mut bytes = 0_u64;
    for run in &asked.runs {
        bytes = bytes.saturating_add(run.len);
        if !paged(run.at) || !paged(run.len) || run.at.checked_add(run.len).is_none() {
            return Err(Status::invalid_argument("a run is not whole pages"));
        }
    }
    if bytes > MOST_ASKED {
        return Err(Status::invalid_argument(format!(
            "{bytes} bytes asked at once, {MOST_ASKED} at most"
        )));
    }
    Ok(asked
        .runs
        .iter()
        .map(|run| Run {
            at: run.at,
            len: run.len,
        })
        .collect())
}

/// Sends `runs` read out of `memory`; ends early once nobody listens.
fn send(
    memory: &dyn PagesOut,
    runs: &[Run],
    chunks: &mpsc::Sender<Result<PageChunk, Status>>,
) -> anyhow::Result<()> {
    let mut packer = Packer::new(true);
    let listened = |carried: Vec<Carried>| {
        carried
            .into_iter()
            .all(|one| chunks.blocking_send(Ok(chunk(one))).is_ok())
    };
    for unit in straight::units(runs) {
        for piece in straight::pieces(unit.at, &straight::read(memory, unit)?) {
            if !listened(packer.push(piece).into_iter().collect()) {
                return Ok(());
            }
        }
    }
    listened(packer.finish().into_iter().collect());
    Ok(())
}

fn chunk(carried: Carried) -> PageChunk {
    PageChunk {
        at: carried.at,
        data: carried.data,
        zeros: carried.zeros,
        runs: carried.runs,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests;
