//! `tinyvmm` - boot a Linux guest with its console on this terminal (M1).
//!
//! ```text
//! tinyvmm --kernel PATH [--initrd PATH] [--mem MIB] [--cmdline STR] [--timeout SECS]
//! ```
//!
//! The guest's serial console (COM1) is wired to stdout, and stdin is fed to it.
//! Messages from tinyvmm itself go to stderr, prefixed `tinyvmm:`.
//!
//! Exit status: 0 when the guest resets itself (`reboot -f`, or after a panic
//! with `panic=1`; check the log for "Kernel panic"), 1 on any VMM error (with
//! the SRS C5 diagnostic on stderr), 2 on bad arguments.

use std::io::{self, Read};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use devices::serial::Serial;
use vmm_core::boot::DEFAULT_CMDLINE;
use vmm_core::pc::{PcBus, COM1_GSI};
use vmm_core::{Platform, RunPolicy, StopReason, Vm, VmConfig};

const DEFAULT_MEM_MIB: usize = 256; // SRS FR-1.2

struct Args {
    kernel: String,
    initrd: Option<String>,
    mem_mib: usize,
    cmdline: String,
    timeout: Option<Duration>,
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: tinyvmm --kernel PATH [--initrd PATH] [--mem MIB] [--cmdline STR] [--timeout SECS]\n\
         defaults: --mem {DEFAULT_MEM_MIB}, --cmdline \"{DEFAULT_CMDLINE}\", no timeout"
    );
    ExitCode::from(2)
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        kernel: String::new(),
        initrd: None,
        mem_mib: DEFAULT_MEM_MIB,
        cmdline: DEFAULT_CMDLINE.to_string(),
        timeout: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--kernel" => args.kernel = value()?,
            "--initrd" => args.initrd = Some(value()?),
            "--mem" => args.mem_mib = value()?.parse().map_err(|_| "--mem takes a number of MiB")?,
            "--cmdline" => args.cmdline = value()?,
            "--timeout" => {
                let secs: u64 = value()?.parse().map_err(|_| "--timeout takes whole seconds")?;
                args.timeout = Some(Duration::from_secs(secs));
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if args.kernel.is_empty() {
        return Err("--kernel is required".to_string());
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
        Err(e) => {
            eprintln!("tinyvmm: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<StopReason, Box<dyn std::error::Error>> {
    let kernel = std::fs::read(&args.kernel).map_err(|e| format!("reading {}: {e}", args.kernel))?;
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

    // COM1: output to our stdout, interrupts on IRQ 4.
    let irq = vm.irq_line(COM1_GSI)?;
    let serial = Arc::new(Mutex::new(Serial::new(io::stdout(), Box::new(move || irq.trigger()))));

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

    let mut bus = PcBus::new(serial);
    let policy = RunPolicy { max_exits: None, deadline: args.timeout };
    let stats = vm.run_with(&policy, &mut bus)?;
    eprintln!(
        "tinyvmm: {} exits in {:.2} s",
        stats.exit_count,
        stats.elapsed.as_secs_f64()
    );
    Ok(stats.stop_reason)
}
