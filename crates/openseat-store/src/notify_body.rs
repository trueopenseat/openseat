//! The bodies of notifications (webhooks, §4, C13) and the rule that says
//! which ends write one (C14). Pure: the stores call it inside the
//! transaction that records the end, so that a body is made from the end
//! being recorded and from nothing a publisher or a program wrote.

use crate::model::{Deployment, DeploymentState, Millis, NotifyFacts, Run};
use openseat_types::api::Timestamp;
use openseat_types::api::hooks::{
    NotifyBody, NotifyDeployment, NotifyEvent, NotifyOn, NotifyRun, NotifySpace,
};
use openseat_types::api::runs::RunState;
use openseat_types::id::{DeliveryId, SpaceId};

/// Whether a notification set for `on` is written for a run that ended
/// as `state` (C14): `always` for every end that writes at all, `failure`
/// for the states that mail calls a failure.
pub fn wants_run(on: NotifyOn, state: RunState) -> bool {
    match state {
        RunState::Succeeded => on == NotifyOn::Always,
        RunState::Failed | RunState::TimedOut | RunState::Lost => true,
        // A cancelled run and one that has not ended write nothing.
        RunState::Cancelled | RunState::Queued | RunState::Running => false,
    }
}

/// Whether a notification set for `on` is written for a deployment that
/// is now in `state` (C14): every deployment that succeeded or failed; a
/// cancelled one, or one that has not ended, writes nothing.
pub fn wants_deployment(on: NotifyOn, state: DeploymentState) -> bool {
    match state {
        DeploymentState::Succeeded => on == NotifyOn::Always,
        DeploymentState::Failed => true,
        _ => false,
    }
}

fn timestamp(at: Option<Millis>) -> Option<Timestamp> {
    at.map(Timestamp::from_millis)
}

fn body(
    event: NotifyEvent,
    delivery: DeliveryId,
    occurred_at: Millis,
    space: SpaceId,
    facts: &NotifyFacts,
) -> NotifyBody {
    NotifyBody {
        event,
        delivery: delivery.to_string(),
        occurred_at: Timestamp::from_millis(occurred_at),
        hub: facts.hub.clone(),
        space: NotifySpace {
            id: space,
            name: facts.space_name.clone(),
            url: facts.space_url.clone(),
        },
        run: None,
        deployment: None,
    }
}

/// The body of `run.ended` for a run that has ended: codes, ids and times
/// only, never the run's message, parameters or log (C13).
pub fn run_ended(delivery: DeliveryId, facts: &NotifyFacts, run: &Run) -> NotifyBody {
    let at = run.finished_at.unwrap_or(run.updated_at);
    NotifyBody {
        run: Some(NotifyRun {
            id: run.id.to_string(),
            state: run.state.as_str().to_owned(),
            reason: run.reason.map(|code| code.as_str().to_owned()),
            trigger: run.trigger.as_str().to_owned(),
            attempt: u32::try_from(run.attempt).unwrap_or(u32::MAX),
            version: u32::try_from(run.version_number).ok(),
            variant: (!run.variant.is_empty()).then(|| run.variant.clone()),
            started_at: timestamp(run.started_at),
            finished_at: timestamp(run.finished_at),
        }),
        ..body(NotifyEvent::RunEnded, delivery, at, run.space_id, facts)
    }
}

/// The body of `deployment.ended`. `version` is the number of the version
/// the deployment made, when it made one.
pub fn deployment_ended(
    delivery: DeliveryId,
    facts: &NotifyFacts,
    deployment: &Deployment,
    version: Option<i64>,
) -> NotifyBody {
    let at = deployment.finished_at.unwrap_or(deployment.updated_at);
    NotifyBody {
        deployment: Some(NotifyDeployment {
            id: deployment.id.to_string(),
            state: deployment.state.as_str().to_owned(),
            error: deployment.error_code.map(|code| code.as_str().to_owned()),
            trigger: deployment.trigger.as_str().to_owned(),
            version: version.and_then(|v| u32::try_from(v).ok()),
            commit: deployment.source.as_ref().map(|s| s.commit.clone()),
            finished_at: timestamp(deployment.finished_at),
        }),
        ..body(
            NotifyEvent::DeploymentEnded,
            delivery,
            at,
            deployment.space_id,
            facts,
        )
    }
}

/// The body of a `test` delivery: the fields every event has.
pub fn test(delivery: DeliveryId, facts: &NotifyFacts, space: SpaceId, now: Millis) -> NotifyBody {
    body(NotifyEvent::Test, delivery, now, space, facts)
}

/// A body as the text that is stored and signed.
pub fn text(body: &NotifyBody) -> String {
    serde_json::to_string(body).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DeploymentSource, NotifyCaps};
    use openseat_types::api::deployments::DeploymentTrigger;
    use openseat_types::api::runs::RunTrigger;
    use openseat_types::id::{BundleId, DeploymentId, UserId, VersionId};

    fn facts() -> NotifyFacts {
        NotifyFacts {
            hub: "hub.example.com".to_owned(),
            space_name: "report".to_owned(),
            space_url: "https://report.apps.example.com/".to_owned(),
            caps: NotifyCaps::STANDARD,
        }
    }

    #[test]
    fn failures_are_wanted_by_both_and_successes_by_always_alone() {
        for state in [RunState::Failed, RunState::TimedOut, RunState::Lost] {
            assert!(wants_run(NotifyOn::Failure, state) && wants_run(NotifyOn::Always, state));
        }
        assert!(!wants_run(NotifyOn::Failure, RunState::Succeeded));
        assert!(wants_run(NotifyOn::Always, RunState::Succeeded));
        for state in [RunState::Cancelled, RunState::Queued, RunState::Running] {
            assert!(!wants_run(NotifyOn::Always, state), "{state:?}");
            assert!(!wants_run(NotifyOn::Failure, state), "{state:?}");
        }
        assert!(wants_deployment(NotifyOn::Failure, DeploymentState::Failed));
        assert!(!wants_deployment(
            NotifyOn::Failure,
            DeploymentState::Succeeded
        ));
        assert!(wants_deployment(
            NotifyOn::Always,
            DeploymentState::Succeeded
        ));
        for state in [
            DeploymentState::Queued,
            DeploymentState::Converting,
            DeploymentState::Planning,
            DeploymentState::Restoring,
            DeploymentState::Migrating,
            DeploymentState::Starting,
            DeploymentState::Activating,
            DeploymentState::Cancelled,
        ] {
            assert!(!wants_deployment(NotifyOn::Always, state), "{state:?}");
        }
    }

    #[test]
    fn a_body_names_codes_and_ids_and_nothing_a_program_wrote() {
        let mut run = crate::conformance::runs::run(
            &crate::conformance::version(&crate::conformance::bundle(
                &crate::conformance::space("report", &crate::conformance::user("ada")),
                "sha256:aa",
            )),
            &crate::conformance::user("ada"),
        );
        run.trigger = RunTrigger::Schedule;
        run.variant = "apac".to_owned();
        run.message = Some("SECRET-LOG-TEXT".to_owned());
        run.state = RunState::Failed;
        run.reason = Some(openseat_types::ErrorCode::RunFailed);
        let delivery = DeliveryId::new();
        let body = run_ended(delivery, &facts(), &run);
        let text = text(&body);
        assert!(!text.contains("SECRET"), "{text}");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["delivery"], delivery.to_string());
        assert_eq!(value["run"]["variant"], "apac");
        assert_eq!(value["run"]["trigger"], "schedule");
        let keys: Vec<&str> = value["run"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "attempt",
                "finished_at",
                "id",
                "reason",
                "started_at",
                "state",
                "trigger",
                "variant",
                "version"
            ]
        );
        let keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            ["delivery", "event", "hub", "occurred_at", "run", "space"]
        );
    }

    #[test]
    fn a_deployment_body_names_each_trigger_and_the_commit() {
        for (trigger, word) in [
            (DeploymentTrigger::Request, "request"),
            (DeploymentTrigger::Follow, "follow"),
            (DeploymentTrigger::Rebuild, "rebuild"),
        ] {
            let deployment = Deployment {
                id: DeploymentId::new(),
                created_at: 1,
                updated_at: 2,
                revision: 1,
                space_id: SpaceId::new(),
                bundle_id: Some(BundleId::new()),
                foreign_bundle_id: None,
                keep_settings: false,
                user_id: UserId::new(),
                state: DeploymentState::Failed,
                error_code: Some(openseat_types::ErrorCode::DeployInterrupted),
                fault: None,
                version_id: Some(VersionId::new()),
                finished_at: Some(2),
                node_id: "n".to_owned(),
                run_id: None,
                source: Some(DeploymentSource {
                    repository: "acme/report".to_owned(),
                    git_ref: "main".to_owned(),
                    commit: "abc123".to_owned(),
                }),
                trigger,
            };
            let body = deployment_ended(DeliveryId::new(), &facts(), &deployment, Some(7));
            let shown = body.deployment.unwrap();
            assert_eq!(shown.trigger, word);
            assert_eq!(shown.commit.as_deref(), Some("abc123"));
            assert_eq!(shown.version, Some(7));
            assert_eq!(shown.error.as_deref(), Some("deploy.interrupted"));
            assert_eq!(body.occurred_at.as_millis(), 2);
            // A migration that failed is named by its code alone (EL5).
            let migration = Deployment {
                error_code: Some(openseat_types::ErrorCode::DeployMigrationFailed),
                ..deployment.clone()
            };
            let body = deployment_ended(DeliveryId::new(), &facts(), &migration, None);
            let shown = body.deployment.unwrap();
            assert_eq!(shown.error.as_deref(), Some("deploy.migration_failed"));
            assert_eq!(shown.state, "failed");
            // The repository's name is a publisher's word: not in the body.
            assert!(
                !text(&deployment_ended(
                    DeliveryId::new(),
                    &facts(),
                    &deployment,
                    None
                ))
                .contains("acme")
            );
        }
    }

    #[test]
    fn a_test_body_has_the_fields_every_event_has() {
        let space = SpaceId::new();
        let body = test(DeliveryId::new(), &facts(), space, 5);
        assert!(body.run.is_none() && body.deployment.is_none());
        let value: serde_json::Value = serde_json::from_str(&text(&body)).unwrap();
        let keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["delivery", "event", "hub", "occurred_at", "space"]);
        assert_eq!(value["event"], "test");
    }
}
