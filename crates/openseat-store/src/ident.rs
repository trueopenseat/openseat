//! The one place where a name is put into SQL text (stage 5, P4).
//!
//! Every value the store sends is a bound parameter, and every statement
//! is a text written in the source. Only a few tools must name a table or
//! a column that is known only at run time (`db copy` and the comparison of
//! schemas); they quote it here, and only a name that cannot need quoting
//! is accepted.

/// `name` in double quotes, if it is a name of the store's own kind:
/// lower-case ASCII letters, digits and `_`, not starting with a digit.
/// `None` for anything else, the empty text included.
pub fn quoted(name: &str) -> Option<String> {
    let mut chars = name.chars();
    let first = chars.next()?;
    let plain = |c: char| c.is_ascii_lowercase() || c == '_';
    if !plain(first) || !chars.all(|c| plain(c) || c.is_ascii_digit()) {
        return None;
    }
    Some(format!("\"{name}\""))
}

/// A statement whose table and column names went through [`quoted`],
/// built here and nowhere else: the copy between databases reads and
/// writes tables by the names of its compiled-in list (P4,
/// [`crate::copy::TABLES`]). Every value is still a bound parameter.
#[derive(Debug)]
pub struct Built(String);

impl Built {
    /// The statement's text.
    pub fn text(&self) -> &str {
        &self.0
    }
}

/// The names, quoted and joined by `, `; `None` if one cannot be quoted.
fn list(names: &[&str]) -> Option<String> {
    let quoted: Option<Vec<String>> = names.iter().map(|n| quoted(n)).collect();
    let quoted = quoted?;
    (!quoted.is_empty()).then(|| quoted.join(", "))
}

/// `SELECT <columns> FROM <table> ORDER BY <key>`, every key column with
/// `NULLS FIRST`, so that both databases give the same order.
pub fn select_ordered(table: &str, columns: &[&str], key: &[&str]) -> Option<Built> {
    let order: Option<Vec<String>> = key
        .iter()
        .map(|k| quoted(k).map(|k| format!("{k} NULLS FIRST")))
        .collect();
    let order = order?;
    if order.is_empty() {
        return None;
    }
    Some(Built(format!(
        "SELECT {} FROM {} ORDER BY {}",
        list(columns)?,
        quoted(table)?,
        order.join(", ")
    )))
}

/// `SELECT count(*) AS n FROM <table>`.
pub fn count_rows(table: &str) -> Option<Built> {
    Some(Built(format!(
        "SELECT count(*) AS n FROM {}",
        quoted(table)?
    )))
}

/// Every value of one column as text, `NULL` where there is none, in the
/// order of `order`. For tests that compare the rows of two schemas.
#[cfg(feature = "testing")]
pub(crate) fn column_as_text(
    kind: crate::DatabaseKind,
    table: &str,
    column: &str,
    order: &[&str],
) -> Option<Built> {
    let (table, column, order) = (quoted(table)?, quoted(column)?, list(order)?);
    // SQLite's `quote` gives every value as text, bytes too.
    let value = match kind {
        crate::DatabaseKind::Sqlite => {
            format!("CASE WHEN {column} IS NULL THEN NULL ELSE quote({column}) END")
        }
        crate::DatabaseKind::Postgres => format!("{column}::text"),
    };
    Some(Built(format!(
        "SELECT {value} AS value FROM {table} ORDER BY {order}"
    )))
}

/// The array types a Postgres insert of [`insert_unnest`] binds.
const ARRAYS: [&str; 5] = [
    "bigint[]",
    "boolean[]",
    "double precision[]",
    "text[]",
    "bytea[]",
];

/// `INSERT INTO <table> (<columns>) SELECT * FROM unnest($1::<type>, …)`
/// for Postgres: one array per column, bound, of one of the [`ARRAYS`]
/// types.
pub fn insert_unnest(table: &str, columns: &[(&str, &str)]) -> Option<Built> {
    let names: Vec<&str> = columns.iter().map(|(name, _)| *name).collect();
    let mut arrays = Vec::with_capacity(columns.len());
    for (n, (_, array)) in columns.iter().enumerate() {
        if !ARRAYS.contains(array) {
            return None;
        }
        arrays.push(format!("${}::{array}", n + 1));
    }
    Some(Built(format!(
        "INSERT INTO {} ({}) SELECT * FROM unnest({})",
        quoted(table)?,
        list(&names)?,
        arrays.join(", ")
    )))
}

/// `INSERT INTO <table> (<columns>) VALUES (?, …)` for SQLite: one bound
/// value per column, in the order of `columns`.
pub fn insert_values(table: &str, columns: &[&str]) -> Option<Built> {
    let marks = vec!["?"; columns.len()].join(", ");
    Some(Built(format!(
        "INSERT INTO {} ({}) VALUES ({marks})",
        quoted(table)?,
        list(columns)?
    )))
}

/// The query of a built statement, on Postgres.
#[cfg(feature = "postgres")]
pub(crate) fn pg(
    built: &Built,
) -> sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(built.0.as_str()))
}

/// The query of a built statement, on SQLite.
pub(crate) fn sqlite(
    built: &Built,
) -> sqlx::query::Query<'_, sqlx::Sqlite, sqlx::sqlite::SqliteArguments> {
    sqlx::query(sqlx::AssertSqlSafe(built.0.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_names_are_quoted() {
        assert_eq!(quoted("users").as_deref(), Some("\"users\""));
        assert_eq!(quoted("only").as_deref(), Some("\"only\""));
        assert_eq!(quoted("_x9").as_deref(), Some("\"_x9\""));
        for refused in [
            "a\"b", "A", "a b", "a;b", "", "9a", "a-b", "é", "a.b", "users\0",
        ] {
            assert_eq!(quoted(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn statements_are_built_from_quoted_names_only() {
        assert_eq!(
            select_ordered("t", &["a", "only"], &["a", "b"])
                .unwrap()
                .text(),
            "SELECT \"a\", \"only\" FROM \"t\" ORDER BY \"a\" NULLS FIRST, \"b\" NULLS FIRST"
        );
        assert_eq!(
            insert_unnest("t", &[("a", "bigint[]"), ("b", "text[]")])
                .unwrap()
                .text(),
            "INSERT INTO \"t\" (\"a\", \"b\") SELECT * FROM unnest($1::bigint[], $2::text[])"
        );
        assert_eq!(
            insert_values("t", &["a", "only"]).unwrap().text(),
            "INSERT INTO \"t\" (\"a\", \"only\") VALUES (?, ?)"
        );
        assert!(insert_values("t", &[]).is_none());
        assert!(insert_values("t", &["a); DROP TABLE x; --"]).is_none());
        assert_eq!(
            count_rows("t").unwrap().text(),
            "SELECT count(*) AS n FROM \"t\""
        );
        assert!(select_ordered("t; DROP", &["a"], &["a"]).is_none());
        assert!(select_ordered("t", &["a\"b"], &["a"]).is_none());
        assert!(select_ordered("t", &["a"], &[]).is_none());
        assert!(select_ordered("t", &[], &["a"]).is_none());
        assert!(insert_unnest("t", &[("a", "text); DROP TABLE x; --")]).is_none());
        assert!(count_rows("T").is_none());
    }
}
