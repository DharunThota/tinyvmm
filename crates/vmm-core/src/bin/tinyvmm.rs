//! `tinyvmm` - boot a Linux guest with its console on this terminal (M1),
//! snapshot it, and restore clones of it (M3).
//!
//! ```text
//! tinyvmm --kernel PATH [--initrd PATH] [--mem MIB] [--cmdline STR] [--no-hw-rng] [run options]
//! tinyvmm --restore SNAPSHOT [run options]
//!
//! run options: [--timeout SECS] [--snapshot PATH [--snapshot-on MARKER]]
//! restore-only: [--barrier off|strict|timeout:MS] [--ready-fd N] [--genid-no-bump]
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
//! UUID from the host CSPRNG (SRS FR-6.2, FR-6.3). `--genid-no-bump` breaks
//! that on purpose: the clone keeps its parent's generation and UUID, so a
//! test can show that in-guest mitigations react to the generation signal
//! and to nothing else. Never use it for anything but that control.
//!
//! Readiness barrier (M7, SRS FR-7): watchers in the guest register with the
//! VMM and acknowledge each new generation through I/O port 0x0f40. After a
//! restore, `--barrier` decides when the clone is reported **ready**: `off`
//! (default, at resume), `strict` (once every watcher in the snapshot has
//! acknowledged), or `timeout:MS` (that, or MS after resume). The ready line
//! and an "acknowledged" line with the residual unsafe window go to file
//! descriptor `--ready-fd N` (opened by the caller), or to stderr.
//!
//! `--no-hw-rng` hides RDRAND and RDSEED from the guest (clones inherit it),
//! for a guest whose kernel CRNG initializes late, as on hosts without them.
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
use std::fs::File;
use std::os::fd::FromRawFd;
use std::time::{Duration, Instant};

use devices::genid::GenIdDevice;
use devices::serial::{Serial, SerialState};
use genid::{Barrier, DeviceState, Generation, Mode, Registry};
use vmm_core::barrier::{self, BarrierRuntime};
use snapshot::{Section, Tag};
use vmm_core::boot::DEFAULT_CMDLINE;
use vmm_core::pc::{MarkerWatch, PcBus, BARRIER_PORT, COM1_GSI, DEFAULT_SNAPSHOT_MARKER, GENID_MMIO_BASE};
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
    /// PROBE (e4-model-gap): snapshot at this host time, via the deadline kick.
    snapshot_at: Option<Duration>,
    restore: Option<PathBuf>,
    genid_no_bump: bool,
    no_hw_rng: bool,
    barrier: Mode,
    ready_fd: Option<i32>,
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: tinyvmm --kernel PATH [--initrd PATH] [--mem MIB] [--cmdline STR] [--no-hw-rng] [run options]\n\
         \x20      tinyvmm --restore SNAPSHOT [run options]\n\
         run options: [--timeout SECS] [--snapshot PATH [--snapshot-on MARKER]]\n\
         restore-only: [--barrier off|strict|timeout:MS] [--ready-fd N]\n\
         \x20             [--genid-no-bump]  (negative control: keep the parent's generation)\n\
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
        snapshot_at: None,
        restore: None,
        genid_no_bump: false,
        no_hw_rng: false,
        barrier: Mode::Disabled,
        ready_fd: None,
    };
    let mut restore_flag_given = false;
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
            "--snapshot-at" => {
                let ms: u64 = value()?.parse().map_err(|_| "--snapshot-at takes milliseconds")?;
                args.snapshot_at = Some(Duration::from_millis(ms));
            }
            "--snapshot-on" => {
                args.snapshot_on = value()?;
                if args.snapshot_on.is_empty() {
                    return Err("--snapshot-on needs a non-empty marker".into());
                }
            }
            "--restore" => args.restore = Some(value()?.into()),
            "--genid-no-bump" => {
                args.genid_no_bump = true;
                restore_flag_given = true;
            }
            "--barrier" => {
                args.barrier = value()?.parse()?;
                restore_flag_given = true;
            }
            "--ready-fd" => {
                let fd: i32 = value()?.parse().map_err(|_| "--ready-fd takes a file descriptor number")?;
                if fd <= 2 {
                    return Err("--ready-fd must not be stdin, stdout or stderr (0-2)".into());
                }
                args.ready_fd = Some(fd);
                restore_flag_given = true;
            }
            "--no-hw-rng" => {
                args.no_hw_rng = true;
                boot_flag_given = true;
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    match (&args.kernel, &args.restore) {
        (None, None) => return Err("--kernel or --restore is required".into()),
        (Some(_), Some(_)) => return Err("--kernel and --restore are mutually exclusive".into()),
        // RAM size, kernel, initramfs and command line all come from the snapshot.
        (None, Some(_)) if boot_flag_given => {
            return Err("--initrd, --mem, --cmdline and --no-hw-rng only apply when booting with --kernel \
                        (a restore inherits them from the snapshot)"
                .into())
        }
        _ => {}
    }
    if restore_flag_given && args.restore.is_none() {
        return Err("--genid-no-bump, --barrier and --ready-fd only apply with --restore".into());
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
    // Take the ready descriptor first: a control plane that passed a bad one
    // should hear so before any restore work is done.
    let ready_sink: Box<dyn io::Write + Send> = match args.ready_fd {
        Some(fd) => Box::new(open_ready_fd(fd)?),
        None => Box::new(io::stderr()),
    };
    // `restored` is how long the restore took, for the barrier's report.
    let (mut vm, uart_state, generation, registry, restored) = match (&args.kernel, &args.restore) {
        (Some(kernel), _) => (boot(&args, kernel)?, None, Generation::boot()?, Registry::default(), None),
        (None, Some(path)) => {
            let (vm, meta, stats) = Vm::restore_snapshot(path)?;
            let uart = meta.require(TAG_UART)?;
            let uart = SerialState::from_bytes(uart).map_err(|why| format!("snapshot UART section: {why}"))?;
            // FR-6.2: this copy is a new generation, with its own UUID -
            // unless the negative control asks for the parent's.
            let saved = DeviceState::from_bytes(meta.require(TAG_GENID)?)?;
            let parent = saved.generation;
            let generation = if args.genid_no_bump {
                eprintln!("tinyvmm: --genid-no-bump: NEGATIVE CONTROL, keeping the parent's generation and UUID");
                parent
            } else {
                parent.after_restore()?
            };
            eprintln!(
                "tinyvmm: restored {} ({} MiB RAM, copy-on-write) in {:.2} ms (metadata {:.2} ms, KVM state {:.2} ms)",
                path.display(),
                vm.memory().size() >> 20,
                (stats.read + stats.install).as_secs_f64() * 1e3,
                stats.read.as_secs_f64() * 1e3,
                stats.install.as_secs_f64() * 1e3,
            );
            eprintln!(
                "tinyvmm: generation {} -> {}, {} watcher(s) registered in the snapshot",
                parent.counter,
                generation.counter,
                saved.registry.len()
            );
            (vm, Some(uart), generation, saved.registry, Some(stats.read + stats.install))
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
    // The barrier. After a restore it gates the ready signal; after a boot
    // there is nothing to gate, but watchers still register so that a
    // snapshot records them.
    let (barrier_state, report) = match restored {
        Some(_) => (Barrier::arm(args.barrier, generation.counter, registry), true),
        None => (barrier::unarmed(generation.counter, registry), false),
    };
    if report {
        eprintln!("tinyvmm: barrier {} on port 0x{BARRIER_PORT:04x}", args.barrier);
    }
    // PROBE (e4-model-gap): guest TSC at resume, and host time since it was set.
    if restored.is_some() {
        let (tsc, since_set) = vm.probe_guest_tsc();
        eprintln!("PROBE resume_tsc={tsc} host_us_since_tsc_set={}", since_set.map_or(0, |d| d.as_micros()));
    }
    // FR-7.5: "resume" is now, just before the restored vCPU first runs.
    let resume = Instant::now();
    let (barrier_runtime, barrier_handle) =
        BarrierRuntime::start(barrier_state, resume, restored.unwrap_or_default(), ready_sink, report)?;
    bus = bus.with_barrier(barrier_handle.clone());

    let policy = RunPolicy { max_exits: None, deadline: args.snapshot_at.or(args.timeout) };
    let result = vm.run_with(&policy, &mut bus);
    // PROBE (e4-model-gap): a host-timed snapshot is the deadline kick.
    let result = match (result, args.snapshot_at) {
        (Err(vmm_core::Error::Timeout { .. }), Some(at)) => Ok(vmm_core::RunStats {
            exit_count: 0,
            stop_reason: StopReason::SnapshotRequested,
            elapsed: at,
        }),
        (r, _) => r,
    };
    // PROBE (e4-model-gap): guest TSC the moment the run loop returned.
    if args.snapshot.is_some() {
        eprintln!("PROBE stop_tsc={}", vm.probe_guest_tsc().0);
    }
    // Stop the barrier thread (it writes any final report) whatever happened.
    drop(barrier_runtime);
    let stats = result?;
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
            Section {
                tag: TAG_GENID,
                data: DeviceState { generation, registry: barrier_handle.registry() }.to_bytes(),
            },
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
    if args.no_hw_rng {
        vm.hide_hw_rng()?;
        eprintln!("tinyvmm: --no-hw-rng: RDRAND and RDSEED hidden from the guest");
    }
    // Announce the generation-ID device and the barrier port to the guest, the
    // way virtio-mmio devices are announced: guest code touches them only if
    // these are present (guest/include/genid_mmio.h, genid_barrier.h).
    let cmdline = format!("{} tinyvmm.genid=0x{GENID_MMIO_BASE:x} tinyvmm.barrier=0x{BARRIER_PORT:x}", args.cmdline);
    let loaded = vm.setup_linux_boot(&kernel, initrd.as_deref(), &cmdline)?;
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

/// Take ownership of the caller-provided descriptor for ready lines.
fn open_ready_fd(fd: i32) -> Result<File, String> {
    // SAFETY: fcntl(F_GETFD) only queries the descriptor table; it checks
    // that `fd` is open before anything takes ownership of it.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return Err(format!("--ready-fd {fd}: {}", io::Error::last_os_error()));
    }
    // SAFETY: `fd` is open (checked above) and was handed to this process
    // for exactly this purpose; nothing else in tinyvmm opens, uses or closes
    // descriptors above 2, so the File becomes its only owner.
    Ok(unsafe { File::from_raw_fd(fd) })
}
