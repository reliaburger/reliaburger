//! Checks: a change says what "worked" means, and the cluster measures it.
//!
//! [`judge`] holds the verdict itself, a pure function from what was
//! measured to an answer. Everything that waits, reads or writes lives
//! elsewhere, so each rule of the verdict can be tested without a cluster.

pub mod judge;
