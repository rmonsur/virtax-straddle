//! The puller against the real service of the other worker, over a socket.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use super::super::*;
use crate::memory::PagesOut;
use crate::memory::late::Awaited;
use crate::names::RegionName;
use crate::work::late::owing::Owing;

const MACHINE: &str = "m";
const ATTEMPT: &str = "m-1";
const PAGES: u64 = 2048;
/// The second region lies above a hole, as memory above 4 GiB does.
const HIGH: u64 = 1 << 32;
const TIMELY: Duration = Duration::from_secs(20);

/// The byte every byte of a page holds, zeros for some.
fn numbered(at: u64) -> u8 {
    (at / PAGE % 7) as u8
}

/// The memory the machine left behind, whose first reads fail.
struct LeftBehind {
    failing: AtomicU64,
}

impl PagesOut for LeftBehind {
    fn read(&self, at: u64, into: &mut [u8]) -> anyhow::Result<()> {
        let fails = self
            .failing
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(1)
            });
        anyhow::ensure!(fails.is_err(), "a read that fails");
        for (index, page) in into.chunks_mut(PAGE as usize).enumerate() {
            page.fill(numbered(at + index as u64 * PAGE));
        }
        Ok(())
    }
}

/// The host module of the worker the machine moved to.
#[derive(Default)]
struct Here {
    /// What each late page came as, by region and page; none before it came.
    late: Mutex<BTreeMap<(RegionName, u64), Option<u8>>>,
    waited_for: Mutex<Vec<(RegionName, u64)>>,
    told: Mutex<Vec<(RegionName, u64)>>,
    lost: AtomicU64,
}

impl Here {
    fn came(&self, region: &RegionName, from: u64, bytes: impl Iterator<Item = u8>) {
        let mut late = self.late.lock().unwrap();
        for (index, byte) in bytes.enumerate() {
            if let Some(page) = late.get_mut(&(region.clone(), from / PAGE + index as u64)) {
                page.get_or_insert(byte);
            }
        }
    }
}

impl LatePages for Here {
    fn late(&self, _: &RegionName, _: &[(u64, u64)]) -> anyhow::Result<()> {
        Ok(())
    }

    fn lost(&self, _: &RegionName) -> anyhow::Result<()> {
        self.lost.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn tell_again(&self, _: &RegionName) -> anyhow::Result<()> {
        let told = std::mem::take(&mut *self.told.lock().unwrap());
        self.waited_for.lock().unwrap().extend(told);
        Ok(())
    }

    fn arrive(&self, region: &RegionName, from: u64, bytes: &[u8]) -> Result<(), NotLaid> {
        self.came(
            region,
            from,
            bytes.chunks(PAGE as usize).map(|page| page[0]),
        );
        Ok(())
    }

    fn arrive_zeros(&self, region: &RegionName, from: u64, len: u64) -> Result<(), NotLaid> {
        self.came(region, from, (0..len / PAGE).map(|_| 0));
        Ok(())
    }

    fn awaited(&self, region: &RegionName, within: Duration) -> anyhow::Result<Option<Awaited>> {
        std::thread::sleep(within.min(Duration::from_millis(1)));
        let late = self.late.lock().unwrap();
        let left = late
            .iter()
            .filter(|((of, _), came)| of == region && came.is_none())
            .count() as u64;
        let mut waited_for = self.waited_for.lock().unwrap();
        let (told, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut *waited_for)
            .into_iter()
            .partition(|(of, _)| of == region);
        *waited_for = kept;
        self.told.lock().unwrap().extend(told.iter().cloned());
        Ok(Some(Awaited {
            runs: told
                .into_iter()
                .map(|(_, page): (RegionName, u64)| (page * PAGE, PAGE))
                .collect(),
            left,
        }))
    }
}

struct Bench {
    _directory: tempfile::TempDir,
    owing: Owing,
    here: Arc<Here>,
    puller: Puller,
    stop: CancellationToken,
}

impl Drop for Bench {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

fn client(socket: &std::path::Path) -> Client {
    let traced = virtax_program::telemetry::grpc::traced_channel(
        virtax_program::unix_channel(socket.to_owned()),
        crate::proto::METHODS,
        virtax_program::telemetry::grpc::always_traced,
    );
    crate::proto::workers_client::WorkersClient::with_interceptor(
        traced,
        virtax_cluster::proof::NodeProof::default().carry(),
    )
}

fn bench() -> Bench {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("workers.sock");
    let (peers, asked) = crate::peers::peers();
    let owing = peers.owing();
    owing.knows_all();
    let stop = CancellationToken::new();
    let (at, stopped) = (socket.clone(), stop.clone());
    tokio::spawn(async move {
        let _asked = asked;
        virtax_program::serve_unix(
            tonic::transport::Server::builder()
                .add_service(crate::proto::workers_server::WorkersServer::new(peers)),
            &at,
            stopped,
        )
        .await
    });
    let regions = vec![
        (RegionName::from("low"), 0, PAGES * PAGE),
        (RegionName::from("high"), HIGH, PAGES * PAGE),
    ];
    let here = Arc::new(Here::default());
    for (region, _, _) in &regions {
        for page in 0..PAGES {
            here.late
                .lock()
                .unwrap()
                .insert((region.clone(), page), None);
        }
    }
    let puller = Puller {
        machine: MACHINE.into(),
        attempt: ATTEMPT.into(),
        reach: Arc::new(move || Some(client(&socket))),
        pages: here.clone(),
        regions: Arc::new(regions),
        stop: CancellationToken::new(),
        pulled: Arc::default(),
        rest: Arc::default(),
    };
    Bench {
        _directory: directory,
        owing,
        here,
        puller,
        stop,
    }
}

fn left_behind(failing: u64) -> Arc<LeftBehind> {
    Arc::new(LeftBehind {
        failing: AtomicU64::new(failing),
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn every_page_comes_as_it_was_though_calls_fail_on_the_way() {
    let bench = bench();
    bench.owing.owe(MACHINE, ATTEMPT, left_behind(3));
    bench
        .here
        .waited_for
        .lock()
        .unwrap()
        .extend([("high".into(), 2000), ("low".into(), 7)]);
    let runs = bench.puller.whole();
    let end = tokio::time::timeout(TIMELY, bench.puller.pull(&runs))
        .await
        .expect("in time");
    assert_eq!(end, End::AllCame);
    for ((region, page), came) in bench.here.late.lock().unwrap().iter() {
        let at = if region.0 == "high" { HIGH } else { 0 };
        assert_eq!(*came, Some(numbered(at + page * PAGE)), "{region} {page}");
    }
    let pulled = bench.puller.pulled.lock().unwrap().clone();
    assert_eq!(pulled.again, 3);

    let came = bench.owing.all_came(MACHINE).expect("still owed");
    assert!(!*came.borrow(), "not before it is told");
    bench.puller.all_came().await;
    assert!(*came.borrow());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_holds_the_memory_no_more_ends_it_as_lost() {
    let bench = bench();
    let runs = bench.puller.whole();
    let end = tokio::time::timeout(TIMELY, bench.puller.pull(&runs))
        .await
        .expect("in time");
    assert!(matches!(end, End::Lost(_)), "{end:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_given_up_here_asks_for_no_more() {
    let bench = bench();
    bench.owing.owe(MACHINE, ATTEMPT, left_behind(u64::MAX));
    let (puller, stop) = (bench.puller.clone(), bench.puller.stop.clone());
    let pulling = tokio::spawn(async move { puller.pull(&puller.whole()).await });
    tokio::time::sleep(FIRST_GAP).await;
    stop.cancel();
    let end = tokio::time::timeout(TIMELY, pulling)
        .await
        .expect("in time")
        .unwrap();
    assert_eq!(end, End::Over);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_started_again_after_the_last_page_loses_nothing_that_was_given_up() {
    let bench = bench();
    for came in bench.here.late.lock().unwrap().values_mut() {
        *came = Some(0);
    }
    let end = tokio::time::timeout(TIMELY, bench.puller.pull(&bench.puller.whole()))
        .await
        .expect("in time");
    assert_eq!(end, End::AllCame, "the other worker holds none of it");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_waited_for_is_still_told_to_whoever_listens_after_the_rest_was_counted() {
    let bench = bench();
    let region = RegionName::from("low");
    bench
        .here
        .waited_for
        .lock()
        .unwrap()
        .push((region.clone(), 7));
    assert_eq!(bench.puller.left().await.unwrap(), Some(2 * PAGES));
    let awaited = bench.here.awaited(&region, Duration::ZERO).unwrap();
    assert_eq!(awaited.unwrap().runs, [(7 * PAGE, PAGE)]);
}

#[tokio::test(start_paused = true)]
async fn the_other_worker_is_told_for_as_long_as_a_long_cut_lasts() {
    const CUT: Duration = Duration::from_secs(3600);
    let bench = bench();
    let tried = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&tried);
    let puller = Puller {
        reach: Arc::new(move || {
            counted.fetch_add(1, Ordering::Relaxed);
            None
        }),
        ..bench.puller.clone()
    };
    let told = tokio::time::timeout(CUT, puller.all_came()).await;
    assert!(told.is_err(), "it goes on while nobody hears it");
    assert!(tried.load(Ordering::Relaxed) > 100);
}
