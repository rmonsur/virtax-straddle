//! Which processor runs where, and how the second server's one starts.

use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

use kvm_bindings::{CpuId, KVM_MP_STATE_RUNNABLE, kvm_mp_state};
use kvm_ioctls::{VcpuFd, VmFd};
use straddle::aside::{Aside, DeviceAccess, Space};
use straddle::engine::Server;

use super::doors::interrupt;
use super::far::answers_from;
use super::{Shared, clock, shared, side, spawn};
use crate::vm::bus::{Bus, lock, read_le, write_le};
use crate::vm::vcpu::{Buses, Vcpu};

const FIRST: usize = 0;
const LOOK_EVERY: Duration = Duration::from_millis(50);
const SEGMENT_SHIFT: u32 = 4;
/// KVM's features for its guests, among what CPUID shows.
const KVM_FEATURES: u32 = 0x4000_0001;
const TOPOLOGY: [u32; 2] = [0xb, 0x1f];

/// Where the second server's processor starts, once it is told.
static STARTED: (Mutex<Option<u32>>, Condvar) = (Mutex::new(None), Condvar::new());

/// The time stamp counter of the machine's first processor.
#[derive(Clone, Copy)]
struct Clock {
    offset: u64,
    khz: u64,
}

pub fn runs(processor: usize) -> bool {
    match side() {
        None => true,
        Some(Server::First) => processor == FIRST,
        Some(Server::Second) => processor != FIRST,
    }
}

/// What the machine's kernel has to know. KVM's own clock and the local
/// timer's calibration are of one server; the devices' interrupts and the
/// PCI devices, whose memory accesses go unseen, stay with the first.
pub fn command_line(given: &str, vcpus: &[VcpuFd]) -> anyhow::Result<String> {
    let (Some(_), Some(first)) = (side(), vcpus.first()) else {
        return Ok(given.to_owned());
    };
    if vcpus.len() == 1 {
        return Ok(given.to_owned());
    }
    let khz = first.get_tsc_khz()?;
    Ok(format!(
        "{given} straddle no-kvmclock tsc=reliable tsc_early_khz={khz} irqaffinity=0 pci=off"
    ))
}

/// What a processor of a machine on two servers is shown.
pub fn plain_features(cpuid: CpuId, processors: u32) -> CpuId {
    if side().is_some() && processors > 1 {
        apart(cpuid)
    } else {
        cpuid
    }
}

/// Takes KVM's shortcuts for its guests away: they are agreements with one
/// server's KVM through memory, and the other server's knows nothing of them.
/// And it leaves only the first level of the topology, so that each processor
/// is a package of its own: the kernel takes the cores of one package to share
/// a cache, and moves work between them far too gladly for two servers.
fn apart(mut cpuid: CpuId) -> CpuId {
    cpuid.retain(|entry| !TOPOLOGY.contains(&entry.function) || entry.index == 0);
    for entry in cpuid.as_mut_slice() {
        if entry.function == KVM_FEATURES {
            (entry.eax, entry.edx) = (0, 0);
        }
    }
    cpuid
}

/// Starts hearing the other server, just before the processors run.
pub fn run(vm: &Arc<VmFd>, vcpus: &[VcpuFd], buses: &Arc<Buses>) -> anyhow::Result<()> {
    let Some(server) = side() else { return Ok(()) };
    if vcpus.len() == 1 {
        return Ok(());
    }
    let engine = shared()?;
    let first = Clock {
        offset: clock::offset(&vcpus[FIRST])?,
        khz: u64::from(vcpus[FIRST].get_tsc_khz()?),
    };
    let (answers, answered) = mpsc::channel();
    if server == Server::Second {
        answers_from(answered)?;
    }
    let (vm, buses) = (vm.clone(), buses.clone());
    spawn("asides", move || {
        // An end of the connection is told by who watches it.
        while let Ok(aside) = engine.next_aside() {
            if let Err(error) = heard(aside, &engine, &vm, &buses, first, &answers) {
                tracing::error!(?aside, "not done for the other server: {error:#}");
            }
        }
    })?;
    Ok(())
}

fn heard(
    aside: Aside,
    engine: &Shared,
    vm: &VmFd,
    buses: &Buses,
    first: Clock,
    answers: &mpsc::Sender<Aside>,
) -> anyhow::Result<()> {
    match aside {
        Aside::Interrupt { processor, vector } => interrupt(vm, processor, vector)?,
        Aside::Start { at } => {
            *lock(&STARTED.0) = Some(at);
            STARTED.1.notify_all();
        }
        Aside::Access(access) => engine.tell(Aside::Answer(reach(
            match access.space {
                Space::Ports => &buses.ports,
                Space::Memory => &buses.memory,
            },
            access,
        )))?,
        Aside::WhatTime => engine.tell(Aside::Time(clock::now(first.offset)))?,
        Aside::WhatRate => engine.tell(Aside::Rate(first.khz))?,
        Aside::Answer(_) | Aside::Time(_) | Aside::Rate(_) => answers.send(aside)?,
    }
    Ok(())
}

fn reach(bus: &Bus, access: DeviceAccess) -> u64 {
    let mut data = [0; size_of::<u64>()];
    let data = &mut data[..usize::from(access.length)];
    match access.value {
        Some(value) => {
            write_le(data, value);
            bus.write(access.address, data);
            0
        }
        None => {
            bus.read(access.address, data);
            read_le(data)
        }
    }
}

/// Holds the second server's processor until the machine's kernel starts it,
/// then sets it as a real one is after its start message. Returns at once for
/// other processors, and when the machine is `stopped`.
pub fn wait_for_start(
    processor: usize,
    vcpu: &Vcpu,
    stopped: impl Fn() -> bool,
) -> anyhow::Result<()> {
    if side() != Some(Server::Second) || processor == FIRST {
        return Ok(());
    }
    let mut started = lock(&STARTED.0);
    let at = loop {
        if let Some(at) = *started {
            break at;
        }
        if stopped() {
            return Ok(());
        }
        started = STARTED
            .1
            .wait_timeout(started, LOOK_EVERY)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    };
    drop(started);
    let vcpu = lock(vcpu);
    clock::follow(&shared()?, &vcpu)?;
    let mut segments = vcpu.get_sregs()?;
    segments.cs.selector = u16::try_from(at >> SEGMENT_SHIFT)?;
    segments.cs.base = u64::from(at);
    vcpu.set_sregs(&segments)?;
    let mut registers = vcpu.get_regs()?;
    registers.rip = 0;
    vcpu.set_regs(&registers)?;
    vcpu.set_mp_state(kvm_mp_state {
        mp_state: KVM_MP_STATE_RUNNABLE,
    })?;
    tracing::info!(processor, at, "the processor starts");
    Ok(())
}

/// Before the processor of this thread goes into the machine again.
pub fn before_run(vcpu: &VcpuFd) {
    if side() == Some(Server::Second)
        && let Err(error) = clock::correct(vcpu)
    {
        tracing::error!("the processor's clock is not corrected: {error:#}");
    }
}

#[cfg(test)]
mod tests {
    use kvm_bindings::kvm_cpuid_entry2;

    use super::*;
    use crate::vm::bus::{Device, shared as device};

    fn leaf(function: u32, index: u32) -> kvm_cpuid_entry2 {
        kvm_cpuid_entry2 {
            function,
            index,
            eax: 1,
            edx: 1,
            ..Default::default()
        }
    }

    #[test]
    fn each_processor_is_a_package_of_its_own_without_kvms_shortcuts() {
        let shown = [
            leaf(1, 0),
            leaf(4, 1),
            leaf(0xb, 0),
            leaf(0xb, 1),
            leaf(0xb, 2),
            leaf(0x1f, 0),
            leaf(0x1f, 1),
            leaf(KVM_FEATURES, 0),
        ];
        let kept = apart(CpuId::from_entries(&shown).expect("few entries"));
        let levels: Vec<_> = kept
            .as_slice()
            .iter()
            .map(|entry| (entry.function, entry.index, entry.eax))
            .collect();
        let features = (KVM_FEATURES, 0, 0);
        assert_eq!(
            levels,
            [(1, 0, 1), (4, 1, 1), (0xb, 0, 1), (0x1f, 0, 1), features]
        );
    }

    #[test]
    fn a_vmm_on_one_server_runs_and_shows_everything_as_before() {
        assert!(runs(0) && runs(1));
        let shown = CpuId::from_entries(&[leaf(0xb, 1), leaf(KVM_FEATURES, 0)]).expect("few");
        assert_eq!(
            plain_features(shown.clone(), 2).as_slice(),
            shown.as_slice()
        );
        assert_eq!(command_line("quiet", &[]).expect("a line"), "quiet");
    }

    /// One register, at any address.
    struct Register(u64);

    impl Device for Register {
        fn read(&mut self, address: u64, data: &mut [u8]) {
            write_le(data, self.0 + address);
        }

        fn write(&mut self, _: u64, data: &[u8]) {
            self.0 = read_le(data);
        }
    }

    #[test]
    fn the_other_server_s_access_reaches_the_device_it_names() {
        let mut ports = Bus::default();
        ports.insert(0x3f8, 8, device(Register(0)));
        let access = |address, value| DeviceAccess {
            space: Space::Ports,
            address,
            length: 2,
            value,
        };
        assert_eq!(reach(&ports, access(0x3f8, Some(0x1234))), 0);
        assert_eq!(reach(&ports, access(0x3f9, None)), 0x1235);
    }
}
