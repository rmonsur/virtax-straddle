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

/// The machines this worker still owes pages of.
#[derive(Clone, Default)]
pub struct Owing(Arc<Mutex<HashMap<String, Owed>>>);

struct Owed {
    attempt: String,
    memory: Arc<dyn PagesOut>,
    all_came: watch::Sender<bool>,
}

impl Owing {
    fn owed(&self) -> MutexGuard<'_, HashMap<String, Owed>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Answers for the pages of `machine` out of `memory`, to the worker that
    /// takes it under `attempt`, until they are forgiven.
    pub fn owe(&self, machine: &str, attempt: &str, memory: Arc<dyn PagesOut>) {
        self.owed().insert(
            machine.to_owned(),
            Owed {
                attempt: attempt.to_owned(),
                memory,
                all_came: watch::Sender::new(false),
            },
        );
    }

    /// Answers no more for `machine`: its pages came, or it never left.
    pub fn forgive(&self, machine: &str) {
        let owed = self.owed().remove(machine);
        drop(owed);
    }

    /// Whether every page of `machine` came, to be waited for; none when
    /// nothing is owed.
    pub fn all_came(&self, machine: &str) -> Option<watch::Receiver<bool>> {
        self.owed()
            .get(machine)
            .map(|owed| owed.all_came.subscribe())
    }

    /// Answers one call of the other worker.
    pub fn answer(&self, asked: LateRequest) -> Result<Chunks, Status> {
        let runs = asked_runs(&asked)?;
        let (chunks, answer) = mpsc::channel(AHEAD);
        let memory = {
            let owed = self.owed();
            let found = owed
                .get(&asked.machine)
                .filter(|owed| owed.attempt == asked.attempt)
                .ok_or_else(|| {
                    Status::not_found(format!(
                        "this worker holds no memory of machine {} for that move",
                        asked.machine
                    ))
                })?;
            if asked.all_came {
                found.all_came.send_replace(true);
                return Ok(answer);
            }
            Arc::clone(&found.memory)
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
mod tests {
    use super::*;

    const MACHINE: &str = "m";
    const ATTEMPT: &str = "m-1";

    /// Every page holds its own number, and every fourth is zeros.
    struct Numbered;

    impl PagesOut for Numbered {
        fn read(&self, at: u64, into: &mut [u8]) -> anyhow::Result<()> {
            for (index, page) in into.chunks_mut(PAGE as usize).enumerate() {
                page.fill(numbered(at / PAGE + index as u64));
            }
            Ok(())
        }
    }

    fn numbered(page: u64) -> u8 {
        (page % 4) as u8
    }

    fn asks(runs: &[(u64, u64)]) -> LateRequest {
        LateRequest {
            machine: MACHINE.into(),
            attempt: ATTEMPT.into(),
            runs: runs
                .iter()
                .map(|(at, len)| Run { at: *at, len: *len }.into())
                .collect(),
            all_came: false,
        }
    }

    fn owing() -> Owing {
        let owing = Owing::default();
        owing.owe(MACHINE, ATTEMPT, Arc::new(Numbered));
        owing
    }

    #[tokio::test]
    async fn the_pages_asked_for_are_answered_and_no_other() {
        let mut answer = owing()
            .answer(asks(&[(4 * PAGE, 4 * PAGE), (64 * PAGE, PAGE)]))
            .expect("answered");
        let mut pages = Vec::new();
        while let Some(chunk) = answer.recv().await {
            let chunk = chunk.expect("the pages are read");
            let mut data = chunk.data.as_ref();
            for run in &chunk.runs {
                for page in run.at / PAGE..(run.at + run.len) / PAGE {
                    let byte = match run.zeros {
                        true => 0,
                        false => {
                            let (page, rest) = data.split_at(PAGE as usize);
                            data = rest;
                            page[0]
                        }
                    };
                    pages.push((page, byte));
                }
            }
        }
        let wanted: Vec<(u64, u8)> = [4, 5, 6, 7, 64].map(|page| (page, numbered(page))).to_vec();
        assert_eq!(pages, wanted);
    }

    #[tokio::test]
    async fn another_attempt_a_part_of_a_page_and_too_much_are_refused() {
        let owing = owing();
        let another = LateRequest {
            attempt: "m-2".into(),
            ..asks(&[(0, PAGE)])
        };
        for (asked, code) in [
            (another, tonic::Code::NotFound),
            (asks(&[(1, PAGE)]), tonic::Code::InvalidArgument),
            (
                asks(&[(0, MOST_ASKED + PAGE)]),
                tonic::Code::InvalidArgument,
            ),
        ] {
            assert_eq!(owing.answer(asked).expect_err("refused").code(), code);
        }
    }

    #[tokio::test]
    async fn the_memory_is_owed_until_every_page_came() {
        let owing = owing();
        let came = owing.all_came(MACHINE).expect("owed");
        assert!(!*came.borrow());
        let done = LateRequest {
            all_came: true,
            ..asks(&[])
        };
        assert!(owing.answer(done).expect("heard").recv().await.is_none());
        assert!(*came.borrow());
        owing.forgive(MACHINE);
        assert!(owing.all_came(MACHINE).is_none());
    }
}
