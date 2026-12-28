//! What the machine waits for, asked for ahead of the rest.

use std::time::{Duration, Instant};

use tokio::task::JoinSet;

use super::Puller;
use super::rest::{Apart, around};

/// How long the host module waits for something to be asked for.
const LISTENS: Duration = Duration::from_millis(250);

impl Puller {
    /// Asks for the pages the machine waits for as the host module tells
    /// them, on a connection apart from the rest.
    pub(super) fn listen(&self) -> JoinSet<()> {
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
            let told = super::super::super::blocking(move || {
                let (region, at, size) = &this.regions[index];
                let awaited = this.pages.awaited(region, LISTENS)?;
                anyhow::Ok(awaited.map(|awaited| (around(&awaited.runs, *at, *size), awaited.left)))
            })
            .await;
            match told {
                Ok(Some((_, 0)) | None) => return,
                Ok(Some((runs, _))) if runs.is_empty() => {}
                Ok(Some((runs, _))) => {
                    self.count(|pulled| pulled.waited += 1);
                    // Before the pages are taken out of the rest, so that they
                    // are always in one or the other.
                    let apart = Apart::begins(&self.rest);
                    let runs = self.rest().waited_for(&runs);
                    if runs.is_empty() {
                        continue;
                    }
                    let (this, mut peer, told) = (self.clone(), peer.clone(), Instant::now());
                    fetching.spawn(async move {
                        let _apart = apart;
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
}
