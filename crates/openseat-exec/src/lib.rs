//! The execution backend interface, its implementations and environment builds.
//!
//! * [`backend`]: the `Backend` interface of the core specification, and
//!   `DynBackend`, its form for `Arc<dyn DynBackend>`.
//! * [`fake`]: an in-memory backend for other crates' tests.
//! * [`process`]: the testing-only backend that runs plain child processes.
//! * [`systemd`]: the client side of the systemd backend over the root
//!   helper.
//! * [`env`]: environment keys and builds; [`build_proxy`]: the proxy that
//!   limits a build's network.
//! * [`runs`]: what the backends share for runs of jobs.
//! * [`conformance`]: the tests every backend must pass.

pub mod backend;
pub mod build_proxy;
pub mod conformance;
pub mod env;
pub mod fake;
pub mod hub_dir;
pub mod logs;
pub mod probe;
mod proc;
pub mod process;
pub mod runs;
pub mod systemd;

pub use backend::{
    Backend, BoxFuture, Capabilities, Check, DynBackend, EnvKind, EnvironmentRef, EnvironmentSpec,
    Established, ExitReason, HubSocketPlace, InstanceRef, Interpreter, ListedInstance, ListenMode,
    LogSink, ProbeResult, Protection, ProtectionReport, RunRef, Status,
};
pub use logs::{LogLine, LogStream};
