//! What a machine on two servers is made of, and which machines can be one.

use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use virtax_machine::proto as machine;

use super::{vmm, wire};
use crate::state::Machine;

const CPUS: u32 = 2;
const MIB: u64 = 1 << 20;
const MIB_IN_KIB: u64 = 1 << 10;
/// The memory of a machine on two servers is one piece, below the hole for
/// devices.
const MOST_MIB: u64 = 3 << 10;
const LEAST_MIB: u64 = 256;
const COMMAND_LINE: &str =
    "console=ttyS0 reboot=k panic=-1 no_timer_check nokaslr quiet straddle.shell";
/// A disk of no size: a vmm wants a boot block, and this machine boots from
/// its initramfs.
const NO_DISK: &str = "/dev/null";
/// Tells the vmm and the guest that there is a disk after all.
const WITH_A_DISK: &str = "straddle.disk";

/// The workers a machine's label names, and what the machine boots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Straddled {
    pub with: String,
    pub guest: Guest,
    /// The name of the file that is its disk, if it has one.
    pub disk: Option<String>,
}

/// The kernel that knows of two servers and its initramfs, which each worker
/// has beside the kernel of every other machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guest {
    kernel: PathBuf,
    initramfs: PathBuf,
}

impl Guest {
    pub fn beside(kernel: &Path) -> Self {
        let directory = kernel.with_file_name("straddle");
        Self {
            kernel: directory.join("bzImage"),
            initramfs: directory.join("initramfs"),
        }
    }
}

/// How much of the machine lives on the second server, and how much of the
/// other's part each server holds at most, both in MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Parts {
    pub(super) lent: u64,
    pub(super) borrow: u64,
}

impl Parts {
    pub(super) fn of(cpus: u32, memory: u64) -> anyhow::Result<Self> {
        ensure!(
            cpus == CPUS,
            "a machine on two servers has {CPUS} processors, not {cpus}"
        );
        let mib = memory / MIB;
        ensure!(
            (LEAST_MIB..=MOST_MIB).contains(&mib),
            "a machine on two servers has from {LEAST_MIB} to {MOST_MIB} MiB of memory, not {mib}"
        );
        let lent = mib / 2;
        Ok(Self {
            lent,
            borrow: lent / 2,
        })
    }
}

/// Refuses a machine that has what a second server cannot reach yet.
pub(super) fn fits(wanted: &Machine) -> anyhow::Result<Parts> {
    ensure!(
        wanted.begin.is_none(),
        "a machine on two servers has no disk yet, so it cannot run an image: make it with --kind efi"
    );
    ensure!(
        wanted.shape.nets.is_empty(),
        "a machine on two servers has no net yet"
    );
    ensure!(
        wanted.disks.len() == 1,
        "a machine on two servers has no disk yet but the one it is made with, which it does not see"
    );
    let most = wanted.most();
    ensure!(
        (most.cpus, most.memory) == (wanted.shape.cpus, wanted.shape.memory),
        "a machine on two servers does not grow yet"
    );
    Parts::of(wanted.shape.cpus, wanted.shape.memory)
}

/// The file `name` of `directory`, for a machine's disk.
pub(super) fn disk_file(directory: &Path, name: &str) -> anyhow::Result<PathBuf> {
    ensure!(super::is_name(name), "{name:?} is no name of a disk's file");
    let file = directory.join(name);
    ensure!(
        file.is_file(),
        "this worker has no file {} for the machine's disk",
        file.display()
    );
    Ok(file)
}

fn booting(guest: &Guest, block: &str, disk: Option<&Path>) -> vmm::Fittings {
    let command_line = match disk {
        Some(_) => format!("{COMMAND_LINE} {WITH_A_DISK}"),
        None => COMMAND_LINE.to_owned(),
    };
    vmm::Fittings {
        boot: Some(vmm::fittings::Boot::Kernel(vmm::KernelBoot {
            kernel: guest.kernel.display().to_string(),
            command_line,
            initramfs: Some(guest.initramfs.display().to_string()),
        })),
        files: vec![vmm::File {
            block: block.to_owned(),
            file: disk.map_or_else(|| NO_DISK.to_owned(), |disk| disk.display().to_string()),
        }],
        ..vmm::Fittings::default()
    }
}

/// The machine as either side makes it. Both boot the kernel, whatever the
/// machine was made to boot by; the disk is the first side's alone, which has
/// every device of the machine.
pub(super) fn one_side(
    asked: &wire::LendRequest,
    guest: &Guest,
    disk: Option<&Path>,
) -> vmm::TakeRequest {
    vmm::TakeRequest {
        machine: Some(machine::Machine {
            id: asked.machine.clone(),
            cpus: asked.cpus,
            memory: asked.memory,
            most: Some(machine::Most {
                cpus: asked.cpus,
                memory: asked.memory,
            }),
            blocks: vec![machine::Block {
                name: asked.block.clone(),
                volume: asked.block.clone(),
            }],
            boot: Some(machine::Boot {
                by: machine::boot::By::Kernel.into(),
                block: asked.block.clone(),
            }),
            nets: Vec::new(),
        }),
        fittings: Some(booting(guest, &asked.block, disk)),
    }
}

/// What `/proc/meminfo` says is left for programs, in MiB.
fn available_mib(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kib / MIB_IN_KIB)
}

pub(super) fn has_room(parts: Parts) -> anyhow::Result<()> {
    let left = available_mib(&std::fs::read_to_string("/proc/meminfo")?)
        .context("this worker's free memory is not known")?;
    let needed = parts.lent + parts.borrow;
    ensure!(
        needed <= left,
        "this worker has {left} MiB left, and its side of the machine needs {needed}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn half_of_the_machine_is_on_the_other_server() {
        let parts = Parts::of(2, GIB).expect("a machine for two servers");
        assert_eq!(
            parts,
            Parts {
                lent: 512,
                borrow: 256
            }
        );
    }

    #[test]
    fn a_machine_that_two_servers_cannot_run_is_refused_with_why() {
        for (cpus, memory, why) in [
            (1, GIB, "2 processors, not 1"),
            (4, GIB, "2 processors, not 4"),
            (2, 4 * GIB, "not 4096"),
            (2, 64 * MIB, "not 64"),
        ] {
            let refused = Parts::of(cpus, memory)
                .expect_err("it cannot run")
                .to_string();
            assert!(refused.contains(why), "{refused}");
        }
    }

    #[test]
    fn free_memory_is_read_from_meminfo() {
        let meminfo = "MemTotal:       16366188 kB\nMemFree:  1 kB\nMemAvailable:   2097152 kB\n";
        assert_eq!(available_mib(meminfo), Some(2048));
        assert_eq!(available_mib("MemTotal: 5 kB\n"), None);
    }

    #[test]
    fn both_sides_make_the_same_machine() {
        let guest = Guest::beside(Path::new("/usr/lib/virtax/bzImage"));
        let asked = wire::LendRequest {
            machine: "mch_a".into(),
            cpus: 2,
            memory: GIB,
            block: "boot".into(),
            at: "10.0.0.2".into(),
            nonce: vec![1; 16],
        };
        let taken = one_side(&asked, &guest, None);
        assert_eq!(taken.fittings, Some(booting(&guest, "boot", None)));
        let made = taken.machine.expect("a machine");
        assert_eq!((made.cpus, made.memory), (2, GIB));
        let boot = made.boot.expect("it boots");
        assert_eq!(boot.block, made.blocks[0].name);
        assert_eq!(boot.by(), machine::boot::By::Kernel);
        assert_eq!(guest.kernel, Path::new("/usr/lib/virtax/straddle/bzImage"));
    }

    #[test]
    fn a_disk_is_the_machines_file_and_the_guest_is_told_of_it() {
        let guest = Guest::beside(Path::new("/usr/lib/virtax/bzImage"));
        let with = booting(&guest, "boot", Some(Path::new("/disks/debian")));
        assert_eq!(with.files[0].file, "/disks/debian");
        assert_eq!(booting(&guest, "boot", None).files[0].file, NO_DISK);
        let told = |fittings: vmm::Fittings| match fittings.boot {
            Some(vmm::fittings::Boot::Kernel(kernel)) => kernel.command_line.ends_with(WITH_A_DISK),
            _ => false,
        };
        assert!(told(with) && !told(booting(&guest, "boot", None)));
    }

    #[test]
    fn a_disks_name_reaches_no_other_directory_and_no_missing_file() {
        let disks = tempfile::tempdir().expect("a directory");
        std::fs::write(disks.path().join("debian"), "").expect("a file");
        let file = |name: &str| disk_file(disks.path(), name);
        assert_eq!(file("debian").expect("found"), disks.path().join("debian"));
        for wrong in ["../debian", "", "/etc/passwd", "gone"] {
            assert!(file(wrong).is_err(), "{wrong}");
        }
    }
}
