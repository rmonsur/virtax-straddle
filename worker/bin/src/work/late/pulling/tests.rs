use super::*;

mod over_a_connection;

#[test]
fn batches_cover_every_run_once_and_stay_small() {
    let runs = [
        Run {
            at: 0,
            len: 3 * BATCH + PAGE,
        },
        Run {
            at: 8 * BATCH,
            len: PAGE,
        },
    ];
    let batches = batches(&runs);
    let bytes: Vec<u64> = batches
        .iter()
        .map(|batch| batch.iter().map(|run| run.len).sum())
        .collect();
    assert_eq!(bytes, [BATCH, BATCH, BATCH, 2 * PAGE]);
    let all: Vec<Run> = batches.into_iter().flatten().collect();
    let merged = |runs: &[Run]| super::super::super::straight::units(runs);
    assert_eq!(merged(&all), merged(&runs));
}

#[test]
fn scattered_pages_are_asked_for_many_at_a_time() {
    let scattered: Vec<Run> = (0..BATCH_RUNS as u64 + 1)
        .map(|page| Run {
            at: page * 2 * PAGE,
            len: PAGE,
        })
        .collect();
    let lengths: Vec<usize> = batches(&scattered).iter().map(Vec::len).collect();
    assert_eq!(lengths, [BATCH_RUNS, 1]);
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
        [
            Run {
                at: AT + AROUND,
                len: AROUND
            },
            Run {
                at: AT + 10 * AROUND,
                len: PAGE
            }
        ]
    );
}

#[test]
fn the_waits_are_told_by_how_many_were_no_longer() {
    let pulled = Pulled {
        waits: (1..=101).rev().map(Duration::from_millis).collect(),
        ..Pulled::default()
    };
    assert_eq!(pulled.wait(0.5), Duration::from_millis(51));
    assert_eq!(pulled.wait(1.0), Duration::from_millis(101));
    assert_eq!(Pulled::default().wait(1.0), Duration::ZERO);
}
