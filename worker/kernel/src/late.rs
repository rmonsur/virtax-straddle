//! Pages of a region that are still on their way: a moved machine runs before
//! all of its memory has come, and whoever touches a page that has not waits.

use std::io;
use std::os::fd::AsRawFd;
use std::time::Duration;

use virtax_machine::Bytes;

use crate::PAGE;
use crate::abi::{self, Plain};
use crate::control::Control;
use crate::failures::{
    ArriveFailure, LateFailure, NoRoom, NoSuchRegion, PagesLost, RegionInUse, unknown,
};
use crate::names::RegionName;
use crate::pages::Pages;

/// The most runs one [`Control::awaited`] tells.
const MOST_TOLD: usize = 128;

/// What waits for pages of a region that have not come.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Awaited {
    /// The pages asked for that were not told before.
    pub runs: Vec<Pages>,
    /// How many pages have not come.
    pub left: u64,
}

impl Control {
    /// Makes pages of the region late: whoever touches one from now on waits
    /// until it arrives. Only while no vmm runs the region's machine. ABI 3.
    pub fn late(&self, region: &RegionName, runs: &[Pages]) -> io::Result<Result<(), LateFailure>> {
        let encoded: Vec<abi::Pages> = runs
            .iter()
            .map(|run| abi::Pages {
                from: run.from.0,
                size: run.size.0,
            })
            .collect();
        self.is_late(region, &encoded, abi::LATE_MARKED)
    }

    /// The pages still late never come: whatever waits for one, or touches
    /// one later, gets a bus error.
    pub fn lost(&self, region: &RegionName) -> io::Result<Result<(), LateFailure>> {
        self.is_late(region, &[], abi::LATE_LOST)
    }

    /// The pages something waits for now are all told by [`Control::awaited`]
    /// again: whoever they were told to is gone, and with it what it asked for.
    pub fn tell_again(&self, region: &RegionName) -> io::Result<Result<(), LateFailure>> {
        self.is_late(region, &[], abi::LATE_UNTOLD)
    }

    fn is_late(
        &self,
        region: &RegionName,
        runs: &[abi::Pages],
        is: u32,
    ) -> io::Result<Result<(), LateFailure>> {
        let mut argument = abi::Late::zeroed();
        argument.region = region.encode();
        argument.runs = runs.as_ptr().addr() as u64;
        argument.count = runs.len() as u64;
        argument.is = is;
        // SAFETY: the argument is the struct this ioctl takes; it points at count runs, which live through the call.
        unsafe { abi::late(self.descriptor().as_raw_fd(), &mut *argument) }?;
        let region = region.clone();
        Ok(match argument.failure {
            abi::NONE => Ok(()),
            abi::NO_SUCH_REGION => Err(LateFailure::NoSuchRegion(NoSuchRegion { region })),
            abi::REGION_IN_USE => Err(LateFailure::RegionInUse(RegionInUse { region })),
            other => return Err(unknown(other)),
        })
    }

    /// Lays `bytes` from `from` on, at the pages that are late and at no other,
    /// while the region's machine may already run.
    pub fn arrive(
        &self,
        region: &RegionName,
        from: Bytes,
        bytes: &[u8],
    ) -> io::Result<Result<(), ArriveFailure>> {
        if bytes.is_empty() {
            return Ok(Ok(()));
        }
        self.arrived(
            region,
            from,
            bytes.len() as u64,
            bytes.as_ptr().addr() as u64,
        )
    }

    /// As [`Control::arrive`], for a run of zeros.
    pub fn arrive_zeros(
        &self,
        region: &RegionName,
        pages: Pages,
    ) -> io::Result<Result<(), ArriveFailure>> {
        self.arrived(region, pages.from, pages.size.0, 0)
    }

    fn arrived(
        &self,
        region: &RegionName,
        from: Bytes,
        size: u64,
        buffer: u64,
    ) -> io::Result<Result<(), ArriveFailure>> {
        if !from.0.is_multiple_of(PAGE) || !size.is_multiple_of(PAGE) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut argument = abi::Write::zeroed();
        argument.region = region.encode();
        argument.from = from.0;
        argument.size = size;
        argument.buffer = buffer;
        // SAFETY: the argument is the struct this ioctl takes; a buffer it points at holds size bytes and lives through the call.
        unsafe { abi::arrive(self.descriptor().as_raw_fd(), &mut *argument) }?;
        let region = region.clone();
        Ok(match argument.failure {
            abi::NONE => Ok(()),
            abi::NO_SUCH_REGION => Err(ArriveFailure::NoSuchRegion(NoSuchRegion { region })),
            abi::PAGES_LOST => Err(ArriveFailure::Lost(PagesLost { region })),
            abi::NO_ROOM => Err(ArriveFailure::NoRoom(NoRoom {
                region,
                laid: Bytes(argument.written),
            })),
            other => return Err(unknown(other)),
        })
    }

    /// The late pages of the region that something waits for and that were not
    /// told before; waits for one at most `within`, and a second at most.
    pub fn awaited(
        &self,
        region: &RegionName,
        within: Duration,
    ) -> io::Result<Result<Awaited, NoSuchRegion>> {
        let mut runs = vec![abi::Pages::default(); MOST_TOLD];
        let mut argument = abi::Awaited::zeroed();
        argument.region = region.encode();
        argument.runs = runs.as_mut_ptr().addr() as u64;
        argument.capacity = runs.len() as u64;
        argument.wait_ms = u32::try_from(within.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: the argument is the struct this ioctl takes; it points at runs, which has room for capacity of them; both live through the call.
        unsafe { abi::awaited(self.descriptor().as_raw_fd(), &mut *argument) }?;
        match argument.failure {
            abi::NONE => {}
            abi::NO_SUCH_REGION => {
                return Ok(Err(NoSuchRegion {
                    region: region.clone(),
                }));
            }
            other => return Err(unknown(other)),
        }
        runs.truncate(usize::try_from(argument.count).map_err(|_| io::ErrorKind::InvalidData)?);
        Ok(Ok(Awaited {
            runs: runs.iter().map(Pages::decode).collect(),
            left: argument.left,
        }))
    }
}
