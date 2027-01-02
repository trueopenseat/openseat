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
//!   ([`crate::remote::cluster::Expected::image_at_start`]). A status that
//!   names a tag (the node came to hold one) is the examined image at a
//!   start when its `imageID` names a digest the image was examined by
//!   ([`Images::digests_of`]), and at every later look while the pod's
//!   spec is as sent: such a pod is kept, with a warning.
//!
//! An id is examined once for each Hub process: nothing of it is stored
//! by the kind. `images_listed` starts no pod: an image no check pod ran
//! for is shown as not examined, and nothing is decided of it.

use super::probes::{PodProbes, ProbePod, Work, give_uids, take_uid};
use super::uids::UidClaims;
use crate::backend::FoundImage;
use crate::env::Platform;
use crate::podman::images::{judge, runtime_arch, tool_program};
use crate::remote::machine::reason;
use openseat_types::api::images::ImageState;
use openseat_types::config::{ImageConfig, InterpretersConfig};
use openseat_types::error::ErrorCode;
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
    /// The digest the check pod's `imageID` named beside the id: the
    /// reference's own, or that of the index the node pulled first. With
    /// the reference's digest, what names the image when a later pod's
    /// status carries a tag ([`Images::digests_of`], C58).
    pub digest: Option<String>,
}

/// The configured images of one backend and what their check pods
/// showed.
pub struct Images {
    configured: Vec<ImageConfig>,
    probes: Arc<dyn PodProbes>,
    uids: Arc<UidClaims>,
    /// The entry's `architecture` (`amd64`, `arm64`).
    architecture: String,
    examined: Mutex<BTreeMap<String, Examined>>,
    /// The id of the agent's image, as the last pod that ran it showed
    /// it: an input of the protections' record (C46).
    agent: Mutex<Option<String>>,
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

/// Whether a self-test's answer shows a program of the image that was
/// executed: an interpreter or a tool that ran. The launcher, which
/// answers, is a program of the node's architecture whatever the image
/// is, so an answer alone shows nothing of the image's platform.
pub fn program_ran(answer: Option<&serde_json::Value>) -> bool {
    ["interpreters", "tools"].iter().any(|key| {
        answer
            .and_then(|a| a.get(key))
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .any(|result| result.get("ran").and_then(serde_json::Value::as_bool) == Some(true))
    })
}

impl Images {
    pub fn new(
        configured: Vec<ImageConfig>,
        probes: Arc<dyn PodProbes>,
        uids: Arc<UidClaims>,
        architecture: &str,
    ) -> Images {
        Images {
            configured,
            probes: super::probes::Claimed::over(probes, uids.clone()),
            uids,
            architecture: architecture.to_owned(),
            examined: Mutex::new(BTreeMap::new()),
            agent: Mutex::new(None),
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

    /// The id of the agent's image, as a pod's status named it.
    pub fn note_agent(&self, id: &str) {
        *self.agent.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.to_owned());
    }

    /// The images' part of the inputs of the protections' record (C46):
    /// the id of the agent's image and of each configured image, as this
    /// process's check pods showed them. `None` while one is not known:
    /// no pod has shown the agent's image yet, or nothing is decided of
    /// an image. An image that is decided and has no id (it cannot be
    /// pulled, say) is an input as that.
    pub fn record_input(&self) -> Option<Vec<u8>> {
        let agent = self
            .agent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        let examined = self.examined();
        let mut parts = vec![format!("agent {agent}")];
        for image in &self.configured {
            let one = examined.get(&image.reference).filter(|e| !e.undecided)?;
            parts.push(format!(
                "{} {}",
                image.reference,
                one.id.as_deref().unwrap_or("none")
            ));
        }
        Some(parts.join("\n").into_bytes())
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

    /// The digests that name the image of `reference` (C58): the
    /// reference's own and the one its check pod's `imageID` named beside
    /// the id, each once.
    pub fn digests_of(&self, reference: &str) -> Vec<String> {
        let mut digests: Vec<String> = crate::remote::cluster::digest_of(reference)
            .map(str::to_owned)
            .into_iter()
            .collect();
        if let Some(seen) = self
            .examined()
            .get(reference)
            .and_then(|e| e.digest.clone())
            && !digests.contains(&seen)
        {
            digests.push(seen);
        }
        digests
    }

    /// The image a pod of content is made with, when `named` is a
    /// configured image that a check pod examined and found usable: its
    /// entry of `[[images]]` and the id every pod of it must report
    /// (C58). Otherwise the code of §6's reason and what the operator
    /// reads: an image that is not configured or was not examined is
    /// `backend.image_missing`, one that is built for another platform
    /// `backend.image_wrong_platform`, and any other that cannot be
    /// used `backend.image_unusable`.
    pub fn usable(&self, named: &str) -> Result<(ImageConfig, String), (ErrorCode, String)> {
        let (reference, _) = self
            .reference_of(named)
            .map_err(|why| (ErrorCode::BackendImageMissing, why))?;
        let image = self
            .configured
            .iter()
            .find(|i| i.reference == reference)
            .cloned()
            .ok_or_else(|| {
                (
                    ErrorCode::BackendImageMissing,
                    format!("`{named}` is none of the configured images"),
                )
            })?;
        let examined = self.examined().get(&reference).cloned();
        match examined {
            Some(Examined {
                id: Some(id),
                verdict: Ok(_),
                ..
            }) => Ok((image, id)),
            Some(Examined {
                verdict: Err(why),
                undecided: false,
                ..
            }) => Err((
                if why.starts_with(reason::IMAGE_WRONG_PLATFORM) {
                    ErrorCode::BackendImageWrongPlatform
                } else if why.starts_with(reason::IMAGE_MISSING) {
                    ErrorCode::BackendImageMissing
                } else {
                    ErrorCode::BackendImageUnusable
                },
                format!("the image `{}` is not usable: {why}", image.name),
            )),
            other => Err((
                ErrorCode::BackendImageMissing,
                format!(
                    "{}: no check pod has examined the image `{}` on this backend, so its \
                     id is not known{}",
                    reason::IMAGE_MISSING,
                    image.name,
                    match other.and_then(|e| e.verdict.err()) {
                        Some(why) => format!(" ({why})"),
                        None => String::new(),
                    }
                ),
            )),
        }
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
                rust: Vec::new(),
                elixir: Vec::new(),
            },
            tools: image.tools.clone(),
            r_platform: image.r_platform.clone(),
            undecided,
            notes: if image.rust.is_empty() {
                Vec::new()
            } else {
                vec![
                    "its `rust` is not used here: a `kubernetes` backend builds no Rust in this \
                     release"
                        .to_owned(),
                ]
            },
            problems: Vec::new(),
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
            digest: None,
        }
    }

    /// Runs the check pod of one image, under an id of `build_uids`
    /// that is claimed for it as a build's is (C18), and given back
    /// once the pod is shown gone. `held` are the user ids of the open
    /// rows of builds.
    async fn examine_one(&self, image: &ImageConfig, held: &BTreeSet<u32>) -> Examined {
        let Some(uid) = take_uid(&self.uids, self.probes.as_ref(), "image", held).await else {
            return Examined {
                id: None,
                verdict: Err(
                    "every id of `build_uids` is held; the check pod did not run".to_owned(),
                ),
                undecided: true,
                digest: None,
            };
        };
        let examined = self.examine_as(image, uid.uid()).await;
        give_uids(&self.uids, self.probes.as_ref(), vec![uid]).await;
        examined
    }

    async fn examine_as(&self, image: &ImageConfig, uid: u32) -> Examined {
        let undecided = |why: String| Examined {
            id: None,
            verdict: Err(why),
            undecided: true,
            digest: None,
        };
        let mut pod = ProbePod::new("image", uid, Work::Launcher(selftest_args(image)));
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
                        digest: None,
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
        if let Some(agent) = &run.agent_image_id {
            self.note_agent(agent);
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
            // C58 (a): only the config digest is an id. What else the
            // node reports is named with its cause: a tag the node holds
            // beside the digest, or a runtime that is not supported.
            return undecided(match &run.image_field {
                Some(field) => format!(
                    "{}; the image is not examined",
                    crate::remote::cluster::named_otherwise(field).unwrap_or_else(|| format!(
                        "the node reports the image as `{field}`, which the kind did not take"
                    ))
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
        // The architecture given to `judge` is the entry's own: no
        // runtime is asked what the image was built for. What shows it
        // is a program of the image that ran.
        let verdict = judge(
            answer,
            image,
            (self.architecture.as_str(), "linux"),
            (arch.as_str(), "linux"),
        )
        .and_then(|platform| {
            if program_ran(answer) {
                Ok(platform)
            } else {
                Err(format!(
                    "its platform was not verified: no program of the image was executed \
                     (the launcher that answered is the node's own, whatever the image is \
                     built for); configure an interpreter or a tool of the image in \
                     `[[images]]`, so that an image that is not built for `{}` shows",
                    self.architecture
                )
                .into())
            }
        });
        let verdict = match verdict {
            Ok(platform) => Ok(platform),
            // A program that was slow or killed is no fact of the image.
            Err(failure) if failure.undecided => return undecided(failure.why),
            Err(failure) => Err(failure.why),
        };
        Examined {
            id: Some(id),
            verdict,
            undecided: false,
            digest: run
                .image_digest_ref
                .as_deref()
                .and_then(crate::remote::cluster::digest_of)
                .map(str::to_owned),
        }
    }

    /// The images, with a check pod for each that was not examined yet
    /// (or of which nothing was decided). `held` are the user ids that
    /// pods this process did not make run as: those of the open rows of
    /// builds, of an earlier process or of another replica (C18). No
    /// check pod is given one of them.
    pub async fn examine(&self, held: &BTreeSet<u32>) -> Vec<FoundImage> {
        let _one = self.examining.lock().await;
        for image in &self.configured {
            let known = self
                .examined()
                .get(&image.reference)
                .is_some_and(|e| !e.undecided);
            if known {
                continue;
            }
            let examined = self.examine_one(image, held).await;
            self.examined().insert(image.reference.clone(), examined);
        }
        self.listed()
    }

    /// The id of the agent's image, with a check pod of the agent's image
    /// alone when no pod of this process has shown it yet (a backend
    /// without a configured image that could be examined). Asked for the
    /// record of the protections, of which it is an input (C46).
    pub async fn learn_agent(&self, held: &BTreeSet<u32>) -> Option<String> {
        let _one = self.examining.lock().await;
        let known = self.agent.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if known.is_some() {
            return known;
        }
        let uid = take_uid(&self.uids, self.probes.as_ref(), "agent-image", held).await?;
        let pod = ProbePod::new(
            "agent-image",
            uid.uid(),
            Work::Launcher(vec!["selftest".to_owned()]),
        );
        let run = match self.probes.open(&pod).await {
            Ok(opened) => Some(self.probes.finish(&pod, opened).await),
            Err(_) => None,
        };
        // C18: given back once no pod is shown running as it.
        give_uids(&self.uids, self.probes.as_ref(), vec![uid]).await;
        let run = run?;
        // Its application container runs the agent's image too.
        let id = run.agent_image_id.or(run.image_id)?;
        self.note_agent(&id);
        Some(id)
    }

    /// Forgets what was examined: `check` examines every image anew.
    pub fn forget(&self) {
        self.examined().clear();
        *self.agent.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}
