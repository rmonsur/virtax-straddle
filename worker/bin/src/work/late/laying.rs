//! Where a page of a machine's memory lies in its regions, and laying what
//! came there.

use super::super::module_calls::Placed;
use super::super::straight::Run;
use crate::memory::late::{LatePages, NotLaid};
use crate::names::RegionName;
use crate::proto::PageChunk;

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
