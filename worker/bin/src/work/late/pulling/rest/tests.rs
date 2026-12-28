use super::super::PAGE;
use super::*;

const FAR: u64 = 1 << 30;

fn run(at: u64, len: u64) -> Run {
    Run { at, len }
}

fn all_of(mut rest: Rest) -> Vec<Vec<Run>> {
    std::iter::from_fn(|| rest.next()).collect()
}

fn bytes(batch: &[Run]) -> u64 {
    batch.iter().map(|run| run.len).sum()
}

#[test]
fn every_run_is_handed_out_once_in_small_batches() {
    let runs = [run(0, 3 * BATCH + PAGE), run(8 * BATCH, PAGE)];
    let batches = all_of(Rest::of(&runs));
    let sizes: Vec<u64> = batches.iter().map(|batch| bytes(batch)).collect();
    assert_eq!(sizes, [BATCH, BATCH, BATCH, 2 * PAGE]);
    assert_eq!(units(&batches.concat()), units(&runs));
}

#[test]
fn scattered_pages_are_asked_for_many_at_a_time() {
    let scattered: Vec<Run> = (0..BATCH / PAGE * 2)
        .map(|page| run(page * 2 * PAGE, PAGE))
        .collect();
    for batch in all_of(Rest::of(&scattered)) {
        assert_eq!(bytes(&batch), BATCH);
        assert!(batch.len() <= BATCH_RUNS);
    }
}

#[test]
fn the_rest_goes_on_after_the_page_the_machine_waited_for() {
    let mut rest = Rest::of(&[run(0, FAR)]);
    assert_eq!(rest.next(), Some(vec![run(0, BATCH)]));
    let waited = run(FAR / 2, AROUND);
    assert_eq!(rest.waited_for(&[waited]), [waited]);
    let after = FAR / 2 + AROUND;
    assert_eq!(rest.next(), Some(vec![run(after, BATCH)]));
    assert_eq!(rest.next(), Some(vec![run(after + BATCH, BATCH)]));
}

#[test]
fn the_places_of_several_programs_are_followed_in_turn() {
    let mut rest = Rest::of(&[run(0, FAR)]);
    let (one, two) = (FAR / 4, FAR / 2);
    rest.waited_for(&[run(one, AROUND)]);
    rest.waited_for(&[run(two, AROUND)]);
    let mut at = || rest.next().unwrap()[0].at;
    assert_eq!(
        [at(), at(), at(), at()],
        [
            two + AROUND,
            one + AROUND,
            two + AROUND + BATCH,
            one + AROUND + BATCH
        ]
    );
}

#[test]
fn a_program_the_rest_is_ahead_of_already_is_followed_from_there() {
    let mut rest = Rest::of(&[run(0, FAR)]);
    rest.waited_for(&[run(FAR / 2, AROUND)]);
    let ahead = rest.next().unwrap()[0];
    assert_eq!(rest.waited_for(&[ahead]), []);
    assert_eq!(
        rest.next(),
        Some(vec![run(ahead.at + ahead.len, BATCH)]),
        "no place is followed twice"
    );
    assert_eq!(rest.next().unwrap()[0].at, ahead.at + ahead.len + BATCH);
}

#[test]
fn a_page_on_its_way_is_not_asked_for_again() {
    let mut rest = Rest::of(&[run(0, 2 * BATCH)]);
    rest.next();
    assert_eq!(rest.waited_for(&[run(0, AROUND)]), []);
    assert_eq!(rest.waited_for(&[run(BATCH, AROUND)]).len(), 1);
}

#[tokio::test]
async fn a_call_dropped_half_way_is_under_way_no_more() {
    let rest = Arc::new(Mutex::new(Rest::default()));
    let mut calls = tokio::task::JoinSet::new();
    let apart = Apart::begins(&rest);
    calls.spawn(async move {
        let _apart = apart;
        std::future::pending::<()>().await;
    });
    tokio::task::yield_now().await;
    assert!(rest.lock().unwrap().is_any_apart());
    calls.shutdown().await;
    assert!(!rest.lock().unwrap().is_any_apart());
}

#[test]
fn whatever_the_machine_waits_for_every_page_is_handed_out_exactly_once() {
    const PAGES: u64 = 4096;
    let mut rest = Rest::of(&[run(0, PAGES * PAGE), run(FAR, PAGES * PAGE)]);
    let mut seen = vec![0; 2 * PAGES as usize];
    let mut count = |runs: &[Run]| {
        for page in runs
            .iter()
            .flat_map(|run| (run.at..run.at + run.len).step_by(PAGE as usize))
        {
            let high = if page >= FAR { PAGES } else { 0 };
            seen[(page % FAR / PAGE + high) as usize] += 1;
        }
    };
    let mut step = 1_u64;
    loop {
        step = step.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let page = (step >> 33) % PAGES;
        let base = if step >> 63 == 0 { 0 } else { FAR };
        count(&rest.waited_for(&around(&[(page * PAGE, PAGE)], base, PAGES * PAGE)));
        match rest.next() {
            Some(batch) => count(&batch),
            None => break,
        }
    }
    assert!(seen.iter().all(|times| *times == 1));
}

#[test]
fn the_pages_around_a_waited_one_come_with_it_and_never_past_the_region() {
    const AT: u64 = 1 << 32;
    let size = 10 * AROUND + PAGE;
    let told = [
        (AROUND + PAGE, PAGE),
        (AROUND + 3 * PAGE, PAGE),
        (10 * AROUND, PAGE),
    ];
    assert_eq!(
        around(&told, AT, size),
        [run(AT + AROUND, AROUND), run(AT + 10 * AROUND, PAGE)]
    );
}
