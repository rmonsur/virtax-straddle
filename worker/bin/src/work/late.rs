//! A move that ends whatever the machine writes: one that writes faster than
//! its rounds carry runs on the other worker before all of its memory came
//! there, and the rest follows, the pages it waits for first.
//!
//! The worker it moved from holds the machine still until the other says that
//! every page came. Until then the machine needs both workers.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use tokio_util::sync::CancellationToken;

use super::module_calls::Placed;
use super::straight::Run;
use super::{Cluster, Hand, Processes, Shared, blocking, lock};
use crate::memory::late::LatePages;
use crate::names::{MachineId, NodeName};

mod laying;
mod obligation;
pub mod owing;
mod pulling;
mod restarted;
pub mod rule;

use pulling::{End, Pulled, Puller, Rest};
pub use restarted::Unfinished;

/// How often a worker that owes pages looks whether the machine is still
/// where it moved to.
const LOOKS: Duration = Duration::from_secs(1);

/// The rest of a machine's memory on its way here.
pub struct Coming {
    attempt: String,
    from: NodeName,
    pages: Arc<dyn LatePages>,
    regions: Arc<Vec<Placed>>,
    stop: CancellationToken,
}

impl<C: Cluster, P: Processes> Shared<C, P> {
    /// Has `runs` of machine `id`, which is about to run here, waited for by
    /// whoever touches them, and asks the worker it comes from for them.
    pub(super) async fn come_late(
        self: &Arc<Self>,
        id: &MachineId,
        attempt: &str,
        runs: Vec<Run>,
    ) -> anyhow::Result<()> {
        let pages = self
            .parts
            .memory
            .late_pages()
            .context("this worker takes no machine with pages still to come")?;
        let from = lock(&self.expecting)
            .get(id)
            .map(|expected| expected.from.clone())
            .with_context(|| format!("no machine {id} is on its way here"))?;
        let regions: Vec<Placed> = self
            .receiving
            .lock()
            .await
            .get(id)
            .into_iter()
            .flat_map(|received| &received.regions)
            .map(|region| (region.name.clone(), region.at, region.size))
            .collect();
        let coming = Coming {
            attempt: attempt.to_owned(),
            from,
            pages,
            regions: Arc::new(regions),
            stop: CancellationToken::new(),
        };
        let runs = coming.mark(runs).await?;
        self.pull(id, coming, runs);
        Ok(())
    }

    fn pull(self: &Arc<Self>, id: &MachineId, coming: Coming, runs: Vec<Run>) {
        let bytes: u64 = runs.iter().map(|run| run.len).sum();
        tracing::info!(%id, from = %coming.from, attempt = %coming.attempt, bytes, runs = runs.len(), "the machine runs here before all of its memory came: the rest is asked for");
        let (shared, from) = (Arc::clone(self), coming.from.clone());
        let puller = Puller {
            machine: id.0.clone(),
            attempt: coming.attempt.clone(),
            reach: Arc::new(move || shared.parts.cluster.peer(&from)),
            pages: Arc::clone(&coming.pages),
            regions: Arc::clone(&coming.regions),
            stop: coming.stop.clone(),
            pulled: Arc::new(Mutex::new(Pulled::default())),
            rest: Arc::new(Mutex::new(Rest::default())),
        };
        let before = lock(&self.coming_late).insert(id.clone(), coming);
        if let Some(before) = before {
            before.stop.cancel();
        }
        let (shared, id) = (Arc::clone(self), id.clone());
        tokio::spawn(async move { shared.pull_all(&id, &puller, &runs).await });
    }

    async fn pull_all(&self, id: &MachineId, puller: &Puller, runs: &[Run]) {
        let began = Instant::now();
        let end = puller.pull(runs).await;
        let pulled = lock(&puller.pulled).clone();
        let took = began.elapsed();
        match &end {
            End::AllCame => tracing::info!(
                %id,
                attempt = %puller.attempt,
                bytes = pulled.bytes,
                took_ms = took.as_millis(),
                mb_per_s = format!("{:.0}", pulled.bytes as f64 / took.as_secs_f64() / 1e6),
                waited_for = pulled.waited,
                asked_apart = pulled.waits.len(),
                wait_us_median = pulled.wait(0.5).as_micros(),
                wait_us_99 = pulled.wait(0.99).as_micros(),
                wait_us_most = pulled.wait(1.0).as_micros(),
                asked_again = pulled.again,
                "every page of the moved machine is here"
            ),
            End::Over => {
                tracing::info!(%id, attempt = %puller.attempt, bytes = pulled.bytes, "the pages still to come are wanted no more: the machine is not here");
            }
            End::Lost(why) => {
                tracing::error!(%id, attempt = %puller.attempt, bytes = pulled.bytes, "the pages still to come are lost, and the machine with them: {why}");
            }
        }
        let ours = {
            let mut coming = lock(&self.coming_late);
            match coming.get(id) {
                Some(now) if now.attempt == puller.attempt => coming.remove(id),
                _ => None,
            }
        };
        if let (End::Lost(_), Some(coming)) = (&end, &ours) {
            coming.lose().await;
        }
        let _ = self.wake.send(());
        // Forgotten only once the other worker and the cluster were told:
        // started again before that, this one tells them then. Neither waits
        // for the other, since either may be out of reach.
        tokio::join!(puller.all_came(), self.say_released(id, puller, &end));
        if ours.is_some() {
            self.finished_coming(id, &puller.attempt);
        }
    }

    /// The worker that machine `id`, which runs here, still has pages on.
    pub(super) fn still_comes_from(&self, id: &MachineId) -> Option<NodeName> {
        lock(&self.coming_late)
            .get(id)
            .map(|coming| coming.from.clone())
    }

    /// The attempt that machine `id`, which runs here, still has pages to come of.
    pub(super) fn comes_late_by(&self, id: &MachineId) -> Option<String> {
        lock(&self.coming_late)
            .get(id)
            .map(|coming| coming.attempt.clone())
    }

    /// What is kept of machine `id` as it starts here with pages still to come.
    pub(super) fn comes_unfinished(&self, id: &MachineId) -> Option<Unfinished> {
        lock(&self.coming_late)
            .get(id)
            .map(|coming| Unfinished::Comes {
                from: coming.from.clone(),
                attempt: coming.attempt.clone(),
            })
    }

    /// Asks for no more pages of machine `id`, whose vmm is about to end:
    /// whatever waits for one faults, so that nothing holds its memory.
    pub(super) async fn stop_coming_late(&self, id: &MachineId) {
        let coming = lock(&self.coming_late).remove(id);
        if let Some(coming) = coming {
            coming.stop.cancel();
            coming.lose().await;
        }
    }
}

impl Coming {
    /// Pages that come from `from`, of a machine with one region.
    #[cfg(test)]
    pub(super) fn of(from: NodeName, pages: Arc<dyn LatePages>) -> Self {
        Self {
            attempt: "an attempt".into(),
            from,
            pages,
            regions: Arc::new(vec![("m.memory".into(), 0, 1 << 20)]),
            stop: CancellationToken::new(),
        }
    }

    fn whole(&self) -> Vec<Run> {
        self.regions
            .iter()
            .map(|(_, at, size)| Run {
                at: *at,
                len: *size,
            })
            .collect()
    }

    /// Makes `runs` late, and says which lie in the machine's regions.
    async fn mark(&self, runs: Vec<Run>) -> anyhow::Result<Vec<Run>> {
        let (pages, regions) = (Arc::clone(&self.pages), Arc::clone(&self.regions));
        blocking(move || {
            laying::name(pages.as_ref(), &regions, &runs)?;
            Ok(runs)
        })
        .await
    }

    async fn lose(&self) {
        let (pages, regions) = (Arc::clone(&self.pages), Arc::clone(&self.regions));
        blocking(move || {
            for (region, _, _) in regions.iter() {
                if let Err(error) = pages.lost(region) {
                    tracing::warn!(%region, "what waits for pages still to come waits on: {error:#}");
                }
            }
        })
        .await;
    }
}

impl<C: Cluster, P: Processes> Hand<C, P> {
    /// Waits until the worker machine `id` moved to has every page of it, or
    /// wants none any more.
    pub(super) async fn owe_no_pages(&self, id: &MachineId) -> anyhow::Result<()> {
        let Some(mut all_came) = self.shared.owing.all_came(&id.0) else {
            return Ok(());
        };
        let attempt = self.shared.owing.attempt(&id.0).unwrap_or_default();
        let began = Instant::now();
        while !*all_came.borrow_and_update() {
            tokio::select! {
                said = all_came.changed() => {
                    if said.is_err() {
                        // Forgiven meanwhile, or owed anew.
                        let Some(anew) = self.shared.owing.all_came(&id.0) else {
                            break;
                        };
                        all_came = anew;
                    }
                }
                () = tokio::time::sleep(LOOKS) => {}
                () = self.stopping.cancelled() => {
                    bail!("this worker is stopping, and the worker the machine moved to still lacks pages of it");
                }
            }
            if self.shared.is_released(id, &attempt) {
                tracing::info!(%id, %attempt, "the cluster has that no page of the machine is owed any more");
                break;
            }
            if !self.shared.is_elsewhere(id) {
                tracing::info!(%id, %attempt, "the machine is no longer on the worker it moved to: no page of it is owed");
                break;
            }
        }
        tracing::info!(%id, %attempt, owed_ms = began.elapsed().as_millis(), "the worker the machine moved to needs nothing more of it");
        self.shared.owing.forgive(&id.0);
        Ok(())
    }
}

impl<C: Cluster, P: Processes> Shared<C, P> {
    fn is_elsewhere(&self, id: &MachineId) -> bool {
        self.parts.cluster.held().is_some()
            || self
                .parts
                .cluster
                .state()
                .machines
                .get(id)
                .is_some_and(|machine| machine.on.as_ref().is_some_and(|on| *on != self.node()))
    }
}
