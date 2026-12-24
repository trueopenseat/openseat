//! Approval of a space's state by its owner (stage 2b, B13).
//!
//! A job may obtain its owner's token from an external service only while
//! the space's state is one the owner put in place or approved. The state
//! has three parts, each approved on its own:
//!
//! *   the active version, approved when the owner's deployment or
//!     rollback activates it;
//! *   the space's own settings, approved when the owner changes them, and
//!     with the version, since a deployment and a rollback set them; not
//!     by one that keeps the space's settings (`keep_settings`, stage 3b),
//!     since those may be a collaborator's that the owner never saw;
//! *   the secrets, by their revision, approved when the owner changes one;
//! *   the backend the space runs on (stage 4, C56), approved by `approve`
//!     and by the owner's first deployment of the space, whose backend the
//!     owner chose; never by a later deployment, so that a space moved to
//!     another backend gets the owner's token there only once the owner
//!     approved that backend.
//!
//! A change by anyone else leaves the approved parts as they were, so the
//! state no longer matches until the owner approves it
//! (`openseat integrations approve`). The owner's change approves only the
//! part it changed: a part the owner never approved stays unapproved, since
//! its value may be a collaborator's that the owner never saw. The whole
//! state is approved only by `approve`, or by attaching an integration as
//! the owner's, both with the state the owner was shown; attaching keeps
//! the backend the owner approved before, if any.
//!
//! Whether a backend is unprotected (C50) is not part of the approval: a
//! backend found unprotected later withholds every external token by the
//! safeguards' own rule, approved or not, and releases them again once it
//! is protected, without the owner doing anything.

use openseat_store::model::{Approved, Millis, Space};
use openseat_store::repo::{IntegrationRepo, StoreResult};
use openseat_types::api::hub_socket::OwnerApproval;
use openseat_types::config::DEFAULT_BACKEND_NAME;
use openseat_types::id::{UserId, VersionId};
use openseat_types::settings::SpaceSettings;
use sha2::{Digest, Sha256};

/// What an action changed of a space's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// A deployment or a rollback: the version and the settings.
    Version,
    /// A deployment or a rollback that kept the space's settings: the
    /// version alone (stage 3b).
    VersionAlone,
    Settings,
    Secrets,
    /// The backend the space runs on (stage 4, C56).
    Backend,
}

impl Part {
    pub const fn as_str(self) -> &'static str {
        match self {
            Part::Version | Part::VersionAlone => "version",
            Part::Settings => "settings",
            Part::Secrets => "secrets",
            Part::Backend => "backend",
        }
    }
}

/// Whether the space's current owner is the account that approved. Never,
/// for a space no account owns.
fn by_current_owner(approved: &Approved, space: &Space) -> bool {
    approved.by.is_some_and(|by| space.owner.is_user(by))
}

/// The parts of the space's current state that differ from the approved
/// ones; all of them while nothing was approved by the current owner.
pub fn differing(approved: &Approved, space: &Space) -> Vec<Part> {
    let by_owner = by_current_owner(approved, space);
    let mut parts = Vec::new();
    if !by_owner || approved.version_id != space.active_version_id {
        parts.push(Part::Version);
    }
    if !by_owner || approved.settings.as_deref() != Some(settings_digest(&space.settings).as_str())
    {
        parts.push(Part::Settings);
    }
    if !by_owner || approved.secrets_revision != Some(space.secrets_revision) {
        parts.push(Part::Secrets);
    }
    // Compared as they are: a backend missing on one side is not the same
    // as one named on the other.
    if !by_owner || approved.backend != space.backend {
        parts.push(Part::Backend);
    }
    parts
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A digest of the space's own settings. `[compat]` is left out: it
/// changes what the proxy tells the application, not what the owner's
/// token may reach, and a deployment from a foreign bundle sets it with
/// the version (stage 3b). Without it the digest is what it was before
/// `[compat]` existed.
pub fn settings_digest(settings: &SpaceSettings) -> String {
    let mut settings = settings.clone();
    settings.compat = Default::default();
    let text = serde_json::to_string(&settings).expect("settings serialise to JSON");
    hex(&Sha256::digest(text.as_bytes()))
}

/// The names of the settings that differ between `old` and `new`, such as
/// `capacity.max_instances` or `launch.env.MODE`; never their values.
/// Recorded with a change, so that the owner sees what a collaborator
/// changed before approving it.
pub fn changed_settings(old: &SpaceSettings, new: &SpaceSettings) -> Vec<String> {
    fn walk(path: &str, old: &serde_json::Value, new: &serde_json::Value, out: &mut Vec<String>) {
        use serde_json::Value;
        match (old, new) {
            (Value::Object(a), Value::Object(b)) => {
                let mut keys: Vec<&String> = a.keys().chain(b.keys()).collect();
                keys.sort();
                keys.dedup();
                for key in keys {
                    let inner = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    walk(
                        &inner,
                        a.get(key).unwrap_or(&Value::Null),
                        b.get(key).unwrap_or(&Value::Null),
                        out,
                    );
                }
            }
            // A table left out, such as `job` when nothing in it is set.
            (Value::Object(_), Value::Null) => {
                walk(path, old, &Value::Object(Default::default()), out);
            }
            (Value::Null, Value::Object(_)) => {
                walk(path, &Value::Object(Default::default()), new, out);
            }
            (a, b) if a != b => out.push(path.to_owned()),
            _ => {}
        }
    }
    let as_value = |s: &SpaceSettings| serde_json::to_value(s).unwrap_or(serde_json::Value::Null);
    let mut out = Vec::new();
    walk("", &as_value(old), &as_value(new), &mut out);
    out
}

/// A digest of a whole state: shown, and given to each unit made from it.
///
/// The backend is part of it, so that a unit made on one backend never
/// matches an approval given on another. A state with no backend, or on
/// the backend of an installation without `[[backends]]`, has the digest
/// it had before stage 4 (C48): an approval and the state shown for it
/// stay what they were at the upgrade. Those two share a digest; whether
/// the backend is the approved one is decided by [`is_approved`], which
/// compares the names themselves.
pub fn state_digest(
    version: Option<VersionId>,
    settings: &str,
    secrets_revision: i64,
    backend: Option<&str>,
) -> String {
    let mut text = format!(
        "{}\n{settings}\n{secrets_revision}",
        version.map(|v| v.to_string()).unwrap_or_default()
    );
    match backend {
        None => {}
        Some(name) if name == DEFAULT_BACKEND_NAME => {}
        // After the secrets' revision, a number: no other state's text
        // can end the same way.
        Some(name) => {
            text.push_str("\nbackend ");
            text.push_str(name);
        }
    }
    hex(&Sha256::digest(text.as_bytes()))
}

/// Whether `approved` covers the state of `space` with `version` active,
/// and was given by the space's current owner. `version` is the unit's
/// version, which for a run of a deployment may differ from the space's
/// active one.
pub fn is_approved(approved: &Approved, space: &Space, version: Option<VersionId>) -> bool {
    version.is_some()
        && by_current_owner(approved, space)
        && approved.version_id == version
        && approved.settings.as_deref() == Some(settings_digest(&space.settings).as_str())
        && approved.secrets_revision == Some(space.secrets_revision)
        && approved.backend == space.backend
}

/// The digest of the approved state, in the form of [`state_digest`];
/// `None` while a part was never approved.
pub fn approved_digest(approved: &Approved) -> Option<String> {
    match (&approved.settings, approved.secrets_revision) {
        (Some(settings), Some(secrets)) if approved.version_id.is_some() => Some(state_digest(
            approved.version_id,
            settings,
            secrets,
            approved.backend.as_deref(),
        )),
        _ => None,
    }
}

/// Whether the space's current owner approved every part of some state,
/// the current one or an earlier one. While not, attaching an integration
/// as the owner's approves the state the owner was shown.
pub fn has_complete_approval(approved: &Approved, space: &Space) -> bool {
    by_current_owner(approved, space) && approved_digest(approved).is_some()
}

/// Why the owner's token is withheld from a space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Withheld {
    /// The space's current state is not the one its current owner put in
    /// place or approved.
    StateNotApproved,
    /// A deployment of the space is under way.
    Deploying,
    /// A unit of the space runs from another state than the approved one,
    /// or the Hub does not know which state it runs from.
    OtherUnit,
}

/// Whether the owner's token may be handed out on any socket of `space`
/// (B13). The units of a space share a user and can reach each other's
/// Hub sockets (S2B-24), so the decision is the space's, not the asking
/// unit's: the space's current state is approved by its current owner, no
/// deployment is under way, and every unit of the space that exists was
/// made from exactly the approved state. `units` holds the state each
/// unit was made from, `None` where the Hub does not know it.
pub fn owner_token_allowed<'a>(
    approved: &Approved,
    space: &Space,
    deploying: bool,
    units: impl IntoIterator<Item = Option<&'a str>>,
) -> Result<(), Withheld> {
    if !is_approved(approved, space, space.active_version_id) {
        return Err(Withheld::StateNotApproved);
    }
    let Some(digest) = approved_digest(approved) else {
        return Err(Withheld::StateNotApproved);
    };
    if deploying {
        return Err(Withheld::Deploying);
    }
    if units.into_iter().any(|unit| unit != Some(digest.as_str())) {
        return Err(Withheld::OtherUnit);
    }
    Ok(())
}

/// The digest of the state a unit is made from, for [`owner_token_allowed`],
/// on the space's backend.
pub fn unit_digest(space: &Space, version: VersionId) -> String {
    unit_digest_on(space, version, space.backend.as_deref())
}

/// The digest of the state a unit of `version` is made from on `backend`,
/// the backend that runs it: its version's.
pub fn unit_digest_on(space: &Space, version: VersionId, backend: Option<&str>) -> String {
    state_digest(
        Some(version),
        &settings_digest(&space.settings),
        space.secrets_revision,
        backend,
    )
}

/// The approval as the API shows it. `backend` is the space's backend,
/// the one `approve` approves, and `backend_unprotected` whether the Hub
/// finds it unprotected (C50), which is shown and approves nothing.
pub fn view(approved: &Approved, space: &Space, backend_unprotected: bool) -> OwnerApproval {
    let current = state_digest(
        space.active_version_id,
        &settings_digest(&space.settings),
        space.secrets_revision,
        space.backend.as_deref(),
    );
    let approved_state = approved_digest(approved);
    OwnerApproval {
        approved: is_approved(approved, space, space.active_version_id),
        approved_state,
        current_state: current,
        changed: Vec::new(),
        backend: space.backend.clone(),
        backend_unprotected,
    }
}

/// The approval after `actor` changed `part` of `space`, which is the
/// space as it is after the change. `None` when nothing changes: the
/// actor is not the owner. The backend is never approved here, also not
/// by the owner's deployment: see [`after_first_deployment`].
pub fn after_change(
    approved: &Approved,
    space: &Space,
    actor: UserId,
    part: Part,
    now: Millis,
) -> Option<Approved> {
    if !space.owner.is_user(actor) {
        return None;
    }
    // Parts approved by someone else, a previous owner, are not this
    // owner's approval.
    let mut next = if approved.by == Some(actor) {
        approved.clone()
    } else {
        Approved::default()
    };
    let settings = settings_digest(&space.settings);
    match part {
        Part::Version => {
            next.version_id = space.active_version_id;
            next.version_at = Some(now);
            next.settings = Some(settings);
            next.settings_at = Some(now);
        }
        Part::VersionAlone => {
            next.version_id = space.active_version_id;
            next.version_at = Some(now);
        }
        Part::Settings => {
            next.settings = Some(settings);
            next.settings_at = Some(now);
        }
        Part::Secrets => {
            next.secrets_revision = Some(space.secrets_revision);
            next.secrets_at = Some(now);
        }
        // Only `approve` and the owner's first deployment approve it.
        Part::Backend => return None,
    }
    next.by = Some(actor);
    Some(next)
}

/// The approval after the owner's first deployment of `space`: what
/// [`after_change`] gives for `part`, with the space's backend approved
/// while this owner had approved none, since the owner chose it. The
/// caller decides that the deployment is the first: every deployment of
/// the space so far was the owner's own.
pub fn after_first_deployment(
    approved: &Approved,
    space: &Space,
    actor: UserId,
    part: Part,
    now: Millis,
) -> Option<Approved> {
    let mut next = after_change(approved, space, actor, part, now)?;
    if next.backend.is_none() {
        next.backend = space.backend.clone();
    }
    Some(next)
}

/// The whole current state, backend included, approved by `by`: what
/// `openseat integrations approve` stores.
pub fn everything(space: &Space, by: UserId, now: Millis) -> Approved {
    Approved {
        version_id: space.active_version_id,
        settings: Some(settings_digest(&space.settings)),
        secrets_revision: Some(space.secrets_revision),
        by: Some(by),
        version_at: Some(now),
        settings_at: Some(now),
        secrets_at: Some(now),
        backend: space.backend.clone(),
    }
}

/// The current state approved by `by` when an integration is attached as
/// theirs: everything but the backend, which stays the one `by` approved
/// in `previous`, if any (C56: only `approve` approves a backend).
pub fn everything_but_the_backend(
    previous: &Approved,
    space: &Space,
    by: UserId,
    now: Millis,
) -> Approved {
    Approved {
        backend: if previous.by == Some(by) {
            previous.backend.clone()
        } else {
            None
        },
        ..everything(space, by, now)
    }
}

/// When the owner last approved `part`; `None` while this owner never
/// approved it, so that every change to it is shown. Also `None` for the
/// backend, whose approval keeps no time: while it differs, the last move
/// of the space is shown, whenever it was.
pub fn approved_at(approved: &Approved, space: &Space, part: Part) -> Option<Millis> {
    if !by_current_owner(approved, space) {
        return None;
    }
    match part {
        Part::Version | Part::VersionAlone => approved.version_at,
        Part::Settings => approved.settings_at,
        Part::Secrets => approved.secrets_at,
        Part::Backend => None,
    }
}

/// Records what the owner changed. Called after a change succeeded, with
/// the space as stored afterwards.
pub async fn record<S: IntegrationRepo>(
    store: &S,
    space: &Space,
    actor: UserId,
    part: Part,
    now: Millis,
) -> StoreResult<()> {
    if !space.owner.is_user(actor) {
        return Ok(());
    }
    let hub = store.space_hub(space.id).await?;
    if let Some(next) = after_change(&hub.approved, space, actor, part, now) {
        store.set_approved(space.id, &next, now).await?;
    }
    Ok(())
}

/// Records what the owner's first deployment of the space approved: as
/// [`record`], and the backend by [`after_first_deployment`].
pub async fn record_first_deployment<S: IntegrationRepo>(
    store: &S,
    space: &Space,
    actor: UserId,
    part: Part,
    now: Millis,
) -> StoreResult<()> {
    if !space.owner.is_user(actor) {
        return Ok(());
    }
    let hub = store.space_hub(space.id).await?;
    if let Some(next) = after_first_deployment(&hub.approved, space, actor, part, now) {
        store.set_approved(space.id, &next, now).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_store::model::{Owner, SpaceKind};
    use openseat_types::id::{SpaceId, UserId};
    use openseat_types::project::Visibility;

    #[test]
    fn the_compat_table_is_no_part_of_the_approved_settings() {
        let plain = SpaceSettings::default();
        let mut identity = plain.clone();
        identity.compat.connect_identity = Some(true);
        assert_eq!(settings_digest(&plain), settings_digest(&identity));
        let mut more = plain.clone();
        more.capacity.max_instances = Some(3);
        assert_ne!(settings_digest(&plain), settings_digest(&more));
    }

    #[test]
    fn a_space_without_variants_keeps_its_digest() {
        // The digest of these settings before variants existed (C28): an
        // approval given then still holds.
        let mut plain = SpaceSettings::default();
        plain.job.retries = Some(2);
        assert_eq!(
            settings_digest(&plain),
            "363631ab7f1efdf68907d7d7fa53cf2babd7f9c0887bc664f1d549613be8f5a9"
        );
        // A variant is part of what the owner approves.
        let mut more = plain.clone();
        more.variants.insert(
            openseat_types::params::VariantName::parse("apac").unwrap(),
            Default::default(),
        );
        assert_ne!(settings_digest(&plain), settings_digest(&more));
    }

    /// The digests of a state, computed before stage 4: an approval of a
    /// space on the backend of an installation without `[[backends]]`,
    /// and the state shown for it, keep them byte for byte (C48).
    const VERSION: &str = "0192f3a0-0000-7000-8000-000000000001";
    const STATE_BEFORE: &str = "282b4e5a71eb17967583d37b992b1ff2a78a82d1a5bc77d93316b0b105d628fa";

    #[test]
    fn a_state_on_the_default_backend_keeps_its_digest() {
        let owner = UserId::new();
        let mut space = space(owner);
        space.active_version_id = Some(VERSION.parse().unwrap());
        space.secrets_revision = 3;
        space.settings.job.retries = Some(2);
        // An approval given before stage 4: no backend on either side.
        let before = everything(&space, owner, 1);
        assert_eq!(before.backend, None);
        assert_eq!(approved_digest(&before).as_deref(), Some(STATE_BEFORE));
        assert_eq!(view(&before, &space, false).current_state, STATE_BEFORE);
        // The upgrade gives the space and the owner's approval the
        // default backend (C60): it is still approved, with the same
        // digests, and a unit made afterwards matches it.
        let mut assigned = before.clone();
        assigned.backend = Some(DEFAULT_BACKEND_NAME.into());
        space.backend = Some(DEFAULT_BACKEND_NAME.into());
        assert!(differing(&assigned, &space).is_empty());
        assert!(is_approved(&assigned, &space, space.active_version_id));
        assert_eq!(approved_digest(&assigned).as_deref(), Some(STATE_BEFORE));
        let shown = view(&assigned, &space, false);
        assert!(shown.approved);
        assert_eq!(shown.current_state, STATE_BEFORE);
        assert_eq!(shown.backend.as_deref(), Some(DEFAULT_BACKEND_NAME));
        let unit = unit_digest(&space, space.active_version_id.unwrap());
        assert_eq!(unit, STATE_BEFORE);
        assert_eq!(
            owner_token_allowed(&assigned, &space, false, [Some(unit.as_str())]),
            Ok(())
        );
    }

    fn on(owner: UserId, backend: &str) -> Space {
        Space {
            backend: Some(backend.into()),
            ..space(owner)
        }
    }

    #[test]
    fn an_approval_on_one_backend_does_not_count_on_another() {
        let owner = UserId::new();
        let on_a = on(owner, "a");
        let approved = everything(&on_a, owner, 1);
        assert_eq!(approved.backend.as_deref(), Some("a"));
        assert!(is_approved(&approved, &on_a, on_a.active_version_id));
        let unit_a = unit_digest(&on_a, on_a.active_version_id.unwrap());
        assert_eq!(
            owner_token_allowed(&approved, &on_a, false, [Some(unit_a.as_str())]),
            Ok(())
        );

        // Moved to `b`: everything else is as approved.
        let on_b = Space {
            backend: Some("b".into()),
            ..on_a.clone()
        };
        assert_eq!(differing(&approved, &on_b), [Part::Backend]);
        assert!(!is_approved(&approved, &on_b, on_b.active_version_id));
        assert!(!view(&approved, &on_b, false).approved);
        assert_eq!(view(&approved, &on_b, false).backend.as_deref(), Some("b"));
        let unit_b = unit_digest(&on_b, on_b.active_version_id.unwrap());
        assert_eq!(
            owner_token_allowed(&approved, &on_b, false, [Some(unit_b.as_str())]),
            Err(Withheld::StateNotApproved)
        );
        // The state shown differs, so that an approval of what was seen
        // on `a` is refused as stale on `b`.
        assert_ne!(
            view(&approved, &on_b, false).current_state,
            view(&approved, &on_a, false).current_state
        );

        // The owner's own changes approve their part, never the backend.
        for part in [
            Part::Version,
            Part::VersionAlone,
            Part::Settings,
            Part::Secrets,
        ] {
            let after = after_change(&approved, &on_b, owner, part, 2).unwrap();
            assert_eq!(after.backend.as_deref(), Some("a"), "{part:?}");
            assert_eq!(differing(&after, &on_b), [Part::Backend], "{part:?}");
        }
        assert_eq!(
            after_change(&approved, &on_b, owner, Part::Backend, 2),
            None
        );
        // Nor does the owner's first deployment change an approved backend.
        let first = after_first_deployment(&approved, &on_b, owner, Part::Version, 2).unwrap();
        assert_eq!(first.backend.as_deref(), Some("a"));
        // Nor attaching an integration as the owner's.
        let attached = everything_but_the_backend(&approved, &on_b, owner, 2);
        assert_eq!(attached.backend.as_deref(), Some("a"));
        assert!(!is_approved(&attached, &on_b, on_b.active_version_id));

        // Approving again restores it, on `b`.
        let again = everything(&on_b, owner, 3);
        assert!(differing(&again, &on_b).is_empty());
        assert_eq!(
            owner_token_allowed(&again, &on_b, false, [Some(unit_b.as_str())]),
            Ok(())
        );
        // A unit still running from the state on `a` does not match it.
        assert_eq!(
            owner_token_allowed(&again, &on_b, false, [Some(unit_a.as_str())]),
            Err(Withheld::OtherUnit)
        );
        assert_ne!(approved_digest(&again), approved_digest(&approved));
    }

    #[test]
    fn the_digest_covers_the_backend() {
        let owner = UserId::new();
        let on_a = on(owner, "a");
        let version = on_a.active_version_id.unwrap();
        let none = Space {
            backend: None,
            ..on_a.clone()
        };
        let digests = [
            unit_digest(&none, version),
            unit_digest(&on_a, version),
            unit_digest(&on(owner, "b"), version),
            unit_digest_on(&on_a, version, Some("b")),
        ];
        assert_ne!(digests[0], digests[1]);
        assert_ne!(digests[1], digests[2]);
        assert_eq!(digests[2], digests[3]);
        // A stored approval on `a` cannot be given as one on `b`: its
        // digest is that of `a`.
        let approved = everything(&on_a, owner, 1);
        assert_eq!(approved_digest(&approved).as_ref(), Some(&digests[1]));
        let replayed = Approved {
            backend: Some("b".into()),
            ..approved.clone()
        };
        assert_ne!(approved_digest(&replayed), approved_digest(&approved));
    }

    #[test]
    fn a_missing_backend_is_not_another_one() {
        let owner = UserId::new();
        // An approval with no backend recorded does not count for a space
        // that has one, nor one with a backend for a space that has none.
        let on_a = on(owner, "a");
        let none = Space {
            backend: None,
            ..on_a.clone()
        };
        let unrecorded = everything(&none, owner, 1);
        assert_eq!(differing(&unrecorded, &on_a), [Part::Backend]);
        assert!(!is_approved(&unrecorded, &on_a, on_a.active_version_id));
        let recorded = everything(&on_a, owner, 1);
        assert_eq!(differing(&recorded, &none), [Part::Backend]);
        assert!(!is_approved(&recorded, &none, none.active_version_id));
        // Nor does the name of the default backend stand for none.
        let default = Space {
            backend: Some(DEFAULT_BACKEND_NAME.into()),
            ..none.clone()
        };
        assert_eq!(differing(&unrecorded, &default), [Part::Backend]);
        // A space with no backend yet, approved as it is: nothing differs.
        assert!(differing(&unrecorded, &none).is_empty());
        assert!(is_approved(&unrecorded, &none, none.active_version_id));
        // An approval by anyone but the owner differs in every part.
        let mut other = none.clone();
        other.owner = Owner::User(UserId::new());
        assert_eq!(
            differing(&unrecorded, &other),
            [Part::Version, Part::Settings, Part::Secrets, Part::Backend]
        );
    }

    #[test]
    fn the_owners_first_deployment_approves_the_backend_it_chose() {
        let owner = UserId::new();
        let collaborator = UserId::new();
        let on_a = on(owner, "a");
        // Nothing approved yet; the owner's first deployment.
        let first =
            after_first_deployment(&Approved::default(), &on_a, owner, Part::Version, 1).unwrap();
        assert_eq!(first.backend.as_deref(), Some("a"));
        assert_eq!(differing(&first, &on_a), [Part::Secrets]);
        // Any other deployment of the owner's does not.
        let later = after_change(&Approved::default(), &on_a, owner, Part::Version, 1).unwrap();
        assert_eq!(later.backend, None);
        assert_eq!(differing(&later, &on_a), [Part::Secrets, Part::Backend]);
        // Nor anyone else's deployment, first or not.
        assert_eq!(
            after_first_deployment(&Approved::default(), &on_a, collaborator, Part::Version, 1),
            None
        );
        // A previous owner's approved backend is not the new owner's.
        let previous = everything(&on_a, collaborator, 1);
        let first = after_first_deployment(&previous, &on_a, owner, Part::Version, 2).unwrap();
        assert_eq!(first.backend.as_deref(), Some("a"));
        assert_eq!(first.by, Some(owner));
        let attached = everything_but_the_backend(&previous, &on_a, owner, 2);
        assert_eq!(attached.backend, None);
        assert_eq!(differing(&attached, &on_a), [Part::Backend]);
    }

    #[test]
    fn a_backend_found_unprotected_keeps_its_approval() {
        // C50: whether the backend is unprotected is the safeguards' to
        // judge, for every token; the approval is of the backend's name,
        // and does not change when the backend is found unprotected.
        let owner = UserId::new();
        let on_a = on(owner, "a");
        let approved = everything(&on_a, owner, 1);
        let protected = view(&approved, &on_a, false);
        let unprotected = view(&approved, &on_a, true);
        assert!(unprotected.backend_unprotected);
        assert!(unprotected.approved);
        assert!(unprotected.changed.is_empty());
        assert_eq!(unprotected.current_state, protected.current_state);
        assert_eq!(unprotected.approved_state, protected.approved_state);
        assert!(differing(&approved, &on_a).is_empty());
        assert_eq!(approved_at(&approved, &on_a, Part::Backend), None);
    }

    fn space(owner: UserId) -> Space {
        Space {
            id: SpaceId::new(),
            created_at: 0,
            updated_at: 0,
            revision: 1,
            name: "nightly".parse().unwrap(),
            content_type: "script-python".into(),
            kind: SpaceKind::Job,
            title: None,
            external: None,
            owner: Owner::User(owner),
            visibility: Visibility::Private,
            settings: SpaceSettings::default(),
            active_version_id: Some(VersionId::new()),
            secrets_revision: 1,
            node_id: "n".into(),
            backend: None,
        }
    }

    #[test]
    fn nothing_is_approved_until_the_owner_acts() {
        let owner = UserId::new();
        let space = space(owner);
        assert!(!is_approved(
            &Approved::default(),
            &space,
            space.active_version_id
        ));
        let all = everything(&space, owner, 5);
        assert!(is_approved(&all, &space, space.active_version_id));
        assert!(view(&all, &space, false).approved);
        assert_eq!(
            view(&all, &space, false).approved_state.as_deref(),
            Some(view(&all, &space, false).current_state.as_str())
        );
    }

    #[test]
    fn a_change_by_someone_else_withdraws_the_approval_until_the_owner_approves() {
        let owner = UserId::new();
        let collaborator = UserId::new();
        let mut current = space(owner);
        let approved = everything(&current, owner, 1);

        // A collaborator's deployment: a new version.
        let mut deployed = current.clone();
        deployed.active_version_id = Some(VersionId::new());
        assert_eq!(
            after_change(&approved, &deployed, collaborator, Part::Version, 2),
            None
        );
        assert!(!is_approved(
            &approved,
            &deployed,
            deployed.active_version_id
        ));

        // A collaborator's secret.
        let mut secret = current.clone();
        secret.secrets_revision += 1;
        assert!(!is_approved(&approved, &secret, secret.active_version_id));

        // A collaborator's setting.
        let mut setting = current.clone();
        setting.settings.capacity.max_instances = Some(2);
        assert!(!is_approved(&approved, &setting, setting.active_version_id));

        // A collaborator's rollback to a version the owner never approved.
        let mut rolled = current.clone();
        rolled.active_version_id = Some(VersionId::new());
        assert!(!is_approved(&approved, &rolled, rolled.active_version_id));

        // The owner's own change of a secret approves that part only.
        current.secrets_revision += 1;
        let after = after_change(&approved, &current, owner, Part::Secrets, 3).unwrap();
        assert!(is_approved(&after, &current, current.active_version_id));
        let mut both = current.clone();
        both.active_version_id = Some(VersionId::new());
        both.secrets_revision += 1;
        let owner_secret = after_change(&after, &both, owner, Part::Secrets, 4).unwrap();
        // The version a collaborator put in place is still not approved.
        assert!(!is_approved(&owner_secret, &both, both.active_version_id));
    }

    #[test]
    fn a_run_of_another_version_than_the_approved_one_is_not_approved() {
        let owner = UserId::new();
        let space = space(owner);
        let approved = everything(&space, owner, 1);
        assert!(!is_approved(&approved, &space, Some(VersionId::new())));
        assert!(!is_approved(&approved, &space, None));
    }

    #[test]
    fn an_approval_by_anyone_but_the_current_owner_does_not_count() {
        let owner = UserId::new();
        let mut space = space(owner);
        let approved = everything(&space, owner, 1);
        assert!(is_approved(&approved, &space, space.active_version_id));
        // The space got another owner: the previous owner's approval lapses.
        space.owner = Owner::User(UserId::new());
        assert!(!is_approved(&approved, &space, space.active_version_id));
        assert!(!view(&approved, &space, false).approved);
        assert_eq!(
            owner_token_allowed(&approved, &space, false, []),
            Err(Withheld::StateNotApproved)
        );
    }

    #[test]
    fn the_owners_token_is_judged_for_the_whole_space() {
        let owner = UserId::new();
        let space = space(owner);
        let v1 = space.active_version_id.unwrap();
        let approved = everything(&space, owner, 1);
        let same = unit_digest(&space, v1);
        assert_eq!(approved_digest(&approved).as_deref(), Some(same.as_str()));
        assert_eq!(
            owner_token_allowed(&approved, &space, false, [Some(same.as_str())]),
            Ok(())
        );
        // A run of another version, for instance a collaborator's, next
        // to a run of the approved one: neither gets the token.
        let other = unit_digest(&space, VersionId::new());
        assert_eq!(
            owner_token_allowed(
                &approved,
                &space,
                false,
                [Some(same.as_str()), Some(other.as_str())]
            ),
            Err(Withheld::OtherUnit)
        );
        // A run made under other settings or secrets.
        let mut changed = space.clone();
        changed.secrets_revision += 1;
        let other_secrets = unit_digest(&changed, v1);
        assert_eq!(
            owner_token_allowed(&approved, &space, false, [Some(other_secrets.as_str())]),
            Err(Withheld::OtherUnit)
        );
        // A unit whose state the Hub does not know.
        assert_eq!(
            owner_token_allowed(&approved, &space, false, [Some(same.as_str()), None]),
            Err(Withheld::OtherUnit)
        );
        // A deployment under way.
        assert_eq!(
            owner_token_allowed(&approved, &space, true, [Some(same.as_str())]),
            Err(Withheld::Deploying)
        );
        // Nothing approved.
        assert_eq!(
            owner_token_allowed(&Approved::default(), &space, false, []),
            Err(Withheld::StateNotApproved)
        );
    }

    #[test]
    fn the_names_of_changed_settings_are_given_without_their_values() {
        let old = SpaceSettings::default();
        let mut new = old.clone();
        new.capacity.max_instances = Some(2);
        new.launch
            .env
            .insert("MODE".into(), "secret-looking".into());
        let names = changed_settings(&old, &new);
        assert_eq!(names, ["capacity.max_instances", "launch.env.MODE"]);
        assert!(changed_settings(&new, &new).is_empty());
        assert_eq!(
            changed_settings(&new, &old),
            ["capacity.max_instances", "launch.env.MODE"]
        );
    }

    #[test]
    fn the_owners_change_approves_only_the_part_it_changed() {
        // The owner created the job, a collaborator deployed its first
        // version, then the owner set a secret: the collaborator's version
        // is not approved by that.
        let owner = UserId::new();
        let space = space(owner);
        let after = after_change(&Approved::default(), &space, owner, Part::Secrets, 1).unwrap();
        assert_eq!(after.version_id, None);
        assert_eq!(after.settings, None);
        assert_eq!(after.secrets_revision, Some(space.secrets_revision));
        assert!(!is_approved(&after, &space, space.active_version_id));
        assert_eq!(approved_digest(&after), None);
        assert_eq!(differing(&after, &space), [Part::Version, Part::Settings]);
        // A change of settings leaves the version unapproved too.
        let after = after_change(&after, &space, owner, Part::Settings, 2).unwrap();
        assert!(!is_approved(&after, &space, space.active_version_id));
        assert_eq!(differing(&after, &space), [Part::Version]);
        // The owner's own deployment approves the version and the settings.
        let after = after_change(&after, &space, owner, Part::Version, 3).unwrap();
        assert!(is_approved(&after, &space, space.active_version_id));
        assert_eq!(after.by, Some(owner));
    }

    #[test]
    fn a_deployment_that_keeps_the_settings_approves_the_version_alone() {
        // A collaborator changed a setting; the owner deploys with the
        // settings kept: the settings the owner never saw stay unapproved.
        let owner = UserId::new();
        let mut space = space(owner);
        let approved = after_change(&Approved::default(), &space, owner, Part::Version, 1).unwrap();
        space.settings.job.retries = Some(3);
        space.active_version_id = Some(VersionId::new());
        let after = after_change(&approved, &space, owner, Part::VersionAlone, 2).unwrap();
        assert_eq!(after.version_id, space.active_version_id);
        assert_eq!(after.settings, approved.settings);
        assert!(!is_approved(&after, &space, space.active_version_id));
        // The secrets were never approved here; the version is.
        assert_eq!(differing(&after, &space), [Part::Settings, Part::Secrets]);
        assert_eq!(approved_at(&after, &space, Part::VersionAlone), Some(2));
    }

    #[test]
    fn a_previous_owners_parts_are_not_the_new_owners() {
        let previous = UserId::new();
        let mut space = space(previous);
        let approved = everything(&space, previous, 1);
        let owner = UserId::new();
        space.owner = Owner::User(owner);
        let after = after_change(&approved, &space, owner, Part::Secrets, 2).unwrap();
        assert_eq!(after.version_id, None);
        assert_eq!(after.settings, None);
        assert!(!is_approved(&after, &space, space.active_version_id));
    }
}
