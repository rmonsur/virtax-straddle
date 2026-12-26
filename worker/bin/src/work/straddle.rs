//! Starts a machine on two workers at once (Straddle).
//!
//! A machine with the label [`WITH`] runs its first processor on the worker it
//! is on, and its second on the worker the label names. The first asks the
//! second for a vmm before it takes the machine, and both make the machine's
//! key from the cluster's node key, so that no key goes over the network.

use std::net::{Ipv4Addr, TcpListener};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use virtax_vmm::share_request::Side;

use super::{Shared, guard, refused, vmm};
use crate::cluster::Cluster;
use crate::names::MachineId;
use crate::proto as wire;
use crate::state::Machine;
use crate::vmm::{Orders, Processes};

mod shape;

pub use shape::{Guest, Straddled};
use shape::{Parts, booting, fits, has_room, second_side};

/// Names the worker that runs the machine's second processor.
pub const WITH: &str = "straddle.with";
/// Where the second side listens for the first, one port for each machine.
const PORTS: std::ops::Range<u16> = 7300..7400;
const NONCE: usize = 16;
const LENDING: Duration = Duration::from_secs(20);

/// A port nothing listens on, looked for from a place that differs from one
/// machine to the next.
fn free_port(at: Ipv4Addr, from: u8) -> anyhow::Result<u16> {
    let first = usize::from(from) % PORTS.len();
    PORTS
        .cycle()
        .skip(first)
        .take(PORTS.len())
        .find(|port| TcpListener::bind((at, *port)).is_ok())
        .with_context(|| format!("no port from {PORTS:?} is free at {at}"))
}

/// The name goes into a path here.
fn is_name(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn share(id: &MachineId, side: Side, at: String, parts: Parts, key: [u8; 32]) -> vmm::ShareRequest {
    vmm::ShareRequest {
        machine: id.0.clone(),
        side: side.into(),
        at,
        lent_mib: parts.lent,
        borrow_mib: parts.borrow,
        key: key.to_vec(),
    }
}

impl<C: Cluster, P: Processes> Shared<C, P> {
    /// What a vmm is handed with machine `id`: `request` as it is for a
    /// machine on one worker; for one on two, the other worker is asked for
    /// its side first, and `orders` is told of this one.
    pub(super) async fn on_two_servers(
        &self,
        id: &MachineId,
        wanted: &Machine,
        orders: &mut Orders,
        request: vmm::TakeRequest,
    ) -> anyhow::Result<vmm::TakeRequest> {
        let Some(Straddled { with, guest }) = self.parts.cluster.straddled(id) else {
            return Ok(request);
        };
        let parts = fits(wanted)?;
        ensure!(
            with != self.node(),
            "the label {WITH} names {with}, the worker the machine is on already"
        );
        let at = self
            .parts
            .cluster
            .worker_at(&with)
            .with_context(|| format!("the cluster has no worker {with}, which {WITH} names"))?;
        let mut nonce = [0; NONCE];
        getrandom::fill(&mut nonce).context("the host gives no random bytes")?;
        let key = self.key_of(id, &nonce)?;
        let block = wanted.shape.boot.0.clone();
        let asked = wire::LendRequest {
            machine: id.0.clone(),
            cpus: wanted.shape.cpus,
            memory: wanted.shape.memory,
            block: block.clone(),
            at: at.to_string(),
            nonce: nonce.to_vec(),
        };
        let mut peer = self
            .parts
            .cluster
            .peer(&with)
            .with_context(|| format!("worker {with} cannot be reached"))?;
        let port = tokio::time::timeout(LENDING, peer.lend(asked))
            .await
            .with_context(|| format!("worker {with} does not answer"))?
            .map_err(|status| {
                anyhow::anyhow!(
                    "worker {with} does not run the machine's second side: {}",
                    status.message()
                )
            })?
            .into_inner()
            .port;
        orders
            .share(share(id, Side::First, format!("{at}:{port}"), parts, key))
            .await
            .map_err(refused("run one side of the machine"))?;
        tracing::info!(%id, %with, port, lent_mib = parts.lent, "the machine starts on two workers");
        Ok(vmm::TakeRequest {
            fittings: Some(booting(&guest, &block)),
            ..request
        })
    }

    fn key_of(&self, id: &MachineId, nonce: &[u8]) -> anyhow::Result<[u8; 32]> {
        self.parts
            .cluster
            .straddle_key(id, nonce)
            .context("the cluster has no node_key, and two servers need one to know each other")
    }

    /// Starts this worker's side of a machine another worker starts, and says
    /// at which port it waits for the first side.
    pub(super) async fn lend(&self, asked: wire::LendRequest) -> anyhow::Result<u16> {
        if self.gate.closed() {
            bail!("this worker is stopping");
        }
        ensure!(is_name(&asked.machine), "that is no machine's id");
        ensure!(
            asked.nonce.len() == NONCE,
            "a nonce has {NONCE} bytes, not {}",
            asked.nonce.len()
        );
        let at: Ipv4Addr = asked.at.parse().context("that is no address")?;
        let parts = Parts::of(asked.cpus, asked.memory)?;
        has_room(parts)?;
        let id = MachineId::from(asked.machine.as_str());
        let key = self.key_of(&id, &asked.nonce)?;
        let guest = self
            .parts
            .cluster
            .straddle_guest()
            .context("this worker has no guest for two servers")?;

        // Apart from the vmms of this worker's own machines, which it looks
        // through and ends when it does not know them.
        let directory = self.parts.paths.vmms.join("straddle");
        std::fs::create_dir_all(&directory)?;
        let socket = directory.join(format!("{id}.sock"));
        if socket.exists() {
            self.parts
                .processes
                .end(&socket, crate::vmm::ENDING)
                .await
                .context("the vmm of the machine's last start is not ended")?;
        }
        let port = free_port(at, asked.nonce[0])?;
        self.parts.processes.spawn(&socket)?;
        let taken = guard::Taken::new(
            socket,
            Arc::clone(&self.parts.processes),
            Arc::clone(&self.gate),
        );
        let mut orders = crate::vmm::connect(taken.socket()).await?;
        orders
            .share(share(&id, Side::Second, format!("{at}:{port}"), parts, key))
            .await
            .map_err(refused("run one side of the machine"))?;
        orders
            .take(second_side(&asked, &guest))
            .await
            .map_err(refused("take the machine"))?;
        tokio::spawn(run_second(id, taken, orders));
        Ok(port)
    }
}

/// The start ends only once the first side has come, and the vmm ends by
/// itself when the first side does.
async fn run_second<P: Processes>(id: MachineId, taken: guard::Taken<P>, mut orders: Orders) {
    if let Err(status) = orders.start(vmm::StartRequest::default()).await {
        tracing::error!(%id, "this worker's side of the machine does not start: {}", status.message());
        return;
    }
    let socket = taken.handed();
    tracing::info!(%id, "this worker runs its side of the machine");
    if let Ok(changes) = orders.changes(vmm::ChangesRequest::default()).await {
        let mut changes = changes.into_inner();
        while let Ok(Some(_)) = changes.message().await {}
    }
    if !crate::vmm::listened(&socket) {
        let _ = std::fs::remove_file(&socket);
        tracing::info!(%id, "this worker's side of the machine has ended");
    }
}

#[cfg(test)]
mod tests;
