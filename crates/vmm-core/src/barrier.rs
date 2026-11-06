//! Runs the readiness barrier (`genid::Barrier`) against a real clock (M7).
//!
//! The state machine is pure; this module supplies time and concurrency:
//!
//! - The **vCPU thread** handles the barrier port and calls
//!   [`BarrierHandle::register`], [`BarrierHandle::acknowledge`] and
//!   [`BarrierHandle::deregister`]. Registration needs an answer within the
//!   same `IN` instruction, so the state sits behind a mutex the vCPU thread
//!   can take directly.
//! - A **barrier thread** waits on a condition variable until the next
//!   deadline or the next acknowledgement, polls the state machine, and writes
//!   the events. It is a thread because a timeout must fire even when the
//!   guest makes no exits at all.
//!
//! All times are offsets from `resume`, taken on the host's monotonic clock
//! just before the restored vCPU first runs. No guest timestamp is used
//! (FR-7.5).
//!
//! Output, one line per event, to the ready sink (`--ready-fd`, else stderr):
//!
//! ```text
//! ready generation=2 mode=strict release=all-acknowledged resume_to_ready_us=212345 restore_us=2710 watchers=2 missing=
//! acknowledged generation=2 mode=strict resume_to_last_ack_us=212345 resume_to_ready_us=212345 unsafe_window_us=0
//! unacknowledged generation=2 mode=timeout:50 resume_to_ready_us=50012 missing=2     (at exit, if any)
//! ```

use std::io::Write;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use genid::{AckOutcome, Barrier, Event, Mode, Registry, Release, WatcherId};

struct State {
    barrier: Barrier,
    stop: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    resume: Instant,
}

/// The vCPU thread's side: register, acknowledge, deregister.
#[derive(Clone)]
pub struct BarrierHandle {
    shared: Arc<Shared>,
}

/// The barrier thread. Dropping it stops the thread after a final report.
pub struct BarrierRuntime {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

/// Longest the barrier thread sleeps when nothing is due, so that a stop
/// request is never missed for long even if a wakeup were lost.
const IDLE_WAIT: Duration = Duration::from_millis(500);

fn ids(list: &[WatcherId]) -> String {
    list.iter().map(|id| id.to_string()).collect::<Vec<_>>().join(",")
}

fn us(d: Duration) -> u128 {
    d.as_micros()
}

impl BarrierRuntime {
    /// Start the barrier thread for `barrier`, timed from `resume`.
    ///
    /// `report` is false for a freshly booted VM: there is no clone event to
    /// gate, but watchers still register so that the snapshot records them.
    /// `restore` is how long the restore itself took, reported alongside the
    /// barrier's cost (E4 expresses one as a fraction of the other).
    pub fn start(
        barrier: Barrier,
        resume: Instant,
        restore: Duration,
        mut out: Box<dyn Write + Send>,
        report: bool,
    ) -> std::io::Result<(BarrierRuntime, BarrierHandle)> {
        let shared = Arc::new(Shared { state: Mutex::new(State { barrier, stop: false }), wake: Condvar::new(), resume });
        let worker = Arc::clone(&shared);
        let thread = thread::Builder::new().name("barrier".into()).spawn(move || {
            let mut state = worker.state.lock().unwrap();
            loop {
                let now = worker.resume.elapsed();
                let mode = state.barrier.mode();
                let generation = state.barrier.generation();
                if report {
                    for event in state.barrier.poll(now) {
                        let line = match event {
                            Event::Ready { at, release, watchers, pending } => {
                                let release = match release {
                                    Release::Disabled => "disabled",
                                    Release::AllAcknowledged => "all-acknowledged",
                                    Release::TimedOut { .. } => "timeout",
                                };
                                format!(
                                    "ready generation={generation} mode={mode} release={release} resume_to_ready_us={} restore_us={} watchers={watchers} missing={}",
                                    us(at),
                                    us(restore),
                                    ids(&pending)
                                )
                            }
                            Event::AllAcknowledged { at, ready_at, unsafe_window } => format!(
                                "acknowledged generation={generation} mode={mode} resume_to_last_ack_us={} resume_to_ready_us={} unsafe_window_us={}",
                                us(at),
                                us(ready_at),
                                us(unsafe_window)
                            ),
                            Event::StillWaiting { at, missing } => {
                                eprintln!(
                                    "tinyvmm: barrier: still waiting for watchers [{}] after {} s",
                                    ids(&missing),
                                    at.as_secs()
                                );
                                continue;
                            }
                        };
                        // The control plane reads this; a failed write is
                        // worth knowing about but not worth stopping the VM.
                        if writeln!(out, "{line}").and_then(|_| out.flush()).is_err() {
                            eprintln!("tinyvmm: barrier: could not write to the ready sink: {line}");
                        }
                    }
                }
                if state.stop {
                    if report {
                        let pending = state.barrier.registry().pending(generation);
                        if state.barrier.is_ready() && !pending.is_empty() {
                            let _ = writeln!(
                                out,
                                "unacknowledged generation={generation} mode={mode} missing={}",
                                ids(&pending)
                            );
                            let _ = out.flush();
                        }
                    }
                    break;
                }
                let wait = state
                    .barrier
                    .next_deadline()
                    .map_or(IDLE_WAIT, |due| due.saturating_sub(now).min(IDLE_WAIT));
                state = worker.wake.wait_timeout(state, wait).unwrap().0;
            }
        })?;
        Ok((BarrierRuntime { shared: Arc::clone(&shared), thread: Some(thread) }, BarrierHandle { shared }))
    }
}

impl Drop for BarrierRuntime {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().stop = true;
        self.shared.wake.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl BarrierHandle {
    /// A watcher registers. Returns its id, or `None` if all are taken.
    pub fn register(&self) -> Option<WatcherId> {
        let id = self.shared.state.lock().unwrap().barrier.register();
        match id {
            Some(id) => eprintln!("tinyvmm: barrier: watcher {id} registered"),
            None => eprintln!("tinyvmm: barrier: registration refused, all {} ids taken", genid::barrier::MAX_WATCHERS),
        }
        id
    }

    pub fn acknowledge(&self, id: WatcherId, generation_low24: u32) {
        let now = self.shared.resume.elapsed();
        let outcome = self.shared.state.lock().unwrap().barrier.acknowledge(id, generation_low24, now);
        match outcome {
            AckOutcome::Accepted => self.shared.wake.notify_all(),
            AckOutcome::AlreadyAcknowledged => {}
            AckOutcome::UnknownWatcher => {
                eprintln!("tinyvmm: barrier: acknowledgement from unknown watcher {id} ignored")
            }
            AckOutcome::WrongGeneration { got } => eprintln!(
                "tinyvmm: barrier: watcher {id} acknowledged generation {got} (low 24 bits), not the current one; ignored"
            ),
        }
    }

    pub fn deregister(&self, id: WatcherId) {
        let now = self.shared.resume.elapsed();
        let removed = self.shared.state.lock().unwrap().barrier.deregister(id, now);
        if removed {
            eprintln!("tinyvmm: barrier: watcher {id} deregistered");
            self.shared.wake.notify_all();
        } else {
            eprintln!("tinyvmm: barrier: deregistration of unknown watcher {id} ignored");
        }
    }

    /// The registry as it stands, for a snapshot.
    pub fn registry(&self) -> Registry {
        self.shared.state.lock().unwrap().barrier.registry().clone()
    }
}

/// Convenience for callers that only need a barrier with nothing to gate
/// (a fresh boot): disabled mode, no reports.
pub fn unarmed(generation: u32, registry: Registry) -> Barrier {
    Barrier::arm(Mode::Disabled, generation, registry)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Write that the test can read back from another thread.
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Sink {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
        /// Wait (bounded) for a line starting with `prefix`.
        fn wait_line(&self, prefix: &str) -> String {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(line) = self.text().lines().find(|l| l.starts_with(prefix)) {
                    return line.to_string();
                }
                assert!(Instant::now() < deadline, "no '{prefix}' line; got:\n{}", self.text());
                thread::sleep(Duration::from_millis(2));
            }
        }
    }

    fn two_watchers() -> Registry {
        let mut r = Registry::default();
        r.register(1).unwrap();
        r.register(1).unwrap();
        r
    }

    #[test]
    fn strict_ready_line_appears_only_after_the_last_acknowledgement() {
        let sink = Sink::default();
        let (runtime, handle) = BarrierRuntime::start(
            Barrier::arm(Mode::Strict, 2, two_watchers()),
            Instant::now(),
            Duration::from_micros(2500),
            Box::new(sink.clone()),
            true,
        )
        .unwrap();
        handle.acknowledge(1, 2);
        thread::sleep(Duration::from_millis(30));
        assert!(!sink.text().contains("ready"), "released with watcher 2 pending:\n{}", sink.text());
        handle.acknowledge(2, 2);
        let ready = sink.wait_line("ready ");
        assert!(ready.contains("release=all-acknowledged") && ready.contains("restore_us=2500"), "{ready}");
        assert!(sink.wait_line("acknowledged ").ends_with("unsafe_window_us=0"));
        drop(runtime);
    }

    #[test]
    fn timeout_fires_with_no_input_and_exit_reports_the_missing_watcher() {
        let sink = Sink::default();
        let (runtime, handle) = BarrierRuntime::start(
            Barrier::arm(Mode::Timeout(Duration::from_millis(40)), 2, two_watchers()),
            Instant::now(),
            Duration::ZERO,
            Box::new(sink.clone()),
            true,
        )
        .unwrap();
        handle.acknowledge(1, 2);
        let ready = sink.wait_line("ready ");
        assert!(ready.contains("release=timeout") && ready.ends_with("missing=2"), "{ready}");
        drop(runtime);
        assert!(sink.text().contains("unacknowledged generation=2 mode=timeout:40 missing=2"), "{}", sink.text());
    }

    #[test]
    fn an_unarmed_barrier_reports_nothing_but_tracks_registrations() {
        let sink = Sink::default();
        let (runtime, handle) =
            BarrierRuntime::start(unarmed(1, Registry::default()), Instant::now(), Duration::ZERO, Box::new(sink.clone()), false)
                .unwrap();
        assert_eq!(handle.register(), Some(1));
        drop(runtime);
        assert_eq!(sink.text(), "");
        assert_eq!(handle.registry().len(), 1);
    }
}
