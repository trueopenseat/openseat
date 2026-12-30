//! The rules of placement (stage 5, piece 5.2c1; C84, C99, C111, C126):
//! what a claim, a scaling down and a comparison decide from the rows
//! read under the lock of the space's row. Both databases read the rows
//! and write what is decided here, so that both decide alike.

use crate::model::{ClaimReason, Claimed, MemberState, NodeId, PlaceClaim};
use crate::repo::{StoreError, StoreResult};
use openseat_types::settings::{Nodes, SpaceSettings};
use std::collections::BTreeMap;

/// The minimum a space's own settings set (`capacity.min_instances`),
/// from the JSON of its row; `None` when it sets none. The store does not
/// know the installation's defaults: a write that changes a spec raises
/// the space's number and writes this minimum when the space sets one,
/// and leaves the row's minimum alone when it does not (C126(1), C139(1)).
pub(crate) fn own_minimum(settings: &str) -> StoreResult<Option<i64>> {
    let parsed = SpaceSettings::from_stored(settings)
        .map_err(|_| StoreError::Unavailable(format!("{} `settings`", crate::repo::CORRUPT)))?;
    Ok(parsed.capacity.min_instances.map(i64::from))
}

/// What a space's own settings say of `capacity.nodes` (C75); `None`
/// when they say nothing, which leaves the holder to the nodes' claims,
/// since the store does not know the defaults of the installation or of
/// the content type.
pub(crate) fn own_nodes(settings: &str) -> StoreResult<Option<Nodes>> {
    let parsed = SpaceSettings::from_stored(settings)
        .map_err(|_| StoreError::Unavailable(format!("{} `settings`", crate::repo::CORRUPT)))?;
    Ok(parsed.capacity.nodes)
}

/// The member the change of a space to `"one"` names as holder (C75): the
/// one with the most instances, the lowest id among equals. `None` when
/// no member has an instance.
pub(crate) fn named_holder(held: &[Held]) -> Option<String> {
    let mut per_owner: BTreeMap<&str, i64> = BTreeMap::new();
    // A draining member is never named (C157).
    for entry in held.iter().filter(|entry| !entry.draining) {
        *per_owner.entry(entry.owner.as_str()).or_default() += entry.count;
    }
    // The map is in the order of ids, and only a greater count replaces
    // the choice, so the lowest id wins a tie.
    let mut chosen: Option<(&str, i64)> = None;
    for (owner, count) in per_owner {
        if count > 0 && chosen.is_none_or(|(_, most)| count > most) {
            chosen = Some((owner, count));
        }
    }
    chosen.map(|(owner, _)| owner.to_owned())
}

/// How long an earlier member was silent, when that is less than `wait`:
/// only then are its spaces taken back. From `wait` on they are the
/// janitor's to free.
pub(crate) fn within_the_wait(
    silent_ms: Option<i64>,
    wait: std::time::Duration,
) -> Option<std::time::Duration> {
    let silent = std::time::Duration::from_millis(silent_ms?.max(0).unsigned_abs());
    (silent < wait).then_some(silent)
}

/// A write to the holder column that a decision calls for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HolderWrite {
    Set(String),
}

/// The space's row of `space_placement`, as far as the rules read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub wanted: i64,
    pub minimum: i64,
}

/// One counted entry of the space: of a member that is `joining`,
/// `active` or `draining`, or left as `stopped_running` and is not
/// cleaned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Held {
    pub owner: String,
    pub version: String,
    pub wanted: i64,
    pub count: i64,
    /// The owner is `draining`: its instances do not count towards the
    /// minimum, so that others replace them before it stops them.
    pub draining: bool,
}

/// How long a space that is below its minimum is spread one place per
/// node: before this, a node that holds more of its instances than an
/// active member that can start instances is refused (C166).
pub(crate) const SPREAD_MS: u64 = 30_000;

/// An active member that is not draining, as far as the spread of a
/// minimum reads it (C166).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Peer {
    pub id: String,
    /// The member can start an instance of the claimed version:
    /// [`can_start`].
    pub can_start: bool,
}

/// Whether the text a member publishes with its heartbeat says that it
/// can start instances (`can_start`) and does not name `version` among
/// the versions it cannot start (`unavailable`) (C166). Whether it has
/// the space's spec does not matter: a member gets the spec only when
/// its own poll or a request asks for it, a poll and a heartbeat later
/// than the claimant, and the spread is for exactly that member. A text
/// that is absent or cannot be read says that it cannot.
pub(crate) fn can_start(published: Option<&str>, version: &str) -> bool {
    let Some(serde_json::Value::Object(fields)) =
        published.and_then(|text| serde_json::from_str(text).ok())
    else {
        return false;
    };
    let unavailable = matches!(fields.get("unavailable"), Some(serde_json::Value::Array(items))
        if items.iter().any(|item| item.as_str() == Some(version)));
    fields.get("can_start") == Some(&serde_json::Value::Bool(true)) && !unavailable
}

/// What a decision reads under the lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Facts {
    /// `None` for a space that does not exist.
    pub row: Option<Row>,
    /// The state of the member that asks; `None` when it has no row.
    pub standing: Option<MemberState>,
    pub held: Vec<Held>,
    /// The counted member that has the claiming user's own instance.
    pub bound: Option<String>,
    /// The member the row names as holder (C75).
    pub holder: Option<String>,
    /// The active members that are not draining, read only for a claim
    /// that [`Facts::spread_matters`] says may need them; empty else.
    pub peers: Vec<Peer>,
}

impl Facts {
    /// Whether a claim may be refused by the spread of the minimum, and
    /// the members must be read: it is for the minimum, the space has
    /// been below it for less than [`SPREAD_MS`], and the claimant holds
    /// some of the space's instances (it cannot hold more than another
    /// otherwise).
    pub(crate) fn spread_matters(&self, claim: &PlaceClaim) -> bool {
        let Some(row) = self.row else {
            return false;
        };
        claim.reason == ClaimReason::Minimum
            && claim.short_for_ms < SPREAD_MS
            && claim.wanted == row.wanted
            && self.of_node(claim.node.as_str(), row.wanted) > 0
    }

    /// The instances `node` has started for the number `wanted`.
    fn of_node(&self, node: &str, wanted: i64) -> i64 {
        self.held
            .iter()
            .filter(|held| held.owner == node && held.wanted == wanted)
            .map(|held| held.count)
            .sum()
    }

    /// Whether the claimant holds more of the space's instances than an
    /// active member that can start instances and is not draining (C166).
    fn holds_more_than_a_peer(&self, node: &str, wanted: i64) -> bool {
        let mine = self.of_node(node, wanted);
        self.peers
            .iter()
            .filter(|peer| peer.can_start && peer.id != node)
            .any(|peer| self.of_node(&peer.id, wanted) < mine)
    }

    /// The instances started for the number `wanted`.
    fn at(&self, wanted: i64) -> i64 {
        self.held
            .iter()
            .filter(|held| held.wanted == wanted)
            .map(|held| held.count)
            .sum()
    }

    /// As [`Facts::at`], of the members that are not `draining`: what the
    /// minimum is asked of.
    fn staying_at(&self, wanted: i64) -> i64 {
        self.held
            .iter()
            .filter(|held| held.wanted == wanted && !held.draining)
            .map(|held| held.count)
            .sum()
    }

    /// The instances of the members that are not `draining`, for any
    /// number.
    fn staying(&self) -> i64 {
        self.held
            .iter()
            .filter(|held| !held.draining)
            .map(|held| held.count)
            .sum()
    }

    fn all(&self) -> i64 {
        self.held.iter().map(|held| held.count).sum()
    }

    /// What `node` has of `version`, started for `wanted`.
    pub(crate) fn own(&self, node: &str, version: &str, wanted: i64) -> i64 {
        self.held
            .iter()
            .filter(|held| held.owner == node && held.version == version && held.wanted == wanted)
            .map(|held| held.count)
            .sum()
    }

    /// Whether `node` has a place of `version`, at any number.
    fn has_any(&self, node: &str, version: &str) -> bool {
        self.held
            .iter()
            .any(|held| held.owner == node && held.version == version && held.count > 0)
    }

    /// Whether the member that asks may be named holder: a draining one
    /// may hold places but is never named (C157).
    pub(crate) fn may_be_named(&self) -> bool {
        matches!(
            self.standing,
            Some(MemberState::Joining | MemberState::Active)
        )
    }

    /// Whether the member that asks may take a new place: a draining
    /// member takes none, for any reason (stage 5, piece 5.2e1).
    pub(crate) fn may_claim(&self) -> bool {
        matches!(
            self.standing,
            Some(MemberState::Joining | MemberState::Active)
        )
    }

    /// Whether the member that asks may hold places.
    pub(crate) fn may_hold(&self) -> bool {
        matches!(
            self.standing,
            Some(MemberState::Joining | MemberState::Active | MemberState::Draining)
        )
    }
}

/// What a claim or a scaling down decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Verdict<A> {
    pub answer: A,
    /// The minimum to write into the row, when it differs.
    pub minimum: Option<i64>,
    /// The holder to write into the row (C75).
    pub holder: Option<HolderWrite>,
}

/// The minimum a call whose number is the row's writes, when it differs.
fn minimum_to_write(row: Row, wanted: i64, min: u32) -> Option<i64> {
    (wanted == row.wanted && row.minimum != i64::from(min)).then_some(i64::from(min))
}

/// Decides a claim. The entry is added only for [`Claimed::Yes`].
pub(crate) fn claim(facts: &Facts, claim: &PlaceClaim) -> Verdict<Claimed> {
    let refused = |answer| Verdict {
        answer,
        minimum: None,
        holder: None,
    };
    let Some(row) = facts.row else {
        return refused(Claimed::Full);
    };
    if claim.wanted != row.wanted {
        return refused(Claimed::Stale { wanted: row.wanted });
    }
    let minimum = minimum_to_write(row, claim.wanted, claim.limits.min);
    let answered = |answer| Verdict {
        answer,
        minimum,
        holder: None,
    };
    if !facts.may_claim() {
        return answered(Claimed::Full);
    }
    // A space that one member holds (C75). The first claim writes the
    // holder; where members already have instances, as when the setting
    // came with the installation's default, the one with the most is
    // named, and the claimant is refused when it is not that one. A
    // claim of a space that is not asked to be kept on one member leaves
    // the holder as it is: the space's own settings, a succession or
    // freeing change it, and no node's defaults (C157).
    let mut holder_write = None;
    if claim.limits.one {
        let me = claim.node.as_str();
        let holder = match &facts.holder {
            Some(holder) => holder.clone(),
            None => match named_holder(&facts.held) {
                Some(named) => named,
                None if facts.may_be_named() => me.to_owned(),
                // A draining member does not become the holder.
                None => return answered(Claimed::Full),
            },
        };
        if facts.holder.is_none() {
            holder_write = Some(HolderWrite::Set(holder.clone()));
        }
        if holder != me {
            return Verdict {
                answer: Claimed::HeldBy(NodeId(holder)),
                minimum,
                holder: holder_write,
            };
        }
    }
    // The first claim writes the holder only when it is granted.
    let answered = |answer: Claimed| Verdict {
        holder: holder_write.clone().filter(|_| answer == Claimed::Yes),
        answer,
        minimum,
    };
    if let Some(other) = &facts.bound
        && other != claim.node.as_str()
    {
        return answered(Claimed::UserElsewhere(NodeId(other.clone())));
    }
    let max = i64::from(claim.limits.max);
    let min = i64::from(claim.limits.min);
    let within_twice = facts.all() < max.saturating_mul(2);
    let within_max = facts.at(row.wanted) < max;
    let room = match claim.reason {
        ClaimReason::Candidate => within_twice,
        ClaimReason::Demand => within_twice && within_max,
        ClaimReason::Minimum => {
            // Of the members that stay, for the maximum as for the minimum:
            // a draining member's instance waits for this one, and a space
            // whose minimum is its maximum would never be replaced. Twice
            // the maximum bounds the two together, as in a change.
            within_twice
                && facts.standing != Some(MemberState::Draining)
                && facts.staying_at(row.wanted) < min.min(max)
                // A space below its minimum is spread one place per
                // node for a while (C166).
                && !(claim.short_for_ms < SPREAD_MS
                    && facts.holds_more_than_a_peer(claim.node.as_str(), row.wanted))
        }
    };
    answered(if room { Claimed::Yes } else { Claimed::Full })
}

/// What a scaling down does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shrunk {
    /// One is subtracted from the entry.
    Subtract,
    /// The node has no such entry: nothing to subtract, and nothing
    /// keeps the instance.
    Nothing,
    /// The minimum keeps the instance.
    Refused,
}

/// Decides whether `node` may give up one instance of `version`, started
/// for `wanted`, to scale down.
pub(crate) fn shrink(
    facts: &Facts,
    node: &str,
    version: &str,
    wanted: i64,
    min: u32,
) -> Verdict<Shrunk> {
    let Some(row) = facts.row else {
        return Verdict {
            answer: Shrunk::Nothing,
            minimum: None,
            holder: None,
        };
    };
    let minimum = minimum_to_write(row, wanted, min);
    let answered = |answer| Verdict {
        answer,
        minimum,
        holder: None,
    };
    let current = wanted == row.wanted;
    let draining = facts.standing == Some(MemberState::Draining);
    if facts.own(node, version, wanted) < 1 {
        // The place of a draining member may be at another number, where a
        // stamp put it whose answer was lost: the row's, or one between
        // when the number was raised since. The instance is not without a
        // place, and is asked about again once the member knows.
        return answered(if draining && facts.has_any(node, version) {
            Shrunk::Refused
        } else {
            Shrunk::Nothing
        });
    }
    // The minimum is the row's for an entry that is not current: the member
    // knows that of the earlier number only. A caller that brings none asks
    // about an instance that is no part of one.
    let least = match i64::from(min) {
        0 => 0,
        _ if !current => row.minimum,
        min => min,
    };
    let left = if draining {
        // It counts for no minimum itself, and goes once the members that
        // stay hold the minimum without it: they replace it first (§5, §7,
        // piece 5.2e1). So with an entry of an earlier number too: the
        // member may not know yet that the number was raised.
        facts.staying_at(row.wanted)
    } else if current {
        facts.staying_at(row.wanted) - 1
    } else {
        // Its number was raised and the member has not stamped it anew or
        // replaced it: until then those of earlier numbers are what the
        // space has.
        facts.staying() - 1
    };
    // The one that holds a space kept on one member goes at once when it
    // drains: no other member can claim its places while it holds the
    // space, and the last place frees the holder ([`frees_holder`]).
    let holds = draining && facts.holder.as_deref() == Some(node);
    if left < least && !holds {
        return answered(Shrunk::Refused);
    }
    answered(Shrunk::Subtract)
}

/// Whether the place a draining member gives up now is its last one in
/// the space it holds as the one node: the holder is freed in the same
/// transaction, so that another member can claim the space (piece 5.2e1).
pub(crate) fn frees_holder(facts: &Facts, node: &str) -> bool {
    facts.standing == Some(MemberState::Draining)
        && facts.holder.as_deref() == Some(node)
        && facts
            .held
            .iter()
            .filter(|held| held.owner == node)
            .map(|held| held.count)
            .sum::<i64>()
            <= 1
}

/// What a place stamped anew decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stamped {
    /// `to` is not the row's number, or the space has no row.
    Stale,
    /// `moved` places go to `to`, and `left` stay at `from`.
    Moved { moved: i64, left: i64 },
}

/// Decides how many of the places `node` has of `version` at `from` may
/// be stamped with `to` (C131(5)): as a claim for demand, no more than
/// the maximum `max` may be at `to` afterwards, counting the entries of
/// every member. What does not fit stays, and is stopped by its node.
///
/// In a drain a space may have its minimum beside the instances that go
/// ([`claim`]), and a new number stops neither: the draining member's
/// places all move, and a member that stays has room up to the minimum of
/// the members that stay. A stamp adds no instance, so what the claims
/// allowed is not passed.
pub(crate) fn restamp(
    facts: &Facts,
    node: &str,
    version: &str,
    from: i64,
    to: i64,
    max: u32,
) -> Stamped {
    let Some(row) = facts.row else {
        return Stamped::Stale;
    };
    if row.wanted != to {
        return Stamped::Stale;
    }
    let have = facts.own(node, version, from);
    if from == to || have < 1 {
        return Stamped::Moved { moved: 0, left: 0 };
    }
    let max = i64::from(max);
    let room = if facts.standing == Some(MemberState::Draining) {
        have
    } else {
        (max - facts.at(to))
            .max(row.minimum.min(max) - facts.staying_at(to))
            .max(0)
    };
    let moved = have.min(room);
    Stamped::Moved {
        moved,
        left: have - moved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PlaceLimits;
    use openseat_types::id::{SpaceId, VersionId};

    fn held(owner: &str, wanted: i64, count: i64, draining: bool) -> Held {
        Held {
            owner: owner.to_owned(),
            version: "v".to_owned(),
            wanted,
            count,
            draining,
        }
    }

    fn facts(wanted: i64, held: Vec<Held>) -> Facts {
        Facts {
            row: Some(Row { wanted, minimum: 0 }),
            standing: Some(MemberState::Active),
            held,
            bound: None,
            holder: None,
            peers: Vec::new(),
        }
    }

    fn peer(id: &str, can_start: bool) -> Peer {
        Peer {
            id: id.to_owned(),
            can_start,
        }
    }

    fn asked(wanted: i64, max: u32, min: u32, reason: ClaimReason) -> PlaceClaim {
        PlaceClaim {
            short_for_ms: 0,
            node: NodeId("a".to_owned()),
            space: SpaceId::new(),
            version: VersionId::new(),
            wanted,
            limits: PlaceLimits {
                max,
                min,
                one: false,
            },
            reason,
            user: None,
        }
    }

    #[test]
    fn the_maximum_is_of_current_entries_and_twice_it_of_all() {
        let full = facts(3, vec![held("a", 3, 2, false), held("b", 3, 2, false)]);
        let demand = asked(3, 4, 0, ClaimReason::Demand);
        assert_eq!(claim(&full, &demand).answer, Claimed::Full);
        // A candidate is held to twice the maximum only.
        let candidate = asked(3, 4, 0, ClaimReason::Candidate);
        assert_eq!(claim(&full, &candidate).answer, Claimed::Yes);
        // Entries of an earlier number are being replaced: they do not
        // count against the maximum, and do count against twice it.
        let replacing = facts(3, vec![held("a", 2, 4, false), held("b", 3, 3, false)]);
        assert_eq!(claim(&replacing, &demand).answer, Claimed::Yes);
        let twice = facts(3, vec![held("a", 2, 5, false), held("b", 3, 3, false)]);
        assert_eq!(claim(&twice, &demand).answer, Claimed::Full);
        assert_eq!(claim(&twice, &candidate).answer, Claimed::Full);
    }

    #[test]
    fn a_number_that_is_not_the_row_s_is_stale_and_writes_nothing() {
        let now = facts(3, Vec::new());
        for behind in [2, 4] {
            let verdict = claim(&now, &asked(behind, 4, 1, ClaimReason::Demand));
            assert_eq!(verdict.answer, Claimed::Stale { wanted: 3 });
            assert_eq!(verdict.minimum, None);
        }
        let verdict = claim(&now, &asked(3, 4, 1, ClaimReason::Demand));
        assert_eq!((verdict.answer, verdict.minimum), (Claimed::Yes, Some(1)));
    }

    #[test]
    fn a_claim_for_the_minimum_is_refused_once_the_minimum_is_met() {
        let minimum = asked(1, 4, 2, ClaimReason::Minimum);
        let one = facts(1, vec![held("b", 1, 1, false)]);
        assert_eq!(claim(&one, &minimum).answer, Claimed::Yes);
        let two = facts(1, vec![held("b", 1, 1, false), held("c", 1, 1, false)]);
        assert_eq!(claim(&two, &minimum).answer, Claimed::Full);
        // A draining member's instances do not count towards it.
        let leaving = facts(1, vec![held("b", 1, 1, false), held("c", 1, 1, true)]);
        assert_eq!(claim(&leaving, &minimum).answer, Claimed::Yes);
        // A draining member adds none for it.
        let mut draining = one.clone();
        draining.standing = Some(MemberState::Draining);
        assert_eq!(claim(&draining, &minimum).answer, Claimed::Full);
        // Nor for demand or as a candidate (piece 5.2e1).
        for reason in [ClaimReason::Demand, ClaimReason::Candidate] {
            assert_eq!(
                claim(&draining, &asked(1, 4, 2, reason)).answer,
                Claimed::Full
            );
        }
    }

    #[test]
    fn a_draining_holder_goes_though_no_other_member_holds_the_minimum() {
        let mut one = facts(1, vec![held("a", 1, 1, true)]);
        one.standing = Some(MemberState::Draining);
        assert_eq!(shrink(&one, "a", "v", 1, 1).answer, Shrunk::Refused);
        one.holder = Some("a".to_owned());
        assert_eq!(shrink(&one, "a", "v", 1, 1).answer, Shrunk::Subtract);
        assert!(frees_holder(&one, "a"));
        // Not the last place: the holder stays.
        let mut two = one.clone();
        two.held = vec![held("a", 1, 2, true)];
        assert!(!frees_holder(&two, "a"));
        // Not a holder, or not draining: nothing is freed.
        one.holder = Some("b".to_owned());
        assert!(!frees_holder(&one, "a"));
        one.holder = Some("a".to_owned());
        one.standing = Some(MemberState::Active);
        assert!(!frees_holder(&one, "a"));
    }

    #[test]
    fn an_ended_member_and_a_space_that_is_gone_get_no_place() {
        let demand = asked(0, 4, 0, ClaimReason::Demand);
        for standing in [None, Some(MemberState::Gone), Some(MemberState::Left)] {
            let mut ended = facts(0, Vec::new());
            ended.standing = standing;
            assert_eq!(claim(&ended, &demand).answer, Claimed::Full);
        }
        let mut gone = facts(0, Vec::new());
        gone.row = None;
        assert_eq!(claim(&gone, &demand).answer, Claimed::Full);
    }

    #[test]
    fn a_user_s_instance_on_another_member_is_answered() {
        let mut elsewhere = facts(0, Vec::new());
        elsewhere.bound = Some("b".to_owned());
        let demand = asked(0, 4, 0, ClaimReason::Demand);
        assert_eq!(
            claim(&elsewhere, &demand).answer,
            Claimed::UserElsewhere(NodeId("b".to_owned()))
        );
        elsewhere.bound = Some("a".to_owned());
        assert_eq!(claim(&elsewhere, &demand).answer, Claimed::Yes);
    }

    #[test]
    fn a_place_stamped_anew_stays_under_the_maximum() {
        let now = |held| facts(1, held);
        // Room for all of them.
        let room = now(vec![held("a", 0, 2, false), held("b", 1, 1, false)]);
        assert_eq!(
            restamp(&room, "a", "v", 0, 1, 4),
            Stamped::Moved { moved: 2, left: 0 }
        );
        // The other member has four at the new number already.
        let full = now(vec![held("a", 0, 4, false), held("b", 1, 4, false)]);
        assert_eq!(
            restamp(&full, "a", "v", 0, 1, 4),
            Stamped::Moved { moved: 0, left: 4 }
        );
        // Part of them fit.
        let part = now(vec![held("a", 0, 4, false), held("b", 1, 3, false)]);
        assert_eq!(
            restamp(&part, "a", "v", 0, 1, 4),
            Stamped::Moved { moved: 1, left: 3 }
        );
        // The node's own entries at the new number count.
        let own = now(vec![held("a", 0, 2, false), held("a", 1, 3, false)]);
        assert_eq!(
            restamp(&own, "a", "v", 0, 1, 4),
            Stamped::Moved { moved: 1, left: 1 }
        );
        // Beside a draining member's place, a member that stays has room up
        // to the minimum, and a draining one for all it has.
        let mut drain = now(vec![held("a", 0, 2, false), held("b", 1, 1, true)]);
        let left = |facts: &Facts, node| restamp(facts, node, "v", 0, 1, 1);
        assert_eq!(left(&drain, "a"), Stamped::Moved { moved: 0, left: 2 });
        drain.row = Some(Row {
            wanted: 1,
            minimum: 1,
        });
        assert_eq!(left(&drain, "a"), Stamped::Moved { moved: 1, left: 1 });
        drain.held = vec![held("a", 1, 1, false), held("b", 0, 2, true)];
        drain.standing = Some(MemberState::Draining);
        assert_eq!(left(&drain, "b"), Stamped::Moved { moved: 2, left: 0 });
        // A number that is not the row's, a node with nothing at the old
        // number, and a move to the same number change nothing.
        assert_eq!(restamp(&room, "a", "v", 0, 2, 4), Stamped::Stale);
        assert_eq!(
            restamp(&room, "c", "v", 0, 1, 4),
            Stamped::Moved { moved: 0, left: 0 }
        );
        assert_eq!(
            restamp(&room, "a", "v", 1, 1, 4),
            Stamped::Moved { moved: 0, left: 0 }
        );
    }

    #[test]
    fn scaling_down_stops_at_the_minimum() {
        let two = facts(1, vec![held("a", 1, 1, false), held("b", 1, 1, false)]);
        assert_eq!(shrink(&two, "a", "v", 1, 1).answer, Shrunk::Subtract);
        let one = facts(1, vec![held("a", 1, 1, false)]);
        assert_eq!(shrink(&one, "a", "v", 1, 1).answer, Shrunk::Refused);
        assert_eq!(shrink(&one, "a", "v", 1, 0).answer, Shrunk::Subtract);
        assert_eq!(shrink(&one, "b", "v", 1, 1).answer, Shrunk::Nothing);
        // An entry of an earlier number is being replaced.
        let old = facts(2, vec![held("a", 1, 1, false)]);
        assert_eq!(shrink(&old, "a", "v", 1, 1).answer, Shrunk::Subtract);
        // It stays while the space has no more than its minimum in all.
        let raised = |held| {
            let mut facts = facts(2, held);
            facts.row = Some(Row {
                wanted: 2,
                minimum: 1,
            });
            facts
        };
        let mut one_left = raised(vec![held("a", 1, 1, false), held("b", 2, 1, true)]);
        assert_eq!(shrink(&one_left, "a", "v", 1, 1).answer, Shrunk::Refused);
        assert_eq!(shrink(&one_left, "a", "v", 1, 0).answer, Shrunk::Subtract);
        one_left.held[1].draining = false;
        assert_eq!(shrink(&one_left, "a", "v", 1, 3).answer, Shrunk::Subtract);
        // A draining member's entry counts for no minimum, and it goes once
        // the members that stay hold the minimum without it (piece 5.2e1).
        let mut alone = facts(1, vec![held("a", 1, 1, true)]);
        alone.standing = Some(MemberState::Draining);
        assert_eq!(shrink(&alone, "a", "v", 1, 1).answer, Shrunk::Refused);
        assert_eq!(shrink(&alone, "a", "v", 1, 0).answer, Shrunk::Subtract);
        let mut replaced = facts(1, vec![held("a", 1, 1, true), held("b", 1, 1, false)]);
        replaced.standing = Some(MemberState::Draining);
        assert_eq!(shrink(&replaced, "a", "v", 1, 1).answer, Shrunk::Subtract);
        assert_eq!(shrink(&replaced, "a", "v", 1, 2).answer, Shrunk::Refused);
        // Its entry of an earlier number waits as well, by the minimum of
        // the row: the caller knows that of its own number only.
        let mut stale = facts(2, vec![held("a", 1, 1, true)]);
        stale.standing = Some(MemberState::Draining);
        let answer = |stale: &Facts, min| shrink(stale, "a", "v", 1, min).answer;
        stale.row = Some(Row {
            wanted: 2,
            minimum: 1,
        });
        assert_eq!(answer(&stale, 1), Shrunk::Refused);
        assert_eq!(answer(&stale, 0), Shrunk::Subtract);
        stale.held.push(held("b", 2, 1, false));
        assert_eq!(answer(&stale, 1), Shrunk::Subtract);
        assert_eq!(answer(&stale, 2), Shrunk::Subtract);
        stale.held[1].wanted = 1;
        assert_eq!(answer(&stale, 1), Shrunk::Refused);
        stale.holder = Some("a".to_owned());
        assert_eq!(answer(&stale, 1), Shrunk::Subtract);
        // The minimum is written by a call whose number is the row's.
        assert_eq!(shrink(&one, "a", "v", 1, 1).minimum, Some(1));
        assert_eq!(shrink(&old, "a", "v", 1, 1).minimum, None);
    }

    /// [C157] A claim that does not ask for one node writes no holder,
    /// whoever claims; a draining member is not named.
    #[test]
    fn a_claim_that_does_not_ask_for_one_node_clears_nothing_and_a_draining_member_is_not_named() {
        let mut held_by_a = facts(3, vec![held("a", 3, 1, false)]);
        held_by_a.holder = Some("a".to_owned());
        for node in ["a", "b"] {
            let mut claimed = asked(3, 4, 0, ClaimReason::Demand);
            claimed.node = NodeId(node.to_owned());
            let verdict = claim(&held_by_a, &claimed);
            assert_eq!(verdict.answer, Claimed::Yes);
            assert_eq!(verdict.holder, None);
        }
        assert_eq!(
            named_holder(&[held("a", 0, 5, true), held("b", 0, 1, false)]),
            Some("b".to_owned())
        );
        assert_eq!(named_holder(&[held("a", 0, 5, true)]), None);
        // A draining member that would be the first holder is refused.
        let mut draining = facts(3, Vec::new());
        draining.standing = Some(MemberState::Draining);
        let mut one = asked(3, 4, 0, ClaimReason::Demand);
        one.limits.one = true;
        let verdict = claim(&draining, &one);
        assert_eq!((verdict.answer, verdict.holder), (Claimed::Full, None));
    }

    /// [C166] A claim for the minimum by a node that holds more than an
    /// active member that can start instances is refused for 30 seconds.
    #[test]
    fn a_minimum_is_spread_for_thirty_seconds() {
        let mut claimed = asked(1, 4, 3, ClaimReason::Minimum);
        let mut state = facts(1, vec![held("a", 1, 1, false)]);
        state.peers = vec![peer("a", true), peer("b", true), peer("c", true)];
        // A holds one, B and C none: A waits.
        for waited in [0, 1, 29_999] {
            claimed.short_for_ms = waited;
            assert_eq!(claim(&state, &claimed).answer, Claimed::Full, "{waited}");
        }
        // After the bound any node may claim, as before.
        claimed.short_for_ms = 30_000;
        assert_eq!(claim(&state, &claimed).answer, Claimed::Yes);
        // A node that holds no more than every other claims at once.
        claimed.short_for_ms = 0;
        let mut even = facts(1, vec![held("a", 1, 1, false), held("b", 1, 1, false)]);
        even.peers = vec![peer("a", true), peer("b", true)];
        assert_eq!(claim(&even, &claimed).answer, Claimed::Yes);
        // The node that holds none claims at once.
        claimed.node = NodeId("b".to_owned());
        assert_eq!(claim(&state, &claimed).answer, Claimed::Yes);
        // Members that cannot start an instance, and those that are not
        // peers, are not waited for.
        claimed.node = NodeId("a".to_owned());
        state.peers = vec![peer("a", true), peer("b", false)];
        assert_eq!(claim(&state, &claimed).answer, Claimed::Yes);
        // Demand is not spread.
        state.peers = vec![peer("a", true), peer("b", true)];
        let mut demand = asked(1, 4, 3, ClaimReason::Demand);
        demand.short_for_ms = 0;
        assert_eq!(claim(&state, &demand).answer, Claimed::Yes);
    }

    /// [C166] A member can start an instance of a version when it says it
    /// can start instances and does not name the version as one it
    /// cannot start; whether it has the space's spec does not matter.
    #[test]
    fn what_a_member_publishes_says_whether_it_can_start_the_version() {
        assert!(can_start(Some(r#"{"can_start":true}"#), "v1"));
        assert!(can_start(
            Some(r#"{"specs":[],"can_start":true,"unavailable":["v2"]}"#),
            "v1"
        ));
        assert!(!can_start(
            Some(r#"{"can_start":true,"unavailable":["v2","v1"]}"#),
            "v1"
        ));
        assert!(!can_start(Some(r#"{"can_start":false}"#), "v1"));
        assert!(!can_start(Some(r#"{"specs":["s1"]}"#), "v1"));
        assert!(!can_start(Some(r#"{"can_start":"yes"}"#), "v1"));
        assert!(!can_start(Some("not json"), "v1"));
        assert!(!can_start(None, "v1"));
    }
}
