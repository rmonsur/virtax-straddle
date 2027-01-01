//! The worker a machine moved to before all of its memory came: it asks the
//! other worker for the rest, the pages the machine waits for first.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, anyhow};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::super::module_calls::Placed;
use super::super::straight::Run;
use super::laying;
use crate::memory::late::{LatePages, NotLaid};
use crate::peers::Client;
use crate::proto::{LateRequest, PageChunk};

mod listening;
mod rest;

pub use rest::Rest;

const PAGE: u64 = 4096;
/// How many calls for the rest run at once.
const BATCHES_AT_ONCE: usize = 4;
/// How long the other worker may take for each chunk before it is asked
/// again on another connection.
const ANSWERS: Duration = Duration::from_secs(5);
/// How often it is looked whether the last calls for waited pages ended.
const SETTLES: Duration = Duration::from_millis(5);
const FIRST_GAP: Duration = Duration::from_millis(50);
const LONGEST_GAP: Duration = Duration::from_secs(2);
/// How long at most until the other worker is told again that every page came.
const LONGEST_TELL_GAP: Duration = Duration::from_secs(30);
/// How often it is told: for a day. Until it hears, it keeps the memory, and
/// its host waits before it shuts down.
const TELLS: usize = 2880;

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
    /// How often the machine was told to wait for pages.
    pub waited: u64,
    /// How long pages asked for because the machine waited took to come. A
    /// page it waits for that was on its way already is not among them.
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
    pub rest: Arc<Mutex<Rest>>,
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
        // This worker may have started again after the last page came: the
        // other one may have given the memory up since, and nothing is lost.
        if matches!(self.left().await, Ok(Some(0))) {
            return End::AllCame;
        }
        self.rest().again(runs);
        let mut listening = self.listen();
        let end = loop {
            if let Some(end) = self.pull_rest().await {
                break end;
            }
            while self.rest().is_any_apart() && !self.stop.is_cancelled() {
                tokio::time::sleep(SETTLES).await;
            }
            match self.left().await {
                Ok(Some(0)) => break End::AllCame,
                Ok(Some(left)) => {
                    tracing::warn!(machine = %self.machine, left, "pages are still to come after all were asked for: all of the memory is asked for");
                    self.rest().again(&self.whole());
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
            gap = (gap * 2).min(LONGEST_TELL_GAP);
        }
        tracing::warn!(machine = %self.machine, attempt = %self.attempt, "the worker the machine came from was not told that every page is here: it holds its copy still");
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

    fn rest(&self) -> MutexGuard<'_, Rest> {
        self.rest.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn count(&self, change: impl FnOnce(&mut Pulled)) {
        change(&mut self.pulled.lock().unwrap_or_else(PoisonError::into_inner));
    }

    /// How many pages are still to come; none once the memory is gone. The
    /// host module tells what the machine waits for only once, and with this
    /// count: it is told anew, for whoever listens to ask for it first.
    async fn left(&self) -> anyhow::Result<Option<u64>> {
        let this = self.clone();
        if this.regions.is_empty() {
            return Ok(None);
        }
        super::super::blocking(move || {
            let mut left = 0;
            for (region, _, _) in this.regions.iter() {
                match this.pages.awaited(region, Duration::ZERO)? {
                    Some(awaited) => {
                        left += awaited.left;
                        if !awaited.runs.is_empty() {
                            this.pages.tell_again(region)?;
                        }
                    }
                    None => return Ok(None),
                }
            }
            Ok(Some(left))
        })
        .await
    }

    /// Asks for all of the rest, a few batches at a time. Says why it ended
    /// when that was before the last.
    async fn pull_rest(&self) -> Option<End> {
        let mut calls = JoinSet::new();
        for _ in 0..BATCHES_AT_ONCE {
            let this = self.clone();
            calls.spawn(async move {
                let mut peer = None;
                loop {
                    let batch = this.rest().next()?;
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
            tracing::info!(machine = %self.machine, attempt = %self.attempt, "pages still to come are asked for again: {error:#}");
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

#[cfg(test)]
mod tests;
