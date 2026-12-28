//! Runs one machine on two servers (Straddle).
//!
//! The order `Share`, before `Take`, makes a vmm one side of such a machine.
//! The last part of the machine's memory lives on the second server, and each
//! holds only so much of the other's at a time.
//!
//! With one processor, the second server only lends memory (`straddle-lend`).
//! With two, it is a vmm too: both make the same machine, and each runs its
//! own processor of it. The machine's devices are the first server's.

mod clock;
mod doors;
mod far;
mod near;
mod processor;
mod sides;

use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

use anyhow::Context;
use straddle::ending::Over;
use straddle::engine::{Engine, Server};
use straddle::real_memory::RealMemory;
use straddle::wire::Layout;
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

pub use doors::{buses, interrupts_elsewhere};
pub use near::near_memory;
pub use processor::{before_run, command_line, plain_features, run, runs, wait_for_start};
pub use sides::{share, side};

const MIB: u64 = 1 << 20;
const PAGES_IN_MIB: usize = 256;
const BUSIEST: usize = 40;
const TELL_EVERY: Duration = Duration::from_secs(5);

type Shared = Arc<Engine<RealMemory>>;

/// The vmm runs one machine, so what it shares with the other server is one.
/// The sharing goes on until the vmm ends, so the memory stays that long too,
/// also when the machine is stopped before.
static SHARED: OnceLock<(Shared, GuestMemoryMmap)> = OnceLock::new();

fn shared() -> anyhow::Result<Shared> {
    SHARED
        .get()
        .map(|(engine, _)| engine.clone())
        .context("the machine's memory is not shared yet")
}

fn spawn(name: &str, work: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    thread::Builder::new()
        .name(format!("straddle-{name}"))
        .spawn(work)
        .map(drop)
}

/// Must come before anything is written to the memory.
pub fn attach(guest: &GuestMemoryMmap) -> anyhow::Result<()> {
    let side = sides::ordered().context("this vmm is no side of a machine on two servers")?;
    let (server, lent, borrow) = (side.server, side.lent_mib, side.borrow_mib);
    anyhow::ensure!(
        SHARED.get().is_none(),
        "a machine on two servers does not start again in the same vmm"
    );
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
    // SAFETY: the region maps all of its file, shared. Nothing uses it from here before the engine has started, and
    // from then on SHARED keeps it mapped until the vmm exits.
    let memory = unsafe { RealMemory::over(file, region.as_ptr(), layout, server) }
        .context("cannot take over the faults of the machine's memory")?;
    let engine = Engine::start(memory, layout, server, side.meet()?)
        .context("cannot share memory with the other server")?;
    SHARED
        .set((engine.clone(), guest.clone()))
        .map_err(|_| anyhow::anyhow!("the vmm has a machine on two servers already"))?;
    go_on_sharing(&engine, server, borrow * PAGES_IN_MIB)?;
    tracing::info!(
        ?server,
        lent_mib = lent,
        borrow_mib = borrow,
        "the machine's memory is on two servers"
    );
    Ok(())
}

fn go_on_sharing(engine: &Shared, server: Server, most_borrowed: usize) -> std::io::Result<()> {
    let started = |name, work: fn(&Shared, Server, usize)| {
        let engine = engine.clone();
        spawn(name, move || work(&engine, server, most_borrowed))
    };
    // Whatever ends one of these ends the sharing, which `watch` hears of.
    started("faults", |engine, _, _| engine.serve_faults())?;
    started("cache", |engine, _, most| drop(engine.keep_under(most)))?;
    started("counts", |engine, _, _| tell_counts(engine))?;
    started("watch", |engine, server, _| watch(engine, server))
}

/// Ends this vmm once its side is no use any more. A processor stopped at a
/// page that will never come cannot be told so: without the other server the
/// machine is lost.
fn watch(engine: &Shared, server: Server) {
    let code = match (engine.until_over(), server) {
        (Over::PeerLeft, Server::Second) => {
            tracing::info!("the machine ended on its first server");
            0
        }
        (Over::PeerLeft, Server::First) if !engine.left_by_us() => {
            tracing::error!("the machine's processor on the second server has ended");
            1
        }
        (Over::Broken(broken), _) if !engine.left_by_us() => {
            tracing::error!("{broken}");
            1
        }
        // The vmm tells its worker how the machine ended, and goes with it.
        (_, Server::First) => return,
        (_, Server::Second) => 1,
    };
    std::process::exit(code)
}

/// Tells the other server that the machine has ended here, however it did.
pub fn leave() {
    let Some((engine, _)) = SHARED.get() else {
        return;
    };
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
