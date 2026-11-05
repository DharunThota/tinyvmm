//! Generation counter (SRS FR-6.1 to FR-6.3), and the watcher registry and
//! readiness barrier (FR-7, module [`barrier`]).
//!
//! A [`Generation`] names one copy of a VM's memory. A freshly booted VM is
//! generation 1. Every restore produces the next generation with a fresh
//! UUID drawn from the host CSPRNG, so:
//!
//! - the counter tells an in-guest reader *that* its memory was duplicated
//!   (it moved since the reader last looked), and
//! - the UUID gives each copy *different* fresh entropy to reseed from.
//!
//! Concurrent clones of one snapshot share a counter value (they are all one
//! step from the same parent) but never a UUID: 128 random bits. Readers that
//! need to tell siblings apart use the UUID; readers that only need to notice
//! duplication use the counter.
//!
//! This crate is pure logic plus one read of `/dev/urandom`; the guest-facing
//! register layout is `devices::genid`, and `guest/include/genid.h` is the
//! same layout from the guest's side.

use std::fs::File;
use std::io::{self, Read};

pub mod barrier;

pub use barrier::{AckOutcome, Barrier, Event, Mode, Registry, Release, WatcherId};

/// Length of the generation UUID in bytes (FR-6.1: 128 bits).
pub const UUID_LEN: usize = 16;

/// One generation of a VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Generation {
    /// Monotonic within a VM's lineage: 1 at boot, +1 per restore.
    pub counter: u32,
    /// Fresh host entropy, new for every generation.
    pub uuid: [u8; UUID_LEN],
}

/// Version of the [`Generation::to_bytes`] encoding.
const STATE_VERSION: u8 = 1;
const STATE_LEN: usize = 1 + 4 + UUID_LEN;

#[derive(Debug)]
pub enum Error {
    /// Reading the host CSPRNG failed.
    Entropy(io::Error),
    /// 2^32 - 1 restores in one lineage. Wrapping would let a reader see an
    /// old counter value again and miss a duplication, so refuse instead.
    CounterExhausted,
    /// A snapshot's generation state could not be decoded; says why.
    BadState(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Entropy(e) => write!(f, "reading host entropy for the generation UUID: {e}"),
            Error::CounterExhausted => write!(f, "generation counter would wrap past {}", u32::MAX),
            Error::BadState(why) => write!(f, "generation state: {why}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Entropy(e) => Some(e),
            _ => None,
        }
    }
}

/// 16 bytes from the host CSPRNG (FR-6.3). `/dev/urandom` is the same
/// generator as `getrandom(2)` and never blocks once the host has booted.
pub fn fresh_uuid() -> Result<[u8; UUID_LEN], Error> {
    let mut uuid = [0u8; UUID_LEN];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut uuid))
        .map_err(Error::Entropy)?;
    Ok(uuid)
}

impl Generation {
    /// Generation 1, for a freshly booted VM.
    pub fn first(uuid: [u8; UUID_LEN]) -> Generation {
        Generation { counter: 1, uuid }
    }

    /// The generation after this one, with `uuid` (FR-6.2).
    pub fn next(&self, uuid: [u8; UUID_LEN]) -> Result<Generation, Error> {
        let counter = self.counter.checked_add(1).ok_or(Error::CounterExhausted)?;
        Ok(Generation { counter, uuid })
    }

    /// Generation 1 with a fresh UUID.
    pub fn boot() -> Result<Generation, Error> {
        Ok(Generation::first(fresh_uuid()?))
    }

    /// The generation a VM restored from a snapshot of this one runs as.
    pub fn after_restore(&self) -> Result<Generation, Error> {
        self.next(fresh_uuid()?)
    }

    /// Snapshot encoding: version, counter (LE), UUID.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(STATE_LEN);
        out.push(STATE_VERSION);
        out.extend_from_slice(&self.counter.to_le_bytes());
        out.extend_from_slice(&self.uuid);
        out
    }

    pub fn from_bytes(b: &[u8]) -> Result<Generation, Error> {
        if b.len() != STATE_LEN {
            return Err(Error::BadState(format!("{} bytes, expected {STATE_LEN}", b.len())));
        }
        if b[0] != STATE_VERSION {
            return Err(Error::BadState(format!("version {}, expected {STATE_VERSION}", b[0])));
        }
        let counter = u32::from_le_bytes(b[1..5].try_into().unwrap());
        if counter == 0 {
            // Generation 0 is never issued; a reader treats it as "no device".
            return Err(Error::BadState("counter is 0".into()));
        }
        Ok(Generation { counter, uuid: b[5..].try_into().unwrap() })
    }
}

/// Everything the generation-ID device carries across a snapshot (FR-4.3):
/// the generation and the watcher registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceState {
    pub generation: Generation,
    pub registry: Registry,
}

/// Version 2 of the `GENID` section: version 1 (the M6 [`Generation`]
/// encoding) followed by the registry. Version 1 still decodes, with an
/// empty registry, so M6 snapshots keep restoring.
const DEVICE_STATE_VERSION: u8 = 2;
const WATCHER_ENTRY_LEN: usize = 1 + 4;

impl DeviceState {
    /// Encoding: version (2), counter (LE), UUID, watcher count (u8), then
    /// per watcher: id (u8), last acknowledged generation (LE u32).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = self.generation.to_bytes();
        out[0] = DEVICE_STATE_VERSION;
        out.push(self.registry.len() as u8); // at most MAX_WATCHERS = 255
        for (id, acked) in self.registry.entries() {
            out.push(id);
            out.extend_from_slice(&acked.to_le_bytes());
        }
        out
    }

    pub fn from_bytes(b: &[u8]) -> Result<DeviceState, Error> {
        match b.first() {
            Some(1) => Ok(DeviceState { generation: Generation::from_bytes(b)?, registry: Registry::default() }),
            Some(&DEVICE_STATE_VERSION) => {
                if b.len() < STATE_LEN + 1 {
                    return Err(Error::BadState(format!("{} bytes is too short for version 2", b.len())));
                }
                let mut v1 = b[..STATE_LEN].to_vec();
                v1[0] = STATE_VERSION;
                let generation = Generation::from_bytes(&v1)?;
                let count = b[STATE_LEN] as usize;
                let entries = &b[STATE_LEN + 1..];
                if entries.len() != count * WATCHER_ENTRY_LEN {
                    return Err(Error::BadState(format!("{count} watchers in {} bytes", entries.len())));
                }
                let registry = Registry::from_entries(
                    entries
                        .chunks_exact(WATCHER_ENTRY_LEN)
                        .map(|e| (e[0], u32::from_le_bytes(e[1..].try_into().unwrap()))),
                )
                .map_err(Error::BadState)?;
                Ok(DeviceState { generation, registry })
            }
            Some(v) => Err(Error::BadState(format!("version {v}, expected 1 or {DEVICE_STATE_VERSION}"))),
            None => Err(Error::BadState("empty".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_bumps_the_counter_and_replaces_the_uuid() {
        let g1 = Generation::boot().unwrap();
        assert_eq!(g1.counter, 1);
        let g2 = g1.after_restore().unwrap();
        assert_eq!(g2.counter, 2);
        assert_ne!(g2.uuid, g1.uuid);
    }

    #[test]
    fn siblings_share_a_counter_but_never_a_uuid() {
        let parent = Generation::boot().unwrap();
        let clones: Vec<Generation> = (0..64).map(|_| parent.after_restore().unwrap()).collect();
        assert!(clones.iter().all(|c| c.counter == parent.counter + 1));
        let mut uuids: Vec<_> = clones.iter().map(|c| c.uuid).collect();
        uuids.sort();
        uuids.dedup();
        assert_eq!(uuids.len(), clones.len(), "two clones drew the same UUID");
    }

    #[test]
    fn counter_refuses_to_wrap() {
        let last = Generation { counter: u32::MAX, uuid: [0; UUID_LEN] };
        assert!(matches!(last.next([1; UUID_LEN]), Err(Error::CounterExhausted)));
    }

    #[test]
    fn state_round_trips_and_rejects_garbage() {
        let g = Generation { counter: 7, uuid: *b"0123456789abcdef" };
        assert_eq!(Generation::from_bytes(&g.to_bytes()).unwrap(), g);
        let good = g.to_bytes();
        assert!(Generation::from_bytes(&good[..STATE_LEN - 1]).is_err());
        let mut bad = good.clone();
        bad[0] = 2;
        assert!(Generation::from_bytes(&bad).is_err(), "unknown version");
        let zero = Generation { counter: 0, uuid: [0; UUID_LEN] }.to_bytes();
        assert!(Generation::from_bytes(&zero).is_err(), "generation 0 is never issued");
    }

    #[test]
    fn device_state_round_trips_with_its_registry() {
        let mut registry = Registry::default();
        registry.register(3).unwrap();
        registry.register(3).unwrap();
        registry.deregister(1);
        let state = DeviceState { generation: Generation { counter: 3, uuid: [7; UUID_LEN] }, registry };
        assert_eq!(DeviceState::from_bytes(&state.to_bytes()).unwrap(), state);
    }

    #[test]
    fn m6_snapshots_still_decode_with_no_watchers() {
        let g = Generation { counter: 4, uuid: [9; UUID_LEN] };
        let state = DeviceState::from_bytes(&g.to_bytes()).unwrap();
        assert_eq!(state.generation, g);
        assert!(state.registry.is_empty());
    }

    #[test]
    fn device_state_rejects_bad_registries() {
        let g = Generation { counter: 2, uuid: [1; UUID_LEN] };
        let mut good = DeviceState { generation: g, registry: Registry::default() }.to_bytes();
        good[STATE_LEN] = 1; // claims one watcher, has none
        assert!(DeviceState::from_bytes(&good).is_err());
        let mut zero_id = DeviceState { generation: g, registry: Registry::default() }.to_bytes();
        zero_id[STATE_LEN] = 1;
        zero_id.extend_from_slice(&[0, 2, 0, 0, 0]); // id 0 is reserved
        assert!(DeviceState::from_bytes(&zero_id).is_err());
        let mut dup = DeviceState { generation: g, registry: Registry::default() }.to_bytes();
        dup[STATE_LEN] = 2;
        dup.extend_from_slice(&[5, 2, 0, 0, 0, 5, 2, 0, 0, 0]);
        assert!(DeviceState::from_bytes(&dup).is_err());
        assert!(DeviceState::from_bytes(&[3]).is_err(), "unknown version");
    }
}
