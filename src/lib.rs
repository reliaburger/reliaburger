//! Reliaburger core library.
//!
//! Contains all subsystems for the Reliaburger container orchestrator:
//! container runtime (Grill), health checking, scheduling (Meat),
//! gossip protocol (Mustard), and everything else.
//!
//! Modules are added incrementally as each roadmap phase is implemented.

#[cfg(all(test, unix))]
#[path = "../tests/support/first_launch.rs"]
pub(crate) mod first_launch;

#[cfg(all(test, unix))]
#[path = "../tests/support/process_scratch.rs"]
pub(crate) mod process_scratch;

#[cfg(test)]
#[path = "../tests/support/test_cgroups.rs"]
pub(crate) mod test_cgroups;

pub mod address;
pub mod appliance;
pub mod brioche;
pub mod bun;
pub mod cluster;
pub mod compatibility;
pub mod config;
pub mod council;
pub mod diag;
pub(crate) mod durable;
pub mod error_chain;
pub mod file_lock;
pub mod firewall;
// No API answer relish decodes is a replicated type, and its check (#3434).
#[cfg(test)]
mod answers;
// Fuzz target bodies (#1398): the crate's own tests and the `fuzz/` crate only.
#[cfg(test)]
mod blocking_rule;
// The list of every wire and stored format, and its check (#3403).
#[cfg(test)]
mod formats;
// Every replicated type refuses a field it doesn't know, and its check (#3403).
#[cfg(any(test, feature = "fuzzing"))]
pub mod fuzz;
pub mod grill;
pub mod http_client;
pub mod ketchup;
pub mod lettuce;
#[cfg(test)]
mod replicated;
// The source rules' parser for macro arguments (#1860): tests only.
#[cfg(test)]
mod macro_args;
pub mod mayo;
pub mod meat;
pub mod moves;
pub mod mustard;
pub(crate) mod object_storage;
#[cfg(test)]
pub(crate) mod off_runtime;
pub mod off_runtime_drop;
pub mod onion;
pub mod os;
pub mod pickle;
pub mod policy;
pub mod proposal;
pub mod reconstruction;
pub mod redact;
#[cfg(test)]
pub(crate) mod refused_address;
pub mod rehearsal;
pub mod relish;
pub mod reporting;
pub mod sesame;
pub mod smoker;
pub mod standby;
pub mod testkit;
pub mod tls_provider;
pub mod units;
pub mod upgrade;
// No issue numbers in user-visible strings (#3362): tests only.
#[cfg(test)]
mod user_text_rule;
pub mod wrapper;
