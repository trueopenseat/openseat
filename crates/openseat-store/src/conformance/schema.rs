//! A description of a database's schema, and a comparison of two.
//!
//! Each implementation describes its own schema from its catalogue; the
//! comparison then says where two differ. Two databases that keep the
//! store's rules have the same tables, columns with their defaults,
//! indexes with their conditions, uniqueness rules, references with their
//! actions and CHECK constraints, by name, in the column types of
//! [`Kind`].
//!
//! Conditions and defaults are kept as each database writes them, and
//! compared in their [`normal`] form, so that two spellings of one rule
//! compare equal and two rules do not.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// What a column holds, whatever the database calls its type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A 64-bit integer: times, counts, revisions.
    Integer,
    /// A flag: a boolean, or on SQLite one of
    /// [`crate::model::FLAG_COLUMNS`].
    Flag,
    Real,
    Text,
    /// Bytes: sealed values, hashes.
    Bytes,
    /// A type the description does not know, as the database names it.
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub kind: Kind,
    pub not_null: bool,
    /// The default, as the database writes it; `None` without one.
    pub default: Option<String>,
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
    /// The CHECK constraints, as the database writes them. A flag's own
    /// rule (that it holds 0 or 1) is part of its kind, and not here.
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

/// The flags of a table, by column name.
fn flags(table: &Table) -> BTreeSet<String> {
    table
        .columns
        .iter()
        .filter(|c| c.kind == Kind::Flag)
        .map(|c| c.name.clone())
        .collect()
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
    // A flag on either side reads its conditions as a flag's: a column of
    // another kind is said once, as such.
    let both: BTreeSet<String> = flags(left).union(&flags(right)).cloned().collect();
    for column in &left.columns {
        let Some(other) = right.columns.iter().find(|c| c.name == column.name) else {
            continue;
        };
        if column.kind != other.kind {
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
        let flag = both.contains(&column.name);
        let default = |c: &Column| c.default.as_deref().map(|d| normal_default(d, flag));
        if default(column) != default(other) {
            say(format!(
                "column {name}.{}: default {:?} on the left, {:?} on the right",
                column.name, column.default, other.default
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
        let left_condition = made.predicate.as_deref().map(|p| normal(p, &both));
        let right_condition = other.predicate.as_deref().map(|p| normal(p, &both));
        if left_condition != right_condition {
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
    let checks = |t: &Table, flags: &BTreeSet<String>| {
        let mut all: Vec<String> = t.checks.iter().map(|c| normal(c, flags)).collect();
        all.sort();
        all
    };
    let (left_checks, right_checks) = (checks(left, &both), checks(right, &both));
    for check in &left_checks {
        if !right_checks.contains(check) {
            say(format!("table {name}: CHECK ({check}) only on the left"));
        }
    }
    for check in &right_checks {
        if !left_checks.contains(check) {
            say(format!("table {name}: CHECK ({check}) only on the right"));
        }
    }
}

/// The normal form of a column's default: as [`normal`], and on a flag
/// `false` or `true` for 0 or 1.
pub fn normal_default(default: &str, flag: bool) -> String {
    let text = normal(default, &BTreeSet::new());
    match text.as_str() {
        "0" | "false" if flag => "false".to_owned(),
        "1" | "true" if flag => "true".to_owned(),
        _ => text,
    }
}

/// The normal form of a condition: a CHECK constraint, the predicate of a
/// partial index, or a default. Two databases' spellings of one rule have
/// the same normal form:
///
/// * keywords and names in lower case, names without their quotes
///   (`"only"` is `only`); text in single quotes kept as it is;
/// * one space between words, none inside parentheses, one after a comma;
/// * a cast dropped (`'request'::text` is `'request'`);
/// * only the parentheses the order of operations needs: `((a = 1))` is
///   `a = 1`, and `(a IS NULL) = (b IS NULL)` keeps its own;
/// * `x = ANY (ARRAY[a, b])` is `x IN (a, b)`, and `!=` is `<>`;
/// * on a flag of `flags`, `f = 1` and `f = true` are `f`, and `f = 0` and
///   `f = false` are `NOT f` (written `not f`).
///
/// A text this grammar does not read keeps its words in lower case with
/// one space between them; it then equals only the same text.
pub fn normal(sql: &str, flags: &BTreeSet<String>) -> String {
    let Some(tokens) = tokens(sql) else {
        return sql
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
    };
    let mut parser = Parser {
        tokens: &tokens,
        at: 0,
    };
    match parser.expression(0) {
        Some(expr) if parser.at == tokens.len() => print(&with_flags(expr, flags), 0),
        _ => tokens.iter().map(Token::text).collect::<Vec<_>>().join(" "),
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    /// A name, a keyword or a number, in lower case.
    Word(String),
    /// Text in single quotes, with its quotes.
    Quoted(String),
    /// An operator or a mark: `(`, `)`, `,`, `[`, `]`, `::`, `=`, `<>`, …
    Mark(String),
}

impl Token {
    fn text(&self) -> String {
        match self {
            Token::Word(w) | Token::Quoted(w) | Token::Mark(w) => w.clone(),
        }
    }

    fn is(&self, word: &str) -> bool {
        matches!(self, Token::Word(w) | Token::Mark(w) if w == word)
    }
}

/// The tokens of a condition; `None` for a text with an open quote.
fn tokens(sql: &str) -> Option<Vec<Token>> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '\'' {
            // Text, with '' for a quote inside it.
            let mut text = String::from("'");
            i += 1;
            loop {
                let &d = chars.get(i)?;
                text.push(d);
                i += 1;
                if d == '\'' {
                    if chars.get(i) == Some(&'\'') {
                        text.push('\'');
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            out.push(Token::Quoted(text));
        } else if c == '"' || c == '`' {
            let end = chars[i + 1..].iter().position(|&d| d == c)? + i + 1;
            let name: String = chars[i + 1..end].iter().collect();
            out.push(Token::Word(name.to_lowercase()));
            i = end + 1;
        } else if c.is_alphanumeric()
            || c == '_'
            || (c == '.' && chars.get(i + 1).is_some_and(char::is_ascii_digit))
        {
            let start = i;
            while i < chars.len()
                && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '.')
            {
                i += 1;
            }
            out.push(Token::Word(
                chars[start..i].iter().collect::<String>().to_lowercase(),
            ));
        } else {
            let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
            let (mark, width) = match two.as_str() {
                "::" | "<>" | "<=" | ">=" | "||" => (two, 2),
                "!=" => ("<>".to_owned(), 2),
                _ => (c.to_string(), 1),
            };
            i += width;
            out.push(Token::Mark(mark));
        }
    }
    Some(out)
}

#[derive(Clone, Debug, PartialEq)]
enum Expr {
    /// A name, a number, text in quotes, `true`, `false` or `null`.
    Atom(String),
    Call(String, Vec<Expr>),
    Array(Vec<Expr>),
    Not(Box<Expr>),
    Negative(Box<Expr>),
    Binary(String, Box<Expr>, Box<Expr>),
    /// `x IS NULL`, or with `true` `x IS NOT NULL`.
    IsNull(Box<Expr>, bool),
    /// `x IN (…)`, or with `true` `x NOT IN (…)`.
    In(Box<Expr>, Vec<Expr>, bool),
}

const OR: u8 = 1;
const AND: u8 = 2;
const NOT: u8 = 3;
const COMPARE: u8 = 4;
const CONCAT: u8 = 5;
const ADD: u8 = 6;
const MULTIPLY: u8 = 7;
const PREFIX: u8 = 8;
const ATOM: u8 = 9;

fn binding(op: &str) -> Option<u8> {
    Some(match op {
        "or" => OR,
        "and" => AND,
        "=" | "<>" | "<" | ">" | "<=" | ">=" | "is" | "in" | "not" | "like" => COMPARE,
        "||" => CONCAT,
        "+" | "-" => ADD,
        "*" | "/" | "%" => MULTIPLY,
        _ => return None,
    })
}

struct Parser<'a> {
    tokens: &'a [Token],
    at: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    fn take(&mut self, word: &str) -> bool {
        let found = self.peek().is_some_and(|t| t.is(word));
        if found {
            self.at += 1;
        }
        found
    }

    /// An expression whose operators bind tighter than `above`.
    fn expression(&mut self, above: u8) -> Option<Expr> {
        let mut left = self.prefix()?;
        while let Some(op) = self.peek().map(Token::text) {
            let Some(power) = binding(&op) else { break };
            if power <= above {
                break;
            }
            self.at += 1;
            left = match op.as_str() {
                "is" => {
                    let negated = self.take("not");
                    if !self.take("null") {
                        return None;
                    }
                    Expr::IsNull(Box::new(left), negated)
                }
                "not" => {
                    if !self.take("in") {
                        return None;
                    }
                    Expr::In(Box::new(left), self.list()?, true)
                }
                "in" => Expr::In(Box::new(left), self.list()?, false),
                _ => {
                    // Comparisons do not chain; the others group to the
                    // left.
                    let right = self.expression(power)?;
                    Expr::Binary(op, Box::new(left), Box::new(right))
                }
            };
        }
        Some(left)
    }

    /// `( a, b, … )`.
    fn list(&mut self) -> Option<Vec<Expr>> {
        if !self.take("(") {
            return None;
        }
        self.items(")")
    }

    /// Items up to `close`, which is taken.
    fn items(&mut self, close: &str) -> Option<Vec<Expr>> {
        let mut items = Vec::new();
        if self.take(close) {
            return Some(items);
        }
        loop {
            items.push(self.expression(0)?);
            if self.take(close) {
                return Some(items);
            }
            if !self.take(",") {
                return None;
            }
        }
    }

    fn prefix(&mut self) -> Option<Expr> {
        let token = self.peek()?.clone();
        self.at += 1;
        let expr = match token {
            Token::Mark(m) if m == "(" => {
                let inner = self.expression(0)?;
                if !self.take(")") {
                    return None;
                }
                inner
            }
            Token::Mark(m) if m == "-" => Expr::Negative(Box::new(self.expression(PREFIX)?)),
            Token::Mark(_) => return None,
            Token::Word(w) if w == "not" => Expr::Not(Box::new(self.expression(NOT)?)),
            Token::Word(w) if w == "array" && self.take("[") => Expr::Array(self.items("]")?),
            Token::Word(w) if self.peek().is_some_and(|t| t.is("(")) => {
                self.at += 1;
                Expr::Call(w, self.items(")")?)
            }
            Token::Word(w) | Token::Quoted(w) => Expr::Atom(w),
        };
        self.casts();
        Some(expr)
    }

    /// Drops casts: `::text`, `::character varying(64)`, `::text[]`.
    fn casts(&mut self) {
        while self.take("::") {
            self.at += 1;
            while self.peek().is_some_and(|t| {
                ["varying", "precision", "with", "without", "time", "zone"]
                    .iter()
                    .any(|w| t.is(w))
            }) {
                self.at += 1;
            }
            if self.peek().is_some_and(|t| t.is("(")) {
                while self.peek().is_some_and(|t| !t.is(")")) {
                    self.at += 1;
                }
                self.at += 1;
            }
            while self.take("[") {
                self.take("]");
            }
        }
    }
}

/// `x = ANY (ARRAY[…])` as `x IN (…)`, and a flag compared with 0 or 1
/// as the flag or its negation, throughout.
fn with_flags(expr: Expr, flags: &BTreeSet<String>) -> Expr {
    let again = |e: Box<Expr>| Box::new(with_flags(*e, flags));
    match expr {
        Expr::Binary(op, left, right) => {
            let (left, right) = (with_flags(*left, flags), with_flags(*right, flags));
            if op == "="
                && let Expr::Call(any, items) = &right
                && any == "any"
                && let [Expr::Array(items)] = items.as_slice()
            {
                return Expr::In(Box::new(left), items.clone(), false);
            }
            if let Expr::Atom(name) = &left
                && flags.contains(name)
                && let Expr::Atom(value) = &right
                && (op == "=" || op == "<>")
            {
                let set = match value.as_str() {
                    "1" | "true" => Some(true),
                    "0" | "false" => Some(false),
                    _ => None,
                };
                if let Some(set) = set {
                    let flag = Expr::Atom(name.clone());
                    return if set == (op == "=") {
                        flag
                    } else {
                        Expr::Not(Box::new(flag))
                    };
                }
            }
            Expr::Binary(op, Box::new(left), Box::new(right))
        }
        Expr::Not(inner) => Expr::Not(again(inner)),
        Expr::Negative(inner) => Expr::Negative(again(inner)),
        Expr::IsNull(inner, negated) => Expr::IsNull(again(inner), negated),
        Expr::In(inner, items, negated) => Expr::In(
            again(inner),
            items.into_iter().map(|e| with_flags(e, flags)).collect(),
            negated,
        ),
        Expr::Call(name, args) => Expr::Call(
            name,
            args.into_iter().map(|e| with_flags(e, flags)).collect(),
        ),
        Expr::Array(items) => {
            Expr::Array(items.into_iter().map(|e| with_flags(e, flags)).collect())
        }
        Expr::Atom(_) => expr,
    }
}

fn power(expr: &Expr) -> u8 {
    match expr {
        Expr::Atom(_) | Expr::Call(..) | Expr::Array(_) => ATOM,
        Expr::Negative(_) => PREFIX,
        Expr::Not(_) => NOT,
        Expr::IsNull(..) | Expr::In(..) => COMPARE,
        Expr::Binary(op, ..) => binding(op).unwrap_or(ATOM),
    }
}

/// The text of `expr`, in parentheses when it binds no tighter than
/// `above` needs.
fn print(expr: &Expr, above: u8) -> String {
    let list = |items: &[Expr]| {
        items
            .iter()
            .map(|e| print(e, 0))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let text = match expr {
        Expr::Atom(a) => a.clone(),
        Expr::Call(name, args) => format!("{name}({})", list(args)),
        Expr::Array(items) => format!("array[{}]", list(items)),
        Expr::Not(inner) => format!("not {}", print(inner, NOT - 1)),
        Expr::Negative(inner) => format!("-{}", print(inner, PREFIX)),
        Expr::IsNull(inner, negated) => format!(
            "{} is {}null",
            print(inner, COMPARE),
            if *negated { "not " } else { "" }
        ),
        Expr::In(inner, items, negated) => format!(
            "{} {}in ({})",
            print(inner, COMPARE),
            if *negated { "not " } else { "" },
            list(items)
        ),
        Expr::Binary(op, left, right) => {
            let power = binding(op).unwrap_or(ATOM);
            // A comparison does not chain, so both sides of it need
            // parentheses at its own level; the others group to the left.
            let left_above = if power == COMPARE { power } else { power - 1 };
            format!("{} {op} {}", print(left, left_above), print(right, power))
        }
    };
    if power(expr) <= above {
        format!("({text})")
    } else {
        text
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
            default: None,
        }
    }

    fn users() -> Schema {
        let mut table = Table {
            columns: vec![
                column("id", Kind::Text),
                column("name", Kind::Text),
                Column {
                    default: Some("0".to_owned()),
                    ..column("disabled", Kind::Flag)
                },
                Column {
                    default: Some("'hub'".to_owned()),
                    ..column("form", Kind::Text)
                },
            ],
            primary_key: vec!["id".to_owned()],
            ..Table::default()
        };
        table.unique.insert(vec!["name".to_owned()]);
        table.indexes.insert(
            "users_enabled".to_owned(),
            Index {
                columns: vec!["name".to_owned(), EXPRESSION.to_owned()],
                unique: false,
                predicate: Some("disabled = 0 AND form <> ''".to_owned()),
            },
        );
        table.foreign_keys.insert(ForeignKey {
            columns: vec!["id".to_owned()],
            table: "accounts".to_owned(),
            to: vec!["id".to_owned()],
            on_delete: "CASCADE".to_owned(),
            on_update: "NO ACTION".to_owned(),
        });
        table
            .checks
            .push("(form IS NULL) = (name IS NULL)".to_owned());
        table.checks.push("form IN ('hub', 'connect')".to_owned());
        Schema {
            tables: [("users".to_owned(), table)].into(),
        }
    }

    /// The same table as Postgres writes it.
    fn as_postgres() -> Schema {
        let mut other = users();
        let table = other.tables.get_mut("users").unwrap();
        table.columns[2].default = Some("false".to_owned());
        table.columns[3].default = Some("'hub'::text".to_owned());
        table.indexes.get_mut("users_enabled").unwrap().predicate =
            Some("((NOT disabled) AND (form <> ''::text))".to_owned());
        table.checks = vec![
            "(form = ANY (ARRAY['hub'::text, 'connect'::text]))".to_owned(),
            "(((form IS NULL)) = (name IS NULL))".to_owned(),
        ];
        other
    }

    #[test]
    fn a_schema_is_the_same_as_itself_and_as_postgres_writes_it() {
        assert_eq!(differences(&users(), &users()), []);
        assert_eq!(differences(&users(), &as_postgres()), []);
        assert_eq!(differences(&as_postgres(), &users()), []);
    }

    #[test]
    fn a_flag_is_not_an_integer() {
        let mut integers = users();
        integers.tables.get_mut("users").unwrap().columns[2].kind = Kind::Integer;
        let found: Vec<String> = differences(&users(), &integers)
            .into_iter()
            .map(|d| d.0)
            .collect();
        assert_eq!(
            found,
            ["column users.disabled: Flag on the left, Integer on the right"]
        );
    }

    #[test]
    fn conditions_and_defaults_are_read() {
        let mut other = as_postgres();
        let table = other.tables.get_mut("users").unwrap();
        table.columns[2].default = Some("true".to_owned());
        table.columns[3].default = Some("'connect'::text".to_owned());
        table.indexes.get_mut("users_enabled").unwrap().predicate =
            Some("(disabled AND (form <> ''::text))".to_owned());
        table.checks[0] = "(form = ANY (ARRAY['hub'::text]))".to_owned();
        let found: Vec<String> = differences(&users(), &other)
            .into_iter()
            .map(|d| d.0)
            .collect();
        assert_eq!(
            found,
            [
                "column users.disabled: default Some(\"0\") on the left, Some(\"true\") on the \
                 right",
                "column users.form: default Some(\"'hub'\") on the left, \
                 Some(\"'connect'::text\") on the right",
                "index users_enabled of users: condition Some(\"disabled = 0 AND form <> ''\") \
                 on the left, Some(\"(disabled AND (form <> ''::text))\") on the right",
                "table users: CHECK (form in ('hub', 'connect')) only on the left",
                "table users: CHECK (form in ('hub')) only on the right",
            ]
        );
    }

    #[test]
    fn the_normal_form() {
        let none = BTreeSet::new();
        let flags: BTreeSet<String> = ["fresh".to_owned(), "is_primary".to_owned()].into();
        for (written, expected) in [
            // Case, space and quotes.
            ("A   IS NOT\n NULL", "a is not null"),
            ("\"only\" = 1", "only = 1"),
            ("`only`=1", "only = 1"),
            ("kind = 'Generated  Here'", "kind = 'Generated  Here'"),
            ("v = 'it''s'", "v = 'it''s'"),
            // Casts.
            ("kind = 'generated'::text", "kind = 'generated'"),
            ("v = 'x'::character varying(64)", "v = 'x'"),
            ("v = ANY (ARRAY['a'::text, 'b'::text])", "v in ('a', 'b')"),
            ("0::bigint", "0"),
            // Parentheses.
            ("((a = 1))", "a = 1"),
            ("((a IS NULL) = (b IS NULL))", "(a is null) = (b is null)"),
            (
                "(a = 1) AND ((b <> 2) OR c = 3)",
                "a = 1 and (b <> 2 or c = 3)",
            ),
            ("a = 1 OR b = 2 AND c = 3", "a = 1 or b = 2 and c = 3"),
            ("(a = 1 OR b = 2) AND c = 3", "(a = 1 or b = 2) and c = 3"),
            ("a - (b - c)", "a - (b - c)"),
            ("(a - b) - c", "a - b - c"),
            ("a != b", "a <> b"),
            ("lower( name )", "lower(name)"),
            ("x NOT IN (1,2)", "x not in (1, 2)"),
        ] {
            assert_eq!(normal(written, &none), expected, "{written}");
        }
        for (written, expected) in [
            ("is_primary = 1", "is_primary"),
            ("(is_primary = true)", "is_primary"),
            ("is_primary", "is_primary"),
            ("is_primary = 0", "not is_primary"),
            ("(NOT is_primary)", "not is_primary"),
            ("is_primary <> 1", "not is_primary"),
            ("fresh IN (0, 1)", "fresh in (0, 1)"),
            ("only = 1", "only = 1"),
        ] {
            assert_eq!(normal(written, &flags), expected, "{written}");
        }
        assert_eq!(normal_default("0", true), "false");
        assert_eq!(normal_default("TRUE", true), "true");
        assert_eq!(normal_default("0", false), "0");
        assert_eq!(normal_default("'{}'::text", false), "'{}'");
        // A text the grammar does not read is compared word for word.
        assert_eq!(normal("a  BETWEEN 1 AND", &none), "a between 1 and");
        assert_eq!(normal("a = 'open", &none), "a = 'open");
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
        table.indexes.get_mut("users_enabled").unwrap().predicate = None;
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
                "table users: columns [\"id\", \"name\", \"disabled\", \"form\"] on the left, \
                 [\"id\", \"name\", \"disabled\", \"form\", \"extra\"] on the right",
                "column users.id: NOT NULL true on the left, false on the right",
                "column users.name: Text on the left, Bytes on the right",
                "table users: unique [\"name\"] only on the left",
                "table users: unique [\"name\", \"id\"] only on the right",
                "index users_enabled of users: condition Some(\"disabled = 0 AND form <> ''\") \
                 on the left, None on the right",
                "table users: reference ForeignKey { columns: [\"id\"], table: \"accounts\", \
                 to: [\"id\"], on_delete: \"CASCADE\", on_update: \"NO ACTION\" } only on \
                 the left",
                "table users: reference ForeignKey { columns: [\"id\"], table: \"accounts\", \
                 to: [\"id\"], on_delete: \"SET NULL\", on_update: \"NO ACTION\" } only on \
                 the right",
                "table users: CHECK ((form is null) = (name is null)) only on the left",
                "table users: CHECK (form in ('hub', 'connect')) only on the left",
                "table spaces: only on the right",
            ]
        );
    }
}
