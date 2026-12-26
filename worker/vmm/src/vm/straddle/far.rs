//! The second server's way to the machine's devices, which are the first's.

use std::sync::{Mutex, OnceLock, mpsc};

use straddle::aside::{Aside, DeviceAccess, MOST_BYTES, Space};

use super::Shared;
use super::doors::{INTERRUPT, interrupt_of};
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

pub struct Far {
    engine: Shared,
    space: Space,
}

impl Far {
    pub fn buses(engine: Shared) -> (Bus, Bus) {
        let whole = |space| {
            let mut bus = Bus::default();
            let engine = engine.clone();
            bus.insert(0, u64::MAX, bus::shared(Self { engine, space }));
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
                data.fill(0xff);
            }
        }
    }

    fn write(&mut self, address: u64, data: &[u8]) {
        let value = read_le(data);
        let done = match (self.space, address) {
            (Space::Ports, INTERRUPT) => self
                .engine
                .tell(interrupt_of(value))
                .map_err(anyhow::Error::from),
            _ => self.access(address, data.len(), Some(value)).map(drop),
        };
        if let Err(error) = done {
            tracing::error!(space = ?self.space, address, "a far device cannot be written: {error:#}");
        }
    }
}
