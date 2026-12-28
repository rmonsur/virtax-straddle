//! The ports through which the machine's kernel reaches its other server.

use std::sync::Arc;

use anyhow::Context;
use kvm_bindings::{KVM_IRQCHIP_IOAPIC, kvm_irqchip, kvm_msi};
use kvm_ioctls::VmFd;
use straddle::aside::Aside;
use straddle::engine::Server;
use straddle::guest::{INTERRUPT, IOAPIC_DATA, IOAPIC_INDEX, PORTS, START, interrupt_of};

use super::far::Far;
use super::{Shared, shared, side};
use crate::vm::bus::{self, Bus, Device, read_le, write_le};

const NMI_VECTOR: u8 = 2;
const NMI: u32 = 0b100 << 8;
const LAPIC: u32 = 0xfee0_0000;
const DESTINATION_SHIFT: u32 = 12;
const DESTINATION: u32 = 0xff;
/// Set in a message whose destination is a set of processors, not one's number.
const DESTINATION_IS_A_SET: u32 = 1 << 2;

const IOAPIC_VERSION: u32 = 1;
const IOAPIC_VERSION_VALUE: u32 = 0x11 | (23 << 16);
const IOAPIC_FIRST_ENTRY: u32 = 0x10;

/// Does what the machine's kernel wrote to the interrupt port, on whichever
/// server the processor runs.
pub fn interrupt_any(vm: &VmFd, engine: &Shared, written: u64) -> anyhow::Result<()> {
    match interrupt_of(written) {
        Aside::Interrupt { processor, vector } if super::runs(processor as usize) => {
            interrupt(vm, processor, vector)
        }
        elsewhere => Ok(engine.tell(elsewhere)?),
    }
}

/// The processor a device's message goes to: the first, when it names several.
fn processor_of(address_lo: u32) -> u32 {
    let destination = (address_lo >> DESTINATION_SHIFT) & DESTINATION;
    match address_lo & DESTINATION_IS_A_SET {
        0 => destination,
        _ if destination == 0 => 0,
        _ => destination.trailing_zeros(),
    }
}

/// Sends a device's interrupt to the other server when the processor it is
/// for runs there, and says whether it did: this server's KVM would drop it.
pub fn interrupts_elsewhere(address_lo: u32, data: u32) -> bool {
    let processor = processor_of(address_lo);
    if side().is_none() || super::runs(processor as usize) {
        return false;
    }
    let vector = data.to_le_bytes()[0];
    let told = shared().and_then(|engine| Ok(engine.tell(Aside::Interrupt { processor, vector })?));
    if let Err(error) = told {
        tracing::error!(
            processor,
            vector,
            "a device's interrupt does not reach the other server: {error:#}"
        );
    }
    true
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
            INTERRUPT => interrupt_any(&self.vm, &self.engine, value),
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
            ports.insert(INTERRUPT, PORTS, bus::shared(doors));
            Ok((ports, memory))
        }
        Some(Server::Second) => Ok(Far::buses(vm, &shared()?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_names_its_processor_by_number_or_as_the_first_of_a_set() {
        let one = |processor: u32| LAPIC | (processor << DESTINATION_SHIFT);
        assert_eq!([0, 1].map(|processor| processor_of(one(processor))), [0, 1]);
        let set = |processors: u32| one(processors) | DESTINATION_IS_A_SET;
        assert_eq!(
            [0b01, 0b10, 0b11, 0].map(|which| processor_of(set(which))),
            [0, 1, 0, 0]
        );
    }

    #[test]
    fn a_machine_on_one_server_has_no_interrupt_for_another() {
        assert!(!interrupts_elsewhere(
            LAPIC | (1 << DESTINATION_SHIFT),
            0x31
        ));
    }
}
