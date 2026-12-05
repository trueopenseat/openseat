//! A description of a database's schema, and a comparison of two.
//!
//! Each implementation describes its own schema from its catalogue; the
//! comparison then says where two differ. Two databases that keep the
//! store's rules have the same tables, columns, indexes, uniqueness rules
//! and references with their actions, by name, in the column types of
//! [`Kind`]. Conditions (CHECK constraints and the predicates of partial
//! indexes) are kept as each database writes them, which differs between
//! dialects; the comparison counts them and does not read them.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// What a column holds, whatever the database calls its type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A 64-bit integer: times, counts, revisions.
    Integer,
    /// A flag. SQLite has no such type and keeps flags in an integer
    /// column, so a flag and an integer are the same kind here.
    Flag,
    Real,
    Text,
    /// Bytes: sealed values, hashes.
    Bytes,
    /// A type the description does not know, as the database names it.
    Other(String),
}

impl Kind {
    fn matches(&self, other: &Kind) -> bool {
        use Kind::{Flag, Integer};
        self == other || matches!((self, other), (Integer, Flag) | (Flag, Integer))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub kind: Kind,
    pub not_null: bool,
}

/// An index made by name. A key part that is an expression, not a column,
/// is [`EXPRESSION`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Index {
    pub columns: Vec<String>,
    pub unique: bool,
    /// The condition of a partial index, as the database writes it.
    pub predicate: Option<String>,
}

/// What a reference does when the row it refers to goes or changes its
/// key, in upper case as SQL writes it: `NO ACTION`, `RESTRICT`,
/// `CASCADE`, `SET NULL` or `SET DEFAULT`.
pub type Action = String;

/// A reference from columns of a table to columns of another.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ForeignKey {
    pub columns: Vec<String>,
    pub table: String,
    pub to: Vec<String>,
    pub on_delete: Action,
    pub on_update: Action,
}

/// The key part of an index that is an expression.
pub const EXPRESSION: &str = "(expression)";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Table {
    /// In the order of the table.
    pub columns: Vec<Column>,
    /// The columns of the primary key, in its order; empty without one.
    pub primary_key: Vec<String>,
    /// The uniqueness rules written in the table, apart from the primary
    /// key: each the columns it covers, in order.
    pub unique: BTreeSet<Vec<String>>,
    /// The indexes made by name, whether or not they are unique.
    pub indexes: BTreeMap<String, Index>,
    pub foreign_keys: BTreeSet<ForeignKey>,
    /// The CHECK constraints, as the database writes them.
    pub checks: Vec<String>,
}

/// The tables of a schema, by name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Schema {
    pub tables: BTreeMap<String, Table>,
}

/// One way in which two schemas differ, for a person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference(pub String);

impl fmt::Display for Difference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where `right` differs from `left`; empty when they are the same.
pub fn differences(left: &Schema, right: &Schema) -> Vec<Difference> {
    let mut found = Vec::new();
    let mut say = |text: String| found.push(Difference(text));
    for (name, table) in &left.tables {
        match right.tables.get(name) {
            None => say(format!("table {name}: only on the left")),
            Some(other) => compare_tables(name, table, other, &mut say),
        }
    }
    for name in right.tables.keys() {
        if !left.tables.contains_key(name) {
            say(format!("table {name}: only on the right"));
        }
    }
    found
}

fn compare_tables(name: &str, left: &Table, right: &Table, say: &mut impl FnMut(String)) {
    let names = |t: &Table| t.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
    if names(left) != names(right) {
        say(format!(
            "table {name}: columns {:?} on the left, {:?} on the right",
            names(left),
            names(right)
        ));
    }
    for column in &left.columns {
        let Some(other) = right.columns.iter().find(|c| c.name == column.name) else {
            continue;
        };
        if !column.kind.matches(&other.kind) {
            say(format!(
                "column {name}.{}: {:?} on the left, {:?} on the right",
                column.name, column.kind, other.kind
            ));
        }
        if column.not_null != other.not_null {
            say(format!(
                "column {name}.{}: NOT NULL {} on the left, {} on the right",
                column.name, column.not_null, other.not_null
            ));
        }
    }
    if left.primary_key != right.primary_key {
        say(format!(
            "table {name}: primary key {:?} on the left, {:?} on the right",
            left.primary_key, right.primary_key
        ));
    }
    for rule in left.unique.difference(&right.unique) {
        say(format!("table {name}: unique {rule:?} only on the left"));
    }
    for rule in right.unique.difference(&left.unique) {
        say(format!("table {name}: unique {rule:?} only on the right"));
    }
    for (index, made) in &left.indexes {
        let Some(other) = right.indexes.get(index) else {
            say(format!("index {index} of {name}: only on the left"));
            continue;
        };
        if made.columns != other.columns {
            say(format!(
                "index {index} of {name}: on {:?} on the left, {:?} on the right",
                made.columns, other.columns
            ));
        }
        if made.unique != other.unique {
            say(format!(
                "index {index} of {name}: unique {} on the left, {} on the right",
                made.unique, other.unique
            ));
        }
        if made.predicate.is_some() != other.predicate.is_some() {
            say(format!(
                "index {index} of {name}: condition {:?} on the left, {:?} on the right",
                made.predicate, other.predicate
            ));
        }
    }
    for index in right.indexes.keys() {
        if !left.indexes.contains_key(index) {
            say(format!("index {index} of {name}: only on the right"));
        }
    }
    for reference in left.foreign_keys.difference(&right.foreign_keys) {
        say(format!(
            "table {name}: reference {reference:?} only on the left"
        ));
    }
    for reference in right.foreign_keys.difference(&left.foreign_keys) {
        say(format!(
            "table {name}: reference {reference:?} only on the right"
        ));
    }
    if left.checks.len() != right.checks.len() {
        say(format!(
            "table {name}: {} CHECK constraints on the left, {} on the right",
            left.checks.len(),
            right.checks.len()
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, kind: Kind) -> Column {
        Column {
            name: name.to_owned(),
            kind,
            not_null: true,
        }
    }

    fn users() -> Schema {
        let mut table = Table {
            columns: vec![
                column("id", Kind::Text),
                column("name", Kind::Text),
                column("disabled", Kind::Integer),
            ],
            primary_key: vec!["id".to_owned()],
            ..Table::default()
        };
        table.unique.insert(vec!["name".to_owned()]);
        table.indexes.insert(
            "users_by_disabled".to_owned(),
            Index {
                columns: vec!["disabled".to_owned(), EXPRESSION.to_owned()],
                unique: false,
                predicate: Some("disabled = 0".to_owned()),
            },
        );
        table.foreign_keys.insert(ForeignKey {
            columns: vec!["id".to_owned()],
            table: "accounts".to_owned(),
            to: vec!["id".to_owned()],
            on_delete: "CASCADE".to_owned(),
            on_update: "NO ACTION".to_owned(),
        });
        table.checks.push("disabled IN (0, 1)".to_owned());
        Schema {
            tables: [("users".to_owned(), table)].into(),
        }
    }

    #[test]
    fn a_schema_is_the_same_as_itself_and_a_flag_as_an_integer() {
        assert_eq!(differences(&users(), &users()), []);
        // A flag is an integer, and conditions are not read.
        let mut flags = users();
        let table = flags.tables.get_mut("users").unwrap();
        table.columns[2].kind = Kind::Flag;
        table.checks[0] = "(disabled = ANY (ARRAY[0, 1]))".to_owned();
        table
            .indexes
            .get_mut("users_by_disabled")
            .unwrap()
            .predicate = Some("(disabled = 0)".to_owned());
        assert_eq!(differences(&users(), &flags), []);
        assert_eq!(differences(&flags, &users()), []);
    }

    #[test]
    fn each_difference_is_named() {
        let mut other = users();
        let table = other.tables.get_mut("users").unwrap();
        table.columns[1].kind = Kind::Bytes;
        table.columns[0].not_null = false;
        table.unique.clear();
        table
            .unique
            .insert(vec!["name".to_owned(), "id".to_owned()]);
        table
            .indexes
            .get_mut("users_by_disabled")
            .unwrap()
            .predicate = None;
        let mut reference = table.foreign_keys.pop_first().unwrap();
        reference.on_delete = "SET NULL".to_owned();
        table.foreign_keys.insert(reference);
        table.checks.clear();
        table.columns.push(column("extra", Kind::Real));
        other.tables.insert("spaces".to_owned(), Table::default());
        let found: Vec<String> = differences(&users(), &other)
            .into_iter()
            .map(|d| d.0)
            .collect();
        assert_eq!(
            found,
            [
                "table users: columns [\"id\", \"name\", \"disabled\"] on the left, \
                 [\"id\", \"name\", \"disabled\", \"extra\"] on the right",
                "column users.id: NOT NULL true on the left, false on the right",
                "column users.name: Text on the left, Bytes on the right",
                "table users: unique [\"name\"] only on the left",
                "table users: unique [\"name\", \"id\"] only on the right",
                "index users_by_disabled of users: condition Some(\"disabled = 0\") on the \
                 left, None on the right",
                "table users: reference ForeignKey { columns: [\"id\"], table: \"accounts\", \
                 to: [\"id\"], on_delete: \"CASCADE\", on_update: \"NO ACTION\" } only on \
                 the left",
                "table users: reference ForeignKey { columns: [\"id\"], table: \"accounts\", \
                 to: [\"id\"], on_delete: \"SET NULL\", on_update: \"NO ACTION\" } only on \
                 the right",
                "table users: 1 CHECK constraints on the left, 0 on the right",
                "table spaces: only on the right",
            ]
        );
    }
}
