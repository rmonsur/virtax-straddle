use super::*;

const MACHINE: &str = "m";
const ATTEMPT: &str = "m-1";

/// Every page holds its own number, and every fourth is zeros.
struct Numbered;

impl PagesOut for Numbered {
    fn read(&self, at: u64, into: &mut [u8]) -> anyhow::Result<()> {
        for (index, page) in into.chunks_mut(PAGE as usize).enumerate() {
            page.fill(numbered(at / PAGE + index as u64));
        }
        Ok(())
    }
}

fn numbered(page: u64) -> u8 {
    (page % 4) as u8
}

fn asks(runs: &[(u64, u64)]) -> LateRequest {
    LateRequest {
        machine: MACHINE.into(),
        attempt: ATTEMPT.into(),
        runs: runs
            .iter()
            .map(|(at, len)| Run { at: *at, len: *len }.into())
            .collect(),
        all_came: false,
    }
}

fn owing() -> Owing {
    let owing = Owing::default();
    owing.knows_all();
    owing.owe(MACHINE, ATTEMPT, Arc::new(Numbered));
    owing
}

#[tokio::test]
async fn a_worker_just_started_never_says_that_pages_are_gone() {
    let owing = Owing::default();
    let refused = |owing: &Owing| {
        owing
            .answer(asks(&[(0, PAGE)]))
            .expect_err("no pages")
            .code()
    };
    assert_eq!(
        refused(&owing),
        tonic::Code::Unavailable,
        "it knows nothing"
    );
    owing.owe_unread(MACHINE, ATTEMPT);
    owing.knows_all();
    assert_eq!(refused(&owing), tonic::Code::Unavailable, "it cannot read");
    assert!(owing.all_came(MACHINE).is_some(), "it is owed all the same");
    assert!(!owing.readable(MACHINE, "m-2", Arc::new(Numbered)));
    assert!(owing.readable(MACHINE, ATTEMPT, Arc::new(Numbered)));
    assert!(owing.answer(asks(&[(0, PAGE)])).is_ok());
    owing.forgive(MACHINE);
    assert_eq!(refused(&owing), tonic::Code::NotFound, "it owes no more");
}

#[tokio::test]
async fn the_pages_asked_for_are_answered_and_no_other() {
    let mut answer = owing()
        .answer(asks(&[(4 * PAGE, 4 * PAGE), (64 * PAGE, PAGE)]))
        .expect("answered");
    let mut pages = Vec::new();
    while let Some(chunk) = answer.recv().await {
        let chunk = chunk.expect("the pages are read");
        let mut data = chunk.data.as_ref();
        for run in &chunk.runs {
            for page in run.at / PAGE..(run.at + run.len) / PAGE {
                let byte = match run.zeros {
                    true => 0,
                    false => {
                        let (page, rest) = data.split_at(PAGE as usize);
                        data = rest;
                        page[0]
                    }
                };
                pages.push((page, byte));
            }
        }
    }
    let wanted: Vec<(u64, u8)> = [4, 5, 6, 7, 64].map(|page| (page, numbered(page))).to_vec();
    assert_eq!(pages, wanted);
}

#[tokio::test]
async fn another_attempt_a_part_of_a_page_and_too_much_are_refused() {
    let owing = owing();
    let another = LateRequest {
        attempt: "m-2".into(),
        ..asks(&[(0, PAGE)])
    };
    for (asked, code) in [
        (another, tonic::Code::NotFound),
        (asks(&[(1, PAGE)]), tonic::Code::InvalidArgument),
        (
            asks(&[(0, MOST_ASKED + PAGE)]),
            tonic::Code::InvalidArgument,
        ),
    ] {
        assert_eq!(owing.answer(asked).expect_err("refused").code(), code);
    }
}

#[tokio::test]
async fn the_memory_is_owed_until_every_page_came() {
    let owing = owing();
    let came = owing.all_came(MACHINE).expect("owed");
    assert!(!*came.borrow());
    let done = LateRequest {
        all_came: true,
        ..asks(&[])
    };
    assert!(owing.answer(done).expect("heard").recv().await.is_none());
    assert!(*came.borrow());
    owing.forgive(MACHINE);
    assert!(owing.all_came(MACHINE).is_none());
}
