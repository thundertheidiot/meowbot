//! Command declarations and parsing.
//!
//! A [`CommandSpec`] is the single source of truth for a command: the bot
//! publishes it as an MSC4391 `command_description` state event (so clients
//! can autocomplete it) and uses the same spec to parse what users send,
//! whether that is the structured `org.matrix.msc4391.command` block or a
//! plain `!command args` line.

use std::collections::BTreeMap;

use base64::Engine;
use matrix_sdk::ruma::events::macros::EventContent;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::markdown::code;

/// Content of an MSC4391 `command_description` state event, keyed by
/// [`state_key`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, EventContent)]
#[ruma_event(type = "org.matrix.msc4391.command_description", kind = State, state_key_type = String)]
pub struct CommandDescriptionEventContent {
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    pub description: TextBlock,
    #[serde(default)]
    pub parameters: Vec<ParamDescription>,
    #[serde(
        rename = "fi.mau.tail_parameter",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub tail_parameter: Option<String>,
}

/// The empty content that withdraws a command description.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, EventContent)]
#[ruma_event(type = "org.matrix.msc4391.command_description", kind = State, state_key_type = String)]
pub struct BlankCommandDescriptionEventContent {}

/// Extensible-events text, `{"m.text": [{"body": ...}]}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextBlock {
    #[serde(rename = "m.text")]
    pub text: Vec<TextRepresentation>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextRepresentation {
    pub body: String,
}

impl TextBlock {
    pub fn plain(body: &str) -> Self {
        Self {
            text: vec![TextRepresentation {
                body: body.to_owned(),
            }],
        }
    }
}

/// One parameter in a command description.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ParamDescription {
    pub key: String,
    pub schema: WireSchema,
    pub description: TextBlock,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
    #[serde(
        rename = "fi.mau.default_value",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub default_value: Option<Value>,
}

/// A parameter schema as MSC4391 spells it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "schema_type", rename_all = "snake_case")]
pub enum WireSchema {
    Primitive {
        #[serde(rename = "type")]
        ty: ParamType,
    },
    Literal {
        literal_type: ParamType,
        value: String,
    },
    Union {
        variants: Vec<WireSchema>,
    },
    Array {
        items: Box<WireSchema>,
    },
}

/// The `org.matrix.msc4391.command` block of a structured invocation.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct InvocationBlock {
    pub command: String,
    #[serde(default)]
    pub arguments: Map<String, Value>,
}

/// The value types MSC4391 defines for parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamType {
    String,
    Integer,
    Boolean,
    UserId,
    ServerName,
    RoomAlias,
    RoomId,
    EventId,
}

impl ParamType {
    fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Integer => "integer",
            Self::Boolean => "boolean",
            Self::UserId => "user_id",
            Self::ServerName => "server_name",
            Self::RoomAlias => "room_alias",
            Self::RoomId => "room_id",
            Self::EventId => "event_id",
        }
    }
}

/// The shape of a parameter's value.
#[derive(Debug, Clone, PartialEq)]
pub enum Schema {
    Primitive(ParamType),
    /// One of a fixed set of string choices (a union of string literals).
    Choice(Vec<String>),
    /// Several values of a primitive type.
    Array(ParamType),
}

impl From<&Schema> for WireSchema {
    fn from(schema: &Schema) -> Self {
        match schema {
            Schema::Primitive(ty) => Self::Primitive { ty: *ty },
            Schema::Choice(choices) => Self::Union {
                variants: choices
                    .iter()
                    .map(|c| Self::Literal {
                        literal_type: ParamType::String,
                        value: c.clone(),
                    })
                    .collect(),
            },
            Schema::Array(ty) => Self::Array {
                items: Box::new(Self::Primitive { ty: *ty }),
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct Param {
    pub key: String,
    pub schema: Schema,
    pub description: String,
    pub optional: bool,
    /// Value used when an optional parameter is not given.
    pub default: Option<Value>,
}

impl Param {
    pub fn new(key: &str, schema: Schema, description: &str) -> Self {
        Self {
            key: key.to_owned(),
            schema,
            description: description.to_owned(),
            optional: false,
            default: None,
        }
    }
    pub fn string(key: &str, description: &str) -> Self {
        Self::new(key, Schema::Primitive(ParamType::String), description)
    }
    pub fn integer(key: &str, description: &str) -> Self {
        Self::new(key, Schema::Primitive(ParamType::Integer), description)
    }
    pub fn boolean(key: &str, description: &str) -> Self {
        Self::new(key, Schema::Primitive(ParamType::Boolean), description).optional()
    }
    pub fn user(key: &str, description: &str) -> Self {
        Self::new(key, Schema::Primitive(ParamType::UserId), description)
    }
    pub fn choice(key: &str, choices: &[&str], description: &str) -> Self {
        Self::new(
            key,
            Schema::Choice(choices.iter().map(|c| (*c).to_owned()).collect()),
            description,
        )
    }
    pub fn optional(mut self) -> Self {
        self.optional = true;
        self
    }
    pub fn default(mut self, value: impl Into<Value>) -> Self {
        self.optional = true;
        self.default = Some(value.into());
        self
    }
}

/// Everything about one command, declared by a plugin.
#[derive(Debug, Clone)]
pub struct CommandSpec {
    /// Space separated words, e.g. `"yt"` or `"rooms add"`.
    pub name: String,
    pub aliases: Vec<String>,
    pub description: String,
    pub params: Vec<Param>,
    /// Key of a string parameter that swallows the rest of the line verbatim.
    pub tail: Option<String>,
    /// Only users listed as admins may run it.
    pub admin_only: bool,
}

impl CommandSpec {
    pub fn new(name: &str, description: &str) -> Self {
        Self {
            name: name.to_owned(),
            aliases: Vec::new(),
            description: description.to_owned(),
            params: Vec::new(),
            tail: None,
            admin_only: false,
        }
    }
    pub fn alias(mut self, alias: &str) -> Self {
        self.aliases.push(alias.to_owned());
        self
    }
    pub fn param(mut self, param: Param) -> Self {
        self.params.push(param);
        self
    }
    /// Add a string parameter that takes the remainder of the line.
    pub fn tail(mut self, param: Param) -> Self {
        self.tail = Some(param.key.clone());
        self.params.push(param);
        self
    }
    pub fn admin_only(mut self) -> Self {
        self.admin_only = true;
        self
    }

    /// Whether text commands can give `p` as a plain word. Optional booleans
    /// are `--flags`, and so are optional parameters of a command with a
    /// tail: a word given to them would be the tail's first word, as in
    /// `!grab the matrix` taking "the" for a `type`.
    pub fn positional(&self, p: &Param) -> bool {
        if p.optional && matches!(p.schema, Schema::Primitive(ParamType::Boolean)) {
            return false;
        }
        match self.tail.as_deref() {
            Some(tail) => tail == p.key || !p.optional,
            None => true,
        }
    }

    /// `!name <required> [optional]`
    pub fn usage(&self, prefix: &str) -> String {
        let mut out = format!("{prefix}{}", self.name);
        for p in &self.params {
            let label = match (&p.schema, p.optional) {
                (Schema::Primitive(ParamType::Boolean), true) => format!("[--{}]", p.key),
                (Schema::Choice(c), true) if !self.positional(p) => {
                    format!("[--{}={}]", p.key, c.join("|"))
                }
                (_, true) if !self.positional(p) => format!("[--{}=<{}>]", p.key, p.key),
                (Schema::Array(_), false) => format!("<{}...>", p.key),
                (Schema::Array(_), true) => format!("[{}...]", p.key),
                (Schema::Choice(c), false) => format!("<{}>", c.join("|")),
                (Schema::Choice(c), true) => format!("[{}]", c.join("|")),
                (_, false) => format!("<{}>", p.key),
                (_, true) => format!("[{}]", p.key),
            };
            out.push(' ');
            out.push_str(&label);
        }
        out
    }

    /// The `content` of this command's MSC4391 description state event.
    pub fn description_content(&self) -> CommandDescriptionEventContent {
        CommandDescriptionEventContent {
            command: self.name.clone(),
            aliases: self.aliases.clone(),
            description: TextBlock::plain(&self.description),
            parameters: self
                .params
                .iter()
                .map(|p| ParamDescription {
                    key: p.key.clone(),
                    schema: (&p.schema).into(),
                    description: TextBlock::plain(&p.description),
                    optional: p.optional,
                    default_value: p.default.clone(),
                })
                .collect(),
            tail_parameter: self.tail.clone(),
        }
    }
}

/// MSC4391 state key: padded base64 of `sha256(command + mxid)`.
pub fn state_key(command: &str, mxid: &str) -> String {
    let digest = Sha256::digest(format!("{command}{mxid}").as_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// Parsed, validated arguments keyed by parameter key.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Args(pub BTreeMap<String, Value>);

impl Args {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key)
    }
    pub fn str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Value::as_str)
    }
    pub fn int(&self, key: &str) -> Option<i64> {
        self.get(key).and_then(Value::as_i64)
    }
    pub fn bool(&self, key: &str) -> bool {
        self.get(key).and_then(Value::as_bool).unwrap_or(false)
    }
    pub fn list(&self, key: &str) -> Vec<&Value> {
        match self.get(key) {
            Some(Value::Array(items)) => items.iter().collect(),
            Some(v) => vec![v],
            None => Vec::new(),
        }
    }
}

/// Where an invocation came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The client sent an `org.matrix.msc4391.command` block.
    Structured,
    /// Parsed from the message body.
    Text,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Invocation {
    /// Canonical command name (never an alias).
    pub command: String,
    pub args: Args,
    pub source: Source,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParseError {
    /// The message is not addressed to the bot at all.
    NotACommand,
    /// Looks like a command but no such command exists.
    Unknown(String),
    /// The command exists but the arguments are wrong.
    BadArgs { command: String, reason: String },
}

/// One word of a command line and the bytes `start..end` it came from.
struct Word {
    start: usize,
    end: usize,
    text: String,
}

/// Split a line into words, honouring "double quotes" (JSON style escapes)
/// and 'single quotes'. Line breaks count as spaces.
fn words(line: &str) -> Vec<Word> {
    let mut out = Vec::new();
    let mut chars = line.char_indices().peekable();
    while let Some(&(start, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let mut word = String::new();
        let mut end = start;
        while let Some(&(i, c)) = chars.peek() {
            if c.is_whitespace() {
                break;
            }
            chars.next();
            end = i + c.len_utf8();
            if c == '"' || c == '\'' {
                let quote = c;
                while let Some((i, c)) = chars.next() {
                    end = i + c.len_utf8();
                    if c == quote {
                        break;
                    }
                    if c == '\\' && quote == '"' {
                        if let Some((i, escaped)) = chars.next() {
                            end = i + escaped.len_utf8();
                            word.push(match escaped {
                                'n' => '\n',
                                't' => '\t',
                                other => other,
                            });
                        }
                        continue;
                    }
                    word.push(c);
                }
            } else {
                word.push(c);
            }
        }
        out.push(Word {
            start,
            end,
            text: word,
        });
    }
    out
}

/// `line[start..]` without the byte ranges in `cut`, which are sorted and
/// lie after `start`; the pieces around a cut are joined by one space.
fn without(line: &str, start: usize, cut: &[(usize, usize)]) -> String {
    let mut out = String::new();
    let mut from = start;
    for &(s, e) in cut {
        let piece = line[from..s].trim_end();
        if !piece.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(piece.trim_start_matches(char::is_whitespace));
        }
        from = e;
    }
    let piece = line[from..].trim();
    if !piece.is_empty() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(piece);
    }
    out
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "yes" | "y" | "on" | "1" => Some(true),
        "false" | "no" | "n" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// Coerce a text word into a JSON value of the given type.
fn coerce_text(t: ParamType, word: &str) -> Option<Value> {
    let word = word.trim();
    Some(match t {
        ParamType::String => json!(word),
        ParamType::Integer => json!(word.parse::<i64>().ok()?),
        ParamType::Boolean => json!(parse_bool(word)?),
        ParamType::UserId => {
            (word.starts_with('@') && word.contains(':')).then_some(())?;
            json!(word)
        }
        ParamType::RoomAlias => {
            (word.starts_with('#') && word.contains(':')).then_some(())?;
            json!(word)
        }
        ParamType::ServerName => {
            (!word.is_empty() && !word.contains(char::is_whitespace)).then_some(())?;
            json!(word)
        }
        ParamType::RoomId => {
            word.starts_with('!').then_some(())?;
            json!({ "type": "room_id", "id": word })
        }
        ParamType::EventId => {
            word.starts_with('$').then_some(())?;
            json!({ "type": "event_id", "event_id": word })
        }
    })
}

/// Validate a value that arrived in a structured invocation.
fn coerce_json(t: ParamType, value: &Value) -> Option<Value> {
    match (t, value) {
        (ParamType::Integer, Value::Number(n)) if n.is_i64() => Some(value.clone()),
        (ParamType::Boolean, Value::Bool(_)) => Some(value.clone()),
        (ParamType::RoomId | ParamType::EventId, Value::Object(_)) => Some(value.clone()),
        (_, Value::String(s)) => coerce_text(t, s),
        _ => None,
    }
}

fn check_choice(choices: &[String], value: &str) -> Option<Value> {
    choices
        .iter()
        .find(|c| c.eq_ignore_ascii_case(value.trim()))
        .map(|c| json!(c))
}

fn bad(spec: &CommandSpec, reason: impl Into<String>) -> ParseError {
    ParseError::BadArgs {
        command: spec.name.clone(),
        reason: reason.into(),
    }
}

/// Fill in defaults and check that every required parameter is present.
fn finish(spec: &CommandSpec, mut args: BTreeMap<String, Value>) -> Result<Args, ParseError> {
    for p in &spec.params {
        if args.contains_key(&p.key) {
            continue;
        }
        if let Some(d) = &p.default {
            args.insert(p.key.clone(), d.clone());
        } else if !p.optional {
            return Err(bad(spec, format!("missing `{}`", p.key)));
        }
    }
    Ok(Args(args))
}

/// The command registry used for parsing.
#[derive(Debug, Clone, Default)]
pub struct Commands {
    specs: Vec<CommandSpec>,
}

impl Commands {
    pub fn new(specs: Vec<CommandSpec>) -> Self {
        Self { specs }
    }

    pub fn specs(&self) -> &[CommandSpec] {
        &self.specs
    }

    pub fn get(&self, name: &str) -> Option<&CommandSpec> {
        self.specs
            .iter()
            .find(|s| s.name == name || s.aliases.iter().any(|a| a == name))
    }

    /// Parse a structured MSC4391 invocation block.
    pub fn parse_structured(&self, block: &InvocationBlock) -> Result<Invocation, ParseError> {
        let name = block.command.trim();
        let spec = self
            .get(name)
            .ok_or_else(|| ParseError::Unknown(name.to_owned()))?;
        let mut args = BTreeMap::new();
        for p in &spec.params {
            let Some(value) = block.arguments.get(&p.key) else {
                continue;
            };
            let coerced = match &p.schema {
                Schema::Primitive(t) => coerce_json(*t, value),
                Schema::Choice(c) => value.as_str().and_then(|s| check_choice(c, s)),
                Schema::Array(t) => match value {
                    Value::Array(items) => items
                        .iter()
                        .map(|i| coerce_json(*t, i))
                        .collect::<Option<Vec<_>>>()
                        .map(Value::Array),
                    single => coerce_json(*t, single).map(|v| json!([v])),
                },
            };
            let v = coerced.ok_or_else(|| bad(spec, format!("invalid value for `{}`", p.key)))?;
            args.insert(p.key.clone(), v);
        }
        Ok(Invocation {
            command: spec.name.clone(),
            args: finish(spec, args)?,
            source: Source::Structured,
        })
    }

    /// Parse `<prefix>command args...`. `prefixes` are tried in order.
    pub fn parse_text(&self, body: &str, prefixes: &[String]) -> Result<Invocation, ParseError> {
        let body = body.trim_start();
        let rest = prefixes
            .iter()
            .filter(|p| !p.is_empty())
            .find_map(|p| body.strip_prefix(p.as_str()))
            .ok_or(ParseError::NotACommand)?;
        // The tail may span lines; everything else is split into words.
        let toks = words(rest);
        if toks.is_empty() {
            return Err(ParseError::NotACommand);
        }

        // Longest match over command names and aliases (multi word commands).
        let (spec, used) = self
            .specs
            .iter()
            .flat_map(|spec| {
                std::iter::once(&spec.name)
                    .chain(&spec.aliases)
                    .map(move |name| (spec, name))
            })
            .filter_map(|(spec, name)| {
                let n: Vec<&str> = name.split_whitespace().collect();
                let matches = n.len() <= toks.len()
                    && n.iter()
                        .zip(&toks)
                        .all(|(a, b)| a.eq_ignore_ascii_case(&b.text));
                matches.then_some((spec, n.len()))
            })
            .max_by_key(|&(_, len)| len)
            .ok_or_else(|| ParseError::Unknown(toks[0].text.clone()))?;

        let mut args = BTreeMap::new();
        let mut positional: Vec<Word> = Vec::new();
        // where the flags were, so they can be cut out of the tail
        let mut flag_spans: Vec<(usize, usize)> = Vec::new();
        for word in toks.into_iter().skip(used) {
            // --flag, --flag=value, --no-flag for named/optional params
            if let Some(name) = word.text.strip_prefix("--") {
                let (name, value) = match name.split_once('=') {
                    Some((n, v)) => (n, Some(v)),
                    None => (name, None),
                };
                let key = name.replace('-', "_");
                let (key, negated) = match spec.params.iter().any(|p| p.key == key) {
                    true => (key, false),
                    false => match key.strip_prefix("no_") {
                        Some(k) => (k.to_owned(), true),
                        None => (key, false),
                    },
                };
                if let Some(p) = spec.params.iter().find(|p| p.key == key) {
                    let v = match (&p.schema, value) {
                        (Schema::Primitive(ParamType::Boolean), None) => Some(json!(!negated)),
                        (Schema::Primitive(t), Some(v)) => coerce_text(*t, v),
                        (Schema::Choice(c), Some(v)) => check_choice(c, v),
                        (Schema::Array(t), Some(v)) => {
                            let item = coerce_text(*t, v)
                                .ok_or_else(|| bad(spec, format!("invalid value for `{key}`")))?;
                            let entry = args.entry(key.clone()).or_insert_with(|| json!([]));
                            entry.as_array_mut().expect("array").push(item);
                            flag_spans.push((word.start, word.end));
                            continue;
                        }
                        _ => None,
                    };
                    let v = v.ok_or_else(|| bad(spec, format!("invalid value for `{key}`")))?;
                    args.insert(key, v);
                    flag_spans.push((word.start, word.end));
                    continue;
                }
            }
            positional.push(word);
        }

        // Hand positional words out to parameters not already set, in order.
        let pending: Vec<&Param> = spec
            .params
            .iter()
            .filter(|p| !args.contains_key(&p.key))
            .filter(|p| spec.positional(p))
            .collect();
        let mut words_iter = positional.into_iter().peekable();
        for (i, p) in pending.iter().enumerate() {
            if words_iter.peek().is_none() {
                break;
            }
            if spec.tail.as_deref() == Some(p.key.as_str()) {
                // the rest of the line as written, minus any flags in it
                let first = words_iter.next().expect("peeked");
                let cut: Vec<_> = flag_spans
                    .iter()
                    .copied()
                    .filter(|&(s, _)| s > first.start)
                    .collect();
                args.insert(p.key.clone(), json!(without(rest, first.start, &cut)));
                words_iter = Vec::new().into_iter().peekable();
                break;
            }
            match &p.schema {
                Schema::Array(t) => {
                    // leave one word for each later required parameter
                    let later = pending[i + 1..].iter().filter(|q| !q.optional).count();
                    let mut all: Vec<_> = words_iter.collect();
                    let take = all.len().saturating_sub(later);
                    let leftover = all.split_off(take);
                    let items = all
                        .iter()
                        .map(|w| coerce_text(*t, &w.text))
                        .collect::<Option<Vec<_>>>()
                        .ok_or_else(|| bad(spec, format!("invalid value for `{}`", p.key)))?;
                    args.insert(p.key.clone(), Value::Array(items));
                    words_iter = leftover.into_iter().peekable();
                }
                Schema::Primitive(t) => {
                    let w = words_iter.next().expect("peeked").text;
                    let v = coerce_text(*t, &w).ok_or_else(|| {
                        bad(spec, format!("{} is not a valid {}", code(&w), t.as_str()))
                    })?;
                    args.insert(p.key.clone(), v);
                }
                Schema::Choice(c) => {
                    let w = words_iter.next().expect("peeked").text;
                    let v = check_choice(c, &w).ok_or_else(|| {
                        bad(spec, format!("`{}` must be one of {}", p.key, c.join(", ")))
                    })?;
                    args.insert(p.key.clone(), v);
                }
            }
        }
        if let Some(extra) = words_iter.next() {
            return Err(bad(
                spec,
                format!("unexpected argument {}", code(&extra.text)),
            ));
        }

        Ok(Invocation {
            command: spec.name.clone(),
            args: finish(spec, args)?,
            source: Source::Text,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> Commands {
        Commands::new(vec![
            CommandSpec::new("yt", "Download a video")
                .alias("youtube")
                .param(Param::string("url", "Video URL"))
                .param(Param::choice("format", &["mp3", "opus"], "Audio format").default("mp3"))
                .param(Param::boolean("video", "Keep video")),
            CommandSpec::new("say", "Repeat text").tail(Param::string("text", "What to say")),
            CommandSpec::new("rooms add", "Add a room")
                .param(Param::new(
                    "rooms",
                    Schema::Array(ParamType::RoomId),
                    "Rooms",
                ))
                .param(Param::integer("limit", "Limit")),
            CommandSpec::new("rooms", "List rooms"),
        ])
    }

    fn p() -> Vec<String> {
        vec!["!".into(), "/".into()]
    }

    #[test]
    fn state_key_matches_spec_shape() {
        let k = state_key("ban", "@draupnir:draupnir.space");
        assert_eq!(k.len(), 44);
        assert!(k.ends_with('='));
    }

    #[test]
    fn text_with_defaults_and_flags() {
        let c = registry();
        let inv = c
            .parse_text("!yt https://youtu.be/x --video", &p())
            .unwrap();
        assert_eq!(inv.command, "yt");
        assert_eq!(inv.args.str("url"), Some("https://youtu.be/x"));
        assert_eq!(inv.args.str("format"), Some("mp3"));
        assert!(inv.args.bool("video"));

        let inv = c
            .parse_text("/youtube https://youtu.be/x OPUS", &p())
            .unwrap();
        assert_eq!(inv.args.str("format"), Some("opus"));
        assert!(!inv.args.bool("video"));
    }

    #[test]
    fn tail_keeps_rest_of_line() {
        let c = registry();
        let inv = c.parse_text("!say hello   there\nfriend", &p()).unwrap();
        assert_eq!(inv.args.str("text"), Some("hello   there\nfriend"));
    }

    #[test]
    fn multi_word_and_arrays() {
        let c = registry();
        let inv = c.parse_text("!rooms add !a:x !b:x 5", &p()).unwrap();
        assert_eq!(inv.command, "rooms add");
        assert_eq!(inv.args.list("rooms").len(), 2);
        assert_eq!(inv.args.int("limit"), Some(5));
        assert_eq!(c.parse_text("!rooms", &p()).unwrap().command, "rooms");
    }

    #[test]
    fn errors() {
        let c = registry();
        assert_eq!(c.parse_text("hello", &p()), Err(ParseError::NotACommand));
        assert!(matches!(
            c.parse_text("!nope", &p()),
            Err(ParseError::Unknown(_))
        ));
        assert!(matches!(
            c.parse_text("!yt", &p()),
            Err(ParseError::BadArgs { .. })
        ));
        assert!(matches!(
            c.parse_text("!yt u flac", &p()),
            Err(ParseError::BadArgs { .. })
        ));
        assert!(matches!(
            c.parse_text("!yt u mp3 extra", &p()),
            Err(ParseError::BadArgs { .. })
        ));
    }

    #[test]
    fn flags_are_cut_out_of_the_tail() {
        let c = Commands::new(vec![
            CommandSpec::new("series", "Add a series")
                .param(Param::boolean("anime", "Anime"))
                .tail(Param::string("query", "Title")),
            CommandSpec::new("torrent", "Add a torrent")
                .tail(Param::string("link", "Link").optional())
                .param(Param::string("category", "Category").optional()),
        ]);
        let inv = c.parse_text("!series the office --anime", &p()).unwrap();
        assert!(inv.args.bool("anime"));
        assert_eq!(inv.args.str("query"), Some("the office"));
        let inv = c.parse_text("!series the --anime office", &p()).unwrap();
        assert_eq!(inv.args.str("query"), Some("the office"));
        // unknown --words stay part of the tail
        let inv = c.parse_text("!series --anime x --y z", &p()).unwrap();
        assert_eq!(inv.args.str("query"), Some("x --y z"));
        let inv = c
            .parse_text(
                "!torrent magnet:?xt=urn:btih:abc&dn=x --category=radarr",
                &p(),
            )
            .unwrap();
        assert_eq!(inv.args.str("link"), Some("magnet:?xt=urn:btih:abc&dn=x"));
        assert_eq!(inv.args.str("category"), Some("radarr"));
    }

    #[test]
    fn optional_params_before_a_tail_are_flags() {
        let types = ["any", "movies", "tv"];
        let c = Commands::new(vec![
            CommandSpec::new("grab", "Search")
                .param(Param::choice("type", &types, "Type").default("any"))
                .tail(Param::string("query", "Query")),
        ]);
        let inv = c.parse_text("!grab the matrix", &p()).unwrap();
        assert_eq!(inv.args.str("type"), Some("any"));
        assert_eq!(inv.args.str("query"), Some("the matrix"));
        let inv = c.parse_text("!grab tv series finale", &p()).unwrap();
        assert_eq!(inv.args.str("type"), Some("any"));
        assert_eq!(inv.args.str("query"), Some("tv series finale"));
        let inv = c
            .parse_text("!grab --type=movies the matrix", &p())
            .unwrap();
        assert_eq!(inv.args.str("type"), Some("movies"));
        assert_eq!(inv.args.str("query"), Some("the matrix"));
        assert_eq!(
            c.get("grab").unwrap().usage("!"),
            "!grab [--type=any|movies|tv] <query>"
        );
        // without a tail an optional choice is still positional
        assert_eq!(
            registry().get("yt").unwrap().usage("!"),
            "!yt <url> [mp3|opus] [--video]"
        );
    }

    #[test]
    fn quoted_words_keep_their_span() {
        let c = registry();
        let inv = c.parse_text(r#"!say "a b" --x"#, &p()).unwrap();
        assert_eq!(inv.args.str("text"), Some(r#""a b" --x"#));
        let err = c.parse_text("!yt u mp3 `x`", &p()).unwrap_err();
        assert_eq!(
            err,
            ParseError::BadArgs {
                command: "yt".into(),
                reason: "unexpected argument `` `x` ``".into()
            }
        );
    }

    #[test]
    fn structured() {
        let c = registry();
        let block = |v: Value| serde_json::from_value::<InvocationBlock>(v).unwrap();
        let inv = c
            .parse_structured(&block(
                json!({"command": "yt", "arguments": {"url": "https://x", "video": true}}),
            ))
            .unwrap();
        assert_eq!(inv.source, Source::Structured);
        assert_eq!(inv.args.str("format"), Some("mp3"));
        assert!(inv.args.bool("video"));
        assert!(
            c.parse_structured(&block(json!({"command": "yt", "arguments": {}})))
                .is_err()
        );
    }

    #[test]
    fn description_shape() {
        let c = registry();
        let wire =
            |name: &str| serde_json::to_value(c.get(name).unwrap().description_content()).unwrap();
        let d = wire("say");
        assert_eq!(d["command"], "say");
        assert_eq!(d["description"]["m.text"][0]["body"], "Repeat text");
        assert_eq!(d["fi.mau.tail_parameter"], "text");
        assert_eq!(d["parameters"][0]["schema"]["schema_type"], "primitive");
        assert_eq!(d["parameters"][0]["schema"]["type"], "string");
        assert!(d.get("aliases").is_none());
        assert!(d["parameters"][0].get("optional").is_none());
        let d = wire("yt");
        assert_eq!(d["aliases"], json!(["youtube"]));
        let format = &d["parameters"][1];
        assert_eq!(format["optional"], true);
        assert_eq!(format["fi.mau.default_value"], "mp3");
        assert_eq!(format["schema"]["schema_type"], "union");
        assert_eq!(
            format["schema"]["variants"][0],
            json!({"schema_type": "literal", "literal_type": "string", "value": "mp3"})
        );
    }

    #[test]
    fn description_round_trips() {
        let c = registry();
        for spec in c.specs() {
            let content = spec.description_content();
            let back: CommandDescriptionEventContent =
                serde_json::from_value(serde_json::to_value(&content).unwrap()).unwrap();
            assert_eq!(back, content);
        }
        // a withdrawn (blank) description is not a description
        assert!(serde_json::from_value::<CommandDescriptionEventContent>(json!({})).is_err());
        assert_eq!(
            serde_json::to_value(BlankCommandDescriptionEventContent {}).unwrap(),
            json!({})
        );
    }
}
