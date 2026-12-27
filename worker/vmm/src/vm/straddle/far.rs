//! The second server's way to the machine's devices, which are the first's.

use std::sync::{Arc, Mutex, OnceLock, mpsc};

use kvm_ioctls::VmFd;
use straddle::aside::{Aside, DeviceAccess, MOST_BYTES, Space};
use straddle::guest::INTERRUPT;

use super::Shared;
use super::doors::interrupt_any;
use crate::vm::bus::{self, Bus, Device, lock, read_le, write_le};

/// Where the answers to this server's questions arrive. It asks one at a
/// time: it has one processor.
static ANSWERS: OnceLock<Mutex<mpsc::Receiver<Aside>>> = OnceLock::new();

pub fn answers_from(receiver: mpsc::Receiver<Aside>) -> anyhow::Result<()> {
    ANSWERS
        .set(Mutex::new(receiver))
        .map_err(|_| anyhow::anyhow!("the answers are heard already"))
}

pub fn ask(engine: &Shared, question: Aside) -> anyhow::Result<Aside> {
    let answers = ANSWERS
        .get()
        .ok_or_else(|| anyhow::anyhow!("nobody hears the answers yet"))?;
    let answers = lock(answers);
    engine.tell(question)?;
    Ok(answers.recv()?)
}

/// What a processor reads where there is no device.
const NOTHING: u8 = 0xff;

pub struct Far {
    vm: Arc<VmFd>,
    engine: Shared,
    space: Space,
}

impl Far {
    pub fn buses(vm: &Arc<VmFd>, engine: &Shared) -> (Bus, Bus) {
        let whole = |space| {
            let mut bus = Bus::default();
            let (vm, engine) = (vm.clone(), engine.clone());
            bus.insert(0, u64::MAX, bus::shared(Self { vm, engine, space }));
            bus
        };
        (whole(Space::Ports), whole(Space::Memory))
    }

    fn access(&self, address: u64, length: usize, value: Option<u64>) -> anyhow::Result<u64> {
        let length = u8::try_from(length).unwrap_or(u8::MAX);
        anyhow::ensure!(length <= MOST_BYTES, "{length} bytes at once");
        let access = DeviceAccess {
            space: self.space,
            address,
            length,
            value,
        };
        match ask(&self.engine, Aside::Access(access))? {
            Aside::Answer(value) => Ok(value),
            other => anyhow::bail!("answered with {other:?}"),
        }
    }
}

impl Device for Far {
    fn read(&mut self, address: u64, data: &mut [u8]) {
        match self.access(address, data.len(), None) {
            Ok(value) => write_le(data, value),
            Err(error) => {
                tracing::error!(space = ?self.space, address, "a far device cannot be read: {error:#}");
                data.fill(NOTHING);
            }
        }
    }

    fn write(&mut self, address: u64, data: &[u8]) {
        let value = read_le(data);
        let done = match (self.space, address) {
            (Space::Ports, INTERRUPT) => interrupt_any(&self.vm, &self.engine, value),
            _ => self.access(address, data.len(), Some(value)).map(drop),
        };
        if let Err(error) = done {
            tracing::error!(space = ?self.space, address, "a far device cannot be written: {error:#}");
        }
    }
}
