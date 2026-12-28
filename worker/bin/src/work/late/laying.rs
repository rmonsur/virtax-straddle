//! Where a page of a machine's memory lies in its regions, and laying what
//! came there.

use std::time::Duration;

use anyhow::{Context, ensure};

use super::super::module_calls::Placed;
use super::super::straight::{Run, units};
use crate::memory::late::{LatePages, NotLaid};
use crate::names::RegionName;
use crate::proto::PageChunk;

const PAGE: u64 = 4096;

/// `run` region by region: each region, where the piece starts in it, and its
/// bytes. What lies in no region is left out.
pub fn pieces(regions: &[Placed], run: Run) -> Vec<(&RegionName, Run)> {
    regions
        .iter()
        .filter_map(|(region, at, size)| {
            let start = run.at.max(*at);
            let end = (run.at + run.len).min(at + size);
            (start < end).then(|| {
                let piece = Run {
                    at: start - at,
                    len: end - start,
                };
                (region, piece)
            })
        })
        .collect()
}

/// Makes `runs` late region by region. The module says how many pages it then
/// waits for: a page it was named and does not wait for would be read as an
/// earlier round left it, so fewer than named is an error.
pub fn name(pages: &dyn LatePages, regions: &[Placed], runs: &[Run]) -> anyhow::Result<()> {
    let runs = units(runs);
    for placed in regions {
        let of_region: Vec<(u64, u64)> = runs
            .iter()
            .flat_map(|run| pieces(std::slice::from_ref(placed), *run))
            .map(|(_, piece)| (piece.at, piece.len))
            .collect();
        if of_region.is_empty() {
            continue;
        }
        let region = &placed.0;
        pages.late(region, &of_region)?;
        let left = pages
            .awaited(region, Duration::ZERO)?
            .with_context(|| format!("{region} is gone"))?
            .left;
        let named = of_region.iter().map(|(_, len)| len).sum::<u64>() / PAGE;
        ensure!(
            left >= named,
            "{named} pages of {region} were named late, and the host module waits for {left}"
        );
    }
    Ok(())
}

/// Lays what `chunk` carries and says how many bytes of the machine's memory
/// that was.
pub fn lay(pages: &dyn LatePages, regions: &[Placed], chunk: &PageChunk) -> Result<u64, NotLaid> {
    if chunk.runs.is_empty() {
        let zeros = chunk.data.is_empty();
        let len = match zeros {
            true => chunk.zeros,
            false => chunk.data.len() as u64,
        };
        let run = Run { at: chunk.at, len };
        lay_run(pages, regions, run, (!zeros).then_some(&chunk.data))?;
        return Ok(len);
    }
    let mut data = chunk.data.as_ref();
    let mut laid = 0;
    for run in &chunk.runs {
        let placed = Run {
            at: run.at,
            len: run.len,
        };
        if run.zeros {
            lay_run(pages, regions, placed, None)?;
        } else {
            let len = usize::try_from(run.len).map_err(anyhow::Error::from)?;
            let (bytes, rest) = data
                .split_at_checked(len)
                .ok_or_else(|| anyhow::anyhow!("a chunk has less data than its runs name"))?;
            lay_run(pages, regions, placed, Some(bytes))?;
            data = rest;
        }
        laid += run.len;
    }
    Ok(laid)
}

fn lay_run(
    pages: &dyn LatePages,
    regions: &[Placed],
    run: Run,
    data: Option<&[u8]>,
) -> Result<(), NotLaid> {
    let mut done = 0;
    for (region, piece) in pieces(regions, run) {
        let Some(bytes) = data else {
            pages.arrive_zeros(region, piece.at, piece.len)?;
            continue;
        };
        let end = done + usize::try_from(piece.len).map_err(anyhow::Error::from)?;
        pages.arrive(region, piece.at, &bytes[done..end])?;
        done = end;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
