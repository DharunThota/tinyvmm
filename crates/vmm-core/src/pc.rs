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

use std::io::Write;
use std::sync::{Arc, Mutex};

use devices::serial::{Serial, PORT_COUNT};

use crate::vm::{ExitAction, ExitHandler, StopReason};

/// COM1's base port and interrupt (IBM PC I/O map; ISA IRQ 4).
pub const COM1_BASE: u16 = 0x3f8;
pub const COM1_GSI: u32 = 4;

/// i8042 keyboard-controller command port, and the "pulse output port bit 0"
/// command that resets the CPU (Intel 8042 command set; Linux's reboot.c).
pub const I8042_COMMAND_PORT: u16 = 0x64;
pub const I8042_CMD_RESET_CPU: u8 = 0xfe;

/// The I/O-port side of the machine.
pub struct PcBus<W: Write> {
    serial: Arc<Mutex<Serial<W>>>,
    trace_unknown: bool,
}

impl<W: Write> PcBus<W> {
    pub fn new(serial: Arc<Mutex<Serial<W>>>) -> Self {
        PcBus { serial, trace_unknown: std::env::var_os("TINYVMM_TRACE_IO").is_some() }
    }

    fn com1_offset(port: u16) -> Option<u8> {
        (COM1_BASE..COM1_BASE + PORT_COUNT).contains(&port).then(|| (port - COM1_BASE) as u8)
    }
}

impl<W: Write> ExitHandler for PcBus<W> {
    fn io_in(&mut self, port: u16, data: &mut [u8]) -> ExitAction {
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
        } else if port == I8042_COMMAND_PORT && data.first() == Some(&I8042_CMD_RESET_CPU) {
            return ExitAction::Stop(StopReason::GuestReset);
        } else if self.trace_unknown {
            eprintln!("tinyvmm: io: out port 0x{port:04x} <- {data:02x?}");
        }
        ExitAction::Continue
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
}
