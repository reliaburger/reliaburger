//! The built-in cluster test and benchmark harness.
//!
//! Everything here runs **client-side**, inside the `relish` process, and
//! talks to the cluster over `BunClient` exactly as an operator would. That
//! is deliberate: a test that reaches inside the agent proves the agent
//! agrees with itself, which is not the question. These cases prove the
//! cluster does what its public API promises.
//!
//! - [`report`] — the `--output json` contract.
//! - [`registry`] — the catalogue and `--filter` selection.
//! - [`context`] — what a case is handed, and namespace isolation.
//! - [`runner`] — parallelism, timeouts and teardown around a selection.
//! - [`cases`] — the integration catalogue.
//! - [`chaos`] — the chaos scenarios, selected by `--chaos`.
//! - [`bun_binary`] — the Bun binary the runtime tests run as their owner.
//! - [`ports`] — leased loopback ports for the crate's own tests.

pub mod bench;
pub mod bun_binary;
pub mod cases;
pub mod chaos;
pub mod conformance;
pub mod context;
pub mod deadline;
pub mod lease;
pub mod oci;
pub mod pinned_images;
pub mod ports;
pub(crate) mod probe;
pub mod registry;
pub mod report;
pub mod runner;
pub mod safety;

pub use context::{PINNED_TEST_WORKLOAD_IMAGE, TestContext};
pub use registry::{TestCase, TestFn, all_cases, chaos_cases, select, unknown};
pub use report::{
    CapturedEvent, CapturedInstance, CaseStep, CleanupOutcome, EvidenceKind, FailureState,
    TestCaseResult, TestEvidence, TestGroup, TestOutcome, TestProfile, TestReport, UnknownKind,
};
pub use runner::{RunConfig, run};
