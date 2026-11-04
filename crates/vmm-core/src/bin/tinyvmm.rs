//! `tinyvmm` - boot a Linux guest with its console on this terminal (M1),
//! snapshot it, and restore clones of it (M3).
//!
//! ```text
//! tinyvmm --kernel PATH [--initrd PATH] [--mem MIB] [--cmdline STR] [boot and run options]
//! tinyvmm --restore SNAPSHOT [run options]
//!
//! run options: [--timeout SECS] [--snapshot PATH [--snapshot-on MARKER]]
//! ```
//!
//! The guest's serial console (COM1) is wired to stdout, and stdin is fed to it.
//! Messages from tinyvmm itself go to stderr, prefixed `tinyvmm:`.
//!
//! With `--snapshot PATH`, the first time the guest prints MARKER (default
//! `TINYVMM:SNAPSHOT-NOW`, which the guest's `snapshot-now` command prints),
//! tinyvmm stops the vCPU, writes a snapshot to PATH, and exits. With
//! `--restore`, it resumes that snapshot; guest RAM is the snapshot file
//! mapped copy-on-write, so any number of clones can run from one file.
//!
//! The guest sees a generation-ID device at 0xd000_0000 (M6): generation 1 at
//! boot, and on every restore the snapshot's generation + 1 with a fresh
//! UUID from the host CSPRNG (SRS FR-6.2, FR-6.3).
//!
//! Exit status: 0 when the guest resets itself (`reboot -f`, or after a panic
//! with `panic=1`; check the log for "Kernel panic") or a snapshot was written,
//! 1 on any VMM error (with the SRS C5 diagnostic on stderr), 2 on bad arguments.

use std::io::{self, Read};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use devices::genid::GenIdDevice;
use devices::serial::{Serial, SerialState};
use genid::Generation;
use snapshot::{Section, Tag};
use vmm_core::boot::DEFAULT_CMDLINE;
use vmm_core::pc::{MarkerWatch, PcBus, COM1_GSI, DEFAULT_SNAPSHOT_MARKER};
use vmm_core::{Platform, RunPolicy, StopReason, Vm, VmConfig};

/// Snapshot sections for device state (SRS FR-4.3): the COM1 UART, and the
/// generation the snapshotted VM was running as.
const TAG_UART: Tag = Tag::new("UART");
const TAG_GENID: Tag = Tag::new("GENID");

const DEFAULT_MEM_MIB: usize = 256; // SRS FR-1.2

struct Args {
    kernel: Option<String>,
    initrd: Option<String>,
    mem_mib: usize,
    cmdline: String,
    timeout: Option<Duration>,
    snapshot: Option<PathBuf>,
    snapshot_on: String,
    restore: Option<PathBuf>,
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: tinyvmm --kernel PATH [--initrd PATH] [--mem MIB] [--cmdline STR] [run options]\n\
         \x20      tinyvmm --restore SNAPSHOT [run options]\n\
         run options: [--timeout SECS] [--snapshot PATH [--snapshot-on MARKER]]\n\
         defaults: --mem {DEFAULT_MEM_MIB}, --cmdline \"{DEFAULT_CMDLINE}\",\n\
         \x20         --snapshot-on {DEFAULT_SNAPSHOT_MARKER}, no timeout"
    );
    ExitCode::from(2)
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        kernel: None,
        initrd: None,
        mem_mib: DEFAULT_MEM_MIB,
        cmdline: DEFAULT_CMDLINE.to_string(),
        timeout: None,
        snapshot: None,
        snapshot_on: DEFAULT_SNAPSHOT_MARKER.to_string(),
        restore: None,
    };
    let mut boot_flag_given = false;
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--kernel" => args.kernel = Some(value()?),
            "--initrd" => {
                args.initrd = Some(value()?);
                boot_flag_given = true;
            }
            "--mem" => {
                args.mem_mib = value()?.parse().map_err(|_| "--mem takes a number of MiB")?;
                boot_flag_given = true;
            }
            "--cmdline" => {
                args.cmdline = value()?;
                boot_flag_given = true;
            }
            "--timeout" => {
                let secs: u64 = value()?.parse().map_err(|_| "--timeout takes whole seconds")?;
                args.timeout = Some(Duration::from_secs(secs));
            }
            "--snapshot" => args.snapshot = Some(value()?.into()),
            "--snapshot-on" => {
                args.snapshot_on = value()?;
                if args.snapshot_on.is_empty() {
                    return Err("--snapshot-on needs a non-empty marker".into());
                }
            }
            "--restore" => args.restore = Some(value()?.into()),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    match (&args.kernel, &args.restore) {
        (None, None) => return Err("--kernel or --restore is required".into()),
        (Some(_), Some(_)) => return Err("--kernel and --restore are mutually exclusive".into()),
        // RAM size, kernel, initramfs and command line all come from the snapshot.
        (None, Some(_)) if boot_flag_given => {
            return Err("--initrd, --mem and --cmdline only apply when booting with --kernel".into())
        }
        _ => {}
    }
    Ok(args)
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("tinyvmm: {msg}");
            return usage();
        }
    };
    match run(args) {
        Ok(StopReason::GuestReset) => {
            eprintln!("tinyvmm: guest requested reset; stopping");
            ExitCode::SUCCESS
        }
        Ok(StopReason::Halted) => {
            eprintln!("tinyvmm: guest halted");
            ExitCode::SUCCESS
        }
        // run() has written the snapshot and reported it.
        Ok(StopReason::SnapshotRequested) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tinyvmm: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<StopReason, Box<dyn std::error::Error>> {
    let (mut vm, uart_state, generation) = match (&args.kernel, &args.restore) {
        (Some(kernel), _) => (boot(&args, kernel)?, None, Generation::boot()?),
        (None, Some(path)) => {
            let (vm, meta, stats) = Vm::restore_snapshot(path)?;
            let uart = meta.require(TAG_UART)?;
            let uart = SerialState::from_bytes(uart).map_err(|why| format!("snapshot UART section: {why}"))?;
            // FR-6.2: this copy is a new generation, with its own UUID.
            let parent = Generation::from_bytes(meta.require(TAG_GENID)?)?;
            let generation = parent.after_restore()?;
            eprintln!(
                "tinyvmm: restored {} ({} MiB RAM, copy-on-write) in {:.2} ms (metadata {:.2} ms, KVM state {:.2} ms)",
                path.display(),
                vm.memory().size() >> 20,
                (stats.read + stats.install).as_secs_f64() * 1e3,
                stats.read.as_secs_f64() * 1e3,
                stats.install.as_secs_f64() * 1e3,
            );
            eprintln!("tinyvmm: generation {} -> {}", parent.counter, generation.counter);
            (vm, Some(uart), generation)
        }
        (None, None) => unreachable!("parse_args requires one of them"),
    };
    eprintln!("tinyvmm: generation {} uuid {}", generation.counter, hex(&generation.uuid));

    // COM1: output to our stdout (watched for the snapshot marker), interrupts
    // on IRQ 4.
    let marker_seen = Arc::new(AtomicBool::new(false));
    let out = MarkerWatch::new(io::stdout(), &args.snapshot_on, Arc::clone(&marker_seen));
    let irq = vm.irq_line(COM1_GSI)?;
    let mut uart = Serial::new(out, Box::new(move || irq.trigger()));
    if let Some(state) = &uart_state {
        uart.restore_state(state);
    }
    let serial = Arc::new(Mutex::new(uart));

    // Host stdin -> guest serial input. Waits while the UART's buffer is full
    // rather than dropping keystrokes. Ends quietly at EOF.
    let input = Arc::clone(&serial);
    thread::Builder::new().name("serial-stdin".into()).spawn(move || {
        let mut buf = [0u8; 64];
        let mut stdin = io::stdin().lock();
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 {
                break;
            }
            let mut sent = 0;
            while sent < n {
                let took = input.lock().unwrap().enqueue_input(&buf[sent..n]);
                sent += took;
                if took == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
    })?;

    let mut bus = PcBus::new(Arc::clone(&serial)).with_genid(GenIdDevice::new(generation.counter, generation.uuid));
    if args.snapshot.is_some() {
        bus = bus.with_snapshot_request(marker_seen);
    }
    let policy = RunPolicy { max_exits: None, deadline: args.timeout };
    let stats = vm.run_with(&policy, &mut bus)?;
    eprintln!(
        "tinyvmm: {} exits in {:.2} s",
        stats.exit_count,
        stats.elapsed.as_secs_f64()
    );

    if stats.stop_reason == StopReason::SnapshotRequested {
        let path = args.snapshot.as_ref().expect("only requested when --snapshot was given");
        let uart = serial.lock().unwrap().state();
        let devices = vec![
            Section { tag: TAG_UART, data: uart.to_bytes() },
            Section { tag: TAG_GENID, data: generation.to_bytes() },
        ];
        let saved = vm.save_snapshot(path, devices)?;
        eprintln!(
            "tinyvmm: snapshot written to {} ({} MiB RAM, {} MSRs; capture {:.2} ms, write {:.0} ms)",
            path.display(),
            saved.ram_size >> 20,
            saved.msr_count,
            saved.capture.as_secs_f64() * 1e3,
            saved.write.as_secs_f64() * 1e3,
        );
    }
    Ok(stats.stop_reason)
}

/// Create a fresh VM and load the kernel, initramfs and command line into it.
fn boot(args: &Args, kernel_path: &str) -> Result<Vm, Box<dyn std::error::Error>> {
    let kernel = std::fs::read(kernel_path).map_err(|e| format!("reading {kernel_path}: {e}"))?;
    let initrd = match &args.initrd {
        Some(p) => Some(std::fs::read(p).map_err(|e| format!("reading {p}: {e}"))?),
        None => None,
    };
    let mut vm = Vm::with_config(VmConfig {
        ram_base: 0,
        ram_size: args.mem_mib << 20,
        platform: Platform::Pc,
    })?;
    let loaded = vm.setup_linux_boot(&kernel, initrd.as_deref(), &args.cmdline)?;
    eprintln!(
        "tinyvmm: {} MiB RAM, kernel entry 0x{:x}, initramfs {} bytes",
        args.mem_mib,
        loaded.entry,
        initrd.as_ref().map_or(0, Vec::len)
    );
    Ok(vm)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
