//! Pages still on their way from the worker a machine moved from: whoever
//! touches one waits until it is laid, and nobody ever sees what lay there
//! before.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use virtax_host_module::{
    ArriveFailure, Control, FreezeFailure, LateFailure, Memory, PAGE, Pages, Region, WriteFailure,
};
use virtax_machine::Bytes;

use crate::common::{layer, mapped, memory, own, pages, removed};
use crate::mapping::Mapping;

const PAGES: u64 = 256;
/// Long enough that a reader that does not wait would have answered.
const WHILE: Duration = Duration::from_millis(200);
const SOON: Duration = Duration::from_secs(5);

fn runs(of: &[(u64, u64)]) -> Vec<Pages> {
    of.iter()
        .map(|(first, count)| Pages {
            from: Bytes(first * PAGE),
            size: Bytes(count * PAGE),
        })
        .collect()
}

fn filled(byte: u8) -> Vec<u8> {
    vec![byte; PAGE as usize]
}

/// A region of PAGES pages mapped into a memory nobody has taken yet, each
/// page holding 0x11 as an early round of a move left it.
fn received(control: &Control, name: &str) -> Region {
    let region = control
        .create(Bytes(PAGES * PAGE), &[], &own())
        .unwrap()
        .unwrap();
    control
        .map(&region.name, &memory(name), Bytes(0))
        .unwrap()
        .unwrap();
    control
        .write(&region.name, Bytes(0), &vec![0x11; (PAGES * PAGE) as usize])
        .unwrap()
        .unwrap();
    region
}

fn taken(name: &str) -> Mapping {
    Mapping::of(Memory::take(&memory(name)).unwrap().unwrap())
}

/// Waits until `count` pages are asked for, and gives them.
fn asked(control: &Control, region: &Region, count: u64) -> Vec<(u64, u64)> {
    let until = Instant::now() + SOON;
    let mut told = Vec::new();
    while told.iter().map(|(_, pages)| pages).sum::<u64>() < count {
        assert!(Instant::now() < until, "only {told:?} were asked for");
        let awaited = control
            .awaited(&region.name, Duration::from_millis(50))
            .unwrap()
            .unwrap();
        told.extend(pages(&awaited.runs));
    }
    told
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn a_late_page_is_waited_for_and_never_read_as_it_was_before() {
    let control = crate::common::open().unwrap();
    let name = format!("late-read-{}", std::process::id());
    let region = received(&control, &name);
    control
        .late(&region.name, &runs(&[(3, 2)]))
        .unwrap()
        .unwrap();
    let vmm = taken(&name);
    assert_eq!(
        vmm.address().read(2),
        0x11,
        "a page that is not late reads at once"
    );
    let (address, done) = (vmm.address(), AtomicBool::new(false));
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let seen = address.read(3);
            done.store(true, Ordering::Release);
            seen
        });
        assert_eq!(asked(&control, &region, 1), vec![(3, 1)]);
        std::thread::sleep(WHILE);
        assert!(
            !done.load(Ordering::Acquire),
            "it read a page that has not come"
        );
        control
            .arrive(&region.name, Bytes(3 * PAGE), &filled(0x22))
            .unwrap()
            .unwrap();
        assert_eq!(reader.join().unwrap(), 0x22);
    });
    let left = control
        .awaited(&region.name, Duration::ZERO)
        .unwrap()
        .unwrap();
    assert_eq!((left.left, left.runs), (1, vec![]));
    control
        .arrive_zeros(&region.name, runs(&[(4, 1)])[0].clone())
        .unwrap()
        .unwrap();
    assert_eq!(vmm.address().read(4), 0);
    assert_eq!(
        control
            .awaited(&region.name, Duration::ZERO)
            .unwrap()
            .unwrap()
            .left,
        0
    );
    removed(&control, vec![(region, vmm)]);
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn a_write_to_a_late_page_waits_and_is_kept_over_what_arrives_again() {
    let control = crate::common::open().unwrap();
    let name = format!("late-write-{}", std::process::id());
    let region = received(&control, &name);
    control
        .late(&region.name, &runs(&[(7, 1)]))
        .unwrap()
        .unwrap();
    let vmm = taken(&name);
    let address = vmm.address();
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| address.write(7, 0x77));
        asked(&control, &region, 1);
        std::thread::sleep(WHILE);
        assert!(
            !writer.is_finished(),
            "it wrote to a page that has not come"
        );
        control
            .arrive(&region.name, Bytes(7 * PAGE), &filled(0x22))
            .unwrap()
            .unwrap();
        writer.join().unwrap();
    });
    control
        .arrive(&region.name, Bytes(7 * PAGE), &filled(0x33))
        .unwrap()
        .unwrap();
    let page = vmm.page(7);
    assert_eq!(
        (page[0], page[100]),
        (0x22, 0x77),
        "a page that came is never replaced"
    );
    removed(&control, vec![(region, vmm)]);
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn a_page_mapped_before_it_was_late_is_waited_for_too() {
    let control = crate::common::open().unwrap();
    let name = format!("late-mapped-{}", std::process::id());
    let region = received(&control, &name);
    let vmm = Mapping::of(Memory::take_open(&memory(&name)).unwrap().unwrap());
    vmm.write(9, 0x44);
    control
        .late(&region.name, &runs(&[(9, 1)]))
        .unwrap()
        .unwrap();
    vmm.memory.seal().unwrap();
    let address = vmm.address();
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| address.read(9));
        asked(&control, &region, 1);
        std::thread::sleep(WHILE);
        assert!(!reader.is_finished(), "it read through its old mapping");
        control
            .arrive(&region.name, Bytes(9 * PAGE), &filled(0x22))
            .unwrap()
            .unwrap();
        assert_eq!(reader.join().unwrap(), 0x22);
    });
    removed(&control, vec![(region, vmm)]);
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn pages_are_made_late_only_before_the_machine_runs_and_no_capture_misses_one() {
    let control = crate::common::open().unwrap();
    let name = format!("late-refused-{}", std::process::id());
    let region = received(&control, &name);
    control
        .late(&region.name, &runs(&[(0, 1)]))
        .unwrap()
        .unwrap();
    assert!(
        control.late(&region.name, &runs(&[(PAGES, 1)])).is_err(),
        "past its end"
    );
    let vmm = taken(&name);
    assert!(matches!(
        control.late(&region.name, &runs(&[(1, 1)])).unwrap(),
        Err(LateFailure::RegionInUse(_))
    ));
    assert!(matches!(
        control.write(&region.name, Bytes(0), &filled(1)).unwrap(),
        Err(WriteFailure::RegionInUse(_))
    ));
    let frozen = layer(&format!("late-frozen-{}", std::process::id()));
    assert!(matches!(
        control.freeze(&region.name, &frozen).unwrap(),
        Err(FreezeFailure::PagesLate(_))
    ));
    control
        .arrive(&region.name, Bytes(0), &filled(2))
        .unwrap()
        .unwrap();
    let region = control.freeze(&region.name, &frozen).unwrap().unwrap();
    let below = crate::common::frozen_layer(&region);
    removed(&control, vec![(region, vmm)]);
    crate::common::forgotten(&control, [&below]);
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn a_page_the_machine_gives_back_is_no_longer_waited_for() {
    let control = crate::common::open().unwrap();
    let name = format!("late-released-{}", std::process::id());
    let region = received(&control, &name);
    control
        .late(&region.name, &runs(&[(5, 3)]))
        .unwrap()
        .unwrap();
    let vmm = taken(&name);
    vmm.memory.release(5, 2).unwrap();
    assert_eq!((vmm.address().read(5), vmm.address().read(6)), (0, 0));
    control
        .arrive(&region.name, Bytes(5 * PAGE), &vec![9; 3 * PAGE as usize])
        .unwrap()
        .unwrap();
    assert_eq!(
        (vmm.address().read(5), vmm.address().read(7)),
        (0, 9),
        "what comes after a page was given back is not laid"
    );
    removed(&control, vec![(region, vmm)]);
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn pages_that_are_lost_end_the_wait_with_a_fault_and_a_killed_waiter_ends_at_once() {
    let control = crate::common::open().unwrap();
    let name = format!("late-lost-{}", std::process::id());
    let region = received(&control, &name);
    control
        .late(&region.name, &runs(&[(1, 1), (2, 1)]))
        .unwrap()
        .unwrap();
    let vmm = taken(&name);
    let child = |page| touches_in_a_child(&name, page);
    let killed = child(1);
    asked(&control, &region, 1);
    // SAFETY: a child of this process that it has not waited for yet.
    unsafe { libc::kill(killed, libc::SIGKILL) };
    assert_eq!(ended_by(killed), libc::SIGKILL);
    let faulted = child(2);
    asked(&control, &region, 1);
    control.lost(&region.name).unwrap().unwrap();
    assert_eq!(ended_by(faulted), libc::SIGBUS);
    assert!(matches!(
        control
            .arrive(&region.name, Bytes(PAGE), &filled(1))
            .unwrap(),
        Err(ArriveFailure::Lost(_))
    ));
    removed(&control, vec![(region, vmm)]);
}

/// A process of its own that reads one page of the memory `name` and exits.
fn touches_in_a_child(name: &str, page: u64) -> libc::pid_t {
    let program = std::env::current_exe().unwrap();
    let child = std::process::Command::new(program)
        .args([
            "--ignored",
            "--exact",
            "late::the_child_that_touches_a_page",
        ])
        .env("VIRTAX_TRY_TOUCH", format!("{name} {page}"))
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    libc::pid_t::try_from(child.id()).unwrap()
}

#[test]
#[ignore = "run by the test above only"]
fn the_child_that_touches_a_page() {
    let Ok(asked) = std::env::var("VIRTAX_TRY_TOUCH") else {
        return;
    };
    let (name, page) = asked.split_once(' ').unwrap();
    taken(name).address().read(page.parse().unwrap());
}

/// The signal the child ended by, within SOON.
fn ended_by(child: libc::pid_t) -> i32 {
    let until = Instant::now() + SOON;
    let mut status = 0;
    // SAFETY: a child of this process; status outlives the call.
    while unsafe { libc::waitpid(child, &mut status, libc::WNOHANG) } == 0 {
        assert!(Instant::now() < until, "the child still waits");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(libc::WIFSIGNALED(status), "it ended with {status:#x}");
    libc::WTERMSIG(status)
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn many_threads_touch_every_page_while_all_of_them_arrive_twice_in_any_order() {
    const THREADS: u64 = 8;
    let control = crate::common::open().unwrap();
    let name = format!("late-many-{}", std::process::id());
    let region = received(&control, &name);
    control
        .late(&region.name, &runs(&[(0, PAGES)]))
        .unwrap()
        .unwrap();
    let vmm = taken(&name);
    let (address, wrong) = (vmm.address(), AtomicU64::new(0));
    std::thread::scope(|scope| {
        for thread in 0..THREADS {
            let (address, wrong) = (&address, &wrong);
            scope.spawn(move || {
                for step in 0..PAGES {
                    let page = (step * 37 + thread * 11) % PAGES;
                    if address.read(page) != came(page) {
                        wrong.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
        for sender in 0..2 {
            let (control, region) = (&control, &region);
            scope.spawn(move || {
                for step in 0..PAGES {
                    let page = if sender == 0 { step } else { PAGES - 1 - step };
                    control
                        .arrive(&region.name, Bytes(page * PAGE), &filled(came(page)))
                        .unwrap()
                        .unwrap();
                }
            });
        }
    });
    assert_eq!(
        wrong.load(Ordering::Relaxed),
        0,
        "every page reads as it came"
    );
    assert_eq!(
        control
            .awaited(&region.name, Duration::ZERO)
            .unwrap()
            .unwrap()
            .left,
        0
    );
    removed(&control, vec![(region, vmm)]);
}

fn came(page: u64) -> u8 {
    (page % 200) as u8 + 0x20
}

/// A worker that starts again was told by nobody what the one before it was.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_page_waited_for_is_told_again_when_asked_until_it_comes() {
    let control = crate::common::open().unwrap();
    let name = format!("late-again-{}", std::process::id());
    let region = received(&control, &name);
    control
        .late(&region.name, &runs(&[(0, 8)]))
        .unwrap()
        .unwrap();
    let vmm = taken(&name);
    let address = vmm.address();
    let nothing_more = || {
        let awaited = control.awaited(&region.name, Duration::ZERO);
        awaited.unwrap().unwrap().runs.is_empty()
    };
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| address.read(3));
        let first = asked(&control, &region, 1);
        let told_once = nothing_more();
        control.tell_again(&region.name).unwrap().unwrap();
        let again = asked(&control, &region, 1);
        control
            .arrive_zeros(&region.name, runs(&[(0, 8)])[0])
            .unwrap()
            .unwrap();
        assert_eq!((first, told_once), (vec![(3, 1)], true));
        assert_eq!(again, [(3, 1)]);
        assert_eq!(reader.join().unwrap(), 0);
    });
    control.tell_again(&region.name).unwrap().unwrap();
    assert!(nothing_more(), "a page that came is waited for no more");
    removed(&control, vec![(region, vmm)]);
}

/// More runs than the module copies from its caller at once, and a last part
/// that is neither whole nor small.
#[test]
#[ignore = "needs root and the host module loaded"]
fn every_run_of_a_long_list_is_late() {
    const NAMED: u64 = 200;
    let control = crate::common::open().unwrap();
    let name = format!("late-many-runs-{}", std::process::id());
    let region = received(&control, &name);
    let one_by_one: Vec<(u64, u64)> = (0..NAMED).map(|page| (page, 1)).collect();
    control
        .late(&region.name, &runs(&one_by_one))
        .unwrap()
        .unwrap();
    let awaited = control
        .awaited(&region.name, Duration::ZERO)
        .unwrap()
        .unwrap();
    assert_eq!(awaited.left, NAMED);
    control
        .arrive_zeros(&region.name, runs(&[(0, NAMED)])[0])
        .unwrap()
        .unwrap();
    let vmm = taken(&name);
    assert_eq!(vmm.address().read(0), 0);
    assert_eq!(vmm.address().read(NAMED), 0x11);
    removed(&control, vec![(region, vmm)]);
}

/// `mapped` maps a memory as a vmm does, with nothing late in it: such a
/// region answers that it waits for nothing.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_region_with_nothing_late_waits_for_nothing() {
    let control = crate::common::open().unwrap();
    let name = format!("late-none-{}", std::process::id());
    let (region, vmm) = mapped(&control, PAGES, &[], &name);
    let awaited = control
        .awaited(&region.name, Duration::ZERO)
        .unwrap()
        .unwrap();
    assert_eq!((awaited.left, awaited.runs), (0, vec![]));
    control
        .arrive(&region.name, Bytes(0), &filled(5))
        .unwrap()
        .unwrap();
    assert_eq!(
        vmm.address().read(0),
        0,
        "only a late page is laid while a machine runs"
    );
    removed(&control, vec![(region, vmm)]);
}
