//! Which release added each migration (stage 5, C13, C105).
//!
//! A database records, for each migration from [`RECORDED_FROM`] on, the
//! serial of the release that added it (`schema_migrations.release_serial`).
//! A binary starts on a database that holds migrations it does not know
//! when every one of them was added by a release at most one serial ahead
//! of its own, because by the two-release rule such a migration only adds
//! (the rules of §7), and refuses one whose newest unknown migration is
//! from a release two or more ahead.

/// The release (its serial) in which each migration was added: pairs of a
/// serial and the number of the first migration of that release, in
/// ascending order. Every migration up to the first with members belongs to
/// serial 1. A release that raises
/// [`openseat_types::release::SERIAL`] adds its entry here, and a test
/// fails until it does.
pub const RELEASES: &[(u32, i64)] = &[(1, 1)];

/// The first migration whose record has the release's serial: the
/// migration that adds the column. The records before it are read as
/// serial 1, which is what the column's default says.
pub const RECORDED_FROM: i64 = 34;

/// The serial of the release that added migration `number`.
pub fn release_of(number: i64) -> u32 {
    RELEASES
        .iter()
        .rev()
        .find(|(_, first)| *first <= number)
        .map_or(1, |(serial, _)| *serial)
}

/// The first of `unknown` (the migrations a database has that its binary
/// does not know, each with the serial the database recorded) that a
/// binary of serial `own` refuses, if any: one of a release more than one
/// ahead.
pub fn too_new(unknown: &[(i64, u32)], own: u32) -> Option<(i64, u32)> {
    unknown
        .iter()
        .copied()
        .filter(|(_, serial)| *serial > own.saturating_add(1))
        .min_by_key(|(number, _)| *number)
}

/// What a refusal says.
pub fn refusal(applied: i64, known: i64, found: (i64, u32), own: u32) -> String {
    format!(
        "the database is at schema {applied}, and this release knows schema {known}: migration \
         {} was added by release serial {}, and this release has serial {own}; a database is \
         served only by a release at most one ahead. Upgrade one release at a time",
        found.0, found.1
    )
}

/// A member of the cluster as `openseat-hub check --upgrade` reads it from
/// the database, without starting a member.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberFact {
    pub name: String,
    pub release: String,
    pub serial: u32,
    pub state: String,
}

/// What `check --upgrade` reads of a database (piece 5.2e2): the
/// migrations it records with the serial of the release that added each,
/// and the members that are not ended. Nothing is written and nothing is
/// refused while it is read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DatabaseFacts {
    pub recorded: Vec<(i64, u32)>,
    pub members: Vec<MemberFact>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_of_releases_is_in_order_and_reaches_the_binarys_serial() {
        assert!(
            RELEASES
                .windows(2)
                .all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1)
        );
        assert_eq!(RELEASES[0], (1, 1));
        // A release that raises the serial says where its migrations begin.
        assert_eq!(
            RELEASES.last().unwrap().0,
            openseat_types::release::SERIAL,
            "add the first migration of the new release to RELEASES"
        );
    }

    #[test]
    fn a_migration_belongs_to_the_release_that_began_at_or_before_it() {
        assert_eq!(release_of(1), 1);
        assert_eq!(release_of(33), 1);
        assert_eq!(release_of(RECORDED_FROM), 1);
    }

    #[test]
    fn only_a_release_more_than_one_ahead_is_too_new() {
        let own = 3;
        assert_eq!(too_new(&[], own), None);
        assert_eq!(too_new(&[(40, 3), (41, 4)], own), None);
        assert_eq!(too_new(&[(40, 4), (41, 5)], own), Some((41, 5)));
        assert_eq!(too_new(&[(43, 6), (41, 5)], own), Some((41, 5)));
    }
}
