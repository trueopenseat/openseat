//! Parameters of a job (stage 3d): declared in the project file's
//! `[params]` table, checked by the Hub, and delivered to every run as
//! environment variables or as a JSON file the Hub writes.
//!
//! A value is data. It is typed and bounded here, and it reaches a run
//! only through what this module writes: text for a variable, or JSON
//! written by `serde_json`. Neither tool nor shell ever reads it as code,
//! an option or a path.

use crate::error::{Error, ErrorCode, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value as Json;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// The most parameters one project file declares.
pub const MAX_PARAMS: usize = 32;
/// The longest name of a parameter, in characters.
pub const MAX_NAME: usize = 40;
/// The longest string value, in bytes of UTF-8.
pub const MAX_STRING: usize = 1024;
/// The most choices of one parameter.
pub const MAX_CHOICES: usize = 100;
/// The largest integer, and with a minus sign the smallest. R's integers
/// are 32 bits, and `-2147483648` is R's missing value.
pub const MAX_INTEGER: i64 = 2_147_483_647;
/// The file a run gets its values in, at the top of its working copy.
pub const FILE_NAME: &str = ".openseat-params.json";
/// The start of the name of each variable that carries a value.
pub const ENV_PREFIX: &str = "OPENSEAT_PARAM_";

/// The keywords of Python. `papermill` writes `name = value`, so a name
/// must not be one.
const PYTHON_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

/// The reserved words of R.
const R_RESERVED: &[&str] = &[
    "if",
    "else",
    "repeat",
    "while",
    "function",
    "for",
    "next",
    "break",
    "TRUE",
    "FALSE",
    "NULL",
    "Inf",
    "NaN",
    "NA",
    "NA_integer_",
    "NA_real_",
    "NA_character_",
    "NA_complex_",
];

/// Words that R's YAML reader turns into a boolean, in any letter case. A
/// name that is one would not reach a document as itself.
const YAML_BOOLEANS: &[&str] = &["n", "y", "yes", "no", "on", "off", "true", "false"];

/// The longest part of a name a message repeats, in characters.
const MAX_SHOWN_NAME: usize = 64;

/// A name as a message shows it: at most [`MAX_SHOWN_NAME`] characters,
/// escaped, so that a name sent by anyone cannot make a message long or
/// carry a control character.
pub fn shown_name(name: &str) -> String {
    let mut shown: String = name
        .chars()
        .take(MAX_SHOWN_NAME)
        .collect::<String>()
        .escape_default()
        .to_string();
    if name.chars().count() > MAX_SHOWN_NAME {
        shown.push_str("...");
    }
    shown
}

fn invalid(message: String) -> Error {
    Error::new(ErrorCode::ParamsInvalid, message)
}

/// The name of a parameter: a letter, then letters, digits and `_`; at
/// most 40 characters; not a keyword of Python or a reserved word of R,
/// nor a word that R's YAML reader takes for a boolean.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParamName(String);

impl ParamName {
    /// Why `name` cannot be the name of a parameter, or `None` if it can.
    pub fn refused(name: &str) -> Option<&'static str> {
        let mut chars = name.chars();
        let formed = name.len() <= MAX_NAME
            && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !formed {
            return Some(
                "is not a parameter name: a letter, then letters, digits and `_`, at most 40 \
                 characters",
            );
        }
        if PYTHON_KEYWORDS.contains(&name) {
            return Some("is a keyword of Python, which a parameter name must not be");
        }
        if R_RESERVED.contains(&name) {
            return Some("is a reserved word of R, which a parameter name must not be");
        }
        if YAML_BOOLEANS.iter().any(|w| w.eq_ignore_ascii_case(name)) {
            return Some(
                "is a word that R's YAML reader turns into true or false, so a document \
                 would not get it as a name; choose another",
            );
        }
        None
    }

    pub fn parse(name: &str) -> Result<ParamName> {
        match Self::refused(name) {
            Some(why) => Err(invalid(format!("`{}` {why}", shown_name(name)))),
            None => Ok(ParamName(name.to_owned())),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ParamName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for ParamName {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

/// Reads a stored name as it is. The rules of a name are checked where a
/// name comes in, by [`ParamName::parse`] and [`ParamDecls::check`]; a
/// rule added later must not make a stored version unreadable.
impl<'de> Deserialize<'de> for ParamName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer).map(ParamName)
    }
}

/// The longest name of a variant, in characters.
pub const MAX_VARIANT_NAME: usize = 40;

/// The name of a variant (stage 3d): a lower-case letter, then lower-case
/// letters, digits and `-`; at most 40 characters; no `--`, and no `-` at
/// the end. It becomes one segment of an address, like a space's name.
/// The empty name is the default rendering wherever a variant is stored.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VariantName(String);

impl VariantName {
    /// Why `name` cannot be the name of a variant, or `None` if it can.
    pub fn refused(name: &str) -> Option<&'static str> {
        let formed = name.len() <= MAX_VARIANT_NAME
            && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !name.contains("--")
            && !name.ends_with('-');
        (!formed).then_some(
            "is not a variant name: a lower-case letter, then lower-case letters, digits and \
             `-`, at most 40 characters, without `--` and not ending with `-`",
        )
    }

    /// Errors: `variants.invalid`.
    pub fn parse(name: &str) -> Result<VariantName> {
        match Self::refused(name) {
            Some(why) => Err(Error::new(
                ErrorCode::VariantsInvalid,
                format!("`{}` {why}", shown_name(name)),
            )),
            None => Ok(VariantName(name.to_owned())),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for VariantName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for VariantName {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

/// Reads a name as it is. Its rules are checked by
/// [`crate::settings::check_variants`] where settings come in, so that a
/// rule added later leaves stored settings readable.
impl<'de> Deserialize<'de> for VariantName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer).map(VariantName)
    }
}

/// The type of a parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamType {
    String,
    /// A whole number from -2147483647 to 2147483647.
    Integer,
    /// A finite floating-point number.
    Number,
    Boolean,
    /// A calendar date, `YYYY-MM-DD`, delivered as text.
    Date,
}

impl ParamType {
    pub const ALL: [ParamType; 5] = [
        ParamType::String,
        ParamType::Integer,
        ParamType::Number,
        ParamType::Boolean,
        ParamType::Date,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            ParamType::String => "string",
            ParamType::Integer => "integer",
            ParamType::Number => "number",
            ParamType::Boolean => "boolean",
            ParamType::Date => "date",
        }
    }

    pub fn parse(text: &str) -> Option<ParamType> {
        Self::ALL.into_iter().find(|t| t.as_str() == text)
    }

    /// What a value of the type is, for a message.
    const fn described(self) -> &'static str {
        match self {
            ParamType::String => "a string",
            ParamType::Integer => "a whole number from -2147483647 to 2147483647",
            ParamType::Number => "a finite number",
            ParamType::Boolean => "true or false",
            ParamType::Date => "a calendar date written YYYY-MM-DD",
        }
    }

    /// The value of this type that `json` holds. `lenient` also takes text
    /// in the type's form, such as `"7"` for an integer, as a request may
    /// send it. `Err` says what a value of the type is; it never repeats
    /// the value.
    pub fn value_of(self, json: &Json, lenient: bool) -> std::result::Result<ParamValue, String> {
        let wrong = || format!("must be {}", self.described());
        let value = match (self, json) {
            (ParamType::String, Json::String(s)) => ParamValue::String(s.clone()),
            (ParamType::Integer, Json::Number(n)) => {
                ParamValue::Integer(n.as_i64().ok_or_else(wrong)?)
            }
            (ParamType::Integer, Json::String(s)) if lenient => {
                let digits = s.strip_prefix('-').unwrap_or(s);
                if digits.is_empty()
                    || digits.len() > 10
                    || !digits.bytes().all(|b| b.is_ascii_digit())
                {
                    return Err(wrong());
                }
                ParamValue::Integer(s.parse().map_err(|_| wrong())?)
            }
            (ParamType::Number, Json::Number(n)) => {
                ParamValue::Number(n.as_f64().ok_or_else(wrong)?)
            }
            (ParamType::Number, Json::String(s)) if lenient => {
                // Rust reads `inf` and `NaN` too; the check below refuses
                // them.
                let plain = !s.is_empty()
                    && s.len() <= 64
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b));
                if !plain {
                    return Err(wrong());
                }
                ParamValue::Number(s.parse().map_err(|_| wrong())?)
            }
            (ParamType::Boolean, Json::Bool(b)) => ParamValue::Boolean(*b),
            (ParamType::Boolean, Json::String(s)) if lenient && (s == "true" || s == "false") => {
                ParamValue::Boolean(s == "true")
            }
            (ParamType::Date, Json::String(s)) => ParamValue::Date(s.clone()),
            _ => return Err(wrong()),
        };
        value.check()?;
        Ok(value)
    }

    /// The value of this type that a stored JSON value holds, by its
    /// structure only: the limits of a value are checked where it comes
    /// in, so that a limit added later leaves stored values readable.
    fn value_stored(self, json: &Json) -> std::result::Result<ParamValue, String> {
        let wrong = || format!("must be {}", self.described());
        Ok(match (self, json) {
            (ParamType::String, Json::String(s)) => ParamValue::String(s.clone()),
            (ParamType::Integer, Json::Number(n)) => {
                ParamValue::Integer(n.as_i64().ok_or_else(wrong)?)
            }
            (ParamType::Number, Json::Number(n)) => {
                ParamValue::Number(n.as_f64().ok_or_else(wrong)?)
            }
            (ParamType::Boolean, Json::Bool(b)) => ParamValue::Boolean(*b),
            (ParamType::Date, Json::String(s)) => ParamValue::Date(s.clone()),
            _ => return Err(wrong()),
        })
    }

    /// The value of this type that a TOML value of the project file holds.
    /// A date may be a TOML string or a TOML local date; a number may be
    /// written as a TOML integer.
    pub fn value_of_toml(self, value: &toml::Value) -> std::result::Result<ParamValue, String> {
        let wrong = || format!("must be {}", self.described());
        let json = match (self, value) {
            (ParamType::Date, toml::Value::Datetime(d)) => match (&d.date, &d.time, &d.offset) {
                (Some(date), None, None) => Json::String(date.to_string()),
                _ => return Err(wrong()),
            },
            (ParamType::Number, toml::Value::Integer(n)) => {
                // A whole number written without a point is still a number.
                let n = *n as f64;
                serde_json::Number::from_f64(n)
                    .map(Json::Number)
                    .ok_or_else(wrong)?
            }
            (ParamType::Number, toml::Value::Float(f)) => serde_json::Number::from_f64(*f)
                .map(Json::Number)
                .ok_or_else(|| "must be a finite number".to_owned())?,
            (_, toml::Value::String(s)) => Json::String(s.clone()),
            (_, toml::Value::Integer(n)) => Json::from(*n),
            (_, toml::Value::Boolean(b)) => Json::Bool(*b),
            _ => return Err(wrong()),
        };
        self.value_of(&json, false)
    }
}

impl fmt::Display for ParamType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One checked value.
#[derive(Clone, Debug, PartialEq)]
pub enum ParamValue {
    String(String),
    Integer(i64),
    Number(f64),
    Boolean(bool),
    Date(String),
}

// A number is always finite: `check` refuses the rest, and JSON cannot
// hold them. Equality is then total.
impl Eq for ParamValue {}

/// Whether `text` is a calendar date written `YYYY-MM-DD`.
fn is_date(text: &str) -> bool {
    let b = text.as_bytes();
    let formed = b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit());
    // Years 0001 to 9999: R and Python know no year 0.
    formed && &text[..4] != "0000" && text.parse::<jiff::civil::Date>().is_ok()
}

impl ParamValue {
    pub const fn kind(&self) -> ParamType {
        match self {
            ParamValue::String(_) => ParamType::String,
            ParamValue::Integer(_) => ParamType::Integer,
            ParamValue::Number(_) => ParamType::Number,
            ParamValue::Boolean(_) => ParamType::Boolean,
            ParamValue::Date(_) => ParamType::Date,
        }
    }

    /// The limits of a value. `Err` says what a value must be; it never
    /// repeats the value.
    pub fn check(&self) -> std::result::Result<(), String> {
        match self {
            ParamValue::String(s) => {
                if s.len() > MAX_STRING {
                    Err(format!("must be at most {MAX_STRING} bytes long"))
                } else if s.chars().any(char::is_control) {
                    Err("must not hold a control character, such as a line break".to_owned())
                } else {
                    Ok(())
                }
            }
            ParamValue::Integer(n) => {
                if (-MAX_INTEGER..=MAX_INTEGER).contains(n) {
                    Ok(())
                } else {
                    Err(format!("must be {}", ParamType::Integer.described()))
                }
            }
            ParamValue::Number(x) => {
                if x.is_finite() {
                    Ok(())
                } else {
                    Err("must be a finite number".to_owned())
                }
            }
            ParamValue::Boolean(_) => Ok(()),
            ParamValue::Date(d) => {
                if is_date(d) {
                    Ok(())
                } else {
                    Err(format!("must be {}", ParamType::Date.described()))
                }
            }
        }
    }

    /// The value in JSON: strings and dates as strings, integers without
    /// a point, numbers with one (`2.0`), booleans as `true` or `false`.
    pub fn to_json(&self) -> Json {
        match self {
            ParamValue::String(s) | ParamValue::Date(s) => Json::String(s.clone()),
            ParamValue::Integer(n) => Json::from(*n),
            ParamValue::Number(x) => {
                serde_json::Number::from_f64(*x).map_or(Json::Null, Json::Number)
            }
            ParamValue::Boolean(b) => Json::Bool(*b),
        }
    }

    /// The value as the text of an environment variable: a boolean is
    /// `true` or `false`, an integer in decimal, a number in its shortest
    /// decimal form (`2`, `0.1`, `1e300`), a date as `YYYY-MM-DD`.
    pub fn to_text(&self) -> String {
        match self {
            ParamValue::String(s) | ParamValue::Date(s) => s.clone(),
            ParamValue::Integer(n) => n.to_string(),
            ParamValue::Number(x) => {
                // The debug form is the shortest that reads back the same,
                // with an exponent for very large and very small numbers.
                let text = format!("{x:?}");
                match text.strip_suffix(".0") {
                    Some(whole) => whole.to_owned(),
                    None => text,
                }
            }
            ParamValue::Boolean(b) => b.to_string(),
        }
    }
}

/// One declared parameter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParamDecl {
    pub kind: ParamType,
    pub default: ParamValue,
    /// For `string` and `integer`: the only values allowed.
    pub choices: Option<Vec<ParamValue>>,
}

/// The stored form of a declaration.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeclForm {
    #[serde(rename = "type")]
    kind: ParamType,
    default: Json,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    choices: Option<Vec<Json>>,
}

impl Serialize for ParamDecl {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        DeclForm {
            kind: self.kind,
            default: self.default.to_json(),
            choices: self
                .choices
                .as_ref()
                .map(|c| c.iter().map(ParamValue::to_json).collect()),
        }
        .serialize(serializer)
    }
}

/// Reads a stored declaration by its structure only; see
/// [`ParamType::value_stored`].
impl<'de> Deserialize<'de> for ParamDecl {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let form = DeclForm::deserialize(deserializer)?;
        let typed = |json: &Json| {
            form.kind
                .value_stored(json)
                .map_err(serde::de::Error::custom)
        };
        Ok(ParamDecl {
            kind: form.kind,
            default: typed(&form.default)?,
            choices: form
                .choices
                .as_ref()
                .map(|c| c.iter().map(typed).collect::<std::result::Result<_, _>>())
                .transpose()?,
        })
    }
}

impl ParamDecl {
    /// Checks a value against the declaration: its type, its limits and
    /// the choices.
    fn admits(&self, value: &ParamValue) -> std::result::Result<(), String> {
        if value.kind() != self.kind {
            return Err(format!("must be {}", self.kind.described()));
        }
        value.check()?;
        if let Some(choices) = &self.choices
            && !choices.contains(value)
        {
            return Err("is not one of the parameter's choices".to_owned());
        }
        Ok(())
    }
}

/// The parameters a version declares, by name. Empty for a version
/// without `[params]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ParamDecls(pub BTreeMap<ParamName, ParamDecl>);

/// A `[params.<name>]` table of the project file, as written.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParamEntry {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<toml::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choices: Option<Vec<toml::Value>>,
}

impl ParamDecls {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The declarations of a project file's `[params]` table, checked.
    /// Every fault is `params.invalid` and names the parameter.
    pub fn from_table(table: &BTreeMap<String, ParamEntry>) -> Result<ParamDecls> {
        let mut decls = BTreeMap::new();
        for (name, entry) in table {
            let at = format!("`[params.{}]`", shown_name(name));
            let name = ParamName::parse(name)
                .map_err(|e| invalid(format!("{at}: the name {}", strip_quoted(&e.message))))?;
            let Some(kind) = entry.kind.as_deref() else {
                return Err(invalid(format!(
                    "{at} needs `type`: `string`, `integer`, `number`, `boolean` or `date`"
                )));
            };
            let Some(kind) = ParamType::parse(kind) else {
                return Err(invalid(format!(
                    "{at}: the type must be `string`, `integer`, `number`, `boolean` or `date`"
                )));
            };
            let Some(default) = &entry.default else {
                return Err(invalid(format!(
                    "{at} needs a `default`, which is used where a run gives no value"
                )));
            };
            let default = kind
                .value_of_toml(default)
                .map_err(|why| invalid(format!("{at}: the default {why}")))?;
            let choices = match &entry.choices {
                None => None,
                Some(list) => Some(
                    list.iter()
                        .map(|c| {
                            kind.value_of_toml(c)
                                .map_err(|why| invalid(format!("{at}: each choice {why}")))
                        })
                        .collect::<Result<Vec<_>>>()?,
                ),
            };
            decls.insert(
                name,
                ParamDecl {
                    kind,
                    default,
                    choices,
                },
            );
        }
        let decls = ParamDecls(decls);
        decls.check()?;
        Ok(decls)
    }

    /// Checks every rule of the declarations: how many, the names, and
    /// that each default and choice fits its parameter.
    pub fn check(&self) -> Result<()> {
        if self.0.len() > MAX_PARAMS {
            return Err(invalid(format!(
                "`[params]` declares {} parameters; at most {MAX_PARAMS} are allowed",
                self.0.len()
            )));
        }
        let mut folded = BTreeSet::new();
        for (name, decl) in &self.0 {
            let at = format!("`[params.{name}]`");
            if let Some(why) = ParamName::refused(name.as_str()) {
                return Err(invalid(format!("{at}: the name {why}")));
            }
            if !folded.insert(name.as_str().to_ascii_lowercase()) {
                return Err(invalid(format!(
                    "{at}: another parameter has the same name in other letter case; names \
                     must differ in more than case"
                )));
            }
            if let Some(choices) = &decl.choices {
                if !matches!(decl.kind, ParamType::String | ParamType::Integer) {
                    return Err(invalid(format!(
                        "{at}: only a `string` or an `integer` parameter has `choices`"
                    )));
                }
                if choices.is_empty() || choices.len() > MAX_CHOICES {
                    return Err(invalid(format!(
                        "{at}: `choices` must list from 1 to {MAX_CHOICES} values"
                    )));
                }
                for (n, choice) in choices.iter().enumerate() {
                    if choice.kind() != decl.kind {
                        return Err(invalid(format!(
                            "{at}: each choice must be {}",
                            decl.kind.described()
                        )));
                    }
                    choice
                        .check()
                        .map_err(|why| invalid(format!("{at}: each choice {why}")))?;
                    if choices[..n].contains(choice) {
                        return Err(invalid(format!("{at}: `choices` lists a value twice")));
                    }
                }
            }
            decl.admits(&decl.default)
                .map_err(|why| invalid(format!("{at}: the default {why}")))?;
        }
        Ok(())
    }

    /// The type of each parameter: what a content type's `ctx.params`
    /// holds.
    pub fn types(&self) -> BTreeMap<String, ParamType> {
        self.0
            .iter()
            .map(|(name, decl)| (name.as_str().to_owned(), decl.kind))
            .collect()
    }

    /// Every parameter's default.
    pub fn defaults(&self) -> ParamValues {
        ParamValues(
            self.0
                .iter()
                .map(|(name, decl)| (name.clone(), decl.default.clone()))
                .collect(),
        )
    }

    /// The complete values of a run: each given value checked and
    /// converted, every other parameter at its default. A value is of its
    /// JSON type or text in the type's form. A fault is `params.invalid`,
    /// names the parameter and never repeats the value.
    pub fn complete(&self, given: &serde_json::Map<String, Json>) -> Result<ParamValues> {
        let mut values = self.defaults();
        for (name, json) in given {
            let Some((known, decl)) = self.0.get_key_value(&ParamName(name.clone())) else {
                return Err(invalid(format!(
                    "`{}` is not a parameter of the space",
                    shown_name(name)
                )));
            };
            let value = decl
                .kind
                .value_of(json, true)
                .and_then(|value| decl.admits(&value).map(|()| value))
                .map_err(|why| invalid(format!("the value of `{known}` {why}")))?;
            values.0.insert(known.clone(), value);
        }
        Ok(values)
    }

    /// The given values, checked as [`Self::complete`] checks them, each
    /// as its parameter's JSON type: text such as `"7"` for an integer
    /// becomes `7`. Only the given names, no defaults. Settings hold these,
    /// so that every later reader, which reads values by their structure,
    /// reads what was checked. A fault is as [`Self::complete`]'s.
    pub fn typed(
        &self,
        given: &serde_json::Map<String, Json>,
    ) -> Result<serde_json::Map<String, Json>> {
        let complete = self.complete(given)?;
        Ok(complete
            .0
            .iter()
            .filter(|(name, _)| given.contains_key(name.as_str()))
            .map(|(name, value)| (name.as_str().to_owned(), value.to_json()))
            .collect())
    }

    /// The complete values stored with a run, read by their structure
    /// only, as [`ParamType::value_stored`] reads a declaration: they were
    /// checked when the run was asked for, and a rule added since leaves
    /// them usable. A parameter without a stored value takes its default.
    /// A fault is `params.invalid`, names the parameter and never repeats
    /// the value.
    pub fn stored(&self, stored: &serde_json::Map<String, Json>) -> Result<ParamValues> {
        let mut values = self.defaults();
        for (name, json) in stored {
            let Some((known, decl)) = self.0.get_key_value(&ParamName(name.clone())) else {
                return Err(invalid(format!(
                    "`{}` is not a parameter of the space",
                    shown_name(name)
                )));
            };
            let value = decl
                .kind
                .value_stored(json)
                .map_err(|why| invalid(format!("the stored value of `{known}` {why}")))?;
            values.0.insert(known.clone(), value);
        }
        Ok(values)
    }
}

/// `"`x` is ..."` without the quoted name, for a message that names the
/// parameter already.
fn strip_quoted(message: &str) -> &str {
    message.split_once("` ").map_or(message, |(_, rest)| rest)
}

/// The complete values of one run: one for every declared parameter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParamValues(pub BTreeMap<ParamName, ParamValue>);

impl ParamValues {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// One variable per parameter, `OPENSEAT_PARAM_<name>`, the name as
    /// declared.
    pub fn to_env(&self) -> Vec<(String, String)> {
        self.0
            .iter()
            .map(|(name, value)| (format!("{ENV_PREFIX}{name}"), value.to_text()))
            .collect()
    }

    /// The values as one JSON object, as the run's file holds them.
    pub fn to_json_value(&self) -> Json {
        Json::Object(
            self.0
                .iter()
                .map(|(name, value)| (name.as_str().to_owned(), value.to_json()))
                .collect(),
        )
    }

    /// The bytes of the run's file: one JSON object from names to values,
    /// written by `serde_json`.
    pub fn to_json(&self) -> Vec<u8> {
        let mut bytes =
            serde_json::to_vec(&self.to_json_value()).expect("values serialise to JSON");
        bytes.push(b'\n');
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn table(text: &str) -> BTreeMap<String, ParamEntry> {
        #[derive(Deserialize)]
        struct File {
            params: BTreeMap<String, ParamEntry>,
        }
        toml::from_str::<File>(text).unwrap().params
    }

    fn decls(text: &str) -> Result<ParamDecls> {
        ParamDecls::from_table(&table(text))
    }

    fn refused(text: &str) -> String {
        let e = decls(text).unwrap_err();
        assert_eq!(e.code, ErrorCode::ParamsInvalid, "{text}");
        e.message
    }

    const EXAMPLE: &str = r#"
[params.region]
type = "string"
default = "EMEA"
choices = ["EMEA", "APAC", "AMER"]

[params.year]
type = "integer"
default = 2026

[params.day]
type = "date"
default = 2026-01-01

[params.share]
type = "number"
default = 2

[params.draft]
type = "boolean"
default = false
"#;

    #[test]
    fn the_example_of_the_design_is_read_and_typed() {
        let d = decls(EXAMPLE).unwrap();
        assert_eq!(d.len(), 5);
        let types = d.types();
        assert_eq!(types["region"], ParamType::String);
        assert_eq!(types["day"], ParamType::Date);
        let values = d.defaults();
        assert_eq!(
            values.to_env(),
            [
                ("OPENSEAT_PARAM_day".to_owned(), "2026-01-01".to_owned()),
                ("OPENSEAT_PARAM_draft".to_owned(), "false".to_owned()),
                ("OPENSEAT_PARAM_region".to_owned(), "EMEA".to_owned()),
                ("OPENSEAT_PARAM_share".to_owned(), "2".to_owned()),
                ("OPENSEAT_PARAM_year".to_owned(), "2026".to_owned()),
            ]
        );
        assert_eq!(
            String::from_utf8(values.to_json()).unwrap(),
            "{\"day\":\"2026-01-01\",\"draft\":false,\"region\":\"EMEA\",\"share\":2.0,\"year\":2026}\n"
        );
    }

    #[test]
    fn declarations_round_trip_through_their_stored_form() {
        let d = decls(EXAMPLE).unwrap();
        let stored = serde_json::to_value(&d).unwrap();
        assert_eq!(
            stored["region"],
            json!({ "type": "string", "default": "EMEA", "choices": ["EMEA", "APAC", "AMER"] })
        );
        assert_eq!(
            stored["year"],
            json!({ "type": "integer", "default": 2026 })
        );
        assert_eq!(stored["share"]["default"], json!(2.0));
        let back: ParamDecls = serde_json::from_value(stored).unwrap();
        assert_eq!(back, d);
        assert_eq!(serde_json::to_string(&ParamDecls::default()).unwrap(), "{}");
        // A stored declaration of the wrong structure is not read.
        assert!(
            serde_json::from_value::<ParamDecls>(json!({"a": {"type": "integer", "default": "x"}}))
                .is_err()
        );
        // One that a rule of today refuses is read as it was stored: the
        // rules are for what comes in.
        let old: ParamDecls = serde_json::from_value(json!({
            "class": {"type": "string", "default": "x"},
            "yes": {"type": "date", "default": "0000-01-01"},
            "n": {"type": "string", "default": "line\nbreak"},
        }))
        .unwrap();
        assert_eq!(old.len(), 3);
        assert!(old.check().is_err());
    }

    #[test]
    fn every_rule_of_a_declaration_is_checked() {
        let one = |kind: &str, default: &str| {
            format!("[params.p]\ntype = \"{kind}\"\ndefault = {default}\n")
        };
        // A default of the wrong type.
        assert!(refused(&one("integer", "\"7\"")).contains("whole number"));
        assert!(refused(&one("string", "7")).contains("string"));
        assert!(refused(&one("boolean", "\"yes\"")).contains("true or false"));
        assert!(refused(&one("boolean", "\"n\"")).contains("true or false"));
        assert!(refused(&one("number", "\"1.5\"")).contains("number"));
        // Integers within R's range; -2147483648 is R's missing value.
        assert!(refused(&one("integer", "3000000000")).contains("2147483647"));
        assert!(refused(&one("integer", "-2147483648")).contains("2147483647"));
        decls(&one("integer", "-2147483647")).unwrap();
        decls(&one("integer", "2147483647")).unwrap();
        // Numbers are finite.
        for x in ["nan", "inf", "-inf"] {
            assert!(refused(&one("number", x)).contains("finite"), "{x}");
        }
        // Dates are calendar dates.
        assert!(refused(&one("date", "\"2026-02-30\"")).contains("YYYY-MM-DD"));
        assert!(refused(&one("date", "\"2026-2-3\"")).contains("YYYY-MM-DD"));
        assert!(refused(&one("date", "2026-01-01T10:00:00")).contains("YYYY-MM-DD"));
        decls(&one("date", "\"2024-02-29\"")).unwrap();
        // Strings: 1024 bytes, no control character; U+2028 is no control
        // character.
        let long = format!("\"{}\"", "x".repeat(1025));
        assert!(refused(&one("string", &long)).contains("1024"));
        decls(&one("string", &format!("\"{}\"", "x".repeat(1024)))).unwrap();
        assert!(refused(&one("string", "\"a\\nb\"")).contains("control"));
        assert!(refused(&one("string", "\"a\\u0000b\"")).contains("control"));
        decls(&one("string", "\"a\u{2028}b\"")).unwrap();
        // Choices.
        let with_choices = |kind: &str, default: &str, choices: &str| {
            format!("{}choices = {choices}\n", one(kind, default))
        };
        assert!(refused(&with_choices("string", "\"X\"", "[\"A\", \"B\"]")).contains("choices"));
        assert!(refused(&with_choices("string", "\"A\"", "[\"A\", \"A\"]")).contains("twice"));
        assert!(refused(&with_choices("string", "\"A\"", "[]")).contains("choices"));
        assert!(refused(&with_choices("number", "1.0", "[1.0]")).contains("only"));
        assert!(refused(&with_choices("integer", "1", "[1, \"2\"]")).contains("whole number"));
        let many: Vec<String> = (0..101).map(|n| n.to_string()).collect();
        assert!(
            refused(&with_choices(
                "integer",
                "1",
                &format!("[{}]", many.join(","))
            ))
            .contains("100")
        );
        decls(&with_choices("integer", "2", "[1, 2, 3]")).unwrap();
        // A type and a default are needed.
        assert!(refused("[params.p]\ndefault = 1\n").contains("type"));
        assert!(refused("[params.p]\ntype = \"integer\"\n").contains("default"));
        assert!(refused(&one("list", "[1]")).contains("type"));
    }

    #[test]
    fn names_are_checked() {
        let named = |name: &str| format!("[params.{name}]\ntype = \"string\"\ndefault = \"x\"\n");
        for bad in [
            "class", "TRUE", "1a", "_a", "a-b", "None", "NA_real_", "function", "\"a b\"",
        ] {
            refused(&named(bad));
        }
        assert!(refused(&named("class")).contains("Python"));
        assert!(refused(&named("TRUE")).contains("R"));
        refused(&named(&"a".repeat(41)));
        decls(&named(&"a".repeat(40))).unwrap();
        // Compared exactly: `Class` and `na` are names.
        for good in ["Class", "na", "nope", "yesterday", "a_1"] {
            decls(&named(good)).unwrap();
        }
        // What R's YAML reader takes for a boolean, in any case.
        for bad in [
            "n", "N", "y", "Y", "yes", "Yes", "no", "NO", "on", "On", "off", "OFF", "true",
            "false", "tRuE",
        ] {
            assert!(refused(&named(bad)).contains("YAML"), "{bad}");
        }
        let twice = format!("{}{}", named("Region"), named("region"));
        assert!(refused(&twice).contains("case"));
    }

    #[test]
    fn at_most_32_parameters() {
        let declare = |n: usize| -> String {
            (0..n)
                .map(|i| format!("[params.p{i}]\ntype = \"boolean\"\ndefault = true\n"))
                .collect()
        };
        assert_eq!(decls(&declare(32)).unwrap().len(), 32);
        assert!(refused(&declare(33)).contains("32"));
    }

    #[test]
    fn given_values_are_typed_and_checked_without_being_repeated() {
        let d = decls(EXAMPLE).unwrap();
        let given = |v: Json| v.as_object().unwrap().clone();
        let values = d
            .complete(&given(
                json!({"year": "2025", "draft": "true", "share": "0.1"}),
            ))
            .unwrap();
        let env: BTreeMap<_, _> = values.to_env().into_iter().collect();
        assert_eq!(env["OPENSEAT_PARAM_year"], "2025");
        assert_eq!(env["OPENSEAT_PARAM_draft"], "true");
        assert_eq!(env["OPENSEAT_PARAM_share"], "0.1");
        assert_eq!(env["OPENSEAT_PARAM_region"], "EMEA");
        let values = d
            .complete(&given(json!({"year": 7, "share": 1e300})))
            .unwrap();
        let env: BTreeMap<_, _> = values.to_env().into_iter().collect();
        assert_eq!(env["OPENSEAT_PARAM_share"], "1e300");
        for (bad, secret) in [
            (json!({"nope": 1}), "nope"),
            (json!({"year": "abc"}), "abc"),
            (json!({"year": 2.5}), "2.5"),
            (json!({"region": "MARS"}), "MARS"),
            (json!({"region": "x".repeat(1025)}), "xxxxxxxx"),
            (json!({"region": "a\nb"}), "a\nb"),
            (json!({"share": "NaN"}), "NaN"),
            (json!({"share": "inf"}), "inf"),
            (json!({"day": "2026-13-01"}), "2026-13-01"),
            (json!({"draft": "yes"}), "yes"),
            (json!({"day": "0000-12-31"}), "0000-12-31"),
        ] {
            let e = d.complete(&given(bad.clone())).unwrap_err();
            assert_eq!(e.code, ErrorCode::ParamsInvalid, "{bad}");
            if secret != "nope" {
                assert!(!e.message.contains(secret), "{}", e.message);
            }
        }
    }

    #[test]
    fn stored_values_are_read_by_their_structure() {
        // L1 of the review of 3d.1-B: values a later rule would refuse are
        // still read; a value of another structure is not.
        let d = decls(EXAMPLE).unwrap();
        let given = |v: Json| v.as_object().unwrap().clone();
        let older = given(json!({"region": "MARS", "day": "0000-12-31"}));
        assert!(d.complete(&older).is_err());
        let values = d.stored(&older).unwrap();
        let env: BTreeMap<_, _> = values.to_env().into_iter().collect();
        assert_eq!(env["OPENSEAT_PARAM_region"], "MARS");
        assert_eq!(env["OPENSEAT_PARAM_day"], "0000-12-31");
        let year = ParamName("year".to_owned());
        assert_eq!(values.0[&year], d.defaults().0[&year]);
        for bad in [json!({"year": "2025"}), json!({"nope": 1})] {
            let e = d.stored(&given(bad.clone())).unwrap_err();
            assert_eq!(e.code, ErrorCode::ParamsInvalid, "{bad}");
            assert!(!e.message.contains("2025"), "{}", e.message);
        }
    }

    #[test]
    fn dates_are_of_the_years_1_to_9999() {
        for good in ["0001-01-01", "9999-12-31", "2024-02-29"] {
            assert!(is_date(good), "{good}");
        }
        for bad in [
            "0000-01-01",
            "0000-12-31",
            "10000-01-01",
            "2026-02-30",
            "2026-1-01",
        ] {
            assert!(!is_date(bad), "{bad}");
        }
    }

    #[test]
    fn a_long_unknown_name_is_repeated_short_and_escaped() {
        let d = decls(EXAMPLE).unwrap();
        let long = format!("{}\u{1b}[2J", "a".repeat(5000));
        let mut given = serde_json::Map::new();
        given.insert(long, json!(1));
        let e = d.complete(&given).unwrap_err();
        assert!(e.message.len() < 200, "{}", e.message);
        assert!(e.message.contains("..."), "{}", e.message);
        assert!(!e.message.contains('\u{1b}'));
        let mut given = serde_json::Map::new();
        given.insert("bad\u{1b}name".to_owned(), json!(1));
        let e = d.complete(&given).unwrap_err();
        assert!(e.message.contains("bad\\u{1b}name"), "{}", e.message);
    }

    #[test]
    fn numbers_are_written_in_their_shortest_form() {
        for (x, text) in [
            (2.0, "2"),
            (0.1, "0.1"),
            (1e300, "1e300"),
            (-1.5, "-1.5"),
            (1e-7, "1e-7"),
        ] {
            assert_eq!(ParamValue::Number(x).to_text(), text);
        }
        assert_eq!(ParamValue::Number(2.0).to_json(), json!(2.0));
        assert_eq!(
            serde_json::to_string(&ParamValue::Number(2.0).to_json()).unwrap(),
            "2.0"
        );
    }

    #[test]
    fn hostile_strings_are_json_strings_and_plain_text() {
        let text = "\"; touch /tmp/x; \" !expr file.create(\"x\") `r 1` $(touch x) {a: b}";
        let mut values = ParamValues::default();
        values.0.insert(
            ParamName::parse("s").unwrap(),
            ParamValue::String(text.to_owned()),
        );
        let file: Json = serde_json::from_slice(&values.to_json()).unwrap();
        assert_eq!(file["s"], text);
        assert_eq!(values.to_env()[0].1, text);
    }
}
