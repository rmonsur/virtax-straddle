//! Pages of a machine's memory that come after it runs, through the host
//! module: whoever touches one that has not come waits until it does.

use std::time::Duration;

use anyhow::Context;
use virtax_host_module as module;
use virtax_machine::Bytes;

use super::{control, region_name};
use crate::names::RegionName;

/// The first ABI of the host module that knows late pages.
const LATE_SINCE: u32 = 3;

/// What waits for pages of a region that have not come.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Awaited {
    /// The pages asked for that were not told before: runs of (start in the
    /// region, bytes).
    pub runs: Vec<(u64, u64)>,
    /// How many pages have not come.
    pub left: u64,
}

/// Why a page that came was not laid.
#[derive(Debug, thiserror::Error)]
pub enum NotLaid {
    /// The region is gone, or its late pages were given up: nothing waits for
    /// them any more.
    #[error("nothing waits for the pages of {0} any more")]
    Over(RegionName),
    #[error(transparent)]
    Failed(#[from] anyhow::Error),
}

/// The late pages of regions.
pub trait LatePages: Send + Sync {
    /// Makes `runs` of `region` late, before its machine runs.
    fn late(&self, region: &RegionName, runs: &[(u64, u64)]) -> anyhow::Result<()>;

    /// Gives up the pages of `region` still late: whoever touches one faults.
    fn lost(&self, region: &RegionName) -> anyhow::Result<()>;

    /// What waits for pages of `region` is told anew by [`LatePages::awaited`],
    /// though the worker before this one was told.
    fn tell_again(&self, region: &RegionName) -> anyhow::Result<()>;

    /// Lays `bytes` at `from`, at the pages still late and at no other.
    fn arrive(&self, region: &RegionName, from: u64, bytes: &[u8]) -> Result<(), NotLaid>;

    /// As [`LatePages::arrive`], for `len` bytes of zeros.
    fn arrive_zeros(&self, region: &RegionName, from: u64, len: u64) -> Result<(), NotLaid>;

    /// What waits for pages of `region`, waiting at most `within` for
    /// something to; `None` once the region is gone.
    fn awaited(&self, region: &RegionName, within: Duration) -> anyhow::Result<Option<Awaited>>;
}

/// Takes a memory to lay a coming machine's pages into it through a mapping.
/// A module that knows late pages makes none in a sealed memory, which a vmm
/// may run, so there the take is open.
pub(super) fn take_to_lay(
    memory: &module::MemoryName,
) -> std::io::Result<Result<module::Memory, module::NoSuchMemory>> {
    match module::known_abi()? {
        Some(abi) if abi >= LATE_SINCE => module::Memory::take_open(memory),
        _ => module::Memory::take(memory),
    }
}

/// The late pages of the host module, from ABI 3 on.
pub struct OfTheModule(module::Control);

impl OfTheModule {
    /// None when the loaded module knows no late pages.
    pub fn open() -> anyhow::Result<Option<Self>> {
        match module::known_abi().context("the host module does not say its ABI")? {
            Some(abi) if abi >= LATE_SINCE => Ok(Some(Self(control()?))),
            _ => Ok(None),
        }
    }
}

fn arrived(
    region: &RegionName,
    laid: std::io::Result<Result<(), module::ArriveFailure>>,
) -> Result<(), NotLaid> {
    match laid.with_context(|| format!("pages that came are not laid into {region}"))? {
        Ok(()) => Ok(()),
        Err(module::ArriveFailure::NoSuchRegion(_) | module::ArriveFailure::Lost(_)) => {
            Err(NotLaid::Over(region.clone()))
        }
        Err(module::ArriveFailure::NoRoom(_)) => Err(NotLaid::Failed(super::PutAwayFull.into())),
    }
}

impl LatePages for OfTheModule {
    fn late(&self, region: &RegionName, runs: &[(u64, u64)]) -> anyhow::Result<()> {
        let runs: Vec<module::Pages> = runs
            .iter()
            .map(|(from, size)| module::Pages {
                from: Bytes(*from),
                size: Bytes(*size),
            })
            .collect();
        self.0
            .late(&region_name(region)?, &runs)?
            .map_err(|failure| anyhow::anyhow!("the pages of {region} are not late: {failure}"))
    }

    fn lost(&self, region: &RegionName) -> anyhow::Result<()> {
        match self.0.lost(&region_name(region)?)? {
            Ok(()) | Err(module::LateFailure::NoSuchRegion(_)) => Ok(()),
            Err(failure) => anyhow::bail!("the pages of {region} are not given up: {failure}"),
        }
    }

    fn tell_again(&self, region: &RegionName) -> anyhow::Result<()> {
        match self.0.tell_again(&region_name(region)?)? {
            Ok(()) | Err(module::LateFailure::NoSuchRegion(_)) => Ok(()),
            Err(failure) => anyhow::bail!("what waits for {region} is not told anew: {failure}"),
        }
    }

    fn arrive(&self, region: &RegionName, from: u64, bytes: &[u8]) -> Result<(), NotLaid> {
        arrived(
            region,
            self.0.arrive(&region_name(region)?, Bytes(from), bytes),
        )
    }

    fn arrive_zeros(&self, region: &RegionName, from: u64, len: u64) -> Result<(), NotLaid> {
        let pages = module::Pages {
            from: Bytes(from),
            size: Bytes(len),
        };
        arrived(region, self.0.arrive_zeros(&region_name(region)?, pages))
    }

    fn awaited(&self, region: &RegionName, within: Duration) -> anyhow::Result<Option<Awaited>> {
        Ok(self
            .0
            .awaited(&region_name(region)?, within)?
            .ok()
            .map(|awaited| Awaited {
                runs: awaited
                    .runs
                    .iter()
                    .map(|run| (run.from.0, run.size.0))
                    .collect(),
                left: awaited.left,
            }))
    }
}
