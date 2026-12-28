//! What is still to be asked for, and in which order: what follows the pages
//! the machine waited for last comes first, since it likely wants that next.
//! Each page is handed out once.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use super::super::super::straight::{Run, units};

/// What one call carries. With the calls that run at once it keeps a fast
/// connection busy, and leaves little ahead of a page the machine waits for
/// on a slow one.
pub const BATCH: u64 = 256 << 10;
/// The most runs of one call, scattered pages among them.
pub const BATCH_RUNS: usize = 256;
/// Asked for around a page the machine waits for.
pub const AROUND: u64 = 64 << 10;
/// How many places the machine waited at are followed at once: about one for
/// each program that goes through its memory.
const MOST_FOLLOWED: usize = 16;
/// How far on from such a place what is left is still what the machine likely
/// wants next.
const NEAR: u64 = 1 << 20;

#[derive(Default)]
pub struct Rest {
    /// The runs nobody asked for yet: where each starts, and its bytes.
    left: BTreeMap<u64, u64>,
    /// Where to go on, the next one first.
    followed: VecDeque<u64>,
    /// The calls under way for pages the machine waits for.
    apart: usize,
}

impl Rest {
    pub fn of(runs: &[Run]) -> Self {
        Self {
            left: units(runs).iter().map(|run| (run.at, run.len)).collect(),
            ..Self::default()
        }
    }

    /// Goes on with `runs`, which are asked for again.
    pub fn again(&mut self, runs: &[Run]) {
        self.left = Self::of(runs).left;
        self.followed.clear();
    }

    /// The next batch; none once all was handed out.
    pub fn next(&mut self) -> Option<Vec<Run>> {
        while let Some(at) = self.followed.pop_front() {
            let batch = self.batch(at, NEAR);
            if let Some(last) = batch.last() {
                self.followed.push_back(last.at + last.len);
                return Some(batch);
            }
        }
        let batch = self.batch(0, u64::MAX);
        (!batch.is_empty()).then_some(batch)
    }

    /// Takes out a batch from `at` on, over gaps shorter than `near`.
    fn batch(&mut self, mut at: u64, near: u64) -> Vec<Run> {
        let mut batch = Vec::new();
        let mut bytes = 0;
        while bytes < BATCH && batch.len() < BATCH_RUNS {
            let Some(start) = self.first_from(at) else {
                break;
            };
            if start - at >= near {
                break;
            }
            for run in self.take(start, start + (BATCH - bytes)) {
                bytes += run.len;
                at = run.at + run.len;
                batch.push(run);
            }
        }
        batch
    }

    /// Where the first page left from `at` on is.
    fn first_from(&self, at: u64) -> Option<u64> {
        let before = self.left.range(..=at).next_back();
        if before.is_some_and(|(from, len)| from + len > at) {
            return Some(at);
        }
        self.left.range(at..).next().map(|(from, _)| *from)
    }

    /// The machine waits for pages of `runs`: what of them nobody asked for
    /// yet, to be asked for apart from the rest, which goes on after them.
    /// What was asked for already is on its way.
    pub fn waited_for(&mut self, runs: &[Run]) -> Vec<Run> {
        let mut wanted = Vec::new();
        for run in runs {
            let end = run.at + run.len;
            wanted.extend(self.take(run.at, end));
            let ahead = end..end + NEAR;
            if !self.followed.iter().any(|at| ahead.contains(at)) {
                self.followed.push_front(end);
            }
        }
        self.followed.truncate(MOST_FOLLOWED);
        wanted
    }

    pub fn is_any_apart(&self) -> bool {
        self.apart > 0
    }

    /// Takes out what is left from `from` to `to`.
    fn take(&mut self, from: u64, to: u64) -> Vec<Run> {
        let over: Vec<(u64, u64)> = self
            .left
            .range(..to)
            .rev()
            .take_while(|(at, len)| **at + **len > from)
            .map(|(at, len)| (*at, *len))
            .collect();
        let mut taken = Vec::new();
        for (at, len) in over.into_iter().rev() {
            let (start, end) = (at.max(from), (at + len).min(to));
            self.left.remove(&at);
            if at < start {
                self.left.insert(at, start - at);
            }
            if end < at + len {
                self.left.insert(end, at + len - end);
            }
            taken.push(Run {
                at: start,
                len: end - start,
            });
        }
        taken
    }
}

/// A call under way for pages the machine waits for. It counts as one until it
/// is dropped, however it ends: a task that is dropped half way too.
pub struct Apart(Arc<Mutex<Rest>>);

impl Apart {
    pub fn begins(rest: &Arc<Mutex<Rest>>) -> Self {
        rest.lock().unwrap_or_else(PoisonError::into_inner).apart += 1;
        Self(Arc::clone(rest))
    }
}

impl Drop for Apart {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).apart -= 1;
    }
}

/// What is asked for when something waits for `runs` of a region that starts
/// at `at` of the machine's memory: the pages around each, once.
pub fn around(runs: &[(u64, u64)], at: u64, size: u64) -> Vec<Run> {
    let wide: Vec<Run> = runs
        .iter()
        .map(|(from, len)| {
            let start = from / AROUND * AROUND;
            let end = (from + len).next_multiple_of(AROUND).min(size);
            Run {
                at: at + start,
                len: end.saturating_sub(start).next_multiple_of(super::PAGE),
            }
        })
        .collect();
    units(&wide)
}

#[cfg(test)]
mod tests;
