//! The watcher registry and the readiness barrier (SRS FR-7.1, FR-7.3 to
//! FR-7.5). Design: `docs/plans/m7-barrier-design.md`.
//!
//! A **watcher** is an in-guest process with state that depends on the
//! generation, which it refreshes when the generation changes. After a
//! restore, every registered watcher owes an acknowledgement of the new
//! generation. The barrier withholds the clone's **ready** signal until they
//! have all acknowledged (strict), or until a timeout (timeout), or not at all
//! (disabled, the baseline).
//!
//! Everything here is a pure function of the registry, the acknowledgements,
//! the mode and the time, which the caller passes in as an offset from the
//! moment of resume. No clock is read, so every decision is deterministic and
//! unit-tested without a VM (NFR-2, NFR-3). The VMM drives this from a thread
//! with a real clock (`vmm_core::barrier`).

use std::collections::BTreeMap;
use std::time::Duration;

/// Watcher ids are one byte on the wire; 0 is reserved for "registry full".
pub type WatcherId = u8;
pub const MAX_WATCHERS: usize = 255;

/// An acknowledgement carries the low 24 bits of the generation (the wire
/// format packs the id into the top 8). Restores would have to wrap 2^24
/// times in one lineage for two generations to compare equal.
pub const ACK_GENERATION_MASK: u32 = 0x00ff_ffff;

/// How often a strict barrier that is still waiting says so (CLAUDE.md rule 2).
pub const STILL_WAITING_EVERY: Duration = Duration::from_secs(1);

/// Registered watchers and the generation each last acknowledged (FR-7.1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Registry {
    acked: BTreeMap<WatcherId, u32>,
}

/// What became of an acknowledgement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckOutcome {
    Accepted,
    /// This watcher had already acknowledged the current generation.
    AlreadyAcknowledged,
    UnknownWatcher,
    /// For a generation other than the current one, e.g. a watcher still
    /// catching up with an older change. Ignored.
    WrongGeneration { got: u32 },
}

impl Registry {
    /// Register a new watcher, given the current generation. It starts out
    /// acknowledged: it read the current state as it started. Returns the
    /// lowest free id, or `None` when all 255 are taken.
    pub fn register(&mut self, current: u32) -> Option<WatcherId> {
        let id = (1..=MAX_WATCHERS as u32).map(|i| i as WatcherId).find(|id| !self.acked.contains_key(id))?;
        self.acked.insert(id, current);
        Some(id)
    }

    /// Remove a watcher. Returns whether it was registered.
    pub fn deregister(&mut self, id: WatcherId) -> bool {
        self.acked.remove(&id).is_some()
    }

    /// Record watcher `id` acknowledging generation `low24` (the low 24 bits)
    /// while `current` is the current generation.
    pub fn acknowledge(&mut self, id: WatcherId, low24: u32, current: u32) -> AckOutcome {
        let Some(acked) = self.acked.get_mut(&id) else {
            return AckOutcome::UnknownWatcher;
        };
        if low24 & ACK_GENERATION_MASK != current & ACK_GENERATION_MASK {
            return AckOutcome::WrongGeneration { got: low24 };
        }
        if *acked == current {
            return AckOutcome::AlreadyAcknowledged;
        }
        *acked = current;
        AckOutcome::Accepted
    }

    /// Watchers that have not acknowledged `current`, in id order.
    pub fn pending(&self, current: u32) -> Vec<WatcherId> {
        self.acked.iter().filter(|(_, &g)| g != current).map(|(&id, _)| id).collect()
    }

    pub fn len(&self) -> usize {
        self.acked.len()
    }

    pub fn is_empty(&self) -> bool {
        self.acked.is_empty()
    }

    /// `(id, last acknowledged generation)` pairs, in id order.
    pub fn entries(&self) -> impl Iterator<Item = (WatcherId, u32)> + '_ {
        self.acked.iter().map(|(&id, &g)| (id, g))
    }

    /// Rebuild from [`Registry::entries`]. Refuses id 0 and duplicates.
    pub fn from_entries(entries: impl IntoIterator<Item = (WatcherId, u32)>) -> Result<Registry, String> {
        let mut acked = BTreeMap::new();
        for (id, g) in entries {
            if id == 0 {
                return Err("watcher id 0 is reserved".into());
            }
            if acked.insert(id, g).is_some() {
                return Err(format!("watcher {id} appears twice"));
            }
        }
        Ok(Registry { acked })
    }
}

/// Barrier mode (FR-7.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Ready at resume. The baseline: what every VMM does today.
    Disabled,
    /// Ready only once every watcher has acknowledged. Never times out by
    /// itself; the VMM's own `--timeout` still bounds the run.
    Strict,
    /// Ready once every watcher has acknowledged, or this long after resume.
    Timeout(Duration),
}

impl std::str::FromStr for Mode {
    type Err = String;

    /// `off`, `strict`, or `timeout:MS`.
    fn from_str(s: &str) -> Result<Mode, String> {
        match s {
            "off" => Ok(Mode::Disabled),
            "strict" => Ok(Mode::Strict),
            _ => {
                let ms = s
                    .strip_prefix("timeout:")
                    .and_then(|ms| ms.parse::<u64>().ok())
                    .ok_or_else(|| format!("barrier mode '{s}': expected off, strict or timeout:MS"))?;
                Ok(Mode::Timeout(Duration::from_millis(ms)))
            }
        }
    }
}

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mode::Disabled => write!(f, "off"),
            Mode::Strict => write!(f, "strict"),
            Mode::Timeout(t) => write!(f, "timeout:{}", t.as_millis()),
        }
    }
}

/// Why the ready signal was released.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Release {
    /// Mode `Disabled`: released at resume, whatever the watchers' state.
    Disabled,
    /// Every watcher registered at that moment had acknowledged.
    AllAcknowledged,
    /// The timeout expired first; these watchers had not acknowledged.
    TimedOut { missing: Vec<WatcherId> },
}

/// Something the VMM must report. Times are offsets from resume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Release the ready signal (FR-7.3). `watchers` were registered at resume.
    Ready { at: Duration, release: Release, watchers: usize, pending: Vec<WatcherId> },
    /// The last outstanding watcher acknowledged (or deregistered) at `at`.
    /// `unsafe_window` = max(0, at - ready), the residual unsafe window (§1.4):
    /// zero whenever the barrier waited; the exposure when it did not.
    AllAcknowledged { at: Duration, ready_at: Duration, unsafe_window: Duration },
    /// A strict barrier is still waiting on these watchers (rule 2).
    StillWaiting { at: Duration, missing: Vec<WatcherId> },
}

/// The barrier for one restore.
#[derive(Clone, Debug)]
pub struct Barrier {
    mode: Mode,
    generation: u32,
    registry: Registry,
    watchers_at_resume: usize,
    ready_at: Option<Duration>,
    /// When the pending set became empty (`Some(0)` if it started empty).
    all_acked_at: Option<Duration>,
    all_acked_reported: bool,
    next_still_waiting: Duration,
}

impl Barrier {
    /// Arm the barrier at resume (time zero), for a clone now running as
    /// `generation`, with the watchers registered in its snapshot.
    pub fn arm(mode: Mode, generation: u32, registry: Registry) -> Barrier {
        let started_empty = registry.pending(generation).is_empty();
        Barrier {
            mode,
            generation,
            watchers_at_resume: registry.len(),
            registry,
            ready_at: None,
            all_acked_at: started_empty.then_some(Duration::ZERO),
            all_acked_reported: false,
            next_still_waiting: STILL_WAITING_EVERY,
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn generation(&self) -> u32 {
        self.generation
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    pub fn is_ready(&self) -> bool {
        self.ready_at.is_some()
    }

    fn note_progress(&mut self, now: Duration) {
        if self.all_acked_at.is_none() && self.registry.pending(self.generation).is_empty() {
            self.all_acked_at = Some(now);
        }
    }

    /// A watcher registers (port read). It starts acknowledged, so it never
    /// holds the barrier back.
    pub fn register(&mut self) -> Option<WatcherId> {
        self.registry.register(self.generation)
    }

    /// A watcher deregisters. If it was the last one pending, that counts as
    /// progress: nobody is left to wait for.
    pub fn deregister(&mut self, id: WatcherId, now: Duration) -> bool {
        let removed = self.registry.deregister(id);
        self.note_progress(now);
        removed
    }

    /// A watcher acknowledges `low24`, the low 24 bits of a generation.
    pub fn acknowledge(&mut self, id: WatcherId, low24: u32, now: Duration) -> AckOutcome {
        let outcome = self.registry.acknowledge(id, low24, self.generation);
        self.note_progress(now);
        outcome
    }

    /// Advance to `now` and return what must be reported, in order.
    pub fn poll(&mut self, now: Duration) -> Vec<Event> {
        let mut events = Vec::new();
        let pending = self.registry.pending(self.generation);

        if self.ready_at.is_none() {
            let release = match self.mode {
                Mode::Disabled => Some((Duration::ZERO, Release::Disabled)),
                _ if pending.is_empty() => Some((now, Release::AllAcknowledged)),
                Mode::Timeout(t) if now >= t => Some((now, Release::TimedOut { missing: pending.clone() })),
                _ => None,
            };
            match release {
                Some((at, release)) => {
                    self.ready_at = Some(at);
                    events.push(Event::Ready { at, release, watchers: self.watchers_at_resume, pending: pending.clone() });
                }
                None => {
                    if now >= self.next_still_waiting {
                        events.push(Event::StillWaiting { at: now, missing: pending.clone() });
                        while self.next_still_waiting <= now {
                            self.next_still_waiting += STILL_WAITING_EVERY;
                        }
                    }
                }
            }
        }

        if let (Some(ready_at), Some(at), false) = (self.ready_at, self.all_acked_at, self.all_acked_reported) {
            self.all_acked_reported = true;
            events.push(Event::AllAcknowledged { at, ready_at, unsafe_window: at.saturating_sub(ready_at) });
        }
        events
    }

    /// The latest time the caller may wait before calling [`Barrier::poll`]
    /// again if nothing else happens (an acknowledgement also warrants a
    /// poll). `None`: nothing will ever be due without new input.
    pub fn next_deadline(&self) -> Option<Duration> {
        if self.ready_at.is_some() {
            return None;
        }
        match self.mode {
            Mode::Disabled => Some(Duration::ZERO),
            Mode::Timeout(t) => Some(t.min(self.next_still_waiting)),
            Mode::Strict => Some(self.next_still_waiting),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// A registry of `n` watchers that all acknowledged generation 1.
    fn watchers(n: usize) -> Registry {
        let mut r = Registry::default();
        for _ in 0..n {
            r.register(1).unwrap();
        }
        r
    }

    fn ready(events: &[Event]) -> Option<&Event> {
        events.iter().find(|e| matches!(e, Event::Ready { .. }))
    }

    #[test]
    fn registry_hands_out_the_lowest_free_id_and_caps_at_255() {
        let mut r = Registry::default();
        assert_eq!(r.register(1), Some(1));
        assert_eq!(r.register(1), Some(2));
        assert!(r.deregister(1));
        assert_eq!(r.register(1), Some(1), "freed ids are reused");
        let mut full = watchers(MAX_WATCHERS);
        assert_eq!(full.register(1), None);
        assert!(!full.entries().any(|(id, _)| id == 0), "id 0 is never issued");
    }

    #[test]
    fn acknowledgements_are_checked_against_the_current_generation() {
        let mut r = watchers(1);
        assert_eq!(r.pending(2), vec![1]);
        assert_eq!(r.acknowledge(1, 1, 2), AckOutcome::WrongGeneration { got: 1 });
        assert_eq!(r.acknowledge(9, 2, 2), AckOutcome::UnknownWatcher);
        assert_eq!(r.acknowledge(1, 2, 2), AckOutcome::Accepted);
        assert_eq!(r.acknowledge(1, 2, 2), AckOutcome::AlreadyAcknowledged);
        assert!(r.pending(2).is_empty());
    }

    #[test]
    fn only_the_low_24_bits_of_the_generation_are_compared() {
        let mut r = Registry::default();
        let id = r.register(0x0100_0004).unwrap();
        let current = 0x0100_0005;
        assert_eq!(r.acknowledge(id, current & ACK_GENERATION_MASK, current), AckOutcome::Accepted);
        assert_eq!(r.acknowledge(id, 0x00_0004, 0x0100_0006), AckOutcome::WrongGeneration { got: 4 });
    }

    #[test]
    fn strict_waits_for_every_watcher_then_releases_with_no_unsafe_window() {
        let mut b = Barrier::arm(Mode::Strict, 2, watchers(3));
        assert!(b.poll(Duration::ZERO).is_empty());
        assert_eq!(b.acknowledge(1, 2, 5 * MS), AckOutcome::Accepted);
        assert_eq!(b.acknowledge(3, 2, 7 * MS), AckOutcome::Accepted);
        assert!(ready(&b.poll(8 * MS)).is_none(), "watcher 2 has not acknowledged");
        b.acknowledge(2, 2, 200 * MS);
        let events = b.poll(200 * MS);
        assert_eq!(
            events,
            vec![
                Event::Ready { at: 200 * MS, release: Release::AllAcknowledged, watchers: 3, pending: vec![] },
                Event::AllAcknowledged { at: 200 * MS, ready_at: 200 * MS, unsafe_window: Duration::ZERO },
            ]
        );
        assert!(b.poll(300 * MS).is_empty(), "each event is reported once");
        assert_eq!(b.next_deadline(), None);
    }

    #[test]
    fn disabled_releases_at_resume_and_measures_the_unsafe_window() {
        let mut b = Barrier::arm(Mode::Disabled, 2, watchers(2));
        let events = b.poll(3 * MS);
        assert_eq!(
            events,
            vec![Event::Ready { at: Duration::ZERO, release: Release::Disabled, watchers: 2, pending: vec![1, 2] }]
        );
        b.acknowledge(1, 2, 150 * MS);
        assert!(b.poll(150 * MS).is_empty());
        b.acknowledge(2, 2, 210 * MS);
        assert_eq!(
            b.poll(211 * MS),
            vec![Event::AllAcknowledged { at: 210 * MS, ready_at: Duration::ZERO, unsafe_window: 210 * MS }]
        );
    }

    #[test]
    fn timeout_releases_at_the_deadline_naming_the_missing_watchers() {
        let mut b = Barrier::arm(Mode::Timeout(Duration::from_millis(50)), 2, watchers(2));
        b.acknowledge(1, 2, 10 * MS);
        assert!(ready(&b.poll(49 * MS)).is_none());
        assert_eq!(b.next_deadline(), Some(50 * MS));
        let events = b.poll(50 * MS);
        assert_eq!(
            events,
            vec![Event::Ready {
                at: 50 * MS,
                release: Release::TimedOut { missing: vec![2] },
                watchers: 2,
                pending: vec![2],
            }]
        );
        b.acknowledge(2, 2, 80 * MS);
        assert_eq!(
            b.poll(80 * MS),
            vec![Event::AllAcknowledged { at: 80 * MS, ready_at: 50 * MS, unsafe_window: 30 * MS }]
        );
    }

    #[test]
    fn timeout_releases_early_when_everyone_acknowledges() {
        let mut b = Barrier::arm(Mode::Timeout(Duration::from_secs(5)), 2, watchers(1));
        b.acknowledge(1, 2, 12 * MS);
        let events = b.poll(12 * MS);
        assert!(matches!(ready(&events), Some(Event::Ready { release: Release::AllAcknowledged, .. })));
    }

    #[test]
    fn no_watchers_means_ready_at_once_in_every_mode() {
        for mode in [Mode::Strict, Mode::Disabled, Mode::Timeout(Duration::from_secs(1))] {
            let mut b = Barrier::arm(mode, 2, Registry::default());
            let events = b.poll(MS);
            assert!(ready(&events).is_some(), "{mode}: not released");
            assert!(
                events.contains(&Event::AllAcknowledged {
                    at: Duration::ZERO,
                    ready_at: if mode == Mode::Disabled { Duration::ZERO } else { MS },
                    unsafe_window: Duration::ZERO
                }),
                "{mode}: {events:?}"
            );
        }
    }

    #[test]
    fn a_strict_barrier_that_keeps_waiting_says_so_every_second() {
        let mut b = Barrier::arm(Mode::Strict, 2, watchers(2));
        assert!(b.poll(999 * MS).is_empty());
        assert_eq!(b.poll(Duration::from_secs(1)), vec![Event::StillWaiting { at: Duration::from_secs(1), missing: vec![1, 2] }]);
        assert!(b.poll(Duration::from_millis(1500)).is_empty());
        // A late poll reports once, not once per missed second.
        assert_eq!(b.poll(Duration::from_secs(4)).len(), 1);
        assert_eq!(b.next_deadline(), Some(Duration::from_secs(5)));
    }

    #[test]
    fn a_pending_watcher_that_deregisters_stops_holding_the_barrier() {
        let mut b = Barrier::arm(Mode::Strict, 2, watchers(2));
        b.acknowledge(1, 2, 5 * MS);
        assert!(b.deregister(2, 9 * MS));
        let events = b.poll(9 * MS);
        assert!(matches!(ready(&events), Some(Event::Ready { release: Release::AllAcknowledged, .. })));
    }

    #[test]
    fn a_watcher_registering_after_resume_does_not_hold_the_barrier() {
        let mut b = Barrier::arm(Mode::Strict, 2, watchers(1));
        let late = b.register().unwrap();
        assert_eq!(b.registry().pending(2), vec![1], "late watcher {late} starts acknowledged");
    }

    #[test]
    fn stale_and_unknown_acknowledgements_change_nothing() {
        let mut b = Barrier::arm(Mode::Strict, 3, watchers(1));
        assert_eq!(b.acknowledge(1, 2, MS), AckOutcome::WrongGeneration { got: 2 });
        assert_eq!(b.acknowledge(7, 3, MS), AckOutcome::UnknownWatcher);
        assert!(ready(&b.poll(2 * MS)).is_none());
    }

    #[test]
    fn modes_parse_and_print() {
        for (text, mode) in [
            ("off", Mode::Disabled),
            ("strict", Mode::Strict),
            ("timeout:250", Mode::Timeout(Duration::from_millis(250))),
        ] {
            assert_eq!(text.parse::<Mode>().unwrap(), mode);
            assert_eq!(mode.to_string(), text);
        }
        assert!("timeout:".parse::<Mode>().is_err());
        assert!("lenient".parse::<Mode>().is_err());
    }
}
