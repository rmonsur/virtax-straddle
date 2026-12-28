use std::sync::Mutex;

use super::*;
use crate::memory::late::Awaited;

/// A module that takes at most `most` runs of a call and says nothing of the
/// rest.
struct TakesAtMost {
    most: usize,
    late: Mutex<u64>,
}

impl TakesAtMost {
    fn new(most: usize) -> Self {
        Self {
            most,
            late: Mutex::new(0),
        }
    }
}

impl LatePages for TakesAtMost {
    fn late(&self, _: &RegionName, runs: &[(u64, u64)]) -> anyhow::Result<()> {
        let taken: u64 = runs.iter().take(self.most).map(|(_, len)| len / PAGE).sum();
        *self.late.lock().unwrap() = taken;
        Ok(())
    }

    fn lost(&self, _: &RegionName) -> anyhow::Result<()> {
        Ok(())
    }

    fn tell_again(&self, _: &RegionName) -> anyhow::Result<()> {
        Ok(())
    }

    fn arrive(&self, _: &RegionName, _: u64, _: &[u8]) -> Result<(), NotLaid> {
        Ok(())
    }

    fn arrive_zeros(&self, _: &RegionName, _: u64, _: u64) -> Result<(), NotLaid> {
        Ok(())
    }

    fn awaited(&self, _: &RegionName, _: Duration) -> anyhow::Result<Option<Awaited>> {
        Ok(Some(Awaited {
            runs: Vec::new(),
            left: *self.late.lock().unwrap(),
        }))
    }
}

fn every_second_page(count: u64) -> Vec<Run> {
    (0..count)
        .map(|page| Run {
            at: page * 2 * PAGE,
            len: PAGE,
        })
        .collect()
}

fn one_region() -> Vec<Placed> {
    vec![(RegionName::from("region-1"), 0, 1024 * PAGE)]
}

#[test]
fn a_page_named_late_that_the_module_does_not_wait_for_is_an_error() {
    let runs = every_second_page(200);
    let error = name(&TakesAtMost::new(128), &one_region(), &runs).unwrap_err();
    assert!(error.to_string().contains("200 pages"), "{error:#}");
}

#[test]
fn a_page_named_twice_is_waited_for_once() {
    let runs = [every_second_page(200), every_second_page(100)].concat();
    name(&TakesAtMost::new(usize::MAX), &one_region(), &runs).unwrap();
}
