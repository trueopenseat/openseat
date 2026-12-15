//! The images of a `kubernetes` backend (stage 6, piece 6.1-D2; design §1
//! "Images", C41, C58, C69 (5)).
//!
//! An image is the operator's: one entry of `[[images]]`, whose
//! `reference` names a manifest by digest, of one platform (recommended)
//! or of an index. The Hub does not talk to a registry. What it knows of
//! an image it learns from the image's **check pod**: a probe pod
//! ([`super::probes`]) whose application container is the image and whose
//! workload is the launcher's `selftest`.
//!
//! * **The id** is the `image` field of the check pod's application
//!   container's status: the image's config digest, `sha256:` and 64
//!   hexadecimal digits. It is the same whichever form of reference
//!   pulled the image and whatever the node pulled before; `imageID`,
//!   which is neither, is never used (C58). A runtime that writes
//!   something else there is not supported: the image is not examined.
//! * **Another architecture.** The cluster does not refuse a manifest of
//!   another architecture: it pulls it, and the launcher cannot execute
//!   the command (exec format error). Such an image is
//!   `backend.image_wrong_platform`.
//! * **Later pods.** A pod of content carries the id its image was
//!   examined with in what its row keeps, and a pod whose status names
//!   another is stopped as `backend.image_changed`
//!   ([`crate::remote::cluster::Expected::image_changed`]).
//!
//! An id is examined once for each Hub process: nothing of it is stored
//! by the kind. `images_listed` starts no pod: an image no check pod ran
//! for is shown as not examined, and nothing is decided of it.

use super::identity::BuildUids;
use super::probes::{PodProbes, ProbePod, Work};
use crate::backend::FoundImage;
use crate::env::Platform;
use crate::podman::images::{judge, runtime_arch, tool_program};
use crate::remote::machine::reason;
use openseat_types::api::images::ImageState;
use openseat_types::config::{ImageConfig, InterpretersConfig};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// What a check pod showed of one reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Examined {
    /// The id the node reported, if it reported one.
    pub id: Option<String>,
    /// The image's platform, or why it is not usable.
    pub verdict: Result<Platform, String>,
    /// Whether nothing is decided: the check pod could not run for a
    /// reason that is not the image's. Such an image is examined again.
    pub undecided: bool,
}

/// The configured images of one backend and what their check pods
/// showed.
pub struct Images {
    configured: Vec<ImageConfig>,
    probes: Arc<dyn PodProbes>,
    uids: Arc<BuildUids>,
    /// The entry's `architecture` (`amd64`, `arm64`).
    architecture: String,
    examined: Mutex<BTreeMap<String, Examined>>,
    /// One examination at a time: a second request waits and finds what
    /// the first learned.
    examining: tokio::sync::Mutex<()>,
}

/// The launcher's arguments for the self-test of `image`.
pub fn selftest_args(image: &ImageConfig) -> Vec<String> {
    let mut args = vec!["selftest".to_owned()];
    for interpreter in image.python.iter().chain(&image.r) {
        args.push("--interpreter".to_owned());
        args.push(interpreter.path.to_string_lossy().into_owned());
    }
    for (name, dir) in &image.tools {
        args.push("--tool".to_owned());
        args.push(tool_program(name, dir).to_string_lossy().into_owned());
    }
    args
}

/// How the kernel's refusal of a program of another architecture reads.
const EXEC_FORMAT: &str = "exec format error";

/// Whether a text names an exec format error.
fn names_exec_format(text: &str) -> bool {
    text.to_ascii_lowercase().contains(EXEC_FORMAT)
}

/// Whether a self-test's answer shows a program of the image that the
/// kernel would not execute for its format (C58): the image is built for
/// another architecture than the node's.
pub fn exec_format_refused(answers: &[serde_json::Value]) -> bool {
    answers.iter().any(|answer| {
        ["interpreters", "tools"].iter().any(|key| {
            answer
                .get(key)
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .any(|result| {
                    result.get("ran").and_then(serde_json::Value::as_bool) == Some(false)
                        && result
                            .get("error")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(names_exec_format)
                })
        })
    })
}

impl Images {
    pub fn new(
        configured: Vec<ImageConfig>,
        probes: Arc<dyn PodProbes>,
        uids: Arc<BuildUids>,
        architecture: &str,
    ) -> Images {
        Images {
            configured,
            probes,
            uids,
            architecture: architecture.to_owned(),
            examined: Mutex::new(BTreeMap::new()),
            examining: tokio::sync::Mutex::new(()),
        }
    }

    fn examined(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Examined>> {
        self.examined.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The ids of the images that were examined and are usable.
    pub fn ids(&self) -> Vec<String> {
        let ids: BTreeSet<String> = self
            .examined()
            .values()
            .filter(|e| e.verdict.is_ok())
            .filter_map(|e| e.id.clone())
            .collect();
        ids.into_iter().collect()
    }

    /// The registry reference of the image a spec names, and the id it
    /// was examined with. A spec names its image by the id the Hub
    /// recorded, or by a configured image's name or reference. Only the
    /// operator's images run (C3, C69 (5)): anything else is refused,
    /// also a reference by digest.
    pub fn reference_of(&self, named: &str) -> Result<(String, Option<String>), String> {
        let examined = self.examined();
        let by_id = self.configured.iter().find(|image| {
            examined
                .get(&image.reference)
                .is_some_and(|e| e.id.as_deref() == Some(named))
        });
        let image = by_id
            .or_else(|| {
                self.configured
                    .iter()
                    .find(|i| i.name == named || i.reference == named)
            })
            .ok_or_else(|| format!("`{named}` is none of the configured images"))?;
        let id = examined.get(&image.reference).and_then(|e| e.id.clone());
        Ok((image.reference.clone(), id))
    }

    fn found(&self, image: &ImageConfig, examined: Option<&Examined>) -> FoundImage {
        let (id, platform, why, undecided, was_examined) = match examined {
            Some(e) => match &e.verdict {
                Ok(platform) => (e.id.clone(), Some(platform.clone()), None, false, true),
                Err(why) => (
                    e.id.clone(),
                    None,
                    Some(why.clone()),
                    e.undecided,
                    !e.undecided,
                ),
            },
            None => (
                None,
                None,
                Some("no check pod has run for the image".to_owned()),
                true,
                false,
            ),
        };
        FoundImage {
            name: image.name.clone(),
            reference: image.reference.clone(),
            id,
            platform,
            state: if why.is_none() {
                ImageState::Usable
            } else {
                ImageState::Unusable
            },
            reason: why,
            interpreters: InterpretersConfig {
                python: image.python.clone(),
                r: image.r.clone(),
            },
            tools: image.tools.clone(),
            r_platform: image.r_platform.clone(),
            undecided,
            notes: Vec::new(),
            examined: was_examined,
        }
    }

    /// The images as they are known now. Starts no pod.
    pub fn listed(&self) -> Vec<FoundImage> {
        let examined = self.examined();
        self.configured
            .iter()
            .map(|image| self.found(image, examined.get(&image.reference)))
            .collect()
    }

    /// C58: an image whose programs the node cannot execute.
    fn wrong_platform(&self, id: Option<String>) -> Examined {
        Examined {
            id,
            verdict: Err(format!(
                "{}: the image is not built for `{}`: a command of it could not be executed \
                 there (exec format error)",
                reason::IMAGE_WRONG_PLATFORM,
                self.architecture
            )),
            undecided: false,
        }
    }

    /// Runs the check pod of one image.
    async fn examine_one(&self, image: &ImageConfig) -> Examined {
        let undecided = |why: String| Examined {
            id: None,
            verdict: Err(why),
            undecided: true,
        };
        let Some(uid) = self.uids.take(&BTreeSet::new()) else {
            return undecided("every id of `build_uids` is held; the check pod did not run".into());
        };
        let mut pod = ProbePod::new("image", uid.id(), Work::Launcher(selftest_args(image)));
        pod.image = Some(image.reference.clone());
        let opened = match self.probes.open(&pod).await {
            Ok(opened) => opened,
            Err(fault) => {
                return match fault.reason {
                    // The cluster's word on the image itself.
                    reason::IMAGE_MISSING | reason::IMAGE_WRONG_PLATFORM => Examined {
                        id: None,
                        verdict: Err(fault.to_string()),
                        undecided: false,
                    },
                    // The launcher itself is a program of the node's
                    // architecture, and an image of another may not let
                    // even it start: the runtime says so.
                    _ if names_exec_format(&fault.detail) => self.wrong_platform(None),
                    _ => undecided(format!("its check pod did not run: {fault}")),
                };
            }
        };
        let run = self.probes.finish(&pod, opened).await;
        // C18: the id is free once the pod is shown gone; a pod that
        // lingers is deleted by the housekeeping, and its id is given
        // again only then.
        if !run.gone {
            self.uids.linger(uid);
        }
        if let Some(fault) = &run.fault {
            return match fault.reason {
                reason::IMAGE_WRONG_PLATFORM => self.wrong_platform(run.image_id.clone()),
                _ if names_exec_format(&fault.detail) => self.wrong_platform(run.image_id.clone()),
                _ => undecided(format!("its check pod gave no answer: {fault}")),
            };
        }
        if exec_format_refused(&run.answers) {
            return self.wrong_platform(run.image_id.clone());
        }
        let Some(id) = run.image_id.clone() else {
            // C58 (a): a runtime whose `image` field is not the config
            // digest is not supported.
            return undecided(match &run.image_field {
                Some(field) => format!(
                    "the node reports the image as `{field}`, which is not an image id \
                     (`sha256:` and 64 hexadecimal digits): this container runtime is not \
                     supported, and the image is not examined"
                ),
                None => "the node did not say which image its check pod ran".to_owned(),
            });
        };
        let arch = runtime_arch(&self.architecture);
        let answer = run
            .answers
            .iter()
            .find(|a| a.get("os_release").is_some() || a.get("interpreters").is_some())
            .or(run.answers.first());
        let verdict = judge(
            answer,
            image,
            (self.architecture.as_str(), "linux"),
            (arch.as_str(), "linux"),
        );
        Examined {
            id: Some(id),
            verdict,
            undecided: false,
        }
    }

    /// The images, with a check pod for each that was not examined yet
    /// (or of which nothing was decided).
    pub async fn examine(&self) -> Vec<FoundImage> {
        let _one = self.examining.lock().await;
        for image in &self.configured {
            let known = self
                .examined()
                .get(&image.reference)
                .is_some_and(|e| !e.undecided);
            if known {
                continue;
            }
            let examined = self.examine_one(image).await;
            self.examined().insert(image.reference.clone(), examined);
        }
        self.listed()
    }

    /// Forgets what was examined: `check --again` examines every image
    /// anew.
    pub fn forget(&self) {
        self.examined().clear();
    }
}
