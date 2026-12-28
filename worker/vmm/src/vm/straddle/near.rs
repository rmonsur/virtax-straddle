//! Tells the guest which part of its memory is near which processor, with
//! ACPI's SRAT: a processor then allocates from the half its own server is
//! home to, and keeps its lists of free pages there.

use acpi_tables::sdt::Sdt;

const OEM: [u8; 6] = *b"VIRTAX";
const TABLE: [u8; 8] = *b"VIRTAXVM";
const HEADER: u32 = 36;
const REVISION: u8 = 3;
const MIB: u64 = 1 << 20;

const PROCESSOR: u8 = 0;
const PROCESSOR_SIZE: u8 = 16;
const MEMORY: u8 = 1;
const MEMORY_SIZE: u8 = 40;
const ENABLED: u32 = 1;

/// The table for this vmm's machine of `size` bytes, if it is on two servers.
pub fn near_memory(size: u64) -> Option<Vec<u8>> {
    let lent = super::sides::ordered()?.lent_mib * MIB;
    Some(table(size.checked_sub(lent)?, size))
}

/// Processor 0 is near the memory below `split`, and processor 1 near the
/// rest, up to `size`.
fn table(split: u64, size: u64) -> Vec<u8> {
    let mut table = Sdt::new(*b"SRAT", HEADER, REVISION, OEM, TABLE, 1);
    // Reserved: the first is 1 for the sake of older systems.
    table.append(1_u32);
    table.append(0_u64);
    for (near, from, to) in [(0, 0, split), (1, split, size)] {
        processor(&mut table, near);
        memory(&mut table, near, from, to - from);
    }
    table.as_slice().to_vec()
}

/// Processor `near`, whose local APIC has the same number.
fn processor(table: &mut Sdt, near: u8) {
    table.append_slice(&[PROCESSOR, PROCESSOR_SIZE, near, near]);
    table.append(ENABLED);
    // No local SAPIC, the rest of the domain's number, no clock domain.
    table.append_slice(&[0; 8]);
}

fn memory(table: &mut Sdt, near: u8, from: u64, size: u64) {
    table.append_slice(&[MEMORY, MEMORY_SIZE]);
    table.append(u32::from(near));
    table.append(0_u16);
    table.append(from);
    table.append(size);
    table.append(0_u32);
    table.append(ENABLED);
    table.append(0_u64);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_processor_is_near_the_half_its_server_is_home_to() {
        const ENTRIES: usize = 48;
        let table = table(512 * MIB, 1024 * MIB);
        assert_eq!(&table[..4], b"SRAT");
        assert_eq!(table.len(), ENTRIES + 2 * (16 + 40));
        assert_eq!(table[4..8], (table.len() as u32).to_le_bytes());
        let sum = table.iter().fold(0_u8, |sum, byte| sum.wrapping_add(*byte));
        assert_eq!(sum, 0, "the checksum");
        for (near, from) in [(0_u8, 0_u64), (1, 512 * MIB)] {
            let entry = &table[ENTRIES + usize::from(near) * 56..][..56];
            let (processor, memory) = entry.split_at(16);
            assert_eq!(processor[..8], [0, 16, near, near, 1, 0, 0, 0]);
            assert_eq!(memory[..6], [1, 40, near, 0, 0, 0]);
            assert_eq!(memory[8..16], from.to_le_bytes());
            assert_eq!(memory[16..24], (512 * MIB).to_le_bytes());
            assert_eq!(memory[28..32], ENABLED.to_le_bytes());
        }
    }
}
