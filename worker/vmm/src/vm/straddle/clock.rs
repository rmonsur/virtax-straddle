//! Sets the second server's processor to the time of the first's.
//!
//! The machine's kernel takes the time stamp counters of its processors to be
//! equal. KVM adds an offset to the server's counter for each processor, so
//! the second server asks for the time and sets its offset to match, again and
//! again while the machine runs.

use std::arch::x86_64::_rdtsc;
use std::os::fd::AsRawFd;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use anyhow::Context;
use kvm_bindings::{KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET, kvm_device_attr};
use kvm_ioctls::VcpuFd;
use straddle::aside::Aside;
use straddle::clock::{Asked, Offset, tick_alike};

use super::far::ask;
use super::{Shared, spawn};
use crate::vm::bus::lock;
use crate::vm::vcpu::kick_thread;

/// Which kvm-ioctls does not offer for a processor on x86-64:
/// _IOW(KVMIO, 0xe1, struct kvm_device_attr), and 0xe2 to read it.
const SET_DEVICE_ATTR: libc::c_ulong = 0x4018_aee1;
const GET_DEVICE_ATTR: libc::c_ulong = 0x4018_aee2;
const ASKS: usize = 200;
/// While the machine runs, the questions share the way with its accesses to
/// devices.
const ASKS_AGAIN: usize = 10;
const FOLLOW_EVERY: Duration = Duration::from_secs(1);
/// The processor stands still for as long as its clock goes back.
const MOST_BACK_MS: i64 = 1;

/// Has KVM read or write the processor's offset at `offset`.
fn call(vcpu: &VcpuFd, request: libc::c_ulong, offset: &mut u64) -> anyhow::Result<()> {
    let attribute = kvm_device_attr {
        group: KVM_VCPU_TSC_CTRL,
        attr: u64::from(KVM_VCPU_TSC_OFFSET),
        addr: std::ptr::from_mut(offset).addr() as u64,
        flags: 0,
    };
    // SAFETY: the attribute names a live u64, which KVM reads or fills.
    let done = unsafe {
        libc::ioctl(
            vcpu.as_raw_fd(),
            request as _,
            std::ptr::from_ref(&attribute),
        )
    };
    anyhow::ensure!(
        done == 0,
        "KVM does not take or tell a processor's time: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

fn here() -> u64 {
    // SAFETY: every x86-64 processor has the instruction.
    unsafe { _rdtsc() }
}

/// How far the processor's counter is from its server's.
pub fn offset(vcpu: &VcpuFd) -> anyhow::Result<u64> {
    let mut offset = 0_u64;
    call(vcpu, GET_DEVICE_ATTR, &mut offset)?;
    Ok(offset)
}

pub fn now(offset: u64) -> u64 {
    here().wrapping_add(offset)
}

/// What the second server's processor has added to its server's counter, and
/// what is still to be added. Its own thread adds it, between two runs.
struct Following {
    used: u64,
    correction: i64,
    /// The processor's thread, to call it out of the machine.
    thread: libc::pthread_t,
}

static FOLLOWING: Mutex<Option<Following>> = Mutex::new(None);

fn time_there(engine: &Shared) -> anyhow::Result<Asked> {
    let asked = here();
    let Aside::Time(there) = ask(engine, Aside::WhatTime)? else {
        anyhow::bail!("the first server did not tell the time");
    };
    Ok(Asked {
        asked,
        there,
        answered: here(),
    })
}

fn offset_there(engine: &Shared, asks: usize) -> anyhow::Result<Offset> {
    let all = (0..asks)
        .map(|_| time_there(engine))
        .collect::<anyhow::Result<Vec<_>>>()?;
    Offset::best(all).context("nobody was asked")
}

/// Gives the processor, on its own thread, the first server's time, and goes
/// on comparing: two servers' counters never tick quite alike.
pub fn follow(engine: &Shared, vcpu: &VcpuFd) -> anyhow::Result<()> {
    let Aside::Rate(there) = ask(engine, Aside::WhatRate)? else {
        anyhow::bail!("the first server did not tell how fast its clock ticks");
    };
    let khz = u64::from(vcpu.get_tsc_khz()?);
    anyhow::ensure!(
        tick_alike(there, khz),
        "the two servers' clocks tick at {there} and {khz} kHz, too far apart for one machine"
    );
    let mut offset = offset_there(engine, ASKS)?;
    call(vcpu, SET_DEVICE_ATTR, &mut offset.ticks)?;
    tracing::info!(
        off_by_ticks = offset.off_by,
        "the processor has the first server's time"
    );
    *lock(&FOLLOWING) = Some(Following {
        used: offset.ticks,
        correction: 0,
        // SAFETY: pthread_self has no preconditions.
        thread: unsafe { libc::pthread_self() },
    });
    let engine = engine.clone();
    spawn("clock", move || {
        while let Err(error) = go_on_following(&engine, khz) {
            tracing::error!("the machine's clocks may drift apart: {error:#}");
        }
    })?;
    Ok(())
}

fn go_on_following(engine: &Shared, khz: u64) -> anyhow::Result<()> {
    let most = i64::try_from(khz)? * MOST_BACK_MS;
    loop {
        thread::sleep(FOLLOW_EVERY);
        let known = offset_there(engine, ASKS_AGAIN)?;
        let mut following = lock(&FOLLOWING);
        let Some(following) = following.as_mut() else {
            continue;
        };
        following.correction = known.correction(following.used).max(-most);
        if following.correction != 0 {
            kick_thread(following.thread);
        }
    }
}

/// On the processor's thread, while it is out of the machine: corrects its
/// clock if need be. One that goes back is first waited for, so that the
/// processor itself never sees an earlier time than it has seen.
pub fn correct(vcpu: &VcpuFd) -> anyhow::Result<()> {
    let mut following = lock(&FOLLOWING);
    let Some(following) = following.as_mut() else {
        return Ok(());
    };
    let correction = std::mem::take(&mut following.correction);
    if correction == 0 {
        return Ok(());
    }
    let since = here();
    while correction < 0 && here().wrapping_sub(since) < correction.unsigned_abs() {
        std::hint::spin_loop();
    }
    let mut offset = following.used.wrapping_add_signed(correction);
    call(vcpu, SET_DEVICE_ATTR, &mut offset)?;
    following.used = offset;
    tracing::info!(ticks = correction, "the processor's clock is corrected");
    Ok(())
}
