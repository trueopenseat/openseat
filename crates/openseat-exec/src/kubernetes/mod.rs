//! The cluster of the `kubernetes` kind (stage 6, piece 6.1-C): the client
//! of the cluster's API, the pod a plan becomes, the comparison of the pod
//! that was admitted with the pod that was meant, and what the cluster's
//! answers mean in the words of the design's §6.
//!
//! * [`client`]: the API client on the Hub's own HTTP stack (C42). It reads
//!   the service account's token again at each request, lists in pages
//!   (an unfinished list is unknown, never empty, C35) and watches with
//!   resumption, bookmarks and both forms of "too old" (C60).
//! * [`pod`]: the pod of §2 as a pure function of a plan, with the
//!   operator's base definition merged in (C16).
//! * [`compare`]: C28. The fields the API server sets by defaulting may
//!   differ, as Step 0 listed them; anything else is a difference that
//!   names its field.
//! * [`mapping`]: refusals of the API, pod statuses and events as §6's
//!   reasons.
//! * [`cluster`]: all of it as the [`Cluster`](crate::remote::cluster::Cluster)
//!   of the remote kind's machine.
//! * [`kind`]: the backend (piece 6.1-D1): an instance's pod, the answer
//!   of every method of the trait, and the directories it refuses to
//!   mount (C55).
//! * [`files`]: the Hub's own work on the shared volume (piece 6.1-D3):
//!   the directories it makes before a pod mounts them, their removal,
//!   and a log read by opening it again, no link followed (§5, C29).
//! * [`build`]: environments built in place by build pods, finished by
//!   the agent and read again by the Hub (§5, C30).
//! * [`tasks`]: pods that are not instances, made by the same machine: a
//!   build's pod and the maintenance pod (C29, C40), and the removal of a
//!   space's directories.
//! * [`probes`], [`protect`], [`images`] (piece 6.1-D2): the probe pods,
//!   the protections they establish with the dry-run probes of the
//!   admission rules and their record (C46), and the images' check pods
//!   (C58).
//! * [`check`] (piece 6.1-F): what `openseat-hub check` says of a backend
//!   beside its protections and images: the rights of the Hub's account,
//!   the namespace, the profile, the volume, the network, and what was
//!   not probed.
//! * [`deadline`] (piece 6.3-B): the moving deadline of a run or an
//!   instance, confirmed to the pod's agent, which holds it on its own
//!   clock (C36).
//! * [`traefik`] (piece 6.3-C): the value of Traefik's sticky cookie for
//!   a Hub replica, computed from its pod address (C63).
//! * [`kubeconfig`] (piece 6.4-I): the kubeconfig of a Hub outside the
//!   cluster (C98): its context, its authority and its credential, a
//!   credential plug-in run with a time-out and its answer kept.
//! * [`fence`] (piece 6.4-J): the fence at the API (C96 (3)): the epoch
//!   annotation, the claim before a delete, the floor.
//! * [`uids`]: the user ids of `build_uids` (C18), claimed by builds,
//!   probe pods and check pods alike in one store on the volume.

pub mod build;
pub mod check;
pub mod client;
pub mod cluster;
pub mod compare;
pub mod deadline;
pub mod fence;
pub mod files;
pub mod images;
pub mod kind;
pub mod kubeconfig;
pub mod mapping;
pub mod pod;
pub mod probes;
pub mod protect;
pub mod quantity;
pub mod runs;
pub mod tasks;
pub mod traefik;
pub mod uids;

pub use client::{Access, ApiClient, ApiConfig, ApiError, PodWatch, Refusal, WatchStep};
pub use cluster::KubeCluster;
pub use compare::{Difference, differences};
pub use kind::KubernetesBackend;
pub use pod::{Content, Dir, ImageLayout, Mount, PlanError, PodKind, Settings, build};
