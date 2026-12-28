//! The worker a machine moved to before all of its memory came: it asks the
//! other worker for the rest, the pages the machine waits for first.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::super::module_calls::Placed;
use super::super::straight::Run;
use super::laying;
use crate::memory::late::{LatePages, NotLaid};
use crate::peers::Client;
use crate::proto::{LateRequest, PageChunk};

const PAGE: u64 = 4096;
/// What one call for the rest carries, and how many run at once: together
/// they keep a fast connection busy, and leave little ahead of a page the
/// machine waits for on a slow one.
const BATCH: u64 = 1 << 20;
const BATCHES_AT_ONCE: usize = 4;
/// The most runs of one call, scattered pages among them.
const BATCH_RUNS: usize = 256;
/// Asked for around a page the machine waits for: it likely wants those next.
const AROUND: u64 = 64 << 10;
/// How long the host module waits for something to be asked for.
const LISTENS: Duration = Duration::from_millis(250);
/// How long the other worker may take for each chunk before it is asked
/// again on another connection.
const ANSWERS: Duration = Duration::from_secs(5);
const FIRST_GAP: Duration = Duration::from_millis(50);
const LONGEST_GAP: Duration = Duration::from_secs(2);
/// How often the other worker is told that every page came before it is left
/// to find out by itself.
const TELLS: usize = 20;

/// Why no more pages are asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    AllCame,
    /// The machine is no longer here.
    Over,
    /// The other worker no longer has the rest.
    Lost(String),
}

/// How a pull went.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Pulled {
    pub bytes: u64,
    /// How long each page the machine waited for took, from being told of it.
    pub waits: Vec<Duration>,
    /// The calls that failed and were made again.
    pub again: u64,
}

impl Pulled {
    /// The wait that `share` of the waits were no longer than.
    pub fn wait(&self, share: f64) -> Duration {
        let mut waits = self.waits.clone();
        waits.sort_unstable();
        let last = waits.len().saturating_sub(1);
        waits
            .get((last as f64 * share).round() as usize)
            .copied()
            .unwrap_or_default()
    }
}

pub type Reach = Arc<dyn Fn() -> Option<Client> + Send + Sync>;

/// The pages of one machine still to come.
#[derive(Clone)]
pub struct Puller {
    pub machine: String,
    pub attempt: String,
    pub reach: Reach,
    pub pages: Arc<dyn LatePages>,
    pub regions: Arc<Vec<Placed>>,
    pub stop: CancellationToken,
    pub pulled: Arc<Mutex<Pulled>>,
}

enum Failed {
    Ended(End),
    Again(anyhow::Error),
}

impl From<NotLaid> for Failed {
    fn from(not: NotLaid) -> Self {
        match not {
            NotLaid::Over(_) => Self::Ended(End::Over),
            NotLaid::Failed(error) => Self::Again(error),
        }
    }
}

impl Puller {
    /// Asks for `runs` until every page of the machine came.
    pub async fn pull(&self, runs: &[Run]) -> End {
        let mut listening = self.listen();
        let mut runs = runs.to_vec();
        let end = loop {
            if let Some(end) = self.pull_rest(&runs).await {
                break end;
            }
            match self.left().await {
                Ok(Some(0)) => break End::AllCame,
                Ok(Some(left)) => {
                    tracing::warn!(machine = %self.machine, left, "pages are still to come after all were asked for: all of the memory is asked for");
                    runs = self.whole();
                }
                Ok(None) => break End::Over,
                Err(error) => {
                    tracing::warn!(machine = %self.machine, "the host module does not say how many pages are still to come: {error:#}");
                    tokio::time::sleep(LONGEST_GAP).await;
                }
            }
        };
        listening.shutdown().await;
        end
    }

    /// Tells the other worker that it may give the machine's memory up.
    pub async fn all_came(&self) {
        let asked = LateRequest {
            machine: self.machine.clone(),
            attempt: self.attempt.clone(),
            runs: Vec::new(),
            all_came: true,
        };
        let mut gap = FIRST_GAP;
        for _ in 0..TELLS {
            if let Some(mut peer) = (self.reach)() {
                match tokio::time::timeout(ANSWERS, peer.late(asked.clone())).await {
                    Ok(Ok(_)) => return,
                    Ok(Err(status)) if status.code() == tonic::Code::NotFound => return,
                    Ok(Err(_)) | Err(_) => {}
                }
            }
            tokio::time::sleep(gap).await;
            gap = (gap * 2).min(LONGEST_GAP);
        }
        tracing::warn!(machine = %self.machine, "the worker the machine came from was not told that every page is here: it holds its copy still");
    }

    /// The whole of the machine's memory: a page that came is laid no more.
    pub fn whole(&self) -> Vec<Run> {
        self.regions
            .iter()
            .map(|(_, at, size)| Run {
                at: *at,
                len: *size,
            })
            .collect()
    }

    fn count(&self, change: impl FnOnce(&mut Pulled)) {
        change(&mut self.pulled.lock().unwrap_or_else(PoisonError::into_inner));
    }

    /// How many pages are still to come; none once the memory is gone.
    async fn left(&self) -> anyhow::Result<Option<u64>> {
        let this = self.clone();
        super::super::blocking(move || {
            let mut left = 0;
            for (region, _, _) in this.regions.iter() {
                match this.pages.awaited(region, Duration::ZERO)? {
                    Some(awaited) => left += awaited.left,
                    None => return Ok(None),
                }
            }
            Ok(Some(left))
        })
        .await
    }

    /// Asks for all of `runs`, a few batches at a time. Says why it ended when
    /// that was before the last.
    async fn pull_rest(&self, runs: &[Run]) -> Option<End> {
        let queue = Arc::new(Mutex::new(batches(runs)));
        let mut calls = JoinSet::new();
        for _ in 0..BATCHES_AT_ONCE {
            let (this, queue) = (self.clone(), Arc::clone(&queue));
            calls.spawn(async move {
                let mut peer = None;
                loop {
                    let next = queue
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .pop_front();
                    let Some(batch) = next else {
                        return None;
                    };
                    if let Err(end) = this.fetch(&mut peer, &batch).await {
                        return Some(end);
                    }
                }
            });
        }
        while let Some(ended) = calls.join_next().await {
            match ended {
                Ok(None) => {}
                Ok(Some(end)) => return Some(end),
                Err(error) => {
                    tracing::warn!(machine = %self.machine, "a call for pages still to come ended early: {error}");
                }
            }
        }
        None
    }

    /// Asks for the pages the machine waits for as the host module tells
    /// them, on a connection apart from the rest.
    fn listen(&self) -> JoinSet<()> {
        let mut listening = JoinSet::new();
        for index in 0..self.regions.len() {
            let this = self.clone();
            listening.spawn(async move { this.listen_to(index).await });
        }
        listening
    }

    async fn listen_to(&self, index: usize) {
        let peer = (self.reach)();
        let mut fetching = JoinSet::new();
        while !self.stop.is_cancelled() {
            let this = self.clone();
            let told = super::super::blocking(move || {
                let (region, at, size) = &this.regions[index];
                let awaited = this.pages.awaited(region, LISTENS)?;
                anyhow::Ok(awaited.map(|awaited| (around(&awaited.runs, *at, *size), awaited.left)))
            })
            .await;
            match told {
                Ok(Some((_, 0)) | None) => return,
                Ok(Some((runs, _))) if runs.is_empty() => {}
                Ok(Some((runs, _))) => {
                    let (this, mut peer, told) = (self.clone(), peer.clone(), Instant::now());
                    fetching.spawn(async move {
                        if this.fetch(&mut peer, &runs).await.is_ok() {
                            this.count(|pulled| pulled.waits.push(told.elapsed()));
                        }
                    });
                }
                Err(error) => {
                    tracing::warn!(machine = %self.machine, "the host module does not say what the machine waits for: {error:#}");
                    tokio::time::sleep(LISTENS).await;
                }
            }
            while fetching.try_join_next().is_some() {}
        }
    }

    /// Has `runs` come, asking again for as long as it takes.
    async fn fetch(&self, peer: &mut Option<Client>, runs: &[Run]) -> Result<(), End> {
        let mut gap = FIRST_GAP;
        loop {
            let fetched = tokio::select! {
                () = self.stop.cancelled() => return Err(End::Over),
                fetched = self.fetch_once(peer, runs) => fetched,
            };
            let error = match fetched {
                Ok(bytes) => {
                    self.count(|pulled| pulled.bytes += bytes);
                    return Ok(());
                }
                Err(Failed::Ended(end)) => return Err(end),
                Err(Failed::Again(error)) => error,
            };
            *peer = None;
            self.count(|pulled| pulled.again += 1);
            tracing::info!(machine = %self.machine, "pages still to come are asked for again: {error:#}");
            tokio::time::sleep(gap).await;
            gap = (gap * 2).min(LONGEST_GAP);
        }
    }

    async fn fetch_once(&self, peer: &mut Option<Client>, runs: &[Run]) -> Result<u64, Failed> {
        let peer = match peer {
            Some(peer) => peer,
            None => peer.insert((self.reach)().ok_or_else(|| {
                Failed::Again(anyhow!(
                    "the cluster does not say where the other worker is"
                ))
            })?),
        };
        let wanted: u64 = runs.iter().map(|run| run.len).sum();
        let asked = LateRequest {
            machine: self.machine.clone(),
            attempt: self.attempt.clone(),
            runs: runs.iter().copied().map(Into::into).collect(),
            all_came: false,
        };
        let mut answer = in_time(peer.late(asked)).await?.into_inner();
        let mut bytes = 0;
        while let Some(chunk) = in_time(answer.message()).await? {
            bytes += self.lay(chunk).await?;
        }
        match bytes == wanted {
            true => Ok(bytes),
            false => Err(Failed::Again(anyhow!(
                "{bytes} bytes came of the {wanted} asked for"
            ))),
        }
    }

    async fn lay(&self, chunk: PageChunk) -> Result<u64, Failed> {
        let (pages, regions) = (Arc::clone(&self.pages), Arc::clone(&self.regions));
        super::super::blocking(move || laying::lay(pages.as_ref(), &regions, &chunk))
            .await
            .map_err(Failed::from)
    }
}

async fn in_time<T>(answer: impl Future<Output = Result<T, tonic::Status>>) -> Result<T, Failed> {
    match tokio::time::timeout(ANSWERS, answer).await {
        Ok(Ok(answered)) => Ok(answered),
        Ok(Err(status)) if status.code() == tonic::Code::NotFound => {
            Err(Failed::Ended(End::Lost(status.message().to_owned())))
        }
        Ok(Err(status)) => Err(Failed::Again(anyhow!("{}", status.message()))),
        Err(elapsed) => Err(Failed::Again(
            Err::<(), _>(elapsed)
                .context("the other worker does not answer")
                .expect_err("an error stays one"),
        )),
    }
}

/// `runs` in calls of at most [`BATCH`] bytes and [`BATCH_RUNS`] runs.
fn batches(runs: &[Run]) -> VecDeque<Vec<Run>> {
    let mut batches = VecDeque::new();
    let mut batch: Vec<Run> = Vec::new();
    let mut bytes = 0;
    for run in super::super::straight::units(runs) {
        let mut done = 0;
        while done < run.len {
            let len = (run.len - done).min(BATCH - bytes);
            batch.push(Run {
                at: run.at + done,
                len,
            });
            done += len;
            bytes += len;
            if bytes == BATCH || batch.len() == BATCH_RUNS {
                batches.push_back(std::mem::take(&mut batch));
                bytes = 0;
            }
        }
    }
    if !batch.is_empty() {
        batches.push_back(batch);
    }
    batches
}

/// What is asked for when something waits for `runs` of a region that starts
/// at `at` of the machine's memory: the pages around each, once.
fn around(runs: &[(u64, u64)], at: u64, size: u64) -> Vec<Run> {
    let wide: Vec<Run> = runs
        .iter()
        .map(|(from, len)| {
            let start = from / AROUND * AROUND;
            let end = (from + len).next_multiple_of(AROUND).min(size);
            Run {
                at: at + start,
                len: end.saturating_sub(start).next_multiple_of(PAGE),
            }
        })
        .collect();
    super::super::straight::units(&wide)
}

#[cfg(test)]
mod tests;
