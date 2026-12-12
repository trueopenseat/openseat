//! `openseat-hub check --upgrade`: what this binary would do on the
//! installation as it is now, said in advance (stage 5, C13, C105, piece
//! 5.2e2).
//!
//! It answers three things, from what the database records and without
//! starting a member, migrating or taking a lease:
//!
//! * whether this binary could join the cluster, given the release serials
//!   of the members that are not ended (a member more than one serial away
//!   in either direction stops a join);
//! * whether the database holds migrations this binary does not know, and
//!   whether the release that added them is too far ahead for it to start;
//! * which migrations a start would apply.
//!
//! [`assess`] is the whole judgement and takes plain facts, so that it is
//! tested without a database; [`run`] reads the facts.

use crate::{config, state};
use openseat_store::releases::{self, DatabaseFacts};
use openseat_types::config::HubConfig;
use openseat_types::release::{self, Away};
use std::fmt::Write;
use std::path::Path;

/// What this binary is, for the judgement.
#[derive(Clone, Debug)]
pub struct Binary {
    pub release: String,
    pub serial: u32,
    /// The migrations it applies: number and the serial of the release
    /// that added each.
    pub migrations: Vec<(i64, u32)>,
    /// The rule "alone" is on in this build (C90): it admits no second
    /// member.
    pub alone: bool,
}

/// What `check --upgrade` finds of the cluster and the database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    /// The lines of the report.
    pub text: String,
    /// This binary could join the cluster as it is.
    pub can_join: bool,
    /// This binary could start on the database as it is.
    pub can_start: bool,
}

/// Judges `facts` for `binary`.
pub fn assess(binary: &Binary, facts: &DatabaseFacts) -> Verdict {
    let mut text = String::new();
    let own = binary.serial;
    let _ = writeln!(
        text,
        "this binary: release {}, serial {own}",
        binary.release
    );

    // The cluster.
    let mut can_join = true;
    if facts.members.is_empty() {
        let _ = writeln!(text, "cluster: no member that is not ended");
    } else {
        let _ = writeln!(text, "cluster: {} member(s) not ended", facts.members.len());
    }
    for member in &facts.members {
        let _ = writeln!(
            text,
            "  `{}`: release {}, serial {}, {}",
            member.name, member.release, member.serial, member.state
        );
        match release::away(own, member.serial) {
            Some(Away::Behind) => {
                can_join = false;
                let _ = writeln!(
                    text,
                    "    BEHIND: more than one release behind this binary; this binary would \
                     stay joining. Upgrade that node to the release before this one first"
                );
            }
            Some(Away::Ahead) => {
                can_join = false;
                let _ = writeln!(
                    text,
                    "    AHEAD: more than one release ahead of this binary; this binary would \
                     stay joining. Install a newer release on this node"
                );
            }
            None => {}
        }
    }
    if binary.alone && !facts.members.is_empty() {
        can_join = false;
        let _ = writeln!(
            text,
            "  this build admits one member only (C90); it would not join beside another"
        );
    }
    let _ = writeln!(
        text,
        "join: {}",
        if can_join {
            "this binary can join the cluster as it is"
        } else {
            "this binary would NOT join the cluster as it is"
        }
    );

    // The database.
    let known: Vec<i64> = binary.migrations.iter().map(|(n, _)| *n).collect();
    let newest_known = known.iter().copied().max().unwrap_or(0);
    let unknown: Vec<(i64, u32)> = facts
        .recorded
        .iter()
        .copied()
        .filter(|(n, _)| *n > newest_known)
        .collect();
    let mut can_start = true;
    if facts.recorded.is_empty() {
        let _ = writeln!(
            text,
            "database: no migrations recorded yet; a start makes it"
        );
    } else if unknown.is_empty() {
        let _ = writeln!(
            text,
            "database: holds no migration this binary does not know"
        );
    } else {
        let list: Vec<String> = unknown
            .iter()
            .map(|(n, s)| format!("{n} (release serial {s})"))
            .collect();
        let _ = writeln!(
            text,
            "database: holds migrations this binary does not know: {}",
            list.join(", ")
        );
        if let Some(found) = releases::too_new(&unknown, own) {
            can_start = false;
            let _ = writeln!(
                text,
                "  TOO NEW: migration {} was added by release serial {}, and this binary has \
                 serial {own}; it would refuse to start. Upgrade one release at a time",
                found.0, found.1
            );
        } else {
            let _ = writeln!(
                text,
                "  at most one release ahead: this binary starts and serves"
            );
        }
    }

    // What a start would apply.
    let recorded: Vec<i64> = facts.recorded.iter().map(|(n, _)| *n).collect();
    let applied = recorded.iter().copied().max().unwrap_or(0);
    let pending: Vec<&(i64, u32)> = binary
        .migrations
        .iter()
        .filter(|(n, _)| *n > applied)
        .collect();
    if !can_start {
        let _ = writeln!(
            text,
            "migrations: none would be applied; the start is refused"
        );
    } else if pending.is_empty() {
        let _ = writeln!(text, "migrations: none to apply");
    } else {
        let list: Vec<String> = pending
            .iter()
            .map(|(n, s)| format!("{n} (release serial {s})"))
            .collect();
        let _ = writeln!(
            text,
            "migrations: a start would apply {}: {}",
            pending.len(),
            list.join(", ")
        );
        if !facts.members.is_empty() {
            let _ = writeln!(
                text,
                "  they run beside the members above, under the migration lock; those of the \
                 release before keep serving"
            );
        }
    }
    let _ = writeln!(
        text,
        "verdict: {}",
        if can_join && can_start {
            "OK"
        } else {
            "NOT OK"
        }
    );
    Verdict {
        text,
        can_join,
        can_start,
    }
}

/// This binary's facts.
fn this_binary(sqlite: bool) -> Binary {
    let numbers = if sqlite {
        openseat_store::sqlite::SqliteStore::migration_numbers()
    } else {
        postgres_numbers()
    };
    Binary {
        release: env!("CARGO_PKG_VERSION").to_owned(),
        serial: release::serial(),
        migrations: numbers
            .into_iter()
            .map(|n| (n, releases::release_of(n)))
            .collect(),
        alone: crate::membership::ALONE,
    }
}

#[cfg(feature = "postgres")]
fn postgres_numbers() -> Vec<i64> {
    openseat_store::postgres::PgStore::migration_numbers()
}

#[cfg(not(feature = "postgres"))]
fn postgres_numbers() -> Vec<i64> {
    Vec::new()
}

/// Reads the facts of the configured database.
async fn read_facts(config: &HubConfig) -> Result<DatabaseFacts, String> {
    match config.database.kind {
        openseat_types::config::DatabaseKind::Sqlite => {
            let path = config::layout(config).database();
            openseat_store::sqlite::SqliteStore::read_upgrade_facts(&path)
                .await
                .map_err(|e| e.to_string())
        }
        #[cfg(feature = "postgres")]
        openseat_types::config::DatabaseKind::Postgres => {
            use openseat_store::postgres::{Migrations, PgStore};
            let settings =
                crate::environment::pg_settings(&config.database, crate::check::hub_uid(config))?;
            let store = PgStore::open_with(&settings, state::now_ms(), Migrations::Inspect)
                .await
                .map_err(|e| crate::database::store_refusal(&e))?;
            let facts = store.upgrade_facts().await.map_err(|e| e.to_string());
            store.close().await;
            facts
        }
        #[cfg(not(feature = "postgres"))]
        openseat_types::config::DatabaseKind::Postgres => Err(
            "database.kind is \"postgres\", and this build of the Hub was made without PostgreSQL"
                .to_owned(),
        ),
    }
}

/// Runs `check --upgrade` for a configuration file: the text for standard
/// output, and whether this binary could join and start.
pub async fn run(config_path: &Path) -> (String, bool) {
    let config = match config::load(config_path) {
        Ok(config) => config,
        Err(problem) => return (format!("configuration: INVALID\n  {problem}\n"), false),
    };
    crate::listener::install_crypto_provider();
    let sqlite = matches!(
        config.database.kind,
        openseat_types::config::DatabaseKind::Sqlite
    );
    let binary = this_binary(sqlite);
    match read_facts(&config).await {
        Ok(facts) => {
            let verdict = assess(&binary, &facts);
            (verdict.text, verdict.can_join && verdict.can_start)
        }
        Err(why) => (
            format!(
                "this binary: release {}, serial {}\ndatabase: cannot be read: {why}\nverdict: NOT OK\n",
                binary.release, binary.serial
            ),
            false,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_store::releases::MemberFact;

    fn binary(serial: u32, last: i64) -> Binary {
        Binary {
            release: "2.0.0".to_owned(),
            serial,
            migrations: (1..=last)
                .map(|n| (n, if n > 34 { serial } else { 1 }))
                .collect(),
            alone: false,
        }
    }

    fn member(name: &str, serial: u32) -> MemberFact {
        MemberFact {
            name: name.to_owned(),
            release: format!("1.{serial}.0"),
            serial,
            state: "active".to_owned(),
        }
    }

    fn facts(last: i64, members: Vec<MemberFact>) -> DatabaseFacts {
        DatabaseFacts {
            recorded: (1..=last).map(|n| (n, 1)).collect(),
            members,
        }
    }

    #[test]
    fn a_member_one_serial_away_in_either_direction_lets_it_join() {
        let verdict = assess(
            &binary(5, 36),
            &facts(34, vec![member("a", 4), member("b", 5), member("c", 6)]),
        );
        assert!(verdict.can_join && verdict.can_start, "{}", verdict.text);
        assert!(
            verdict
                .text
                .contains("a start would apply 2: 35 (release serial 5), 36")
        );
        assert!(verdict.text.contains("verdict: OK"));
    }

    #[test]
    fn a_member_two_serials_away_stops_the_join_either_way() {
        let behind = assess(&binary(5, 34), &facts(34, vec![member("old", 3)]));
        assert!(!behind.can_join);
        assert!(behind.text.contains("BEHIND"), "{}", behind.text);
        assert!(behind.text.contains("would NOT join"));
        let ahead = assess(&binary(5, 34), &facts(34, vec![member("new", 7)]));
        assert!(!ahead.can_join);
        assert!(ahead.text.contains("AHEAD"), "{}", ahead.text);
        assert!(ahead.text.contains("verdict: NOT OK"));
    }

    #[test]
    fn a_database_migrated_by_the_next_release_is_served_and_two_ahead_is_not() {
        // This binary has serial 5 and knows 34; the database has 35 from
        // serial 6.
        let mut one_ahead = facts(34, vec![]);
        one_ahead.recorded.push((35, 6));
        let verdict = assess(&binary(5, 34), &one_ahead);
        assert!(verdict.can_start, "{}", verdict.text);
        assert!(verdict.text.contains("35 (release serial 6)"));
        assert!(verdict.text.contains("migrations: none to apply"));

        let mut two_ahead = facts(34, vec![]);
        two_ahead.recorded.push((35, 7));
        let verdict = assess(&binary(5, 34), &two_ahead);
        assert!(!verdict.can_start);
        assert!(verdict.text.contains("TOO NEW"), "{}", verdict.text);
        assert!(verdict.text.contains("the start is refused"));
    }

    #[test]
    fn an_empty_database_is_made_by_the_start() {
        let verdict = assess(&binary(1, 34), &DatabaseFacts::default());
        assert!(verdict.can_join && verdict.can_start);
        assert!(verdict.text.contains("no migrations recorded yet"));
        assert!(verdict.text.contains("a start would apply 34"));
    }

    #[test]
    fn the_rule_alone_keeps_a_second_member_out() {
        let mut one = binary(1, 34);
        one.alone = true;
        let verdict = assess(&one, &facts(34, vec![member("first", 1)]));
        assert!(!verdict.can_join);
        assert!(verdict.text.contains("admits one member only"));
        assert!(assess(&one, &facts(34, vec![])).can_join);
    }
}
