//! Machines on two servers (Straddle) are for x86-64: elsewhere a vmm refuses
//! to be one side of one, and nothing else changes.

use std::sync::Arc;

use kvm_ioctls::{VcpuFd, VmFd};
use straddle::engine::Server;
use vm_memory::GuestMemoryMmap;

use super::bus::Bus;
use super::vcpu::{Buses, Vcpu};
use crate::proto;

pub fn share(_: proto::ShareRequest) -> anyhow::Result<()> {
    anyhow::bail!("a machine on two servers needs an Intel processor")
}

pub fn side() -> Option<Server> {
    None
}

pub fn near_memory(_: u64) -> Option<Vec<u8>> {
    None
}

pub fn attach(_: &GuestMemoryMmap) -> anyhow::Result<()> {
    Ok(())
}

pub fn leave() {}

pub fn buses(_: &Arc<VmFd>, ports: Bus, memory: Bus) -> anyhow::Result<(Bus, Bus)> {
    Ok((ports, memory))
}

pub fn run(_: &Arc<VmFd>, _: &[VcpuFd], _: &Arc<Buses>) -> anyhow::Result<()> {
    Ok(())
}

pub fn runs(_: usize) -> bool {
    true
}

pub fn interrupts_elsewhere(_: u32, _: u32) -> bool {
    false
}

pub fn wait_for_start(_: usize, _: &Vcpu, _: impl Fn() -> bool) -> anyhow::Result<()> {
    Ok(())
}

pub fn before_run(_: &VcpuFd) {}

pub fn command_line(given: &str, _: &[VcpuFd]) -> anyhow::Result<String> {
    Ok(given.to_owned())
}
