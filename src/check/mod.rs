//! Checks: a change says what "worked" means, and the cluster measures it.
//!
//! [`judge`] holds the verdict itself, a pure function from what was
//! measured to an answer. Everything that waits, reads or writes lives
//! elsewhere, so each rule of the verdict can be tested without a cluster.
//! [`spec`] reads the check itself and refuses one that couldn't be judged.
//! [`steps`] says what the leader does next, also right after an election, and
//! [`stopwatch`] how long a phase has lasted, whoever leads.

pub mod bounded;
pub mod judge;
pub mod record;
pub mod spec;
pub mod steps;
pub mod stopwatch;
