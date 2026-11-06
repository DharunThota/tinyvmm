//! The generation-ID MMIO device (SRS FR-6.1): one read-only page of guest
//! physical address space holding the generation record.
//!
//! Register layout - the contract shared with `guest/include/genid.h`; keep
//! the two in step. Little-endian, offsets from the region base:
//!
//! ```text
//! 0x00  u32  magic "TVGI" (0x49475654), so a reader can tell it found the device
//! 0x04  u32  generation counter: 1 at boot, +1 on every restore and clone
//! 0x08  16B  generation UUID: fresh host entropy on every restore and clone
//! 0x18       end of record; the rest of the page reads as zero
//! ```
//!
//! Like `serial`, this is a pure model: the VMM hands it the offset and size
//! of each `KVM_EXIT_MMIO` and supplies the values (from `genid::Generation`).
//! The record never changes while the guest runs - only between a snapshot and
//! a restore, when no vCPU is running - so a reader can never see a torn
//! update, whatever access sizes it uses.

// ------------------------------------------------------------------------
// The barrier port (M7, SRS FR-7.1, FR-7.2): how watchers register and
// acknowledge. One 32-bit I/O port; layout shared with
// guest/include/genid_barrier.h.
//
//   inl  -> register: returns the new watcher id (1..=255), or 0 if full
//   outl <- (id << 24) | (generation & 0xffffff): acknowledge that generation
//   outl <- (id << 24) | 0: deregister (generation 0 is never issued)
//
// A single 32-bit access is atomic, so watchers in different processes can
// never interleave half-messages.
// ------------------------------------------------------------------------

/// A decoded write to the barrier port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarrierWrite {
    Acknowledge { id: u8, generation_low24: u32 },
    Deregister { id: u8 },
}

/// Decode a 32-bit write to the barrier port.
pub fn decode_barrier_write(value: u32) -> BarrierWrite {
    let id = (value >> 24) as u8;
    match value & 0x00ff_ffff {
        0 => BarrierWrite::Deregister { id },
        generation_low24 => BarrierWrite::Acknowledge { id, generation_low24 },
    }
}

/// The value a registration read returns: the id, or 0 if the registry is full.
pub fn encode_registration(id: Option<u8>) -> u32 {
    id.map_or(0, u32::from)
}

/// u32 "TVGI" read as little-endian (genid.h `GENID_MAGIC`).
pub const GENID_MAGIC: u32 = 0x4947_5654;

pub const OFF_MAGIC: u64 = 0x00;
pub const OFF_GENERATION: u64 = 0x04;
pub const OFF_UUID: u64 = 0x08;
pub const RECORD_SIZE: usize = 0x18;

/// The region is one 4 KiB page, the granularity `/dev/mem` maps in.
pub const REGION_SIZE: u64 = 0x1000;

/// The device.
#[derive(Clone, Debug)]
pub struct GenIdDevice {
    record: [u8; RECORD_SIZE],
}

/// What a guest write did: nothing, since the device is read-only. Returned
/// so the VMM can trace it rather than lose it silently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IgnoredWrite;

impl GenIdDevice {
    pub fn new(generation: u32, uuid: [u8; 16]) -> GenIdDevice {
        let mut record = [0u8; RECORD_SIZE];
        record[OFF_MAGIC as usize..][..4].copy_from_slice(&GENID_MAGIC.to_le_bytes());
        record[OFF_GENERATION as usize..][..4].copy_from_slice(&generation.to_le_bytes());
        record[OFF_UUID as usize..][..16].copy_from_slice(&uuid);
        GenIdDevice { record }
    }

    /// A guest read of `data.len()` bytes at `offset` within the region.
    /// Bytes past the record, and past the region, read as zero.
    pub fn read(&self, offset: u64, data: &mut [u8]) {
        for (i, byte) in data.iter_mut().enumerate() {
            let at = offset.saturating_add(i as u64);
            *byte = if at < RECORD_SIZE as u64 { self.record[at as usize] } else { 0 };
        }
    }

    /// A guest write. The device is read-only; the write has no effect.
    pub fn write(&mut self, _offset: u64, _data: &[u8]) -> IgnoredWrite {
        IgnoredWrite
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_u32(dev: &GenIdDevice, off: u64) -> u32 {
        let mut b = [0u8; 4];
        dev.read(off, &mut b);
        u32::from_le_bytes(b)
    }

    #[test]
    fn registers_hold_magic_generation_and_uuid() {
        let uuid = *b"ABCDEFGHIJKLMNOP";
        let dev = GenIdDevice::new(7, uuid);
        assert_eq!(read_u32(&dev, OFF_MAGIC), GENID_MAGIC);
        assert_eq!(read_u32(&dev, OFF_GENERATION), 7);
        let mut u = [0u8; 16];
        dev.read(OFF_UUID, &mut u);
        assert_eq!(u, uuid);
    }

    #[test]
    fn any_access_size_sees_the_same_bytes() {
        // A guest may read with 1-, 2-, 4- or 8-byte accesses; all must agree.
        let dev = GenIdDevice::new(0x0102_0304, [0xaa; 16]);
        let mut whole = [0u8; RECORD_SIZE];
        dev.read(0, &mut whole);
        for size in [1usize, 2, 4, 8] {
            let mut pieced = Vec::new();
            for off in (0..RECORD_SIZE).step_by(size) {
                let mut b = vec![0u8; size];
                dev.read(off as u64, &mut b);
                pieced.extend(b);
            }
            assert_eq!(pieced, whole, "{size}-byte reads disagree");
        }
        let mut q = [0u8; 8];
        dev.read(0, &mut q);
        assert_eq!(u64::from_le_bytes(q), (0x0102_0304u64 << 32) | GENID_MAGIC as u64);
    }

    #[test]
    fn past_the_record_reads_zero_and_writes_change_nothing() {
        let mut dev = GenIdDevice::new(3, [9; 16]);
        assert_eq!(read_u32(&dev, RECORD_SIZE as u64), 0);
        assert_eq!(read_u32(&dev, REGION_SIZE - 4), 0);
        let mut straddle = [0xffu8; 8];
        dev.read(RECORD_SIZE as u64 - 4, &mut straddle);
        assert_eq!(straddle, [9, 9, 9, 9, 0, 0, 0, 0]);
        assert_eq!(dev.write(OFF_GENERATION, &99u32.to_le_bytes()), IgnoredWrite);
        assert_eq!(read_u32(&dev, OFF_GENERATION), 3);
    }

    #[test]
    fn barrier_port_wire_format() {
        assert_eq!(decode_barrier_write(0x0300_0002), BarrierWrite::Acknowledge { id: 3, generation_low24: 2 });
        assert_eq!(
            decode_barrier_write(0xff12_3456),
            BarrierWrite::Acknowledge { id: 255, generation_low24: 0x12_3456 }
        );
        assert_eq!(decode_barrier_write(0x0700_0000), BarrierWrite::Deregister { id: 7 });
        assert_eq!(encode_registration(Some(9)), 9);
        assert_eq!(encode_registration(None), 0);
    }
}
