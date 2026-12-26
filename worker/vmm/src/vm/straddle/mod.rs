//! Runs one machine on two servers (Straddle).
//!
//! The first server's vmm has STRADDLE_PEER set to where the second listens;
//! the second's has STRADDLE_LISTEN. The last STRADDLE_LENT_MIB of the
//! machine's memory live on the second server, and each holds at most
//! STRADDLE_BORROW_MIB of the other's at a time.
//!
//! With one processor, the second server only lends memory (`straddle-lend`).
//! With two, it is a vmm too: both make the same machine, and each runs its
//! own processor of it. The machine's devices are the first server's.

mod clock;
mod doors;
mod far;
mod processor;

use std::net::{TcpListener, TcpStream};
use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

use anyhow::Context;
use straddle::engine::{Engine, Server};
use straddle::real_memory::RealMemory;
use straddle::wire::Layout;
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

pub use doors::buses;
pub use processor::{command_line, plain_features, run, runs, wait_for_start};

const PEER: &str = "STRADDLE_PEER";
const LISTEN: &str = "STRADDLE_LISTEN";
const LENT: &str = "STRADDLE_LENT_MIB";
const BORROW: &str = "STRADDLE_BORROW_MIB";
const MIB: u64 = 1 << 20;
const PAGES_IN_MIB: usize = 256;
const BUSIEST: usize = 40;
const TELL_EVERY: Duration = Duration::from_secs(5);

type Shared = Arc<Engine<RealMemory>>;

/// The vmm runs one machine, so what it shares with the other server is one.
static SHARED: OnceLock<Shared> = OnceLock::new();

/// Which of the machine's two servers this is, if it is on two.
pub fn side() -> Option<Server> {
    if std::env::var_os(PEER).is_some() {
        return Some(Server::First);
    }
    std::env::var_os(LISTEN).map(|_| Server::Second)
}

fn shared() -> anyhow::Result<Shared> {
    SHARED
        .get()
        .cloned()
        .context("the machine's memory is not shared yet")
}

fn setting<T: FromStr<Err: std::error::Error + Send + Sync + 'static>>(
    name: &str,
) -> anyhow::Result<T> {
    std::env::var(name)
        .with_context(|| format!("{name} is not set"))?
        .parse()
        .with_context(|| format!("{name} is not a number"))
}

fn connect(server: Server) -> anyhow::Result<TcpStream> {
    match server {
        Server::First => {
            let peer = std::env::var(PEER)?;
            TcpStream::connect(&peer).with_context(|| format!("cannot reach the server {peer}"))
        }
        Server::Second => {
            let at = std::env::var(LISTEN)?;
            let listener =
                TcpListener::bind(&at).with_context(|| format!("cannot listen at {at}"))?;
            tracing::info!(at, "waiting for the machine's first server");
            Ok(listener.accept()?.0)
        }
    }
}

fn spawn(name: &str, work: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    thread::Builder::new()
        .name(format!("straddle-{name}"))
        .spawn(work)
        .map(drop)
}

/// Must come before anything is written to the memory.
pub fn attach(guest: &GuestMemoryMmap, server: Server) -> anyhow::Result<()> {
    let (lent, borrow): (u64, usize) = (setting(LENT)?, setting(BORROW)?);
    let mut regions = guest.iter();
    let (Some(region), None) = (regions.next(), regions.next()) else {
        anyhow::bail!("a machine on two servers has its memory in one piece, below 3 GiB");
    };
    let file = region
        .file_offset()
        .context("the machine's memory has no file")?
        .file()
        .try_clone()?;
    let layout = Layout::of_mib(region.len() / MIB, lent)?;
    // SAFETY: the region maps all of its file, shared, and the vmm keeps its one machine's memory mapped until it
    // exits.
    let memory = unsafe { RealMemory::over(file, region.as_ptr(), layout, server) }
        .context("cannot take over the faults of the machine's memory")?;
    let engine = Engine::start(memory, layout, server, connect(server)?)
        .context("cannot share memory with the other server")?;
    let (faults, cache, told, watched) = (
        engine.clone(),
        engine.clone(),
        engine.clone(),
        engine.clone(),
    );
    spawn("faults", move || faults.serve_faults())?;
    spawn("cache", move || {
        cache.keep_under(borrow * PAGES_IN_MIB);
    })?;
    spawn("counts", move || tell_counts(&told))?;
    // A processor stopped at a page that will never come cannot be told so:
    // without the other server the machine is lost.
    spawn("watch", move || {
        let broken = watched.until_broken();
        match (watched.left(), server) {
            (false, _) => {
                tracing::error!("{broken}");
                std::process::exit(1);
            }
            (true, Server::First) => {}
            (true, Server::Second) => {
                tell_busiest(&watched);
                tracing::info!("the machine ended on its first server");
                std::process::exit(0);
            }
        }
    })?;
    tracing::info!(
        ?server,
        lent_mib = lent,
        borrow_mib = borrow,
        "the machine's memory is on two servers"
    );
    SHARED
        .set(engine)
        .map_err(|_| anyhow::anyhow!("the vmm has a machine on two servers already"))
}

/// Tells the other server that the machine has ended.
pub fn leave() {
    let Some(engine) = SHARED.get() else { return };
    tell_busiest(engine);
    if let Err(broken) = engine.leave() {
        tracing::warn!("the other server is not told of the end: {broken}");
    }
}

/// Which pages went back and forth most: what slows the machine down.
fn tell_busiest(engine: &Shared) {
    let pages: Vec<String> = engine
        .busiest(BUSIEST)
        .into_iter()
        .map(|(page, waits)| format!("{page:#x}:{waits}"))
        .collect();
    tracing::info!("straddle busiest pages: {}", pages.join(" "));
}

fn tell_counts(engine: &Shared) {
    loop {
        thread::sleep(TELL_EVERY);
        let counts = engine.counts();
        tracing::info!(
            faults = counts.faults,
            sent = counts.pages_sent,
            received = counts.pages_received,
            borrowed_mib = engine.borrowed() / PAGES_IN_MIB,
            "straddle"
        );
    }
}
