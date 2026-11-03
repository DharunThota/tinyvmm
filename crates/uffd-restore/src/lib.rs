//! userfaultfd paging, fault-trace record/replay, prefetch scheduling.
//!
//! Empty at M0 by design. First content lands at M4, and M4 begins with a
//! probe that must confirm KVM-originated guest faults reach a userspace
//! handler (SRS A2) before any implementation.
