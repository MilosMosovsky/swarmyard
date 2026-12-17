//! Cross-origin advisor candidate selection, evidence snapshotting, and durable jobs.

pub mod audit;
pub mod evidence;
pub mod jobs;
pub mod request;

pub use audit::JobAudit;
pub use jobs::{AdvisorResult, JOB_TIMEOUT, Jobs};
pub use request::{AdvisorError, Prepared, Request, prepare};
