//! The legacy PC devices a Linux guest reaches through I/O ports (M1).
//!
//! Only two are emulated:
//!
//! - **COM1**, a 16550A UART (`devices::serial`): the console.
//! - **The i8042 reset line.** With `reboot=k` on the command line, Linux
//!   restarts by writing 0xFE to the keyboard controller's command port
//!   (`arch/x86/kernel/reboot.c`, `BOOT_KBD`), which on a PC pulses the CPU
//!   reset line. tinyvmm treats that as "the guest asked to stop". It is also
//!   how `panic=1` ends a run, one second after a panic.
//!
//! Every other port reads as 0xFF, like an unpopulated ISA bus, and ignores
//! writes. The PIC, PIT and speaker port are handled inside KVM
//! (`Platform::Pc`), so they never reach this code.
//!
//! Set `TINYVMM_TRACE_IO=1` to log every access to a port nothing emulates.
//!
//! MMIO (M6): the generation-ID device's page at [`GENID_MMIO_BASE`]. Any
//! other MMIO address is left unhandled, so the run loop stops with the C5
//! diagnostic.
//!
//! Snapshot trigger (M3): a [`MarkerWatch`] around the console output raises a
//! flag when the guest prints a chosen marker, and a bus built with
//! [`PcBus::with_snapshot_request`] turns that flag into
//! [`StopReason::SnapshotRequested`] at the end of the same exit.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use devices::genid::{decode_barrier_write, encode_registration, BarrierWrite, GenIdDevice, REGION_SIZE as GENID_REGION_SIZE};

use crate::barrier::BarrierHandle;
use devices::serial::{Serial, PORT_COUNT};

use crate::vm::{ExitAction, ExitHandler, StopReason};

/// COM1's base port and interrupt (IBM PC I/O map; ISA IRQ 4).
pub const COM1_BASE: u16 = 0x3f8;
pub const COM1_GSI: u32 = 4;

/// i8042 keyboard-controller command port, and the "pulse output port bit 0"
/// command that resets the CPU (Intel 8042 command set; Linux's reboot.c).
pub const I8042_COMMAND_PORT: u16 = 0x64;
pub const I8042_CMD_RESET_CPU: u8 = 0xfe;

/// Guest-physical base of the generation-ID device: the first page of the MMIO
/// gap (`boot::MMIO_GAP_START`). Guest code finds it here
/// (`guest/include/genid.h`, `GENID_MMIO_BASE`); keep the two in step.
pub const GENID_MMIO_BASE: u64 = crate::boot::MMIO_GAP_START;

/// The readiness-barrier port (M7; protocol in `devices::genid`,
/// `guest/include/genid_barrier.h`). Chosen because a traced boot of the
/// pinned guest touches no unemulated port except 0x60/0x64 (i8042) and 0x87
/// (DMA page register, used for I/O delays), so nothing the kernel does can
/// be mistaken for a watcher. One 32-bit port.
pub const BARRIER_PORT: u16 = 0x0f40;

/// Snapshot marker printed by the initramfs helper `/bin/snapshot-now`.
pub const DEFAULT_SNAPSHOT_MARKER: &str = "TINYVMM:SNAPSHOT-NOW";

/// A writer that passes everything through to `inner` and sets `seen` once
/// the byte stream contains `marker`. Matches across write boundaries, since
/// the UART delivers the console one byte per write.
pub struct MarkerWatch<W: Write> {
    inner: W,
    marker: Vec<u8>,
    window: VecDeque<u8>,
    seen: Arc<AtomicBool>,
}

impl<W: Write> MarkerWatch<W> {
    /// `marker` must not be empty.
    pub fn new(inner: W, marker: &str, seen: Arc<AtomicBool>) -> Self {
        assert!(!marker.is_empty(), "an empty marker would match at once");
        MarkerWatch { inner, marker: marker.as_bytes().to_vec(), window: VecDeque::new(), seen }
    }
}

impl<W: Write> Write for MarkerWatch<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        for &b in buf {
            if self.window.len() == self.marker.len() {
                self.window.pop_front();
            }
            self.window.push_back(b);
            if self.window.iter().eq(self.marker.iter()) {
                self.seen.store(true, Ordering::Release);
            }
        }
        self.inner.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// The I/O-port side of the machine.
pub struct PcBus<W: Write> {
    serial: Arc<Mutex<Serial<W>>>,
    trace_unknown: bool,
    snapshot_request: Option<Arc<AtomicBool>>,
    genid: Option<GenIdDevice>,
    barrier: Option<BarrierHandle>,
}

impl<W: Write> PcBus<W> {
    pub fn new(serial: Arc<Mutex<Serial<W>>>) -> Self {
        PcBus { serial, trace_unknown: std::env::var_os("TINYVMM_TRACE_IO").is_some(), snapshot_request: None, genid: None, barrier: None }
    }

    /// Map the generation-ID device at [`GENID_MMIO_BASE`].
    pub fn with_genid(mut self, device: GenIdDevice) -> Self {
        self.genid = Some(device);
        self
    }

    /// Serve the barrier port at [`BARRIER_PORT`] from `handle`.
    pub fn with_barrier(mut self, handle: BarrierHandle) -> Self {
        self.barrier = Some(handle);
        self
    }

    /// Offset into the generation-ID page, if the whole access lies in it.
    fn genid_offset(&self, addr: u64, len: usize) -> Option<u64> {
        let offset = addr.checked_sub(GENID_MMIO_BASE)?;
        (self.genid.is_some() && offset + len as u64 <= GENID_REGION_SIZE).then_some(offset)
    }

    /// Stop with [`StopReason::SnapshotRequested`] after the first exit at
    /// which `flag` is set (it is cleared when acted on).
    pub fn with_snapshot_request(mut self, flag: Arc<AtomicBool>) -> Self {
        self.snapshot_request = Some(flag);
        self
    }

    fn snapshot_requested(&self) -> bool {
        self.snapshot_request.as_ref().is_some_and(|f| f.swap(false, Ordering::AcqRel))
    }

    fn com1_offset(port: u16) -> Option<u8> {
        (COM1_BASE..COM1_BASE + PORT_COUNT).contains(&port).then(|| (port - COM1_BASE) as u8)
    }
}

impl<W: Write> ExitHandler for PcBus<W> {
    fn io_in(&mut self, port: u16, data: &mut [u8]) -> ExitAction {
        if port == BARRIER_PORT {
            if let (Some(barrier), 4) = (&self.barrier, data.len()) {
                // inl: register a watcher; the id is the value read.
                data.copy_from_slice(&encode_registration(barrier.register()).to_le_bytes());
                return ExitAction::Continue;
            }
        }
        match Self::com1_offset(port) {
            // The UART's registers are all one byte wide.
            Some(offset) if data.len() == 1 => data[0] = self.serial.lock().unwrap().read(offset),
            _ => {
                if self.trace_unknown {
                    eprintln!("tinyvmm: io: in  port 0x{port:04x} ({} bytes) -> 0xff", data.len());
                }
                data.fill(0xff);
            }
        }
        ExitAction::Continue
    }

    fn io_out(&mut self, port: u16, data: &[u8]) -> ExitAction {
        if let (Some(offset), [byte]) = (Self::com1_offset(port), data) {
            self.serial.lock().unwrap().write(offset, *byte);
            if self.snapshot_requested() {
                return ExitAction::Stop(StopReason::SnapshotRequested);
            }
        } else if let (BARRIER_PORT, Some(barrier), Ok(bytes)) = (port, &self.barrier, <[u8; 4]>::try_from(data)) {
            match decode_barrier_write(u32::from_le_bytes(bytes)) {
                BarrierWrite::Acknowledge { id, generation_low24 } => barrier.acknowledge(id, generation_low24),
                BarrierWrite::Deregister { id } => barrier.deregister(id),
            }
        } else if port == I8042_COMMAND_PORT && data.first() == Some(&I8042_CMD_RESET_CPU) {
            return ExitAction::Stop(StopReason::GuestReset);
        } else if self.trace_unknown {
            eprintln!("tinyvmm: io: out port 0x{port:04x} <- {data:02x?}");
        }
        ExitAction::Continue
    }

    fn mmio_read(&mut self, addr: u64, data: &mut [u8]) -> Option<ExitAction> {
        let offset = self.genid_offset(addr, data.len())?;
        self.genid.as_ref()?.read(offset, data);
        Some(ExitAction::Continue)
    }

    fn mmio_write(&mut self, addr: u64, data: &[u8]) -> Option<ExitAction> {
        let offset = self.genid_offset(addr, data.len())?;
        self.genid.as_mut()?.write(offset, data);
        if self.trace_unknown {
            eprintln!("tinyvmm: genid: ignored write of {data:02x?} at offset 0x{offset:x} (read-only)");
        }
        Some(ExitAction::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bus() -> PcBus<Vec<u8>> {
        PcBus::new(Arc::new(Mutex::new(Serial::new(Vec::new(), Box::new(|| {})))))
    }

    #[test]
    fn com1_writes_reach_the_uart() {
        let mut b = bus();
        assert_eq!(b.io_out(COM1_BASE, b"A"), ExitAction::Continue);
        assert_eq!(b.serial.lock().unwrap().read(devices::serial::reg::SCR), 0);
        b.io_out(COM1_BASE + 7, &[0x5a]); // scratch register
        let mut v = [0u8];
        b.io_in(COM1_BASE + 7, &mut v);
        assert_eq!(v[0], 0x5a);
    }

    #[test]
    fn keyboard_controller_reset_stops_the_vm() {
        let mut b = bus();
        assert_eq!(b.io_out(I8042_COMMAND_PORT, &[0xfe]), ExitAction::Stop(StopReason::GuestReset));
        assert_eq!(b.io_out(I8042_COMMAND_PORT, &[0xad]), ExitAction::Continue, "other 8042 commands ignored");
    }

    #[test]
    fn unknown_ports_float_high() {
        let mut b = bus();
        let mut v = [0u8; 2];
        b.io_in(0x2f8, &mut v);
        assert_eq!(v, [0xff, 0xff]);
    }

    #[test]
    fn marker_across_single_byte_writes_requests_a_snapshot_once() {
        let seen = Arc::new(AtomicBool::new(false));
        let out = MarkerWatch::new(Vec::new(), "SNAP!", Arc::clone(&seen));
        let mut b = PcBus::new(Arc::new(Mutex::new(Serial::new(out, Box::new(|| {})))))
            .with_snapshot_request(Arc::clone(&seen));
        // "SNASNAP!": a false start, then the marker; byte by byte, as the UART sends.
        let mut actions = Vec::new();
        for &c in b"SNASNAP!x" {
            actions.push(b.io_out(COM1_BASE, &[c]));
        }
        let stop = ExitAction::Stop(StopReason::SnapshotRequested);
        assert_eq!(actions.iter().filter(|&&a| a == stop).count(), 1);
        assert_eq!(actions[7], stop, "stops on the marker's last byte");
        assert!(!seen.load(Ordering::Acquire), "the request is consumed");
    }

    #[test]
    fn marker_watch_passes_output_through_unchanged() {
        let seen = Arc::new(AtomicBool::new(false));
        let mut w = MarkerWatch::new(Vec::new(), "abc", Arc::clone(&seen));
        w.write_all(b"xxab").unwrap();
        assert!(!seen.load(Ordering::Acquire));
        w.write_all(b"cyy").unwrap();
        assert!(seen.load(Ordering::Acquire));
        assert_eq!(w.inner, b"xxabcyy");
    }

    #[test]
    fn genid_page_is_routed_and_nothing_else_is() {
        let mut b = bus().with_genid(GenIdDevice::new(5, [0x11; 16]));
        let mut v = [0u8; 4];
        assert_eq!(b.mmio_read(GENID_MMIO_BASE + 4, &mut v), Some(ExitAction::Continue));
        assert_eq!(u32::from_le_bytes(v), 5);
        assert_eq!(b.mmio_write(GENID_MMIO_BASE + 4, &[0; 4]), Some(ExitAction::Continue));
        // Just past the page, or straddling its end: not the device's.
        assert_eq!(b.mmio_read(GENID_MMIO_BASE + GENID_REGION_SIZE, &mut v), None);
        assert_eq!(b.mmio_read(GENID_MMIO_BASE + GENID_REGION_SIZE - 2, &mut v), None);
        assert_eq!(b.mmio_read(GENID_MMIO_BASE - 4, &mut v), None);
        // And with no device mapped, nothing is.
        assert_eq!(bus().mmio_read(GENID_MMIO_BASE, &mut v), None);
    }
}
