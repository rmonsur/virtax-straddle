//! Sets the second server's processor to the time of the first's.
//!
//! The machine's kernel takes the time stamp counters of its processors to be
//! equal. KVM adds an offset to the server's counter for each processor, so
//! the second server asks for the time and sets its offset to match.

use std::arch::x86_64::_rdtsc;
use std::os::fd::AsRawFd;

use kvm_bindings::{KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET, kvm_device_attr};
use kvm_ioctls::VcpuFd;
use straddle::aside::Aside;

use super::Shared;
use super::far::ask;

/// Which kvm-ioctls does not offer for a processor on x86-64:
/// _IOW(KVMIO, 0xe1, struct kvm_device_attr), and 0xe2 to read it.
const SET_DEVICE_ATTR: libc::c_ulong = 0x4018_aee1;
const GET_DEVICE_ATTR: libc::c_ulong = 0x4018_aee2;
const ASKS: usize = 200;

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

/// Of many questions, trusts the one answered fastest, and takes its answer
/// to be from halfway.
pub fn follow(engine: &Shared, vcpu: &VcpuFd) -> anyhow::Result<()> {
    let mut best: Option<(u64, u64)> = None;
    for _ in 0..ASKS {
        let asked = here();
        let Aside::Time(there) = ask(engine, Aside::WhatTime)? else {
            anyhow::bail!("the first server did not tell the time");
        };
        let took = here().wrapping_sub(asked);
        if best.is_none_or(|(least, _)| took < least) {
            best = Some((took, there.wrapping_sub(asked.wrapping_add(took / 2))));
        }
    }
    let (took, mut offset) = best.ok_or_else(|| anyhow::anyhow!("nobody was asked"))?;
    call(vcpu, SET_DEVICE_ATTR, &mut offset)?;
    tracing::info!(
        round_trip_ticks = took,
        "the processor has the first server's time"
    );
    Ok(())
}
