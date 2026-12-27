//! Which side of a machine on two servers this vmm is, as it was ordered, and
//! how it finds the other side.

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context;
use straddle::engine::Server;
use straddle::secure::{Channel, Key};

use crate::proto::{self, share_request};

/// The second side is ordered just before the first: it may still be making
/// its machine when the first side calls.
const CALLING_WITHIN: Duration = Duration::from_secs(20);
const CALL_AGAIN_AFTER: Duration = Duration::from_millis(50);
/// A second side whose first never comes would wait for ever.
const CALLED_WITHIN: Duration = Duration::from_secs(60);

pub struct Side {
    pub server: Server,
    pub lent_mib: u64,
    pub borrow_mib: usize,
    machine: String,
    at: SocketAddr,
    key: Key,
}

/// The vmm runs one machine, so it is one side of one.
static SIDE: OnceLock<Side> = OnceLock::new();

impl TryFrom<proto::ShareRequest> for Side {
    type Error = anyhow::Error;

    fn try_from(asked: proto::ShareRequest) -> anyhow::Result<Self> {
        let server = match asked.side() {
            share_request::Side::First => Server::First,
            share_request::Side::Second => Server::Second,
        };
        anyhow::ensure!(!asked.machine.is_empty(), "no machine is named");
        anyhow::ensure!(asked.borrow_mib > 0, "a side has to borrow some memory");
        Ok(Self {
            server,
            lent_mib: asked.lent_mib,
            borrow_mib: usize::try_from(asked.borrow_mib)?,
            machine: asked.machine,
            at: asked
                .at
                .parse()
                .with_context(|| format!("{} is not address:port", asked.at))?,
            key: Key::try_from(asked.key.as_slice())?,
        })
    }
}

/// Where the kernel tells whether KVM lets the processor mark pages as used.
const MARKS_PAGES: &str = "/sys/module/kvm_intel/parameters/eptad";

/// With those marks on, every walk of the guest's page tables counts as a
/// write to them, so that no server could keep a copy only to read.
fn marks_no_pages(parameter: Option<&str>) -> anyhow::Result<()> {
    anyhow::ensure!(
        parameter.is_some_and(|value| value.trim() == "N"),
        "a machine on two servers needs an Intel processor and its KVM loaded with eptad=0"
    );
    Ok(())
}

/// Makes this vmm one side of the machine it takes next.
pub fn share(asked: proto::ShareRequest) -> anyhow::Result<()> {
    marks_no_pages(std::fs::read_to_string(MARKS_PAGES).ok().as_deref())?;
    let side = Side::try_from(asked)?;
    SIDE.set(side)
        .map_err(|_| anyhow::anyhow!("this vmm is one side of a machine already"))
}

pub fn ordered() -> Option<&'static Side> {
    SIDE.get()
}

/// Which of the machine's two servers this is, if it is on two.
pub fn side() -> Option<Server> {
    ordered().map(|side| side.server)
}

impl Side {
    /// Finds the other side, which has to prove that it has the machine's
    /// key, as this one does to it.
    pub fn meet(&self) -> anyhow::Result<Channel> {
        match self.server {
            Server::First => self.call(),
            Server::Second => self.wait(),
        }
    }

    fn call(&self) -> anyhow::Result<Channel> {
        let until = Instant::now() + CALLING_WITHIN;
        loop {
            let met = TcpStream::connect_timeout(&self.at, CALLING_WITHIN)
                .and_then(|stream| Channel::connect(stream, &self.key, &self.machine));
            match met {
                Ok(channel) => return Ok(channel),
                Err(_) if Instant::now() < until => thread::sleep(CALL_AGAIN_AFTER),
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("the machine's other server is not met at {}", self.at)
                    });
                }
            }
        }
    }

    fn wait(&self) -> anyhow::Result<Channel> {
        let listener =
            TcpListener::bind(self.at).with_context(|| format!("cannot listen at {}", self.at))?;
        let (met, meeting) = std::sync::mpsc::channel::<()>();
        super::spawn("patience", move || {
            if meeting.recv_timeout(CALLED_WITHIN).is_err() {
                tracing::error!("the machine's first server did not come");
                std::process::exit(1);
            }
        })?;
        tracing::info!(at = %self.at, "waiting for the machine's first server");
        let channel = Channel::accept(&listener, &self.key, &self.machine, |from, why| {
            tracing::warn!(%from, "refused a connection that is not the machine's: {why}");
        })?;
        met.send(())?;
        Ok(channel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked() -> proto::ShareRequest {
        proto::ShareRequest {
            machine: "mch_a".into(),
            side: share_request::Side::Second.into(),
            at: "127.0.0.1:7300".into(),
            lent_mib: 512,
            borrow_mib: 256,
            key: vec![1; 32],
        }
    }

    #[test]
    fn a_side_is_as_it_was_asked() {
        let side = Side::try_from(asked()).expect("a side");
        assert_eq!(side.server, Server::Second);
        assert_eq!((side.lent_mib, side.borrow_mib), (512, 256));
    }

    #[test]
    fn a_server_whose_processor_marks_pages_is_refused() {
        assert!(marks_no_pages(Some("Y\n")).is_err());
        assert!(marks_no_pages(Some("N\n")).is_ok());
        assert!(marks_no_pages(None).is_err(), "no Intel processor");
    }

    #[test]
    fn a_side_that_makes_no_sense_is_refused() {
        let wrong: [fn(&mut proto::ShareRequest); 4] = [
            |asked| asked.key = vec![1; 16],
            |asked| asked.at = "somewhere".into(),
            |asked| asked.machine.clear(),
            |asked| asked.borrow_mib = 0,
        ];
        for change in wrong {
            let mut asked = asked();
            change(&mut asked);
            assert!(Side::try_from(asked).is_err());
        }
    }
}
