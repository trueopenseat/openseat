//! Error codes. Every code is a stable string of the form `<area>.<reason>`.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Who has to act for the error to go away.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fault {
    /// The request was wrong in itself.
    Caller,
    /// The bundle, or the application in it.
    Bundle,
    /// The server's configuration or its host.
    Operator,
    /// The Hub itself.
    Hub,
}

macro_rules! codes {
    ($( $variant:ident => $text:literal, $http:expr, $fault:ident; )*) => {
        /// A stable error and reason code.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum ErrorCode {
            $( #[serde(rename = $text)] $variant, )*
        }

        impl ErrorCode {
            /// Every code, in the order of the specification's table.
            pub const ALL: &'static [ErrorCode] = &[ $( ErrorCode::$variant, )* ];

            /// The code as it appears in responses, events and logs.
            pub const fn as_str(self) -> &'static str {
                match self { $( ErrorCode::$variant => $text, )* }
            }

            /// The HTTP status, for codes that are themselves a response.
            /// `None` for codes that appear only as the error of a
            /// deployment or change, or as an event's reason.
            pub const fn http_status(self) -> Option<u16> {
                match self { $( ErrorCode::$variant => $http, )* }
            }

            /// Who has to act.
            pub const fn fault(self) -> Fault {
                match self { $( ErrorCode::$variant => Fault::$fault, )* }
            }
        }

        impl std::str::FromStr for ErrorCode {
            type Err = UnknownCode;
            fn from_str(s: &str) -> std::result::Result<Self, UnknownCode> {
                match s {
                    $( $text => Ok(ErrorCode::$variant), )*
                    _ => Err(UnknownCode),
                }
            }
        }
    };
}

codes! {
    AuthInvalidCredentials => "auth.invalid_credentials", Some(401), Caller;
    AuthTokenExpired => "auth.token_expired", Some(401), Caller;
    AuthThrottled => "auth.throttled", Some(429), Caller;
    AuthBusy => "auth.busy", Some(503), Caller;
    AuthPasswordChangeRequired => "auth.password_change_required", Some(403), Caller;
    AuthForbidden => "auth.forbidden", Some(403), Caller;
    AuthOriginRefused => "auth.origin_refused", Some(403), Caller;
    AuthReviewRequired => "auth.review_required", Some(403), Caller;
    AuthFreshSigninRequired => "auth.fresh_signin_required", Some(403), Caller;
    AccessUnchecked => "access.unchecked", Some(500), Hub;
    ReviewExpired => "review.expired", Some(410), Caller;
    ReviewUsed => "review.used", Some(409), Caller;
    ReviewObjectChanged => "review.object_changed", Some(409), Caller;
    ReviewTooMany => "review.too_many", Some(429), Caller;
    RequestInvalid => "request.invalid", Some(400), Caller;
    SettingsInvalid => "settings.invalid", Some(400), Caller;
    SettingsReservedName => "settings.reserved_name", Some(400), Caller;
    RequestNotFound => "request.not_found", Some(404), Caller;
    RoleNotFound => "role.not_found", Some(400), Caller;
    RoleLocked => "role.locked", Some(409), Caller;
    RoleSeeded => "role.seeded", Some(409), Caller;
    RoleInUse => "role.in_use", Some(409), Caller;
    RoleTooMany => "role.too_many", Some(409), Caller;
    RoleClusterMixed => "role.cluster_mixed", Some(409), Operator;
    RoleInvalid => "role.invalid", Some(400), Caller;
    RolePermissionUnknown => "role.permission_unknown", Some(400), Caller;
    RolePermissionReserved => "role.permission_reserved", Some(400), Caller;
    RoleReachTooNarrow => "role.reach_too_narrow", Some(400), Caller;
    RoleNotHeld => "role.not_held", Some(403), Caller;
    RoleTargetExceeds => "role.target_exceeds", Some(403), Caller;
    // Galaxies, part A §7.
    GalaxyNotFound => "galaxy.not_found", Some(404), Caller;
    GalaxySpaceNotIn => "galaxy.space_not_in", Some(404), Caller;
    GalaxyNotEmpty => "galaxy.not_empty", Some(409), Caller;
    GalaxyLastOwner => "galaxy.last_owner", Some(409), Caller;
    GalaxyClusterMixed => "galaxy.cluster_mixed", Some(409), Operator;
    GalaxyOwnerAttachment => "galaxy.owner_attachment", Some(409), Caller;
    GalaxyAtLimit => "galaxy.at_limit", Some(409), Caller;
    GalaxyTurnedOff => "galaxy.turned_off", Some(403), Operator;
    VolumeNotFound => "volume.not_found", Some(404), Caller;
    VolumeInUse => "volume.in_use", Some(409), Caller;
    VolumeBackendMismatch => "volume.backend_mismatch", Some(409), Caller;
    VolumeWriterTaken => "volume.writer_taken", Some(409), Caller;
    VolumeNoRoom => "volume.no_room", Some(409), Operator;
    VolumeUnsupported => "volume.unsupported", Some(409), Operator;
    VolumeQuotaUnavailable => "volume.quota_unavailable", Some(409), Operator;
    VolumeOverQuota => "volume.over_quota", Some(409), Caller;
    VolumePathInvalid => "volume.path_invalid", Some(400), Caller;
    VolumeTooMany => "volume.too_many", Some(400), Caller;
    OfferNotFound => "offer.not_found", Some(404), Caller;
    OfferExpired => "offer.expired", Some(409), Caller;
    TokenScopeInvalid => "token.scope_invalid", Some(400), Caller;
    TokenScopeTooMany => "token.scope_too_many", Some(400), Caller;
    TokenScopeNotHeld => "token.scope_not_held", Some(403), Caller;
    ConflictRevision => "conflict.revision", Some(409), Caller;
    UserSelfLockout => "user.self_lockout", Some(409), Caller;
    ConflictNameTaken => "conflict.name_taken", Some(409), Caller;
    DeployInProgress => "deploy.in_progress", Some(409), Caller;
    DeployTypeMismatch => "deploy.type_mismatch", Some(409), Caller;
    DeployBundleRejected => "deploy.bundle_rejected", Some(400), Bundle;
    DeployInterrupted => "deploy.interrupted", None, Hub;
    DeployCancelled => "deploy.cancelled", None, Caller;
    DeployMigrationFailed => "deploy.migration_failed", Some(409), Bundle;
    DeployMigrationTimeout => "deploy.migration_timeout", None, Bundle;
    PlanUnknownType => "plan.unknown_type", None, Bundle;
    PlanInvalidProjectFile => "plan.invalid_project_file", None, Bundle;
    PlanLockfileMissing => "plan.lockfile_missing", None, Bundle;
    PlanMissingPackage => "plan.missing_package", None, Bundle;
    PlanLimitExceeded => "plan.limit_exceeded", None, Operator;
    PlanScriptLimit => "plan.script_limit", None, Hub;
    PlanScriptError => "plan.script_error", None, Hub;
    PlanToolUnavailable => "plan.tool_unavailable", None, Operator;
    PlanModeUnsupported => "plan.mode_unsupported", None, Operator;
    PlanClusterMixed => "plan.cluster_mixed", Some(409), Operator;
    // Rust, RS6: a program the publisher brings, checked at the plan.
    BinaryNotAllowed => "binary.not_allowed", Some(403), Caller;
    BinaryTooLarge => "binary.too_large", None, Bundle;
    BinaryNotElf => "binary.not_elf", None, Bundle;
    BinaryWrongArchitecture => "binary.wrong_architecture", None, Bundle;
    BinaryLibcUnsupported => "binary.libc_unsupported", None, Bundle;
    BinaryGlibcTooNew => "binary.glibc_too_new", None, Bundle;
    BinaryLibraryMissing => "binary.library_missing", None, Bundle;
    RestorePackageBuildFailed => "restore.package_build_failed", None, Bundle;
    RestoreUnsupportedSource => "restore.unsupported_source", None, Bundle;
    RestoreLockfileOutdated => "restore.lockfile_outdated", None, Bundle;
    RestoreLockfileVersion => "restore.lockfile_version", None, Bundle;
    RestoreCargoConfigAbove => "restore.cargo_config_above", None, Operator;
    RestoreInterpreterUnavailable => "restore.interpreter_unavailable", None, Operator;
    RestoreRepositoryDenied => "restore.repository_denied", None, Operator;
    RestoreRepositoryUnreachable => "restore.repository_unreachable", None, Operator;
    RestoreTimeout => "restore.timeout", None, Operator;
    RestoreDiskLimit => "restore.disk_limit", None, Bundle;
    RestoreDiskLow => "restore.disk_low", None, Operator;
    RestorePrivateRegistryUnsupported => "restore.private_registry_unsupported", None, Operator;
    InstanceReadinessTimeout => "instance.readiness_timeout", None, Bundle;
    InstanceExitedAtStart => "instance.exited_at_start", None, Bundle;
    InstanceOomKilled => "instance.oom_killed", None, Bundle;
    InstanceStopped => "instance.stopped", None, Hub;
    InstanceLost => "instance.lost", None, Hub;
    RunAlreadyActive => "run.already_active", Some(409), Caller;
    RunQueueFull => "run.queue_full", Some(429), Caller;
    RunFailed => "run.failed", None, Bundle;
    RunOomKilled => "run.oom_killed", None, Bundle;
    RunOutputRefused => "run.output_refused", None, Bundle;
    RunOutputTooLarge => "run.output_too_large", None, Bundle;
    RunTimedOut => "run.timed_out", None, Caller;
    RunCancelled => "run.cancelled", None, Caller;
    RunLost => "run.lost", None, Hub;
    SettingsNewSpecNotReady => "settings.new_spec_not_ready", None, Bundle;
    SpaceNotDeployed => "space.not_deployed", Some(404), Caller;
    SpaceAtCapacity => "space.at_capacity", Some(503), Operator;
    NodeAtCapacity => "node.at_capacity", Some(503), Operator;
    SpaceCrashLoop => "space.crash_loop", Some(503), Bundle;
    IsolationProtectionMissing => "isolation.protection_missing", Some(503), Operator;
    StorageNoSpace => "storage.no_space", Some(503), Operator;
    StorageDatabaseUnavailable => "storage.database_unavailable", Some(503), Operator;
    // Stage 2a, sign-in through a provider.
    AuthNoAccount => "auth.no_account", Some(403), Caller;
    AuthUsernameTaken => "auth.username_taken", Some(403), Caller;
    AuthAccountDisabled => "auth.account_disabled", Some(403), Caller;
    AuthProviderUnavailable => "auth.provider_unavailable", Some(503), Operator;
    AuthProviderMisconfigured => "auth.provider_misconfigured", Some(503), Operator;
    AuthProviderError => "auth.provider_error", Some(400), Caller;
    // Stage 2a, addresses.
    ConflictAddressTaken => "conflict.address_taken", Some(409), Caller;
    ConflictAddressLimit => "conflict.address_limit", Some(409), Caller;
    // Stage 2b, custom domains.
    AddressDomainNotAllowed => "address.domain_not_allowed", Some(403), Caller;
    AddressInvalidDomain => "address.invalid_domain", Some(400), Caller;
    // Stage 2b, integrations and Git.
    IntegrationNotFound => "integration.not_found", Some(404), Caller;
    IntegrationInvalid => "integration.invalid", Some(400), Caller;
    IntegrationDiscoveryFailed => "integration.discovery_failed", Some(502), Operator;
    IntegrationKindMismatch => "integration.kind_mismatch", Some(400), Caller;
    AuthRecentSigninRequired => "auth.recent_signin_required", Some(403), Caller;
    SourceInvalid => "source.invalid", Some(400), Caller;
    SourceNotSet => "source.not_set", Some(409), Caller;
    SourceChanged => "source.changed", Some(409), Caller;
    SourceConnectionMissing => "source.connection_missing", Some(409), Caller;
    SourceNotFound => "source.not_found", Some(422), Caller;
    SourceTooLarge => "source.too_large", Some(413), Bundle;
    SourceRejected => "source.rejected", Some(422), Bundle;
    SourceUnavailable => "source.unavailable", Some(502), Operator;
    SourceFollowDisabled => "source.follow_disabled", Some(409), Operator;
    SourceFollowOwnerIntegration => "source.follow_owner_integration", Some(409), Caller;
    // Stage 2b, the Hub socket.
    IntegrationAttachRefused => "integration.attach_refused", Some(409), Caller;
    IntegrationNotAttached => "integration.not_attached", Some(403), Caller;
    IntegrationIdentityInvalid => "integration.identity_invalid", Some(403), Caller;
    IntegrationNotConnected => "integration.not_connected", Some(409), Caller;
    IntegrationReconnectNeeded => "integration.reconnect_needed", Some(409), Caller;
    IntegrationConsentNeeded => "integration.consent_needed", Some(409), Caller;
    IntegrationOwnerApprovalNeeded => "integration.owner_approval_needed", Some(409), Caller;
    IntegrationUnavailable => "integration.unavailable", Some(503), Operator;
    HubSelfAccessOff => "hub.self_access_off", Some(403), Caller;
    RequestTooLarge => "request.too_large", Some(413), Caller;
    RequestRateLimited => "request.rate_limited", Some(429), Caller;
    RequestTimeout => "request.timeout", Some(408), Caller;
    // Stage 3a, the scheduler.
    ScheduleInvalid => "schedule.invalid", Some(400), Caller;
    ScheduleTooFrequent => "schedule.too_frequent", Some(400), Caller;
    ScheduleNotJob => "schedule.not_job", Some(409), Caller;
    ScheduleNotSet => "schedule.not_set", Some(404), Caller;
    // Stage 3a, mail.
    MailInvalid => "mail.invalid", Some(400), Caller;
    MailRecipientNotAllowed => "mail.recipient_not_allowed", Some(400), Caller;
    MailNotConfigured => "mail.not_configured", Some(409), Operator;
    MailNotJob => "mail.not_job", Some(409), Caller;
    // Webhooks: the hooks of a space and its notification.
    HookNotFound => "hook.not_found", Some(404), Caller;
    HookInactive => "hook.inactive", Some(403), Caller;
    HookRateLimited => "hook.rate_limited", Some(429), Caller;
    HookNotJob => "hook.not_job", Some(409), Caller;
    HookDisabled => "hook.disabled", Some(409), Operator;
    HookTooMany => "hook.too_many", Some(409), Caller;
    HookSignatureInvalid => "hook.signature_invalid", Some(401), Caller;
    HookNotJson => "hook.not_json", Some(415), Caller;
    HookNotCreator => "hook.not_creator", Some(403), Caller;
    NotifyDisabled => "notify.disabled", Some(409), Operator;
    NotifyNotSet => "notify.not_set", Some(404), Caller;
    NotifySuspended => "notify.suspended", Some(409), Caller;
    NotifyAddressInvalid => "notify.address_invalid", Some(400), Caller;
    NotifyAddressRefused => "notify.address_refused", Some(400), Caller;
    NotifyHostNotAllowed => "notify.host_not_allowed", Some(400), Caller;
    // Stage 3b, the Hub API additions.
    SpaceNoType => "space.no_type", Some(409), Caller;
    SpaceExternalNameTaken => "space.external_name_taken", Some(409), Caller;
    SpaceGalaxyOwned => "space.galaxy_owned", Some(409), Caller;
    ForeignFormatUnknown => "foreign.format_unknown", Some(400), Caller;
    ForeignNotHeld => "foreign.not_held", Some(404), Caller;
    ForeignConvertTimeout => "foreign.convert_timeout", None, Bundle;
    // The errors of a deployment's `convert` phase (stage 3b).
    ConnectManifestInvalid => "connect.manifest_invalid", None, Bundle;
    ConnectModeUnsupported => "connect.mode_unsupported", None, Bundle;
    ConnectRequirementsUnsupported => "connect.requirements_unsupported", None, Bundle;
    ConnectResolveFailed => "connect.resolve_failed", None, Bundle;
    ConnectLockfileMissing => "connect.lockfile_missing", None, Bundle;
    ConnectPackageSourceUnsupported => "connect.package_source_unsupported", None, Bundle;
    // Stage 3b, tokens for Posit Connect's clients.
    ConnectDisabled => "connect.disabled", Some(409), Operator;
    // Stage 3d, parameters of a job.
    ParamsInvalid => "params.invalid", Some(400), Caller;
    ParamsOwnerOnly => "params.owner_only", Some(403), Caller;
    ParamsUseVariant => "params.use_variant", Some(409), Caller;
    // Stage 3d, variants of a document.
    VariantsInvalid => "variants.invalid", Some(400), Caller;
    VariantsUnknown => "variants.unknown", Some(404), Caller;
    // Stage 3c, host accounts.
    AuthAccountMismatch => "auth.account_mismatch", Some(403), Operator;
    // Stage 5, milestone 5.1: the database, refused at start.
    StorageDatabaseInUse => "storage.database_in_use", None, Operator;
    StorageDatabaseMoved => "storage.database_moved", None, Operator;
    StorageDatabaseUnsupported => "storage.database_unsupported", None, Operator;
    StorageInstallationMismatch => "storage.installation_mismatch", None, Operator;
    // Stage 4, backends.
    BackendUnknown => "backend.unknown", Some(400), Bundle;
    BackendClosed => "backend.closed", Some(409), Caller;
    BackendNotAllowed => "backend.not_allowed", Some(403), Caller;
    BackendMismatch => "backend.mismatch", Some(409), Caller;
    BackendStopped => "backend.stopped", Some(503), Operator;
    BackendMissing => "backend.missing", Some(503), Operator;
    BackendWeaker => "backend.weaker", Some(409), Caller;
    BackendIsDefault => "backend.is_default", Some(409), Caller;
    SafeguardsBackendUnprotected => "safeguards.backend_unprotected", Some(409), Operator;
    // Stage 4, rebuilding.
    RebuildInProgress => "rebuild.in_progress", Some(409), Caller;
    // Stage 4, builds in place (C124(4)).
    DeployUncheckedReplace => "deploy.unchecked_replace", None, Hub;
    // Stage 4, builds in place (C129(3)).
    RestoreBuildNoteUnknown => "restore.build_note_unknown", None, Operator;
    // Stage 4.3, the `podman` kind and its images.
    BackendImageUnknown => "backend.image_unknown", Some(400), Bundle;
    BackendImageUnusable => "backend.image_unusable", Some(409), Operator;
    BackendImageMissing => "backend.image_missing", Some(503), Operator;
    BackendEnvironmentMissing => "backend.environment_missing", Some(503), Operator;
    BackendRuntimeUnavailable => "backend.runtime_unavailable", Some(503), Operator;
    BackendRuntimeRefused => "backend.runtime_refused", None, Operator;
    BackendUidsExhausted => "backend.uids_exhausted", Some(409), Operator;
    // Stage 6, the `kubernetes` kind: why a pod did not start or was ended
    // (design §6). `backend.image_missing` and `backend.runtime_unavailable`
    // are the kind's too.
    BackendNoCapacity => "backend.no_capacity", Some(503), Operator;
    BackendForbidden => "backend.forbidden", Some(503), Operator;
    BackendPodMutated => "backend.pod_mutated", Some(503), Operator;
    BackendImageWrongPlatform => "backend.image_wrong_platform", Some(409), Operator;
    BackendImageChanged => "backend.image_changed", Some(409), Operator;
    BackendVolumeMismatch => "backend.volume_mismatch", Some(503), Operator;
    BackendListenerExposed => "backend.listener_exposed", Some(409), Bundle;
    BackendPodEvicted => "backend.pod_evicted", Some(503), Operator;
    BackendPodGone => "backend.pod_gone", Some(503), Operator;
    BackendStartInterrupted => "backend.start_interrupted", Some(503), Operator;
    BackendAuthorityRotated => "backend.authority_rotated", Some(503), Operator;
    BackendEpochAhead => "backend.epoch_ahead", Some(503), Operator;
    BackendAgentUnbound => "backend.agent_unbound", Some(503), Operator;
    // A route of this API that a later piece builds (C125(8)).
    RequestNotBuilt => "request.not_built", Some(501), Hub;
    // Stage 5, milestone 5.2: the nodes of a cluster. The first three are
    // refusals at joining.
    NodeNameTaken => "node.name_taken", None, Operator;
    NodeMismatch => "node.mismatch", None, Operator;
    NodeFilesystem => "node.filesystem", None, Operator;
    NodeSessionElsewhere => "node.session_elsewhere", Some(503), Operator;
    // A space that another node holds, where the browser cannot be moved
    // there (stage 5, C98).
    NodeSpaceElsewhere => "node.space_elsewhere", Some(503), Operator;
    // A second node that waits for the one confirmation (C98): shown as
    // the reason a member stays `joining`.
    NodeUnconfirmed => "node.unconfirmed", None, Operator;
    // A Hub cannot make or lock the directory of its member's lock
    // (C116(3)): a refusal at start.
    NodeRuntimeDir => "node.runtime_dir", None, Operator;
    // A drain asked of a member that cannot drain: it is not `active`, or
    // the installation is on SQLite (piece 5.2e1).
    NodeNotDrainable => "node.not_drainable", Some(409), Operator;
    // A node that drains begins no run and no build, and a deployment
    // that waits for it fails: ask again, another node takes it (piece
    // 5.2e1).
    NodeDraining => "node.draining", Some(503), Operator;
}

/// A text that is not one of the known codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnknownCode;

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a bundle was rejected: the `detail` of `deploy.bundle_rejected`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleRejection {
    PathTraversal,
    OutsideLink,
    DeviceFile,
    TooLarge,
    TooManyFiles,
}

/// An error as the API returns it and the CLI prints it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Error {
    pub code: ErrorCode,
    pub fault: Fault,
    /// One sentence for a person.
    pub message: String,
    /// Structured detail whose shape depends on the code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
    /// What the server's own parts tell each other about the error, such
    /// as which backend refused (stage 4). Never serialised and never read
    /// from what is deserialised: a client neither sees it nor makes it.
    #[serde(skip)]
    pub internal: Option<serde_json::Value>,
}

/// The message of every answer with `storage.database_unavailable`, on
/// both databases (P5, C47): the cause goes to the log only.
pub const DATABASE_UNAVAILABLE_MESSAGE: &str = "The Hub cannot reach its database at the \
    moment. Try again shortly; if this lasts, the administrator finds the cause in the Hub's log.";

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            fault: code.fault(),
            message: message.into(),
            detail: None,
            internal: None,
        }
    }

    #[must_use]
    pub fn with_detail(mut self, detail: impl Serialize) -> Self {
        self.detail = serde_json::to_value(detail).ok();
        self
    }

    /// Keeps the cause the message leaves out, such as what the database
    /// answered (P5), for the operator's own surfaces: never serialised.
    #[must_use]
    pub fn with_cause(mut self, cause: impl Into<String>) -> Self {
        let cause = serde_json::Value::String(cause.into());
        match &mut self.internal {
            Some(serde_json::Value::Object(map)) => {
                map.insert("cause".to_owned(), cause);
            }
            _ => self.internal = Some(serde_json::json!({ "cause": cause })),
        }
        self
    }

    /// The cause [`Error::with_cause`] kept.
    pub fn cause(&self) -> Option<&str> {
        self.internal.as_ref()?.get("cause")?.as_str()
    }

    /// The message with its cause, for what only the operator reads (the
    /// log, `admin status`); a caller is answered the message alone.
    pub fn for_operator(&self) -> String {
        match self.cause() {
            Some(cause) => format!("{} ({cause})", self.message),
            None => self.message.clone(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn a_cause_is_kept_for_the_operator_and_never_serialised() {
        let error = Error::new(ErrorCode::StorageDatabaseUnavailable, "away")
            .with_cause("the server refused: table `runs`");
        assert_eq!(error.cause(), Some("the server refused: table `runs`"));
        assert_eq!(
            error.for_operator(),
            "away (the server refused: table `runs`)"
        );
        let text = serde_json::to_string(&error).unwrap();
        assert!(!text.contains("runs"), "{text}");
        let plain = Error::new(ErrorCode::StorageDatabaseUnavailable, "away");
        assert_eq!(plain.for_operator(), "away");
    }

    #[test]
    fn codes_are_unique_and_well_formed() {
        let mut seen = HashSet::new();
        for code in ErrorCode::ALL {
            let text = code.as_str();
            assert!(seen.insert(text), "{text} appears twice");
            let (area, reason) = text.split_once('.').expect("area.reason");
            for part in [area, reason] {
                assert!(!part.is_empty());
                assert!(
                    part.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                    "{text}"
                );
            }
        }
        assert_eq!(seen.len(), 238);
    }

    #[test]
    fn role_not_found_is_a_caller_error_of_status_400() {
        assert_eq!(ErrorCode::RoleNotFound.as_str(), "role.not_found");
        assert_eq!(ErrorCode::RoleNotFound.http_status(), Some(400));
        assert_eq!(ErrorCode::RoleNotFound.fault(), Fault::Caller);
        assert_eq!(
            "role.not_found".parse::<ErrorCode>(),
            Ok(ErrorCode::RoleNotFound)
        );
    }

    #[test]
    fn the_role_codes_have_the_statuses_of_section_8() {
        use ErrorCode::*;
        for code in [
            RoleLocked,
            RoleSeeded,
            RoleInUse,
            RoleTooMany,
            RoleClusterMixed,
        ] {
            assert_eq!(code.http_status(), Some(409), "{code}");
        }
        assert_eq!(RoleClusterMixed.fault(), Fault::Operator);
        for code in [
            RoleInvalid,
            RolePermissionUnknown,
            RolePermissionReserved,
            RoleReachTooNarrow,
        ] {
            assert_eq!(code.http_status(), Some(400), "{code}");
        }
        for code in [RoleNotHeld, RoleTargetExceeds] {
            assert_eq!(code.http_status(), Some(403), "{code}");
        }
        for code in [
            RoleLocked,
            RoleSeeded,
            RoleInUse,
            RoleTooMany,
            RoleInvalid,
            RolePermissionUnknown,
            RolePermissionReserved,
            RoleReachTooNarrow,
            RoleNotHeld,
            RoleTargetExceeds,
        ] {
            assert_eq!(code.fault(), Fault::Caller, "{code}");
        }
        assert_eq!(RoleNotFound.http_status(), Some(400));
        assert_eq!(RoleClusterMixed.as_str(), "role.cluster_mixed");
        assert_eq!(RoleReachTooNarrow.as_str(), "role.reach_too_narrow");
        assert_eq!(RoleTargetExceeds.as_str(), "role.target_exceeds");
    }

    #[test]
    fn the_token_scope_codes_have_the_statuses_of_the_plan() {
        use ErrorCode::*;
        for (code, text, status) in [
            (TokenScopeInvalid, "token.scope_invalid", 400),
            (TokenScopeTooMany, "token.scope_too_many", 400),
            (TokenScopeNotHeld, "token.scope_not_held", 403),
        ] {
            assert_eq!(code.as_str(), text);
            assert_eq!(code.http_status(), Some(status), "{code}");
            assert_eq!(code.fault(), Fault::Caller, "{code}");
        }
    }

    #[test]
    fn the_codes_of_uploaded_programs_have_the_statuses_of_the_plan() {
        use ErrorCode::*;
        for (code, text, status, fault) in [
            (
                BinaryNotAllowed,
                "binary.not_allowed",
                Some(403),
                Fault::Caller,
            ),
            (BinaryTooLarge, "binary.too_large", None, Fault::Bundle),
            (BinaryNotElf, "binary.not_elf", None, Fault::Bundle),
            (
                BinaryWrongArchitecture,
                "binary.wrong_architecture",
                None,
                Fault::Bundle,
            ),
            (
                BinaryLibcUnsupported,
                "binary.libc_unsupported",
                None,
                Fault::Bundle,
            ),
            (
                BinaryGlibcTooNew,
                "binary.glibc_too_new",
                None,
                Fault::Bundle,
            ),
            (
                BinaryLibraryMissing,
                "binary.library_missing",
                None,
                Fault::Bundle,
            ),
        ] {
            assert_eq!(code.as_str(), text);
            assert_eq!(code.http_status(), status, "{code}");
            assert_eq!(code.fault(), fault, "{code}");
        }
    }

    #[test]
    fn the_codes_of_galaxies_have_the_statuses_of_the_design() {
        use ErrorCode::*;
        let rows = [
            (GalaxyNotFound, "galaxy.not_found", 404, Fault::Caller),
            (GalaxySpaceNotIn, "galaxy.space_not_in", 404, Fault::Caller),
            (GalaxyNotEmpty, "galaxy.not_empty", 409, Fault::Caller),
            (GalaxyLastOwner, "galaxy.last_owner", 409, Fault::Caller),
            (
                GalaxyClusterMixed,
                "galaxy.cluster_mixed",
                409,
                Fault::Operator,
            ),
            (
                GalaxyOwnerAttachment,
                "galaxy.owner_attachment",
                409,
                Fault::Caller,
            ),
            (GalaxyAtLimit, "galaxy.at_limit", 409, Fault::Caller),
            (GalaxyTurnedOff, "galaxy.turned_off", 403, Fault::Operator),
            (SpaceGalaxyOwned, "space.galaxy_owned", 409, Fault::Caller),
            (VolumeNotFound, "volume.not_found", 404, Fault::Caller),
            (VolumeInUse, "volume.in_use", 409, Fault::Caller),
            (
                VolumeBackendMismatch,
                "volume.backend_mismatch",
                409,
                Fault::Caller,
            ),
            (VolumeWriterTaken, "volume.writer_taken", 409, Fault::Caller),
            (VolumeNoRoom, "volume.no_room", 409, Fault::Operator),
            (
                VolumeUnsupported,
                "volume.unsupported",
                409,
                Fault::Operator,
            ),
            (
                VolumeQuotaUnavailable,
                "volume.quota_unavailable",
                409,
                Fault::Operator,
            ),
            (VolumeOverQuota, "volume.over_quota", 409, Fault::Caller),
            (VolumePathInvalid, "volume.path_invalid", 400, Fault::Caller),
            (VolumeTooMany, "volume.too_many", 400, Fault::Caller),
            (OfferNotFound, "offer.not_found", 404, Fault::Caller),
            (OfferExpired, "offer.expired", 409, Fault::Caller),
        ];
        assert_eq!(rows.len(), 20);
        for (code, text, status, fault) in rows {
            assert_eq!(code.as_str(), text);
            assert_eq!(code.http_status(), Some(status), "{code}");
            assert_eq!(code.fault(), fault, "{code}");
        }
    }

    #[test]
    fn codes_round_trip_as_text_and_json() {
        for code in ErrorCode::ALL {
            assert_eq!(code.as_str().parse::<ErrorCode>(), Ok(*code));
            let json = serde_json::to_string(code).unwrap();
            assert_eq!(json, format!("\"{code}\""));
            assert_eq!(serde_json::from_str::<ErrorCode>(&json).unwrap(), *code);
        }
        assert_eq!("no.such_code".parse::<ErrorCode>(), Err(UnknownCode));
    }

    #[test]
    fn status_and_fault_follow_the_table() {
        use ErrorCode::*;
        assert_eq!(AuthThrottled.http_status(), Some(429));
        assert_eq!(AuthBusy.http_status(), Some(503));
        assert_eq!(AuthBusy.fault(), Fault::Caller);
        assert_eq!(DeployBundleRejected.http_status(), Some(400));
        assert_eq!(DeployBundleRejected.fault(), Fault::Bundle);
        assert_eq!(DeployInterrupted.http_status(), None);
        assert_eq!(PlanLimitExceeded.fault(), Fault::Operator);
        assert_eq!(SpaceCrashLoop.fault(), Fault::Bundle);
        assert_eq!(SpaceNotDeployed.http_status(), Some(404));
        for code in [AuthNoAccount, AuthUsernameTaken, AuthAccountDisabled] {
            assert_eq!(code.http_status(), Some(403));
            assert_eq!(code.fault(), Fault::Caller);
        }
        for code in [AuthProviderUnavailable, AuthProviderMisconfigured] {
            assert_eq!(code.http_status(), Some(503));
            assert_eq!(code.fault(), Fault::Operator);
        }
        assert_eq!(AuthProviderError.http_status(), Some(400));
        assert_eq!(AuthProviderError.fault(), Fault::Caller);
        for code in [
            StorageDatabaseInUse,
            StorageDatabaseMoved,
            StorageDatabaseUnsupported,
            StorageInstallationMismatch,
        ] {
            assert_eq!(code.http_status(), None);
            assert_eq!(code.fault(), Fault::Operator);
        }
        for code in [
            NodeNameTaken,
            NodeMismatch,
            NodeFilesystem,
            NodeRuntimeDir,
            NodeUnconfirmed,
        ] {
            assert_eq!(code.http_status(), None);
            assert_eq!(code.fault(), Fault::Operator);
        }
        assert_eq!(NodeNotDrainable.http_status(), Some(409));
        assert_eq!(NodeNotDrainable.fault(), Fault::Operator);
        assert_eq!(NodeDraining.http_status(), Some(503));
        assert_eq!(NodeDraining.fault(), Fault::Operator);
        assert_eq!(NodeSessionElsewhere.http_status(), Some(503));
        assert_eq!(NodeSessionElsewhere.fault(), Fault::Operator);
        assert_eq!(NodeSpaceElsewhere.http_status(), Some(503));
        assert_eq!(NodeSpaceElsewhere.fault(), Fault::Operator);
        assert_eq!(BackendUnknown.http_status(), Some(400));
        assert_eq!(BackendUnknown.fault(), Fault::Bundle);
        assert_eq!(BackendNotAllowed.http_status(), Some(403));
        for code in [BackendStopped, BackendMissing] {
            assert_eq!(code.http_status(), Some(503));
            assert_eq!(code.fault(), Fault::Operator);
        }
        for code in [
            BackendClosed,
            BackendMismatch,
            BackendWeaker,
            BackendIsDefault,
            RebuildInProgress,
        ] {
            assert_eq!(code.http_status(), Some(409));
            assert_eq!(code.fault(), Fault::Caller);
        }
        assert_eq!(SafeguardsBackendUnprotected.http_status(), Some(409));
        assert_eq!(SafeguardsBackendUnprotected.fault(), Fault::Operator);
        // Stage 4.3 (C85, C102).
        assert_eq!(BackendImageUnknown.http_status(), Some(400));
        assert_eq!(BackendImageUnknown.fault(), Fault::Bundle);
        for (code, status) in [
            (BackendImageUnusable, Some(409)),
            (BackendImageMissing, Some(503)),
            (BackendEnvironmentMissing, Some(503)),
            (BackendRuntimeUnavailable, Some(503)),
            (BackendRuntimeRefused, None),
            (BackendUidsExhausted, Some(409)),
        ] {
            assert_eq!(code.http_status(), status, "{code}");
            assert_eq!(code.fault(), Fault::Operator, "{code}");
        }
        // Stage 6, §6: every reason is the operator's to act on, but a
        // listener the application opened.
        for (code, status) in [
            (BackendNoCapacity, Some(503)),
            (BackendForbidden, Some(503)),
            (BackendPodMutated, Some(503)),
            (BackendImageWrongPlatform, Some(409)),
            (BackendImageChanged, Some(409)),
            (BackendVolumeMismatch, Some(503)),
            (BackendPodEvicted, Some(503)),
            (BackendPodGone, Some(503)),
            (BackendStartInterrupted, Some(503)),
            (BackendAuthorityRotated, Some(503)),
            (BackendEpochAhead, Some(503)),
            (BackendAgentUnbound, Some(503)),
        ] {
            assert_eq!(code.http_status(), status, "{code}");
            assert_eq!(code.fault(), Fault::Operator, "{code}");
        }
        assert_eq!(BackendListenerExposed.http_status(), Some(409));
        assert_eq!(BackendListenerExposed.fault(), Fault::Bundle);
        assert_eq!(RequestNotBuilt.http_status(), Some(501));
        assert_eq!(RequestNotBuilt.fault(), Fault::Hub);
    }

    #[test]
    fn an_error_serialises_with_its_fault() {
        let e = Error::new(
            ErrorCode::DeployBundleRejected,
            "the archive has a device file",
        )
        .with_detail(BundleRejection::DeviceFile);
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["code"], "deploy.bundle_rejected");
        assert_eq!(v["fault"], "bundle");
        assert_eq!(v["detail"], "device_file");
        assert_eq!(serde_json::from_value::<Error>(v).unwrap(), e);
    }

    #[test]
    fn what_the_servers_parts_tell_each_other_is_neither_sent_nor_read() {
        let mut e = Error::new(ErrorCode::InstanceLost, "gone");
        e.internal = Some(serde_json::json!({"backend_error": "unassigned"}));
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v.get("internal"), None);
        assert!(!v.to_string().contains("backend_error"));
        // A client that writes it in is not believed.
        let mut sent = v.clone();
        sent["internal"] = serde_json::json!({"backend_error": "stopped"});
        let read: Error = serde_json::from_value(sent).unwrap();
        assert_eq!(read.internal, None);
    }
}
