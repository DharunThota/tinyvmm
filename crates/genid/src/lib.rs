//! Generation counter (SRS FR-6.1 to FR-6.3); from M7, the watcher registry
//! and readiness barrier (FR-7).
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
}
