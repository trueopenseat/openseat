//! The description of the SQLite schema, for comparison with another
//! database's (see [`crate::conformance::schema`]).

use super::{SqliteStore, map_error};
use crate::conformance::schema::{Column, EXPRESSION, ForeignKey, Index, Kind, Schema, Table};
use crate::repo::StoreResult;
use sqlx::SqlitePool;
use std::collections::BTreeMap;

/// The kind of a column by SQLite's rules for the affinity of a declared
/// type.
fn kind(declared: &str) -> Kind {
    let upper = declared.to_ascii_uppercase();
    let has = |part: &str| upper.contains(part);
    if has("INT") {
        Kind::Integer
    } else if has("CHAR") || has("CLOB") || has("TEXT") {
        Kind::Text
    } else if has("BLOB") {
        Kind::Bytes
    } else if has("REAL") || has("FLOA") || has("DOUB") {
        Kind::Real
    } else {
        Kind::Other(declared.to_owned())
    }
}

/// The texts in parentheses that follow the word `CHECK` in a table's
/// definition, outside quotes.
fn checks(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut found = Vec::new();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if matches!(b, b'\'' | b'"' | b'`') {
            quote = Some(b);
            i += 1;
            continue;
        }
        let word = i + 5 <= bytes.len() && bytes[i..i + 5].eq_ignore_ascii_case(b"CHECK");
        let alone = (i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_')
            && bytes
                .get(i + 5)
                .is_none_or(|c| !c.is_ascii_alphanumeric() && *c != b'_');
        if !(word && alone) {
            i += 1;
            continue;
        }
        let mut j = i + 5;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if bytes.get(j) != Some(&b'(') {
            i = j;
            continue;
        }
        let (start, mut depth, mut inner) = (j + 1, 0usize, None::<u8>);
        let mut k = j;
        while k < bytes.len() {
            let c = bytes[k];
            match inner {
                Some(q) if c == q => inner = None,
                Some(_) => {}
                None if matches!(c, b'\'' | b'"' | b'`') => inner = Some(c),
                None if c == b'(' => depth += 1,
                None if c == b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                None => {}
            }
            k += 1;
        }
        found.push(sql[start..k.min(sql.len())].trim().to_owned());
        i = k + 1;
    }
    found
}

/// The condition of a partial index: what follows `WHERE` after the
/// parenthesis that closes its key.
fn predicate(sql: &str) -> Option<String> {
    let open = sql.find('(')?;
    let mut depth = 0usize;
    for (at, c) in sql[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    let rest = sql[open + at + 1..].trim_start();
                    let head = rest.get(..5)?;
                    return head
                        .eq_ignore_ascii_case("WHERE")
                        .then(|| rest[5..].trim().to_owned());
                }
            }
            _ => {}
        }
    }
    None
}

async fn table(pool: &SqlitePool, name: &str) -> StoreResult<Table> {
    let rows: Vec<(String, String, i64, i64)> =
        sqlx::query_as("SELECT name, type, \"notnull\", pk FROM pragma_table_info(?) ORDER BY cid")
            .bind(name)
            .fetch_all(pool)
            .await
            .map_err(map_error)?;
    let mut key: Vec<(i64, String)> = rows
        .iter()
        .filter(|(_, _, _, pk)| *pk > 0)
        .map(|(column, _, _, pk)| (*pk, column.clone()))
        .collect();
    key.sort();
    let mut table = Table {
        columns: rows
            .iter()
            .map(|(column, declared, not_null, _)| Column {
                name: column.clone(),
                kind: kind(declared),
                not_null: *not_null != 0,
            })
            .collect(),
        primary_key: key.into_iter().map(|(_, column)| column).collect(),
        ..Table::default()
    };
    let indexes: Vec<(String, i64, String, i64)> = sqlx::query_as(
        "SELECT name, \"unique\", origin, partial FROM pragma_index_list(?) ORDER BY name",
    )
    .bind(name)
    .fetch_all(pool)
    .await
    .map_err(map_error)?;
    for (index, unique, origin, partial) in indexes {
        let parts: Vec<Option<String>> =
            sqlx::query_scalar("SELECT name FROM pragma_index_info(?) ORDER BY seqno")
                .bind(&index)
                .fetch_all(pool)
                .await
                .map_err(map_error)?;
        let columns: Vec<String> = parts
            .into_iter()
            .map(|part| part.unwrap_or_else(|| EXPRESSION.to_owned()))
            .collect();
        match origin.as_str() {
            // The primary key's own index: the key is read above.
            "pk" => {}
            "u" => {
                table.unique.insert(columns);
            }
            _ => {
                let sql: Option<String> = if partial != 0 {
                    sqlx::query_scalar(
                        "SELECT sql FROM sqlite_schema WHERE type = 'index' AND name = ?",
                    )
                    .bind(&index)
                    .fetch_optional(pool)
                    .await
                    .map_err(map_error)?
                    .flatten()
                } else {
                    None
                };
                table.indexes.insert(
                    index,
                    Index {
                        columns,
                        unique: unique != 0,
                        // A partial index whose text cannot be read still
                        // counts as partial.
                        predicate: (partial != 0)
                            .then(|| sql.as_deref().and_then(predicate).unwrap_or_default()),
                    },
                );
            }
        }
    }
    let references: Vec<(i64, String, String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT id, \"table\", \"from\", \"to\", on_update, on_delete
         FROM pragma_foreign_key_list(?) ORDER BY id, seq",
    )
    .bind(name)
    .fetch_all(pool)
    .await
    .map_err(map_error)?;
    let mut by_id: BTreeMap<i64, ForeignKey> = BTreeMap::new();
    for (id, parent, from, to, on_update, on_delete) in references {
        let reference = by_id.entry(id).or_insert_with(|| ForeignKey {
            columns: Vec::new(),
            table: parent,
            to: Vec::new(),
            on_delete: on_delete.to_ascii_uppercase(),
            on_update: on_update.to_ascii_uppercase(),
        });
        reference.columns.push(from);
        // Empty when the reference names no columns: the parent's key.
        reference.to.push(to.unwrap_or_default());
    }
    table.foreign_keys = by_id.into_values().collect();
    let sql: Option<String> =
        sqlx::query_scalar("SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?")
            .bind(name)
            .fetch_optional(pool)
            .await
            .map_err(map_error)?
            .flatten();
    table.checks = sql.as_deref().map(checks).unwrap_or_default();
    Ok(table)
}

impl SqliteStore {
    /// The tables, columns, indexes and uniqueness rules of the database,
    /// read from its catalogue. SQLite's own tables are left out.
    pub async fn schema(&self) -> StoreResult<Schema> {
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_schema
             WHERE type = 'table' AND substr(name, 1, 7) <> 'sqlite_'
             ORDER BY name",
        )
        .fetch_all(&self.readers)
        .await
        .map_err(map_error)?;
        let mut schema = Schema::default();
        for name in names {
            let described = table(&self.readers, &name).await?;
            schema.tables.insert(name, described);
        }
        // A reference that names no columns refers to the parent's key.
        let keys: BTreeMap<String, Vec<String>> = schema
            .tables
            .iter()
            .map(|(name, t)| (name.clone(), t.primary_key.clone()))
            .collect();
        for described in schema.tables.values_mut() {
            let references = std::mem::take(&mut described.foreign_keys);
            for mut reference in references {
                if reference.to.iter().any(String::is_empty)
                    && let Some(key) = keys.get(&reference.table)
                {
                    reference.to.clone_from(key);
                }
                described.foreign_keys.insert(reference);
            }
        }
        Ok(schema)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_and_conditions_are_read_from_the_text() {
        assert_eq!(
            checks(
                "CREATE TABLE t (a INTEGER CHECK (a IN (0, 1)), b TEXT DEFAULT 'check (x)',
                 checked INTEGER, CONSTRAINT c check(b <> ')'))"
            ),
            ["a IN (0, 1)", "b <> ')'"]
        );
        assert_eq!(
            predicate("CREATE INDEX i ON t (a, lower(b)) WHERE a IS NOT NULL"),
            Some("a IS NOT NULL".to_owned())
        );
        assert_eq!(predicate("CREATE INDEX i ON t (a)"), None);
    }
}
