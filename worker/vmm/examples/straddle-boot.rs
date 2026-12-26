//! Boots a kernel and an initramfs in one vmm and shows the machine's
//! console, until the machine switches itself off.
//!
//! `straddle-boot VMM KERNEL INITRAMFS DISK MEMORY_MIB [CPUS]`. The machine is
//! on two servers when STRADDLE_PEER says where the second one listens, and on
//! the second one when STRADDLE_LISTEN says where to listen. Both then need
//! STRADDLE_LENT_MIB, STRADDLE_BORROW_MIB and STRADDLE_KEY_FILE.

use std::error::Error;
use std::io::Write;
use std::time::Instant;

use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use virtax_machine::proto as machine;
use virtax_program::testing::{Running, unix};
use virtax_vmm::vmm_client::VmmClient;
use virtax_vmm::*;

const MACHINE: &str = "straddle";
const COMMAND_LINE: &str = "console=ttyS0 reboot=k panic=-1 no_timer_check nokaslr";

fn setting(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| format!("{name} is not set"))
}

fn side() -> Result<Option<ShareRequest>, Box<dyn Error>> {
    let (side, at) = match (setting("STRADDLE_PEER"), setting("STRADDLE_LISTEN")) {
        (Ok(peer), _) => (share_request::Side::First, peer),
        (_, Ok(listen)) => (share_request::Side::Second, listen),
        _ => return Ok(None),
    };
    Ok(Some(ShareRequest {
        machine: MACHINE.into(),
        side: side.into(),
        at,
        lent_mib: setting("STRADDLE_LENT_MIB")?.parse()?,
        borrow_mib: setting("STRADDLE_BORROW_MIB")?.parse()?,
        key: std::fs::read(setting("STRADDLE_KEY_FILE")?)?,
    }))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let (vmm, kernel, initramfs, disk, mib, cpus) = match &arguments[..] {
        [vmm, kernel, initramfs, disk, mib] => (vmm, kernel, initramfs, disk, mib, 1),
        [vmm, kernel, initramfs, disk, mib, cpus] => {
            (vmm, kernel, initramfs, disk, mib, cpus.parse()?)
        }
        _ => return Err("usage: straddle-boot VMM KERNEL INITRAMFS DISK MEMORY_MIB [CPUS]".into()),
    };
    let memory = mib.parse::<u64>()? << 20;
    let directory = tempfile::tempdir()?;
    let orders = directory.path().join("vmm.sock");
    let mut running = Running::start(vmm, &["--orders", orders.to_str().ok_or("a path")?]);
    let mut vmm = VmmClient::new(unix(&mut running, &orders).await);

    let (_typing, typed) = mpsc::channel::<ConsoleRequest>(1);
    let mut written = vmm.console(ReceiverStream::new(typed)).await?.into_inner();
    let console = tokio::spawn(async move {
        while let Ok(Some(characters)) = written.message().await {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(&characters.bytes);
            let _ = out.flush();
        }
    });
    let mut changes = vmm.changes(ChangesRequest::default()).await?.into_inner();

    let started = Instant::now();
    let extra = std::env::var("STRADDLE_CMDLINE").unwrap_or_default();
    if let Some(asked) = side()? {
        vmm.share(asked).await?;
    }
    vmm.take(TakeRequest {
        machine: Some(machine::Machine {
            id: MACHINE.into(),
            cpus,
            memory,
            most: Some(machine::Most { cpus, memory }),
            blocks: vec![machine::Block {
                name: "boot".into(),
                volume: "boot".into(),
            }],
            boot: Some(machine::Boot {
                by: machine::boot::By::Kernel.into(),
                block: "boot".into(),
            }),
            nets: Vec::new(),
        }),
        fittings: Some(Fittings {
            interrupt_controller: virtax_vmm::proto::saved::InterruptController::GicV3.into(),
            seen: None,
            boot: Some(fittings::Boot::Kernel(KernelBoot {
                kernel: kernel.clone(),
                command_line: format!("{COMMAND_LINE} {extra}"),
                initramfs: Some(initramfs.clone()),
            })),
            taps: Vec::new(),
            memory: None,
            assets: None,
            files: vec![File {
                block: "boot".into(),
                file: disk.clone(),
            }],
            state: None,
        }),
    })
    .await?;
    vmm.start(StartRequest::default()).await?;
    println!("straddle-boot: started after {:?}", started.elapsed());
    // The second server's vmm ends with the machine, and says no more.
    let second = std::env::var_os("STRADDLE_LISTEN").is_some();
    loop {
        let change = match changes.message().await {
            Ok(Some(change)) => change,
            Err(_) if second => break,
            Ok(None) => break,
            Err(status) => return Err(status.into()),
        };
        if let Some(changes_answer::Holding::Busy(busy)) = change.holding
            && busy.boots > 0
            && busy.phase() == machine::Phase::Stopped
        {
            println!(
                "straddle-boot: ended after {:?}: {:?}",
                started.elapsed(),
                busy.why_ended
            );
            break;
        }
    }
    console.abort();
    running.stop().await;
    Ok(())
}
