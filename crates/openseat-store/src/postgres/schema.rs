//! The description of the Postgres schema, read from its catalogue, for
//! comparison with SQLite's (see [`crate::conformance::schema`]).
//!
//! What the description has no field for is not read: the collation of a
//! text other than `"C"` makes its kind `Other`, so that it differs; a
//! unique key's `NULLS NOT DISTINCT` is not described.

use super::{PgStore, map_error};
use crate::conformance::schema::{Column, EXPRESSION, ForeignKey, Index, Kind, Schema, Table};
use crate::repo::StoreResult;
use sqlx::postgres::PgConnection;

const TABLES: &str = "SELECT c.oid::bigint, c.relname::text FROM pg_class c
    WHERE c.relnamespace = (SELECT oid FROM pg_namespace WHERE nspname = current_schema())
      AND c.relkind = 'r'
    ORDER BY c.relname";

const COLUMNS: &str = "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod),
        a.attnotnull, pg_get_expr(d.adbin, d.adrelid), co.collname::text
    FROM pg_attribute a
    LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
    LEFT JOIN pg_collation co ON co.oid = a.attcollation AND a.attcollation <> 0
    WHERE a.attrelid = $1::bigint::oid AND a.attnum > 0 AND NOT a.attisdropped
    ORDER BY a.attnum";

/// The constraints of a table: kind, columns, the table and columns a
/// reference names, its actions, and its text.
const CONSTRAINTS: &str = "SELECT con.contype::text,
        ARRAY(SELECT a.attname::text FROM unnest(con.conkey) WITH ORDINALITY k(n, ord)
              JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.n
              ORDER BY k.ord),
        (SELECT relname::text FROM pg_class WHERE oid = con.confrelid),
        ARRAY(SELECT a.attname::text FROM unnest(con.confkey) WITH ORDINALITY k(n, ord)
              JOIN pg_attribute a ON a.attrelid = con.confrelid AND a.attnum = k.n
              ORDER BY k.ord),
        con.confdeltype::text, con.confupdtype::text, pg_get_constraintdef(con.oid)
    FROM pg_constraint con
    WHERE con.conrelid = $1::bigint::oid AND con.contype IN ('p', 'u', 'f', 'c')
    ORDER BY con.conname";

/// The indexes that no constraint made.
const INDEXES: &str = "SELECT i.relname::text, ix.indisunique,
        ARRAY(SELECT a.attname::text FROM unnest(ix.indkey::int2[]) WITH ORDINALITY k(n, ord)
              LEFT JOIN pg_attribute a ON a.attrelid = ix.indrelid AND a.attnum = k.n
              ORDER BY k.ord),
        pg_get_expr(ix.indpred, ix.indrelid)
    FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid
    WHERE ix.indrelid = $1::bigint::oid
      AND NOT EXISTS (SELECT 1 FROM pg_constraint con
                      WHERE con.conindid = ix.indexrelid AND con.conrelid = ix.indrelid)
    ORDER BY i.relname";

/// The kind of a column by its type, and for a text by its collation.
fn kind(declared: &str, collation: Option<&str>) -> Kind {
    match (declared, collation) {
        ("bigint", _) => Kind::Integer,
        ("boolean", _) => Kind::Flag,
        ("double precision", _) => Kind::Real,
        ("bytea", _) => Kind::Bytes,
        ("text", Some("C")) => Kind::Text,
        ("text", Some(other)) => Kind::Other(format!("text collate {other}")),
        (other, _) => Kind::Other(other.to_owned()),
    }
}

/// A reference's action by its code in `pg_constraint`.
fn action(code: &str) -> String {
    match code {
        "a" => "NO ACTION",
        "r" => "RESTRICT",
        "c" => "CASCADE",
        "n" => "SET NULL",
        "d" => "SET DEFAULT",
        _ => code,
    }
    .to_owned()
}

/// The condition of a CHECK from its definition, `CHECK (…)`.
fn check_condition(definition: &str) -> String {
    let text = definition.trim();
    let text = text.strip_suffix(" NOT VALID").unwrap_or(text);
    text.strip_prefix("CHECK ")
        .unwrap_or(text)
        .trim()
        .to_owned()
}

/// A column: name, type, NOT NULL, default, collation.
type ColumnRow = (String, String, bool, Option<String>, Option<String>);

/// An index: name, unique, columns (`None` for an expression), predicate.
type IndexRow = (String, bool, Vec<Option<String>>, Option<String>);

type ConstraintRow = (
    String,
    Vec<String>,
    Option<String>,
    Vec<String>,
    String,
    String,
    String,
);

async fn table(conn: &mut PgConnection, oid: i64) -> StoreResult<Table> {
    let columns: Vec<ColumnRow> = sqlx::query_as(COLUMNS)
        .bind(oid)
        .fetch_all(&mut *conn)
        .await
        .map_err(map_error)?;
    let mut table = Table {
        columns: columns
            .into_iter()
            .map(|(name, declared, not_null, default, collation)| Column {
                name,
                kind: kind(&declared, collation.as_deref()),
                not_null,
                default,
            })
            .collect(),
        ..Table::default()
    };
    let constraints: Vec<ConstraintRow> = sqlx::query_as(CONSTRAINTS)
        .bind(oid)
        .fetch_all(&mut *conn)
        .await
        .map_err(map_error)?;
    for (kind, columns, parent, to, on_delete, on_update, definition) in constraints {
        match kind.as_str() {
            "p" => table.primary_key = columns,
            "u" => {
                table.unique.insert(columns);
            }
            "f" => {
                table.foreign_keys.insert(ForeignKey {
                    columns,
                    table: parent.unwrap_or_default(),
                    to,
                    on_delete: action(&on_delete),
                    on_update: action(&on_update),
                });
            }
            _ => table.checks.push(check_condition(&definition)),
        }
    }
    let indexes: Vec<IndexRow> = sqlx::query_as(INDEXES)
        .bind(oid)
        .fetch_all(&mut *conn)
        .await
        .map_err(map_error)?;
    for (name, unique, columns, predicate) in indexes {
        table.indexes.insert(
            name,
            Index {
                columns: columns
                    .into_iter()
                    .map(|c| c.unwrap_or_else(|| EXPRESSION.to_owned()))
                    .collect(),
                unique,
                predicate,
            },
        );
    }
    Ok(table)
}

impl PgStore {
    /// The tables, columns, indexes, keys, references and CHECKs of the
    /// schema, read from the catalogue.
    pub async fn schema(&self) -> StoreResult<Schema> {
        let mut conn = self.connection().await?;
        let tables: Vec<(i64, String)> = sqlx::query_as(TABLES)
            .fetch_all(&mut *conn)
            .await
            .map_err(map_error)?;
        let mut schema = Schema::default();
        for (oid, name) in tables {
            let described = table(&mut conn, oid).await?;
            schema.tables.insert(name, described);
        }
        Ok(schema)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_and_conditions_are_read() {
        assert_eq!(kind("bigint", None), Kind::Integer);
        assert_eq!(kind("boolean", None), Kind::Flag);
        assert_eq!(kind("text", Some("C")), Kind::Text);
        assert_eq!(
            kind("text", Some("default")),
            Kind::Other("text collate default".to_owned())
        );
        assert_eq!(
            check_condition("CHECK ((\"only\" = 1))"),
            "((\"only\" = 1))"
        );
        assert_eq!(action("c"), "CASCADE");
    }
}
