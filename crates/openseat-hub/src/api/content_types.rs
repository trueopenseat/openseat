//! Content types: the list, and detection for `openseat init`.

use super::{ApiResult, Caller, Json, invalid, ok};
use crate::state::App;
use axum::extract::State;
use axum::response::Response;
use openseat_content::{FileOutcome, Origin, SettingType as DefinedType, TypeInfo};
use openseat_types::api::content_types::{
    ContentType, ContentTypeList, DetectMatch, DetectRequest, DetectResponse,
    MAX_DETECT_CONTENT_BYTES, MAX_DETECT_FILES, SettingType, SkippedDefinition, TypeOrigin,
    TypeSetting,
};
use openseat_types::api::spaces::SpaceKind;
use openseat_types::api::tokens::Needed;
use openseat_types::id::UserId;
use openseat_types::{Error, ErrorCode};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The most detections that are evaluated at a time. A detection calls
/// `detect` of every content type, and may take the evaluation limit of
/// each.
pub const MAX_DETECTS: usize = 2;

/// The most detections that wait for their turn. A further one is told
/// at once to come back.
pub const MAX_DETECTS_WAITING: usize = 4;

/// The most detections of one user that run or wait.
pub const MAX_DETECTS_PER_USER: usize = 2;

/// The longest a detection waits for its turn.
const MAX_DETECT_WAIT: Duration = Duration::from_secs(30);

/// Who may detect now. Any user who may read can ask for a detection,
/// and each takes a thread and, with content types of the operator, a
/// process; so few run, few wait, and one user has few of both.
/// Deployments do not pass through here.
#[derive(Debug)]
pub struct DetectGate {
    turns: Arc<tokio::sync::Semaphore>,
    counts: Mutex<Counts>,
}

#[derive(Debug, Default)]
struct Counts {
    waiting: usize,
    per_user: HashMap<UserId, usize>,
}

/// One admitted detection. Dropping it gives its places back; it is
/// kept by the thread that evaluates, so a caller who hangs up does not
/// free a place that is still in use.
#[derive(Debug)]
pub struct DetectTurn {
    gate: Arc<DetectGate>,
    user: UserId,
    _turn: tokio::sync::OwnedSemaphorePermit,
}

/// One user's count, taken back when dropped unless a turn took it over.
struct Counted<'a> {
    gate: &'a DetectGate,
    user: UserId,
    waiting: bool,
    kept: bool,
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        let mut counts = self.gate.counts.lock().unwrap_or_else(|e| e.into_inner());
        if self.waiting {
            counts.waiting = counts.waiting.saturating_sub(1);
        }
        if !self.kept {
            DetectGate::leave(&mut counts, self.user);
        }
    }
}

impl Default for DetectGate {
    fn default() -> Self {
        DetectGate {
            turns: Arc::new(tokio::sync::Semaphore::new(MAX_DETECTS)),
            counts: Mutex::default(),
        }
    }
}

fn come_back(message: String) -> Error {
    Error::new(ErrorCode::AuthThrottled, message)
        .with_detail(serde_json::json!({ "retry_after_s": 10 }))
}

impl DetectGate {
    fn leave(counts: &mut Counts, user: UserId) {
        if let Some(count) = counts.per_user.get_mut(&user) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.per_user.remove(&user);
            }
        }
    }

    /// A turn for a detection of `user`. Refused at once, with
    /// `auth.throttled`, when the user has as many as one may or as many
    /// wait as may; refused after the wait when no turn came.
    pub async fn admit(self: &Arc<Self>, user: UserId) -> Result<DetectTurn, Error> {
        self.admit_within(user, MAX_DETECT_WAIT).await
    }

    async fn admit_within(
        self: &Arc<Self>,
        user: UserId,
        wait: Duration,
    ) -> Result<DetectTurn, Error> {
        let mut counted = {
            let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
            let mine = counts.per_user.get(&user).copied().unwrap_or(0);
            if mine >= MAX_DETECTS_PER_USER {
                return Err(come_back(format!(
                    "{MAX_DETECTS_PER_USER} detections of yours are running already, which \
                     is the most one user may have; wait for them and try again."
                )));
            }
            let waiting = self.turns.available_permits() == 0;
            if waiting && counts.waiting >= MAX_DETECTS_WAITING {
                return Err(come_back(
                    "The server is examining other projects and more are waiting; try again \
                     in a moment."
                        .to_owned(),
                ));
            }
            if waiting {
                counts.waiting += 1;
            }
            *counts.per_user.entry(user).or_insert(0) += 1;
            Counted {
                gate: self,
                user,
                waiting,
                kept: false,
            }
        };
        let turn = tokio::time::timeout(wait, Arc::clone(&self.turns).acquire_owned()).await;
        let Ok(Ok(turn)) = turn else {
            return Err(come_back(format!(
                "The server was examining other projects for more than {} s; try again in a \
                 moment.",
                wait.as_secs()
            )));
        };
        counted.kept = true;
        Ok(DetectTurn {
            gate: Arc::clone(self),
            user,
            _turn: turn,
        })
    }
}

impl Drop for DetectTurn {
    fn drop(&mut self) {
        let mut counts = self.gate.counts.lock().unwrap_or_else(|e| e.into_inner());
        DetectGate::leave(&mut counts, self.user);
    }
}

fn type_out(info: TypeInfo) -> ContentType {
    ContentType {
        name: info.name,
        kind: if info.kind == "job" {
            SpaceKind::Job
        } else {
            SpaceKind::Service
        },
        slot_unit: info.slot_unit,
        api_version: info.api_version,
        definition_version: info.definition_version,
        settings: info
            .settings
            .into_iter()
            .map(|s| {
                let setting = TypeSetting {
                    setting_type: match s.kind {
                        DefinedType::String => SettingType::String,
                        DefinedType::Version => SettingType::Version,
                        DefinedType::Path => SettingType::Path,
                        DefinedType::Int => SettingType::Int,
                        DefinedType::Bool => SettingType::Bool,
                    },
                    default: s.default,
                    doc: s.doc,
                };
                (s.name, setting)
            })
            .collect(),
        origin: match info.origin {
            Origin::Builtin => TypeOrigin::Builtin,
            Origin::Operator => TypeOrigin::Operator,
        },
        file: (info.origin == Origin::Operator).then_some(info.file),
        unstable: info.unstable,
        load_error: info.load_error,
    }
}

pub async fn list(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    caller.p.require(Needed::Read, None)?;
    // The names of the operator's files and what is wrong with them are
    // for administrators: an error quotes lines of a definition.
    let admin = caller.require_admin().is_ok();
    let items = app
        .registry
        .list()
        .into_iter()
        .map(type_out)
        .map(|mut item| {
            if !admin {
                item.file = None;
                item.load_error = None;
            }
            item
        })
        .collect();
    // A skipped file whose earlier definition is in use is shown with
    // that type, as its `load_error`.
    let skipped = if admin {
        app.registry
            .files()
            .into_iter()
            .filter(|f| f.outcome == FileOutcome::Skipped && f.content_type.is_none())
            .map(|f| SkippedDefinition {
                file: f.file_name,
                error: f.error.unwrap_or_default(),
            })
            .collect()
    } else {
        Vec::new()
    };
    Ok(ok(&ContentTypeList { items, skipped }))
}

pub async fn detect(
    State(app): State<Arc<App>>,
    // Before the body, which is read only for a caller who may read.
    super::operator_types::ReadingCaller(caller): super::operator_types::ReadingCaller,
    Json(request): Json<DetectRequest>,
) -> ApiResult<Response> {
    if !request.within_limits() {
        return Err(invalid(format!(
            "A detect request lists at most {MAX_DETECT_FILES} files and carries at most \
             {MAX_DETECT_CONTENT_BYTES} bytes of file contents; send the files nearest the \
             project's root."
        )));
    }
    // Before a thread is taken: few detections run, few wait.
    let turn = app.detects.admit(caller.user_id()).await?;
    let registry = Arc::clone(&app.registry);
    // Definitions are evaluated on a thread of their own: an evaluation
    // may take its whole time limit.
    let matches = tokio::task::spawn_blocking(move || {
        // The turn ends with the evaluation, not with the request.
        let _turn = turn;
        let facts = request.into_facts();
        registry.detect(&facts)
    })
    .await
    .map_err(|_| invalid("The project could not be examined; try again."))?;
    Ok(ok(&DetectResponse::sorted(
        matches
            .into_iter()
            .map(|m| DetectMatch {
                content_type: m.content_type,
                reason: m.reason,
                priority: m.priority,
            })
            .collect(),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_user_has_few_detections_at_a_time_and_gets_the_place_back() {
        let gate = Arc::new(DetectGate::default());
        let alice = UserId::new();
        let mut held = Vec::new();
        for _ in 0..MAX_DETECTS_PER_USER {
            held.push(gate.admit(alice).await.unwrap());
        }
        let refused = gate.admit(alice).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::AuthThrottled);
        assert!(
            refused.message.contains("detections of yours"),
            "{refused:?}"
        );
        assert_eq!(refused.detail.unwrap()["retry_after_s"], 10);
        held.pop();
        gate.admit(alice).await.unwrap();
    }

    #[tokio::test]
    async fn few_detections_wait_and_a_further_one_is_sent_away_at_once() {
        let gate = Arc::new(DetectGate::default());
        // Every turn is taken, each by another user.
        let mut running = Vec::new();
        for _ in 0..MAX_DETECTS {
            running.push(gate.admit(UserId::new()).await.unwrap());
        }
        // As many as may wait do wait.
        let mut waiting = Vec::new();
        for _ in 0..MAX_DETECTS_WAITING {
            let gate = Arc::clone(&gate);
            waiting.push(tokio::spawn(async move {
                gate.admit_within(UserId::new(), Duration::from_secs(20))
                    .await
            }));
        }
        while gate.counts.lock().unwrap().waiting < MAX_DETECTS_WAITING {
            tokio::task::yield_now().await;
        }
        // One more is answered at once.
        let started = std::time::Instant::now();
        let refused = gate.admit(UserId::new()).await.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(refused.code, ErrorCode::AuthThrottled);
        assert!(refused.message.contains("more are waiting"), "{refused:?}");
        // A turn that ends lets one of the waiting in.
        running.pop();
        let (first, _, rest) = futures_util::future::select_all(waiting).await;
        let _admitted = first.unwrap().unwrap();
        assert_eq!(gate.counts.lock().unwrap().waiting, MAX_DETECTS_WAITING - 1);
        // One that waits in vain is told so, and leaves nothing behind.
        for task in rest {
            task.abort();
        }
        let impatient = gate
            .admit_within(UserId::new(), Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(impatient.message.contains("for more than"), "{impatient:?}");
        tokio::task::yield_now().await;
    }

    #[tokio::test]
    async fn a_waiting_detection_that_is_given_up_frees_its_place_in_the_queue() {
        let gate = Arc::new(DetectGate::default());
        let mut running = Vec::new();
        for _ in 0..MAX_DETECTS {
            running.push(gate.admit(UserId::new()).await.unwrap());
        }
        let user = UserId::new();
        let waiting = {
            let gate = Arc::clone(&gate);
            tokio::spawn(async move { gate.admit(user).await })
        };
        while gate.counts.lock().unwrap().waiting < 1 {
            tokio::task::yield_now().await;
        }
        waiting.abort();
        let _ = waiting.await;
        let counts = gate.counts.lock().unwrap();
        assert_eq!(counts.waiting, 0);
        assert!(!counts.per_user.contains_key(&user));
    }
}
