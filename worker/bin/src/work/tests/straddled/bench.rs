//! Two workers in one process, the first of which reaches the second.

use std::net::Ipv4Addr;

use super::super::super::straddle::{Guest, Straddled};
use super::super::*;

const GIB: u64 = 1 << 30;
const NONCE: [u8; 16] = [3; 16];
const HERE: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// A worker of two. The first reaches the second at `other`.
pub(super) struct Half {
    local: Arc<Local>,
    other: Option<PathBuf>,
    has_key: bool,
}

impl Half {
    fn guest() -> Guest {
        Guest::beside(Path::new("/guest/bzImage"))
    }
}

impl Cluster for Half {
    fn node(&self) -> &NodeName {
        self.local.node()
    }

    fn state(&self) -> Arc<State> {
        self.local.state()
    }

    fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.local.changes()
    }

    fn position(&self) -> u64 {
        self.local.position()
    }

    fn register(&self, change: Change) {
        self.local.register(change);
    }

    async fn decide(&self, change: Change) -> Result<(), String> {
        self.local.decide(change).await
    }

    async fn grant(
        &self,
        layer: &crate::state::AnyLayer,
    ) -> Result<crate::state::Placed, crate::state::Refused> {
        self.local.grant(layer).await
    }

    async fn usage(&self, usage: virtax_cluster::Usage) {
        self.local.usage(usage).await;
    }

    fn worker_at(&self, _worker: &NodeName) -> Option<Ipv4Addr> {
        Some(HERE)
    }

    fn peer(&self, _worker: &NodeName) -> Option<crate::peers::Client> {
        let traced = virtax_program::telemetry::grpc::traced_channel(
            virtax_program::unix_channel(self.other.clone()?),
            crate::proto::METHODS,
            virtax_program::telemetry::grpc::always_traced,
        );
        Some(
            crate::proto::workers_client::WorkersClient::with_interceptor(
                traced,
                virtax_cluster::proof::NodeProof::default().carry(),
            ),
        )
    }

    fn straddled(&self, _machine: &MachineId) -> Option<Straddled> {
        self.other.as_ref().map(|_| Straddled {
            disk: None,
            with: "worker-0,worker-1".into(),
            guest: Self::guest(),
        })
    }

    fn straddle_guest(&self) -> Option<Guest> {
        Some(Self::guest())
    }

    fn straddle_key(&self, machine: &MachineId, nonce: &[u8]) -> Option<[u8; 32]> {
        let first = machine.0.len() as u8;
        self.has_key
            .then(|| std::array::from_fn(|at| first ^ nonce[at % nonce.len()]))
    }
}

pub(super) fn worker(
    directory: &Path,
    name: &str,
    other: Option<PathBuf>,
    has_key: bool,
) -> (Worker<Half, FakeProcesses>, Arc<FakeProcesses>, Arc<Local>) {
    let directory = directory.join(name);
    std::fs::create_dir(&directory).unwrap();
    let record = directory.join("record.json");
    let made = || State::new(4 * GIB, Vec::new());
    let local = Arc::new(Local::open(name.into(), record, made).unwrap());
    let processes = Arc::new(FakeProcesses::default());
    let worker = Worker::new(Parts {
        cluster: Arc::new(Half {
            local: local.clone(),
            other,
            has_key,
        }),
        link: Link::open(directory.join("nobody.sock"), local.clone()),
        memory: Arc::new(FakeMemory::default()),
        processes: processes.clone(),
        paths: Paths {
            vmm: "virtax-vmm".into(),
            vmms: directory.join("vmm"),
            blocks: directory.join("blocks.sock"),
            held: directory.join("held.json"),
            taps: "vx".into(),
        },
        spare: 0,
        sockets: Sockets::default(),
        maker: None,
        network: None,
        nets: nets(),
    })
    .unwrap();
    (worker, processes, local)
}

/// Serves what other workers ask of `shared`, but only the lending.
pub(super) fn lends(shared: Arc<Shared<Half, FakeProcesses>>, at: PathBuf) {
    let (peers, mut asked) = crate::peers::peers();
    let workers = crate::proto::workers_server::WorkersServer::new(peers);
    tokio::spawn(async move {
        virtax_program::serve_unix(
            tonic::transport::Server::builder().add_service(workers),
            &at,
            CancellationToken::new(),
        )
        .await
    });
    tokio::spawn(async move {
        while let Some(asking) = asked.recv().await {
            if let crate::peers::Asked::Lend { request, lent } = asking.asked {
                let done = shared.lend(request).await;
                let _ = lent.send(done.map_err(|error| format!("{error:#}")));
            }
            let _ = asking.answer.send(Ok(()));
        }
    });
}

pub(super) fn asked() -> crate::proto::LendRequest {
    crate::proto::LendRequest {
        machine: "m".into(),
        cpus: 2,
        memory: GIB,
        block: "root".into(),
        at: HERE.to_string(),
        nonce: NONCE.to_vec(),
    }
}

pub(super) fn machine(cpus: u32) -> Machine {
    let made = serde_json::json!({
        "shape": { "cpus": cpus, "memory": GIB, "boot": "root", "nets": [] },
        "boot": { "kernel": "/kernel", "command_line": "" },
        "disks": [{ "name": "root", "volume": "m.root" }],
        "on": "worker-0",
        "phase": "stopped",
        "wanted": "running",
        "from": null,
    });
    serde_json::from_value(made).expect("a machine")
}

/// Every side the vmms of `processes` were made, and the machine each holds.
pub(super) fn sides(
    processes: &FakeProcesses,
) -> Vec<(vmm::ShareRequest, Option<machine::Machine>)> {
    let running = processes.running.lock().unwrap();
    running
        .values()
        .flat_map(|(_, vmm)| {
            let held = vmm.0.lock().unwrap();
            let holds = held.holding.as_ref().map(|(machine, _)| machine.clone());
            let sides = held.sides.clone();
            sides.into_iter().map(move |side| (side, holds.clone()))
        })
        .collect()
}

pub(super) async fn vmm_of(processes: &FakeProcesses, directory: &Path) -> Orders {
    let socket = directory.join("first.sock");
    processes.spawn(&socket).unwrap();
    crate::vmm::connect(&socket).await.unwrap()
}
