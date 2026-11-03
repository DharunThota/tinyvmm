//! 16550A UART at COM1 (SRS FR-3.1).
//!
//! A pure state machine: it knows nothing about KVM. The VMM feeds it register
//! reads and writes from `KVM_EXIT_IO`, gives it an output sink (host stdout),
//! pushes host stdin into it, and supplies a callback that raises the guest's
//! interrupt line. Keeping KVM out means every register rule below is unit
//! tested without a VM (NFR-2).
//!
//! Sources:
//! - Texas Instruments, *PC16550D Universal Asynchronous Receiver/Transmitter
//!   with FIFOs*, datasheet (register map, IIR priority, loopback).
//! - Linux `include/uapi/linux/serial_reg.h` (bit names used below).
//! - Linux `drivers/tty/serial/8250/8250_port.c`, `autoconfig()`: the probes a
//!   guest runs at boot, which this model has to pass.
//!
//! Simplifications, all invisible to a guest:
//! - Transmission is instantaneous. The transmitter is always empty, so `LSR`
//!   always reports `THRE | TEMT`, and a written byte goes straight to the sink.
//! - Baud rate, word length and parity are stored but have no effect.
//! - The modem-status and line-status interrupts are never raised; nothing in
//!   this project drives modem lines or produces line errors.

use std::collections::VecDeque;
use std::io::Write;

/// Register offsets from the UART's base port (0x3F8 for COM1).
pub mod reg {
    pub const DATA: u8 = 0; // RBR on read, THR on write; DLL when LCR.DLAB=1
    pub const IER: u8 = 1; // interrupt enable; DLM when LCR.DLAB=1
    pub const IIR_FCR: u8 = 2; // IIR on read, FCR on write
    pub const LCR: u8 = 3; // line control
    pub const MCR: u8 = 4; // modem control
    pub const LSR: u8 = 5; // line status (read-only)
    pub const MSR: u8 = 6; // modem status (read-only)
    pub const SCR: u8 = 7; // scratch
}

/// Number of I/O ports the UART occupies.
pub const PORT_COUNT: u16 = 8;

// IER bits (serial_reg.h: UART_IER_*).
const IER_RDI: u8 = 0x01; // received data available
const IER_THRI: u8 = 0x02; // transmit holding register empty
const IER_MASK: u8 = 0x0f; // upper nibble reserved on a 16550A

// IIR values (serial_reg.h: UART_IIR_*).
const IIR_NO_INT: u8 = 0x01;
const IIR_THRI: u8 = 0x02;
const IIR_RDI: u8 = 0x04;
const IIR_FIFO_ENABLED: u8 = 0xc0; // both bits set = 16550A with working FIFOs

// FCR bits (serial_reg.h: UART_FCR_*).
const FCR_ENABLE_FIFO: u8 = 0x01;
const FCR_CLEAR_RCVR: u8 = 0x02;

// LCR bits.
const LCR_DLAB: u8 = 0x80; // divisor latch access

// MCR bits (serial_reg.h: UART_MCR_*).
const MCR_DTR: u8 = 0x01;
const MCR_RTS: u8 = 0x02;
const MCR_OUT1: u8 = 0x04;
const MCR_OUT2: u8 = 0x08;
const MCR_LOOP: u8 = 0x10;
const MCR_MASK: u8 = 0x1f;

// LSR bits (serial_reg.h: UART_LSR_*).
const LSR_DR: u8 = 0x01; // data ready
const LSR_THRE: u8 = 0x20; // transmit holding register empty
const LSR_TEMT: u8 = 0x40; // transmitter empty

// MSR bits (serial_reg.h: UART_MSR_*).
const MSR_CTS: u8 = 0x10;
const MSR_DSR: u8 = 0x20;
const MSR_RI: u8 = 0x40;
const MSR_DCD: u8 = 0x80;

/// With no loopback, report a connected peer: carrier detect, data set ready
/// and clear to send. Matches Firecracker's `vm-superio` serial default.
const MSR_DEFAULT: u8 = MSR_DCD | MSR_DSR | MSR_CTS;

/// Receive buffer depth. A real 16550A FIFO holds 16 bytes; a deeper buffer
/// only reduces how often the input thread waits for the guest to catch up.
pub const RX_CAPACITY: usize = 64;

/// Called whenever the UART raises an interrupt. The VMM wires this to an
/// edge-triggered pulse on the guest's IRQ 4 (COM1's ISA interrupt).
pub type InterruptTrigger = Box<dyn FnMut() + Send>;

/// A 16550A UART.
pub struct Serial<W: Write> {
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    dll: u8,
    dlm: u8,
    fifo_enabled: bool,
    /// THRE interrupt condition. Set when the THR empties (instantly, after
    /// every write) or when THRI is enabled; cleared by reading IIR while it is
    /// the reported source, or by writing THR (PC16550D, IIR description).
    thre_pending: bool,
    rx: VecDeque<u8>,
    out: W,
    irq: InterruptTrigger,
}

impl<W: Write> Serial<W> {
    pub fn new(out: W, irq: InterruptTrigger) -> Self {
        Serial {
            ier: 0,
            lcr: 0x03, // 8 data bits, the conventional reset value
            mcr: MCR_OUT2,
            scr: 0,
            dll: 0x0c, // divisor 12: 9600 baud at the PC's 1.8432 MHz clock
            dlm: 0,
            fifo_enabled: false,
            thre_pending: false,
            rx: VecDeque::with_capacity(RX_CAPACITY),
            out,
            irq,
        }
    }

    fn dlab(&self) -> bool {
        self.lcr & LCR_DLAB != 0
    }

    fn loopback(&self) -> bool {
        self.mcr & MCR_LOOP != 0
    }

    /// The interrupt the IIR would report now, highest priority first:
    /// received data, then THR empty (PC16550D, Table 4).
    fn current_iir(&self) -> u8 {
        if self.ier & IER_RDI != 0 && !self.rx.is_empty() {
            IIR_RDI
        } else if self.ier & IER_THRI != 0 && self.thre_pending {
            IIR_THRI
        } else {
            IIR_NO_INT
        }
    }

    /// Raise the interrupt line if any enabled condition is pending.
    fn update_interrupt(&mut self) {
        if self.current_iir() != IIR_NO_INT {
            (self.irq)();
        }
    }

    /// Guest reads register `offset`.
    pub fn read(&mut self, offset: u8) -> u8 {
        match offset {
            reg::DATA if self.dlab() => self.dll,
            reg::DATA => {
                let byte = self.rx.pop_front().unwrap_or(0);
                // More data still queued: keep the guest's handler coming back.
                self.update_interrupt();
                byte
            }
            reg::IER if self.dlab() => self.dlm,
            reg::IER => self.ier,
            reg::IIR_FCR => {
                let iir = self.current_iir();
                if iir == IIR_THRI {
                    // Reading IIR while it reports THRE clears that condition.
                    self.thre_pending = false;
                }
                iir | if self.fifo_enabled { IIR_FIFO_ENABLED } else { 0 }
            }
            reg::LCR => self.lcr,
            reg::MCR => self.mcr,
            reg::LSR => {
                let dr = if self.rx.is_empty() { 0 } else { LSR_DR };
                dr | LSR_THRE | LSR_TEMT
            }
            reg::MSR => {
                if self.loopback() {
                    // Loopback wires the modem-control outputs back to the
                    // modem-status inputs: RTS->CTS, DTR->DSR, OUT1->RI,
                    // OUT2->DCD. Linux's autoconfig() relies on exactly this.
                    let mut msr = 0;
                    if self.mcr & MCR_RTS != 0 { msr |= MSR_CTS; }
                    if self.mcr & MCR_DTR != 0 { msr |= MSR_DSR; }
                    if self.mcr & MCR_OUT1 != 0 { msr |= MSR_RI; }
                    if self.mcr & MCR_OUT2 != 0 { msr |= MSR_DCD; }
                    msr
                } else {
                    MSR_DEFAULT
                }
            }
            reg::SCR => self.scr,
            _ => 0xff,
        }
    }

    /// Guest writes `value` to register `offset`.
    pub fn write(&mut self, offset: u8, value: u8) {
        match offset {
            reg::DATA if self.dlab() => self.dll = value,
            reg::DATA => {
                if self.loopback() {
                    // Loopback: the transmitted byte arrives at our own receiver.
                    if self.rx.len() < RX_CAPACITY {
                        self.rx.push_back(value);
                    }
                } else {
                    // A lost console byte is not worth killing the VM over.
                    let _ = self.out.write_all(&[value]);
                    let _ = self.out.flush();
                }
                // Transmission is instant, so the THR is empty again at once.
                self.thre_pending = true;
                self.update_interrupt();
            }
            reg::IER if self.dlab() => self.dlm = value,
            reg::IER => {
                let enabling_thri = value & IER_THRI != 0 && self.ier & IER_THRI == 0;
                self.ier = value & IER_MASK;
                if enabling_thri {
                    // The THR is always empty here, so enabling THRI raises an
                    // interrupt at once - the 8250 driver waits for exactly this
                    // before it starts sending.
                    self.thre_pending = true;
                }
                self.update_interrupt();
            }
            reg::IIR_FCR => {
                self.fifo_enabled = value & FCR_ENABLE_FIFO != 0;
                if value & FCR_CLEAR_RCVR != 0 {
                    self.rx.clear();
                }
            }
            reg::LCR => self.lcr = value,
            reg::MCR => self.mcr = value & MCR_MASK,
            reg::SCR => self.scr = value,
            _ => {} // LSR and MSR are read-only
        }
    }

    /// Room left in the receive buffer.
    pub fn rx_space(&self) -> usize {
        RX_CAPACITY - self.rx.len()
    }

    /// Host input arriving for the guest. Takes as many bytes as fit and
    /// returns how many it took; the caller retries the rest later.
    pub fn enqueue_input(&mut self, bytes: &[u8]) -> usize {
        let n = bytes.len().min(self.rx_space());
        self.rx.extend(&bytes[..n]);
        if n > 0 {
            self.update_interrupt();
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn uart() -> (Serial<Vec<u8>>, Arc<AtomicUsize>) {
        let irqs = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&irqs);
        let serial = Serial::new(
            Vec::new(),
            Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        );
        (serial, irqs)
    }

    #[test]
    fn written_bytes_reach_the_output_and_lsr_says_ready() {
        let (mut s, _) = uart();
        s.write(reg::DATA, b'h');
        s.write(reg::DATA, b'i');
        assert_eq!(s.out, b"hi");
        // printk polls for THRE before every byte; it must always be set.
        assert_eq!(s.read(reg::LSR) & (LSR_THRE | LSR_TEMT), LSR_THRE | LSR_TEMT);
    }

    #[test]
    fn dlab_redirects_data_and_ier_to_the_divisor_latch() {
        let (mut s, _) = uart();
        s.write(reg::LCR, 0x83); // DLAB on
        s.write(reg::DATA, 0x01); // DLL, not THR
        s.write(reg::IER, 0x00); // DLM, not IER
        assert!(s.out.is_empty(), "a divisor write must not be transmitted");
        assert_eq!(s.read(reg::DATA), 0x01);
        s.write(reg::LCR, 0x03); // DLAB off
        assert_eq!(s.read(reg::IER), 0, "IER untouched by the DLM write");
    }

    #[test]
    fn scratch_register_round_trips() {
        // autoconfig() writes and reads SCR to check a UART is present.
        let (mut s, _) = uart();
        s.write(reg::SCR, 0xa5);
        assert_eq!(s.read(reg::SCR), 0xa5);
    }

    #[test]
    fn loopback_msr_passes_linux_autoconfig() {
        // 8250_port.c autoconfig(): writes MCR = LOOP | 0x0A, then requires
        // (MSR & 0xF0) == 0x90, i.e. RTS->CTS and OUT2->DCD.
        let (mut s, _) = uart();
        s.write(reg::MCR, MCR_LOOP | 0x0a);
        assert_eq!(s.read(reg::MSR) & 0xf0, 0x90);
    }

    #[test]
    fn loopback_returns_transmitted_bytes_to_the_receiver() {
        let (mut s, _) = uart();
        s.write(reg::MCR, MCR_LOOP);
        s.write(reg::DATA, 0x42);
        assert!(s.out.is_empty());
        assert_eq!(s.read(reg::LSR) & LSR_DR, LSR_DR);
        assert_eq!(s.read(reg::DATA), 0x42);
    }

    #[test]
    fn fifo_enable_shows_in_iir() {
        // autoconfig() identifies a 16550A by IIR's top two bits after FCR=1.
        let (mut s, _) = uart();
        assert_eq!(s.read(reg::IIR_FCR) & 0xc0, 0);
        s.write(reg::IIR_FCR, FCR_ENABLE_FIFO);
        assert_eq!(s.read(reg::IIR_FCR) & 0xc0, 0xc0);
    }

    #[test]
    fn enabling_thri_raises_an_interrupt_that_iir_then_clears() {
        let (mut s, irqs) = uart();
        s.write(reg::IER, IER_THRI);
        assert_eq!(irqs.load(Ordering::SeqCst), 1);
        assert_eq!(s.read(reg::IIR_FCR) & 0x0f, IIR_THRI);
        assert_eq!(s.read(reg::IIR_FCR) & 0x0f, IIR_NO_INT, "reading IIR clears THRE");
    }

    #[test]
    fn each_transmitted_byte_re_raises_thre() {
        // Interrupt-driven TX: the driver writes a byte per THRE interrupt.
        let (mut s, irqs) = uart();
        s.write(reg::IER, IER_THRI);
        let _ = s.read(reg::IIR_FCR);
        s.write(reg::DATA, b'x');
        assert_eq!(irqs.load(Ordering::SeqCst), 2);
        assert_eq!(s.read(reg::IIR_FCR) & 0x0f, IIR_THRI);
    }

    #[test]
    fn no_interrupts_while_ier_is_zero() {
        // Polled printk output must not inject interrupts nobody asked for.
        let (mut s, irqs) = uart();
        s.write(reg::DATA, b'a');
        s.enqueue_input(b"b");
        assert_eq!(irqs.load(Ordering::SeqCst), 0);
        assert_eq!(s.read(reg::IIR_FCR) & 0x0f, IIR_NO_INT);
    }

    #[test]
    fn input_raises_rdi_and_drains_in_order() {
        let (mut s, irqs) = uart();
        s.write(reg::IER, IER_RDI);
        assert_eq!(s.enqueue_input(b"ok"), 2);
        assert!(irqs.load(Ordering::SeqCst) >= 1);
        assert_eq!(s.read(reg::IIR_FCR) & 0x0f, IIR_RDI);
        assert_eq!(s.read(reg::DATA), b'o');
        assert_eq!(s.read(reg::DATA), b'k');
        assert_eq!(s.read(reg::LSR) & LSR_DR, 0);
        assert_eq!(s.read(reg::IIR_FCR) & 0x0f, IIR_NO_INT);
    }

    #[test]
    fn received_data_outranks_thre() {
        let (mut s, _) = uart();
        s.write(reg::IER, IER_RDI | IER_THRI);
        s.enqueue_input(b"z");
        assert_eq!(s.read(reg::IIR_FCR) & 0x0f, IIR_RDI);
        let _ = s.read(reg::DATA);
        assert_eq!(s.read(reg::IIR_FCR) & 0x0f, IIR_THRI);
    }

    #[test]
    fn input_beyond_capacity_is_refused_not_lost() {
        let (mut s, _) = uart();
        let big = [b'x'; RX_CAPACITY + 10];
        assert_eq!(s.enqueue_input(&big), RX_CAPACITY);
        assert_eq!(s.rx_space(), 0);
        assert_eq!(s.enqueue_input(b"y"), 0, "caller must retry later");
    }

    #[test]
    fn fcr_can_clear_the_receiver() {
        let (mut s, _) = uart();
        s.enqueue_input(b"abc");
        s.write(reg::IIR_FCR, FCR_ENABLE_FIFO | FCR_CLEAR_RCVR);
        assert_eq!(s.read(reg::LSR) & LSR_DR, 0);
    }
}
