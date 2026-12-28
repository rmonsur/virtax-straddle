//! The ports where second sides wait for their first, one for each machine.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, TcpListener};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Context;

const PORTS: std::ops::Range<u16> = 7300..7400;

/// The ports given to machines whose vmm may not listen yet: two machines
/// that start at once never get the same one.
#[derive(Clone, Default)]
pub struct Ports(Arc<Mutex<BTreeSet<u16>>>);

/// A port that is one machine's until this is dropped.
pub struct Port {
    number: u16,
    of: Ports,
}

impl Ports {
    fn taken(&self) -> MutexGuard<'_, BTreeSet<u16>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A port that is no other machine's and that nothing listens on, looked
    /// for from a place that differs from one machine to the next.
    pub fn take(&self, at: Ipv4Addr, from: u8) -> anyhow::Result<Port> {
        let mut taken = self.taken();
        let number = PORTS
            .cycle()
            .skip(usize::from(from) % PORTS.len())
            .take(PORTS.len())
            .find(|port| !taken.contains(port) && TcpListener::bind((at, *port)).is_ok())
            .with_context(|| format!("no port from {PORTS:?} is free at {at}"))?;
        taken.insert(number);
        Ok(Port {
            number,
            of: self.clone(),
        })
    }
}

impl Port {
    pub fn number(&self) -> u16 {
        self.number
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        self.of.taken().remove(&self.number);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An address of this test's own, so that no other test has its ports.
    const AT: Ipv4Addr = Ipv4Addr::new(127, 73, 0, 1);

    #[test]
    fn machines_that_start_at_once_get_a_port_each() {
        let ports = Ports::default();
        let first = ports.take(AT, 5).unwrap();
        let second = ports.take(AT, 5).unwrap();
        assert_eq!((first.number(), second.number()), (7305, 7306));
    }

    #[test]
    fn a_port_is_free_again_once_its_machine_ended() {
        let ports = Ports::default();
        drop(ports.take(AT, 20).unwrap());
        assert_eq!(ports.take(AT, 20).unwrap().number(), 7320);
    }

    #[test]
    fn a_port_something_else_listens_on_is_passed_over() {
        let _other = TcpListener::bind((AT, 7340)).unwrap();
        assert_eq!(Ports::default().take(AT, 40).unwrap().number(), 7341);
    }

    #[test]
    fn a_worker_with_no_port_left_says_so() {
        let ports = Ports::default();
        let all: Vec<Port> = PORTS.map(|_| ports.take(AT, 60).unwrap()).collect();
        assert_eq!(all.len(), PORTS.len());
        assert!(ports.take(AT, 60).is_err());
    }
}
