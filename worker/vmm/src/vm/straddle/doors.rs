//! The ports through which the machine's kernel reaches its other server.

use std::sync::Arc;

use anyhow::Context;
use kvm_bindings::{KVM_IRQCHIP_IOAPIC, kvm_irqchip, kvm_msi};
use kvm_ioctls::VmFd;
use straddle::aside::Aside;
use straddle::engine::Server;

use super::far::Far;
use super::{Shared, shared, side};
use crate::vm::bus::{self, Bus, Device, read_le, write_le};

/// These are also in the guest's kernel: arch/x86/kernel/apic/straddle.c.
pub const INTERRUPT: u64 = 0x620;
const START: u64 = 0x624;
const IOAPIC_INDEX: u64 = 0x628;
const IOAPIC_DATA: u64 = 0x62c;
const DOORS: u64 = 0x10;

const PROCESSOR_SHIFT: u64 = 8;
const VECTOR: u64 = 0xff;
const NMI_VECTOR: u8 = 2;
const NMI: u32 = 0b100 << 8;
const LAPIC: u32 = 0xfee0_0000;
const DESTINATION_SHIFT: u32 = 12;

const IOAPIC_VERSION: u32 = 1;
const IOAPIC_VERSION_VALUE: u32 = 0x11 | (23 << 16);
const IOAPIC_FIRST_ENTRY: u32 = 0x10;

/// What the machine's kernel wrote to the interrupt port.
pub fn interrupt_of(written: u64) -> Aside {
    Aside::Interrupt {
        processor: (written >> PROCESSOR_SHIFT) as u32,
        vector: (written & VECTOR) as u8,
    }
}

/// Interrupts a processor that runs here.
pub fn interrupt(vm: &VmFd, processor: u32, vector: u8) -> anyhow::Result<()> {
    vm.signal_msi(kvm_msi {
        address_lo: LAPIC | (processor << DESTINATION_SHIFT),
        data: match vector {
            NMI_VECTOR => NMI,
            vector => u32::from(vector),
        },
        ..Default::default()
    })?;
    Ok(())
}

struct Doors {
    vm: Arc<VmFd>,
    engine: Shared,
    ioapic_index: u32,
}

impl Doors {
    /// The entry of the IOAPIC's table that the index is at, and how far its
    /// half of the entry is shifted.
    fn entry(&self) -> Option<(usize, u32)> {
        let half = self.ioapic_index.checked_sub(IOAPIC_FIRST_ENTRY)?;
        let entry = (half / 2) as usize;
        (entry < crate::vm::arch::PINS as usize).then_some((entry, (half % 2) * u32::BITS))
    }

    fn ioapic(&self) -> anyhow::Result<kvm_irqchip> {
        let mut chip = kvm_irqchip {
            chip_id: KVM_IRQCHIP_IOAPIC,
            ..Default::default()
        };
        self.vm.get_irqchip(&mut chip)?;
        Ok(chip)
    }

    fn read_ioapic(&self) -> anyhow::Result<u32> {
        if self.ioapic_index == IOAPIC_VERSION {
            return Ok(IOAPIC_VERSION_VALUE);
        }
        let Some((entry, shift)) = self.entry() else {
            return Ok(0);
        };
        let chip = self.ioapic()?;
        // SAFETY: KVM filled the state of the IOAPIC, which was asked for, and every bit pattern of it is valid.
        let bits = unsafe { chip.chip.ioapic.redirtbl[entry].bits };
        Ok((bits >> shift) as u32)
    }

    fn write_ioapic(&self, value: u32) -> anyhow::Result<()> {
        let (entry, shift) = self
            .entry()
            .context("a write to the IOAPIC outside its table")?;
        let mut chip = self.ioapic()?;
        // SAFETY: as above; the same field is written back.
        unsafe {
            let bits = chip.chip.ioapic.redirtbl[entry].bits;
            chip.chip.ioapic.redirtbl[entry].bits =
                (bits & !(u64::from(u32::MAX) << shift)) | (u64::from(value) << shift);
        }
        self.vm.set_irqchip(&chip)?;
        Ok(())
    }

    fn written(&mut self, port: u64, value: u64) -> anyhow::Result<()> {
        match port {
            INTERRUPT => match interrupt_of(value) {
                Aside::Interrupt { processor, vector } if super::runs(processor as usize) => {
                    interrupt(&self.vm, processor, vector)
                }
                aside => Ok(self.engine.tell(aside)?),
            },
            START => Ok(self.engine.tell(Aside::Start { at: value as u32 })?),
            IOAPIC_INDEX => {
                self.ioapic_index = value as u32;
                Ok(())
            }
            IOAPIC_DATA => self.write_ioapic(value as u32),
            _ => anyhow::bail!("no such port"),
        }
    }
}

impl Device for Doors {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let value = match INTERRUPT + offset {
            IOAPIC_DATA => self.read_ioapic(),
            _ => Ok(0),
        };
        match value {
            Ok(value) => write_le(data, u64::from(value)),
            Err(error) => tracing::error!("the IOAPIC cannot be read: {error:#}"),
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let port = INTERRUPT + offset;
        if let Err(error) = self.written(port, read_le(data)) {
            tracing::error!(port, "a door of the machine does not open: {error:#}");
        }
    }
}

/// The buses the processors of this server use: its own with the doors, or,
/// on the second server, ones that reach the first's.
pub fn buses(vm: &Arc<VmFd>, mut ports: Bus, memory: Bus) -> anyhow::Result<(Bus, Bus)> {
    match side() {
        None => Ok((ports, memory)),
        Some(Server::First) => {
            let doors = Doors {
                vm: vm.clone(),
                engine: shared()?,
                ioapic_index: 0,
            };
            ports.insert(INTERRUPT, DOORS, bus::shared(doors));
            Ok((ports, memory))
        }
        Some(Server::Second) => Ok(Far::buses(shared()?)),
    }
}
