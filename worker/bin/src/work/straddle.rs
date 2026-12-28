//! Starts a machine on two workers at once (Straddle).
//!
//! A machine with the label [`WITH`] runs its first processor on the worker it
//! is on, and its second on the other worker the label names. The first asks the
//! second for a vmm before it takes the machine, and both make the machine's
//! key from the cluster's node key, so that no key goes over the network.

use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use virtax_vmm::share_request::Side;

use super::{Shared, guard, refused, vmm};
use crate::cluster::Cluster;
use crate::names::{MachineId, NodeName};
use crate::proto as wire;
use crate::state::Machine;
use crate::vmm::{Orders, Processes};

mod shape;

pub use shape::{Guest, Straddled};
use shape::{Parts, disk_file, fits, has_room, one_side};

/// Names the machine's workers, with commas between them. The cluster may start
/// a machine again on another worker than before, so both are named.
pub const WITH: &str = "straddle.with";
/// Names the file under [`DISKS`] that is the machine's disk, on the worker
/// its first processor runs on. The file is that worker's alone.
pub const DISK: &str = "straddle.disk";
const DISKS: &str = "/var/lib/virtax/straddle";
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

/// The first of the workers in `label` that is not `this` one.
fn other_than(this: &NodeName, label: &str) -> anyhow::Result<NodeName> {
    label
        .split(',')
        .map(|name| NodeName::from(name.trim()))
        .find(|name| name != this)
        .with_context(|| {
            format!("the label {WITH} names only {this}, the worker the machine is on already")
        })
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
        let Some(Straddled { with, guest, disk }) = self.parts.cluster.straddled(id) else {
            return Ok(request);
        };
        let parts = fits(wanted)?;
        let with = other_than(&self.node(), &with)?;
        let at = self
            .parts
            .cluster
            .worker_at(&with)
            .with_context(|| format!("the cluster has no worker {with}, which {WITH} names"))?;
        let mut nonce = [0; NONCE];
        getrandom::fill(&mut nonce).context("the host gives no random bytes")?;
        let key = self.key_of(id, &nonce)?;
        let asked = wire::LendRequest {
            machine: id.0.clone(),
            cpus: wanted.shape.cpus,
            memory: wanted.shape.memory,
            block: wanted.shape.boot.0.clone(),
            at: at.to_string(),
            nonce: nonce.to_vec(),
        };
        let port = self.borrow_from(&with, asked.clone()).await?;
        orders
            .share(share(id, Side::First, format!("{at}:{port}"), parts, key))
            .await
            .map_err(refused("run one side of the machine"))?;
        tracing::info!(%id, %with, port, lent_mib = parts.lent, "the machine starts on two workers");
        let disk = disk
            .map(|name| disk_file(Path::new(DISKS), &name))
            .transpose()?;
        Ok(one_side(&asked, &guest, disk.as_deref()))
    }

    /// Has the worker `with` start the machine's second side, and gives the
    /// port that side waits at.
    async fn borrow_from(&self, with: &NodeName, asked: wire::LendRequest) -> anyhow::Result<u32> {
        let mut peer = self
            .parts
            .cluster
            .peer(with)
            .with_context(|| format!("worker {with} cannot be reached"))?;
        let answer = tokio::time::timeout(LENDING, peer.lend(asked))
            .await
            .with_context(|| format!("worker {with} does not answer"))?
            .map_err(|status| {
                anyhow::anyhow!(
                    "worker {with} does not run the machine's second side: {}",
                    status.message()
                )
            })?;
        Ok(answer.into_inner().port)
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
        let port = free_port(at, asked.nonce[0])?;
        let taken = self.vmm_for_second(&id).await?;
        let mut orders = crate::vmm::connect(taken.socket()).await?;
        orders
            .share(share(&id, Side::Second, format!("{at}:{port}"), parts, key))
            .await
            .map_err(refused("run one side of the machine"))?;
        orders
            .take(one_side(&asked, &guest, None))
            .await
            .map_err(refused("take the machine"))?;
        tokio::spawn(run_second(id, taken, orders));
        Ok(port)
    }

    /// Apart from the vmms of this worker's own machines, which it looks
    /// through and ends when it does not know them.
    async fn vmm_for_second(&self, id: &MachineId) -> anyhow::Result<guard::Taken<P>> {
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
        self.parts.processes.spawn(&socket)?;
        Ok(guard::Taken::new(
            socket,
            Arc::clone(&self.parts.processes),
            Arc::clone(&self.gate),
        ))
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
