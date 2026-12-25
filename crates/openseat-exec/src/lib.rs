//! The execution backend interface, its implementations and environment builds.
//!
//! * [`backend`]: the `Backend` interface of the core specification,
//!   `DynBackend`, its form for `Arc<dyn DynBackend>`, the declarations a
//!   kind makes, and `Environments`.
//! * [`set`]: the Hub's named backends, each operation routed by what the
//!   store records; [`kinds`]: the one place that builds a kind from its
//!   configuration; [`error`]: what they refuse with.
//! * [`fake`]: an in-memory backend for other crates' tests.
//! * [`fake_remote`]: the `process` kind behind a relay, as a remote kind
//!   is, for the tests of stage 6's trait changes.
//! * [`process`]: the testing-only backend that runs plain child processes.
//! * [`systemd`]: the client side of the systemd backend over the root
//!   helper.
//! * [`env`]: environment keys and builds; [`build_proxy`]: the proxy that
//!   limits a build's network.
//! * [`runs`]: what the backends share for runs of jobs.
//! * [`connect`]: the one way every kind connects to an instance's socket,
//!   without following a link (C74).
//! * [`podman`]: the client of the container runtime's API and the body
//!   that makes a container (C72, C93), used by no kind yet.
//! * [`kubernetes`]: the client of a cluster's API, the pod a plan becomes
//!   and its comparison with the pod that was admitted (stage 6, 6.1-C),
//!   and the `kubernetes` kind for services on them (6.1-D1).
//! * [`conformance`]: the tests every backend must pass.

pub mod backend;
pub mod build_proxy;
pub mod conformance;
pub mod connect;
pub mod env;
pub mod error;
pub mod fake;
pub mod fake_remote;
#[cfg(feature = "host-pod")]
pub mod host_pod;
pub mod hub_dir;
pub mod kinds;
pub mod kubernetes;
pub mod logs;
pub mod podman;
pub mod probe;
mod proc;
pub mod process;
pub mod remote;
pub mod runs;
pub mod set;
pub mod systemd;

pub use backend::{
    Backend, BoxFuture, BoxStream, Capabilities, Capacity, Check, DeadlineSet, DynBackend, EnvKind,
    EnvironmentHold, EnvironmentRef, EnvironmentSpec, Environments, Established, ExitReason,
    FileWork, FoundImage, HubSocketPlace, ImageUse, InstanceRef, Interpreter, LastEstablished,
    ListedInstance, ListenMode, Location, LogSink, MadeVolume, Output, ProbeResult, Protection,
    ProtectionReport, ReplaceCheck, RunRef, Status, Storage, Stream, VolumeSupport, VolumeUse,
    Work, boxed,
};
pub use logs::{LogLine, LogStream};
