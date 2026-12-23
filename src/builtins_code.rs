use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use deno_task_shell::{ExecuteResult, ShellCommand, ShellCommandContext};
use futures::future::LocalBoxFuture;
use futures::FutureExt;
use grep_matcher::Matcher;
use grep_regex::RegexMatcherBuilder;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::Number;

use crate::args::{FlagSpec, ParseOptions, ParsedArgs, ParsedValue, PosixArgParser};
use crate::shell::search::{WalkConfig, WorkspaceWalk};
use crate::shell::{
    arg_strings, canonicalize_clean, format_path_display, ExecCtx, PathAccess, SegmentPump,
    ShellPipeWriterAdapter, ShellWriteLine as _,
};
use crate::encoding::PipeReaderAdapter;
use crate::workspace_cache;

const MAX_JQ_DEPTH: usize = 64;
const MAX_JQ_REGEX_CACHE: usize = 64;
const MAX_OUTLINE_FILE_BYTES: u64 = 2 * 1024 * 1024;

// ============================================================================
// Insertion-ordered JSON value for `jq` (zero extra crates, O(1) on large maps)
// ============================================================================

const JQ_MAP_INDEX_THRESHOLD: usize = 16;

#[derive(Clone, Debug, Default)]
struct JqMap {
    entries: Vec<(String, Value)>,
    // Boxed so small (<16-key) objects stay 32B instead of 72B on the heap.
    #[allow(clippy::box_collection)]
    index: Option<Box<HashMap<String, usize>>>,
}

impl JqMap {
    fn new() -> Self {
        Self::default()
    }

    fn ensure_index(&mut self) {
        if self.index.is_none() && self.entries.len() >= JQ_MAP_INDEX_THRESHOLD {
            let mut idx = HashMap::with_capacity(self.entries.len() * 2);
            for (i, (k, _)) in self.entries.iter().enumerate() {
                idx.insert(k.clone(), i);
            }
            self.index = Some(Box::new(idx));
        }
    }

    fn insert(&mut self, key: String, val: Value) {
        if let Some(ref mut idx) = self.index {
            if let Some(&pos) = idx.get(&key) {
                self.entries[pos].1 = val;
                return;
            }
            let pos = self.entries.len();
            idx.insert(key.clone(), pos);
            self.entries.push((key, val));
            return;
        }
        if let Some((_, existing)) = self.entries.iter_mut().find(|(k, _)| k == &key) {
            *existing = val;
            return;
        }
        self.entries.push((key, val));
        self.ensure_index();
    }

    fn get(&self, key: &str) -> Option<&Value> {
        if let Some(ref idx) = self.index {
            return idx.get(key).map(|&pos| &self.entries[pos].1);
        }
        self.entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn keys(&self) -> impl Iterator<Item = &String> {
        self.entries.iter().map(|(k, _)| k)
    }

    fn values(&self) -> impl Iterator<Item = &Value> {
        self.entries.iter().map(|(_, v)| v)
    }

    fn iter(&self) -> std::slice::Iter<'_, (String, Value)> {
        self.entries.iter()
    }

    fn sort_keys_recursive(&mut self) {
        self.entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, v) in &mut self.entries {
            v.sort_keys_recursive();
        }
        if let Some(ref mut idx) = self.index {
            idx.clear();
            for (i, (k, _)) in self.entries.iter().enumerate() {
                idx.insert(k.clone(), i);
            }
        }
    }
}

impl<'a> IntoIterator for &'a JqMap {
    type Item = &'a (String, Value);
    type IntoIter = std::slice::Iter<'a, (String, Value)>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter()
    }
}

#[derive(Clone, Debug)]
enum Value {
    Null,
    Bool(bool),
    Number(Number),
    /// A number with more digits than 64 bits or a double hold, as it was written.
    /// It prints and compares exactly; arithmetic rounds it to a double, as in jq 1.7.
    BigNumber(Box<str>),
    String(String),
    Array(Vec<Value>),
    Object(Box<JqMap>),
}

impl Value {
    fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    #[cfg(test)]
    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(n) => n.as_f64(),
            _ => None,
        }
    }

    fn sort_keys_recursive(&mut self) {
        match self {
            Self::Array(arr) => {
                for v in arr {
                    v.sort_keys_recursive();
                }
            }
            Self::Object(map) => map.sort_keys_recursive(),
            _ => {}
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        jq_eq(self, other)
    }
}

impl Serialize for Value {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(b) => serializer.serialize_bool(*b),
            Self::Number(n) => n.serialize(serializer),
            Self::BigNumber(text) => RawValue::from_string(text.to_string())
                .map_err(serde::ser::Error::custom)?
                .serialize(serializer),
            Self::String(s) => serializer.serialize_str(s),
            Self::Array(arr) => {
                let mut seq = serializer.serialize_seq(Some(arr.len()))?;
                for elem in arr {
                    seq.serialize_element(elem)?;
                }
                seq.end()
            }
            Self::Object(map) => {
                let mut m = serializer.serialize_map(Some(map.len()))?;
                for (k, v) in map.iter() {
                    m.serialize_entry(k, v)?;
                }
                m.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct JqVisitor;

        impl<'de> Visitor<'de> for JqVisitor {
            type Value = Value;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any valid JSON value")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
                Ok(Value::Bool(v))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
                Ok(Value::Number(Number::from(v)))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
                Ok(Value::Number(Number::from(v)))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
                Ok(Number::from_f64(v).map(Value::Number).unwrap_or(Value::Null))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
                Ok(Value::String(v.to_owned()))
            }

            fn visit_string<E>(self, v: String) -> Result<Value, E> {
                Ok(Value::String(v))
            }

            fn visit_none<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }

            fn visit_unit<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
                let mut vec = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(elem) = seq.next_element()? {
                    vec.push(elem);
                }
                Ok(Value::Array(vec))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
                let mut map = JqMap::new();
                while let Some((k, v)) = access.next_entry::<String, Value>()? {
                    map.insert(k, v);
                }
                Ok(Value::Object(Box::new(map)))
            }
        }

        deserializer.deserialize_any(JqVisitor)
    }
}

/// Whether a number token would print as another decimal once it is an integer or a double.
fn is_big_number(token: &str) -> bool {
    let mantissa = token.split(['e', 'E']).next().unwrap_or(token);
    let digits = mantissa.bytes().filter(u8::is_ascii_digit).skip_while(|b| *b == b'0').count();
    if digits <= 15 || token.parse::<i64>().is_ok() || token.parse::<u64>().is_ok() {
        return false;
    }
    // Most programs write the shortest digits that name a double, which are at most 17.
    digits > 17
        || !token
            .parse()
            .ok()
            .and_then(Number::from_f64)
            .map(|n| n.to_string())
            .is_some_and(|short| short == token || jq_decimal(&short) == jq_decimal(token))
}

fn has_big_number(json: &str) -> bool {
    let bytes = json.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += 1 + usize::from(bytes[i] == b'\\');
                }
                i += 1;
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                while bytes.get(i).is_some_and(|b| b.is_ascii_digit() || b"+-.eE".contains(b)) {
                    i += 1;
                }
                if i - start > 15 && is_big_number(&json[start..i]) {
                    return true;
                }
            }
            _ => i += 1,
        }
    }
    false
}

/// Reads JSON that has already been parsed once, which also bounds its depth, again
/// with every digit.
fn parse_exact(raw: &RawValue) -> serde_json::Result<Value> {
    struct Entries<'a>(Vec<(String, &'a RawValue)>);
    impl<'de: 'a, 'a> Deserialize<'de> for Entries<'a> {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct EntriesVisitor;
            impl<'de> Visitor<'de> for EntriesVisitor {
                type Value = Vec<(String, &'de RawValue)>;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("an object")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut entries = Vec::new();
                    while let Some(entry) = map.next_entry()? {
                        entries.push(entry);
                    }
                    Ok(entries)
                }
            }
            deserializer.deserialize_map(EntriesVisitor).map(Entries)
        }
    }

    let text = raw.get();
    match text.as_bytes().first() {
        Some(b'[') => {
            let items: Vec<&RawValue> = serde_json::from_str(text)?;
            items.into_iter().map(parse_exact).collect::<Result<_, _>>().map(Value::Array)
        }
        Some(b'{') => {
            let mut map = JqMap::new();
            for (key, value) in serde_json::from_str::<Entries>(text)?.0 {
                map.insert(key, parse_exact(value)?);
            }
            Ok(Value::Object(Box::new(map)))
        }
        Some(b'-' | b'0'..=b'9') if is_big_number(text) => Ok(Value::BigNumber(text.into())),
        _ => serde_json::from_str(text),
    }
}

fn parse_jq_json(text: &str) -> serde_json::Result<Value> {
    let value = serde_json::from_str(text)?;
    if has_big_number(text) {
        parse_exact(serde_json::from_str(text)?)
    } else {
        Ok(value)
    }
}

/// A computed double as jq prints it: `3`, not `3.0`, and the largest double for infinity.
fn jq_float(v: f64) -> Value {
    if v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 {
        return Value::Number(Number::from(v as i64));
    }
    Number::from_f64(v.clamp(f64::MIN, f64::MAX)).map_or(Value::Null, Value::Number)
}

/// The decimal value of a number token: sign, digits after `0.` and exponent.
fn jq_decimal(token: &str) -> (bool, String, i64) {
    let (mantissa, exp) = token.split_once(['e', 'E']).unwrap_or((token, "0"));
    let (int, frac) = mantissa.trim_start_matches('-').split_once('.').unwrap_or((mantissa.trim_start_matches('-'), ""));
    let all = format!("{int}{frac}");
    let digits = all.trim_start_matches('0');
    let exp = exp.parse::<i64>().unwrap_or(0) + int.len() as i64 - (all.len() - digits.len()) as i64;
    let digits = digits.trim_end_matches('0').to_string();
    if digits.is_empty() { (false, digits, i64::MIN) } else { (token.starts_with('-'), digits, exp) }
}

/// Compares two numbers of which at least one is a `BigNumber`.
fn jq_big_cmp(a: &Value, b: &Value) -> std::cmp::Ordering {
    let ((neg_a, digits_a, exp_a), (neg_b, digits_b, exp_b)) =
        (jq_decimal(&jq_value_to_string(a)), jq_decimal(&jq_value_to_string(b)));
    let size = exp_a.cmp(&exp_b).then_with(|| digits_a.cmp(&digits_b));
    neg_b.cmp(&neg_a).then(if neg_a { size.reverse() } else { size })
}

#[cfg(test)]
impl From<serde_json::Value> for Value {
    fn from(v: serde_json::Value) -> Self {
        match v {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(b) => Self::Bool(b),
            serde_json::Value::Number(n) => Self::Number(n),
            serde_json::Value::String(s) => Self::String(s),
            serde_json::Value::Array(a) => Self::Array(a.into_iter().map(Self::from).collect()),
            serde_json::Value::Object(m) => {
                let mut out = JqMap::new();
                for (k, val) in m {
                    out.insert(k, Self::from(val));
                }
                Self::Object(Box::new(out))
            }
        }
    }
}

#[cfg(test)]
impl PartialEq<serde_json::Value> for Value {
    fn eq(&self, other: &serde_json::Value) -> bool {
        let converted = Value::from(other.clone());
        jq_eq(self, &converted)
    }
}

thread_local! {
    static JQ_REGEX_CACHE: RefCell<HashMap<String, Option<grep_regex::RegexMatcher>>> =
        RefCell::new(HashMap::new());
}

const JQ_UNSUPPORTED_REGEX: &str = "a regular expression that the built-in engine cannot read as jq does";

/// The members of POSIX classes, which are Unicode in jq and ASCII in this engine.
const JQ_POSIX_CLASSES: &[(&str, &str)] = &[
    ("alnum", r"\p{Alphabetic}\p{Nd}"),
    ("alpha", r"\p{Alphabetic}"),
    ("ascii", r"\x00-\x7F"),
    ("blank", r"\p{Zs}\t"),
    ("cntrl", r"\p{Cc}"),
    ("digit", r"\d"),
    ("graph", r"[^\s\p{Cc}\p{Cn}]"),
    ("lower", r"\p{Lowercase}"),
    ("print", r"[^\p{Cc}\p{Cn}\p{Zl}\p{Zp}]"),
    ("punct", r"\p{P}\p{S}"),
    ("space", r"\s"),
    ("upper", r"\p{Uppercase}"),
    ("word", r"\p{Alphabetic}\p{M}\p{Nd}\p{Pc}"),
    ("xdigit", "0-9A-Fa-f"),
];

/// The pattern for this engine. `None` if it has syntax that jq's Oniguruma accepts too
/// but reads differently: set operations and nested sets, possessive quantifiers, some
/// escapes and some groups.
fn jq_regex_pattern(pattern: &str) -> Option<String> {
    let bytes = pattern.as_bytes();
    let mut out = String::with_capacity(pattern.len());
    let (mut i, mut copied, mut in_set, mut quantified) = (0, 0, false, false);
    while i < bytes.len() {
        let rest = &bytes[i..];
        let after_quantifier = std::mem::take(&mut quantified);
        match bytes[i] {
            b'\\' => {
                match rest.get(1) {
                    Some(b'<' | b'>' | b'v' | b'u' | b'U') => return None,
                    Some(b'p' | b'P') if rest.get(2) != Some(&b'{') => return None,
                    Some(b'b') if rest.get(2) == Some(&b'{') => return None,
                    _ => {}
                }
                i += 1;
            }
            b'[' if in_set => {
                let (name, after) = pattern[i..].strip_prefix("[:")?.split_once(":]")?;
                let (caret, name) = name.strip_prefix('^').map_or(("", name), |name| ("^", name));
                // jq refuses a class as the end of a range.
                if after.starts_with('-') && !after.starts_with("-]") {
                    return None;
                }
                let (_, members) = JQ_POSIX_CLASSES.iter().find(|(class, _)| *class == name)?;
                out.push_str(&pattern[copied..i]);
                out.push_str(&format!("[{caret}{members}]"));
                copied = pattern.len() - after.len();
                i = copied;
                continue;
            }
            b'[' => {
                in_set = true;
                i += usize::from(rest.get(1) == Some(&b'^'));
                i += usize::from(bytes.get(i + 1) == Some(&b']'));
            }
            b']' => in_set = false,
            b'&' | b'-' | b'~' if in_set && rest.get(1) == Some(&bytes[i]) => return None,
            _ if in_set => {}
            b'+' if after_quantifier => return None,
            b'*' | b'+' | b'?' | b'}' => quantified = true,
            b'(' if rest.get(1) == Some(&b'?') => {
                // `(?P<name>` and flags such as `(?U)`.
                let mut flags = rest[2..].iter().take_while(|b| b.is_ascii_alphabetic() || **b == b'-');
                if flags.any(|b| !b"imsx-".contains(b)) {
                    return None;
                }
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push_str(&pattern[copied..]);
    Some(out)
}

/// jq's `$` also matches before a final line break, which this engine cannot express.
/// `Some(true)` if every `$` of the pattern ends an alternative, so that matching without
/// that line break gives the same answer; `None` if there is no `$`.
fn jq_dollar_is_last(pattern: &str) -> Option<bool> {
    let bytes = pattern.as_bytes();
    let (mut i, mut in_set, mut last) = (0, false, None);
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if bytes.get(i + 1) == Some(&b'z') => return Some(false),
            b'\\' => i += 1,
            b'[' => in_set = true,
            b']' => in_set = false,
            b'$' if !in_set => {
                let next = bytes[i + 1..].iter().find(|b| **b != b')');
                last = Some(last != Some(false) && matches!(next, None | Some(b'|')));
            }
            _ => {}
        }
        i += 1;
    }
    last
}

/// `None` if the built-in engine cannot stand in for jq's.
fn jq_regex_test(pattern: &str, haystack: &str) -> Option<bool> {
    JQ_REGEX_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if !cache.contains_key(pattern) {
            if cache.len() >= MAX_JQ_REGEX_CACHE {
                cache.clear();
            }
            let compiled = jq_regex_pattern(pattern).and_then(|p| RegexMatcherBuilder::new().build(&p).ok());
            cache.insert(pattern.to_string(), compiled);
        }
        let regex = cache.get(pattern)?.as_ref()?;
        if regex.is_match(haystack.as_bytes()).ok()? {
            return Some(true);
        }
        match (haystack.strip_suffix('\n'), jq_dollar_is_last(pattern)) {
            (Some(line), Some(true)) => regex.is_match(line.as_bytes()).ok(),
            (Some(_), Some(false)) => None,
            _ => Some(false),
        }
    })
}

// ============================================================================
// Built-in: `jq` (pure Rust on serde_json)
// ============================================================================

pub struct JqCommand {
    pub(crate) ctx: ExecCtx,
}

impl ShellCommand for JqCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        JqPlan::prepare(&arg_strings(&context.args)).execute(self.ctx.clone(), context)
    }
}

pub(crate) const JQ_SPECS: &[FlagSpec] = &[
    FlagSpec::flag("raw_output", Some('r'), Some("raw-output")),
    FlagSpec::flag("raw_input", Some('R'), Some("raw-input")),
    FlagSpec::flag("compact_output", Some('c'), Some("compact-output")),
    FlagSpec::flag("null_input", Some('n'), Some("null-input")),
    FlagSpec::flag("slurp", Some('s'), Some("slurp")),
    FlagSpec::flag("exit_status", Some('e'), Some("exit-status")),
    FlagSpec::flag("monochrome", Some('M'), Some("monochrome-output")),
    FlagSpec::flag("sort_keys", Some('S'), Some("sort-keys")),
    FlagSpec::pair("arg", None, Some("arg")),
    FlagSpec::pair("argjson", None, Some("argjson")),
    FlagSpec::flag("help", Some('h'), Some("help")),
];

fn is_valid_jq_var_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

// Only documented host options can request an external fallback. Describing
// their arity lets the parser check all bindings even when a host flag comes first.
const JQ_HOST_OPTIONS: &[FlagSpec] = &[
    FlagSpec::flag("host", Some('j'), Some("join-output")),
    FlagSpec::flag("host", Some('a'), Some("ascii-output")),
    FlagSpec::flag("host", Some('b'), Some("binary")),
    FlagSpec::flag("host", Some('C'), Some("color-output")),
    FlagSpec::flag("host", Some('V'), Some("version")),
    FlagSpec::flag("host", Some('f'), Some("from-file")),
    FlagSpec::flag("host", None, Some("raw-output0")),
    FlagSpec::flag("host", None, Some("tab")),
    FlagSpec::flag("host", None, Some("unbuffered")),
    FlagSpec::flag("host", None, Some("stream")),
    FlagSpec::flag("host", None, Some("stream-errors")),
    FlagSpec::flag("host", None, Some("seq")),
    FlagSpec::flag("host", None, Some("args")),
    FlagSpec::flag("host", None, Some("jsonargs")),
    FlagSpec::flag("host", None, Some("build-configuration")),
    FlagSpec::str("host", Some('L'), None),
    FlagSpec::str("host", None, Some("indent")),
    FlagSpec::pair("host", None, Some("rawfile")),
    FlagSpec::pair("host", None, Some("slurpfile")),
];

pub(crate) struct JqProgram {
    parsed: ParsedArgs,
    ast: JqExpr,
    vars: HashMap<String, Value>,
}

pub(crate) enum JqPlan {
    Help,
    Error(i32, String),
    Unsupported(i32, String),
    Run(Box<JqProgram>),
}

impl JqPlan {
    pub(crate) fn prepare(args: &[String]) -> Self {
        let (parsed, host_flag) = match PosixArgParser::parse("jq", JQ_SPECS, args, ParseOptions::default()) {
            Ok(parsed) => (parsed, None),
            Err(original) => {
                let specs = [JQ_SPECS, JQ_HOST_OPTIONS].concat();
                match PosixArgParser::parse("jq", &specs, args, ParseOptions::default()) {
                    Ok(parsed) if parsed.has("host") => (parsed, Some(original)),
                    Ok(_) => return Self::Error(2, original),
                    Err(error) => return Self::Error(2, error),
                }
            }
        };
        // jq 1.7 accepts any argv string (including an empty name) as a
        // named key; only identifiers are eligible for direct variable lookup.
        // Validate even ignored duplicates before considering any fallback.
        let mut vars = HashMap::new();
        let mut named = JqMap::new();
        for (id, value) in parsed.occurrences() {
            let ParsedValue::Pair(name, raw) = value else { continue };
            if name.contains('\0') {
                return Self::Error(2, format!("jq: invalid name for --{id}"));
            }
            let value = match id {
                "arg" => Value::String(raw.clone()),
                "argjson" => match parse_jq_json(raw) {
                    Ok(v) => v,
                    Err(e) => return Self::Error(2, format!(
                        "jq: invalid JSON text passed to --argjson for '{name}': {e}"
                    )),
                },
                _ => continue,
            };
            if named.get(name).is_some() {
                continue;
            }
            if is_valid_jq_var_name(name) && name != "ARGS" {
                vars.insert(name.clone(), value.clone());
            }
            named.insert(name.clone(), value);
        }
        if parsed.has("help") {
            return Self::Help;
        }
        if let Some(reason) = host_flag {
            return Self::Unsupported(2, reason);
        }
        let mut args_obj = JqMap::new();
        args_obj.insert("positional".to_string(), Value::Array(Vec::new()));
        args_obj.insert("named".to_string(), Value::Object(Box::new(named)));
        vars.insert("ARGS".to_string(), Value::Object(Box::new(args_obj)));
        let filter = parsed.positionals().first().map_or(".", String::as_str);
        match parse_jq_expr(filter).and_then(|ast| validate_jq(&ast, &vars).map(|()| ast)) {
            Ok(ast) => Self::Run(Box::new(JqProgram { parsed, ast, vars })),
            Err(error) => match error.kind() {
                JqParseErrorKind::Unsupported(_) => Self::Unsupported(3, error.to_string()),
                JqParseErrorKind::Syntax(_) => Self::Error(3, error.to_string()),
            },
        }
    }

    pub(crate) fn execute(
        self,
        ctx: ExecCtx,
        context: ShellCommandContext,
    ) -> LocalBoxFuture<'static, ExecuteResult> {
        ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        async move {
            let cwd = context.state.cwd().clone();
            let mut stdin = PipeReaderAdapter(context.stdin);
            let mut stdout = ShellPipeWriterAdapter(context.stdout);
            let mut stderr = ShellPipeWriterAdapter(context.stderr);
            let code = tokio::task::spawn_blocking(move || {
                run_prepared_jq(self, &cwd, &ctx, &mut stdin, &mut stdout, &mut stderr)
            }).await.unwrap_or(2);
            ExecuteResult::from_exit_code(code)
        }.boxed_local()
    }
}

pub(crate) fn run_jq_sync<R: std::io::Read + ?Sized, W: std::io::Write + ?Sized>(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
    stdin: &mut R,
    stdout: &mut W,
    stderr: &mut W,
) -> i32 {
    run_prepared_jq(JqPlan::prepare(args), cwd, ctx, stdin, stdout, stderr)
}

pub(crate) fn run_prepared_jq<R: std::io::Read + ?Sized, W: std::io::Write + ?Sized>(
    plan: JqPlan,
    cwd: &Path,
    ctx: &ExecCtx,
    stdin: &mut R,
    stdout: &mut W,
    stderr: &mut W,
) -> i32 {
    let JqProgram { parsed, ast, vars } = match plan {
        JqPlan::Help => {
            let usage = PosixArgParser::format_usage(
                "jq", "[OPTIONS] [FILTER] [FILE...]", "Filter and transform JSON inputs.", JQ_SPECS,
            );
            let _ = stdout.write_all(usage.as_bytes());
            return 0;
        }
        JqPlan::Error(code, msg) | JqPlan::Unsupported(code, msg) => {
            let _ = stderr.write_line(&msg);
            return code;
        }
        JqPlan::Run(program) => *program,
    };
    let raw_out = parsed.has("raw_output");
    let raw_input = parsed.has("raw_input");
    let compact = parsed.has("compact_output");
    let null_input = parsed.has("null_input");
    let slurp = parsed.has("slurp");
    let exit_status = parsed.has("exit_status");
    let sort_keys = parsed.has("sort_keys");
    let files = parsed.into_positionals().into_iter().skip(1).collect::<Vec<_>>();
    // As in jq, a bad record is reported and does not take the results of the others with it.
    // Unlike in jq, whose exit code is that of the last record, a good one after it does not
    // hide the error.
    let mut code = 0;

    let roots = if null_input {
        vec![Value::Null]
    } else {
        let targets = if files.is_empty() {
            vec!["-".to_string()]
        } else {
            files
        };

        let mut inputs: Vec<Value> = Vec::new();
        let mut raw_slurp_buf = String::new();
        'files: for t in targets {
            if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                return 124;
            }
            let raw_bytes = if crate::shell::fence::is_stdin(&t) {
                let mut b = Vec::new();
                if let Err(e) = crate::capture::read_piped_input(stdin, &mut b) {
                    let _ = stderr.write_line(&format!("jq: {e}"));
                    return 2;
                }
                b
            } else if crate::shell::fence::is_null_device(&t) {
                Vec::new()
            } else {
                let full = match ctx.resolve_path(cwd, &t, PathAccess::Read) {
                    Ok(p) => p,
                    Err(msg) => {
                        let _ = stderr.write_line(&msg);
                        return 1;
                    }
                };
                match workspace_cache::global().read_file_verified(&full) {
                    Ok(b) => (*b).clone(),
                    Err(e) => {
                        let _ = stderr.write_line(&format!("jq: {t}: {e}"));
                        return 2;
                    }
                }
            };
            let decoded =
                crate::encoding::decode_vec_smart(raw_bytes, ctx.fallback_preference(), true);
            ctx.record_lossy_replacements(decoded.invalid_sequences);
            let raw_text = decoded.text;
            let text = raw_text.strip_prefix('\u{feff}').unwrap_or(&raw_text);
            if raw_input {
                if slurp {
                    raw_slurp_buf.push_str(text);
                } else {
                    for line in text.lines() {
                        inputs.push(Value::String(line.trim_end_matches('\r').to_string()));
                    }
                }
            } else {
                let first = inputs.len();
                let mut bad = None;
                let de = serde_json::Deserializer::from_str(text).into_iter::<Value>();
                for item in de {
                    if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                        return 124;
                    }
                    match item {
                        Ok(v) => inputs.push(v),
                        Err(e) => {
                            bad = Some(e);
                            break;
                        }
                    }
                }
                if has_big_number(text) {
                    inputs.truncate(first);
                    for item in serde_json::Deserializer::from_str(text).into_iter::<&RawValue>() {
                        match item.and_then(parse_exact) {
                            Ok(v) => inputs.push(v),
                            Err(e) => {
                                bad = Some(e);
                                break;
                            }
                        }
                    }
                }
                if let Some(e) = bad {
                    let _ = stderr.write_line(&format!("jq: JSON parse error: {e}"));
                    code = 4;
                    if slurp {
                        return code;
                    }
                    break 'files;
                }
            }
        }

        if raw_input && slurp {
            vec![Value::String(raw_slurp_buf)]
        } else if slurp {
            vec![Value::Array(inputs)]
        } else {
            inputs
        }
    };
    let mut results = Vec::new();
    let several = roots.len() > 1;
    for (n, root) in roots.iter().enumerate() {
        if ctx.stats.abort_flag.load(Ordering::Relaxed) {
            return 124;
        }
        if let Err(e) = eval_jq_into(&ast, root, &vars, &ctx.stats.abort_flag, &mut results) {
            if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                return 124;
            }
            let place = if several { format!(" (input {})", n + 1) } else { String::new() };
            let _ = stderr.write_line(&format!("{e}{place}"));
            code = if code == 0 { 5 } else { code };
        }
    }

    let mut out = Vec::new();
    let mut last_truthy = false;
    for v in &mut results {
        if ctx.stats.abort_flag.load(Ordering::Relaxed) {
            return 124;
        }
        if sort_keys {
            v.sort_keys_recursive();
        }
        last_truthy = !matches!(v, Value::Null | Value::Bool(false));
        if raw_out {
            if let Value::String(s) = v {
                out.extend_from_slice(s.as_bytes());
                out.push(b'\n');
                continue;
            }
        }
        let encoded = if compact {
            serde_json::to_writer(&mut out, &*v)
        } else {
            serde_json::to_writer_pretty(&mut out, &*v)
        };
        if let Err(e) = encoded {
            let _ = stderr.write_line(&format!("jq: {e}"));
            return 5;
        }
        out.push(b'\n');
    }
    if !out.is_empty() {
        let _ = stdout.write_all(&out);
    }
    if code != 0 {
        code
    } else if exit_status && (!last_truthy || results.is_empty()) {
        1
    } else {
        0
    }
}

#[derive(Clone, Debug)]
enum JqExpr {
    Identity,
    Empty,
    Literal(Value),
    Var(String),
    Pipe(Box<JqExpr>, Box<JqExpr>),
    Comma(Box<JqExpr>, Box<JqExpr>),
    Field(String, bool),
    Index(Box<JqExpr>, bool),
    /// `target[key]` or `target."k_\(.id)"`: evaluates both `target` and `key` against the same input.
    Lookup(Box<(JqExpr, JqExpr)>, bool),
    Slice(Option<Box<JqExpr>>, Option<Box<JqExpr>>, bool),
    Iter(bool),
    Builtin(String, Option<Box<JqExpr>>),
    BinOp(String, Box<JqExpr>, Box<JqExpr>),
    Neg(Box<JqExpr>),
    ArrayCtor(Option<Box<JqExpr>>),
    ObjCtor(Vec<(JqKey, JqExpr)>),
    IfElse(Box<JqExpr>, Box<JqExpr>, Box<JqExpr>),
    /// `"text \(expr) text"`: string interpolation (each `Expr` part renders like `tostring`).
    StrInterp(Box<[JqStrPart]>),
}

#[derive(Clone, Debug)]
enum JqStrPart {
    Lit(String),
    Expr(Box<JqExpr>),
}

#[derive(Clone, Debug)]
enum JqKey {
    Static(String),
    Dynamic(Box<JqExpr>),
}

impl Drop for JqExpr {
    fn drop(&mut self) {
        fn drain_children(node: &mut JqExpr, stack: &mut Vec<JqExpr>) {
            match node {
                JqExpr::Identity
                | JqExpr::Empty
                | JqExpr::Literal(_)
                | JqExpr::Var(_)
                | JqExpr::Field(_, _)
                | JqExpr::Iter(_) => {}
                JqExpr::Pipe(a, b) | JqExpr::Comma(a, b) | JqExpr::BinOp(_, a, b) => {
                    stack.push(std::mem::replace(a.as_mut(), JqExpr::Empty));
                    stack.push(std::mem::replace(b.as_mut(), JqExpr::Empty));
                }
                JqExpr::Index(a, _) | JqExpr::Neg(a) => {
                    stack.push(std::mem::replace(a.as_mut(), JqExpr::Empty));
                }
                JqExpr::Lookup(pair, _) => {
                    stack.push(std::mem::replace(&mut pair.0, JqExpr::Empty));
                    stack.push(std::mem::replace(&mut pair.1, JqExpr::Empty));
                }
                JqExpr::Slice(a, b, _) => {
                    if let Some(x) = a {
                        stack.push(std::mem::replace(x.as_mut(), JqExpr::Empty));
                    }
                    if let Some(x) = b {
                        stack.push(std::mem::replace(x.as_mut(), JqExpr::Empty));
                    }
                }
                JqExpr::Builtin(_, opt) | JqExpr::ArrayCtor(opt) => {
                    if let Some(x) = opt {
                        stack.push(std::mem::replace(x.as_mut(), JqExpr::Empty));
                    }
                }
                JqExpr::ObjCtor(entries) => {
                    for (k, v) in std::mem::take(entries) {
                        if let JqKey::Dynamic(ke) = k {
                            stack.push(*ke);
                        }
                        stack.push(v);
                    }
                }
                JqExpr::IfElse(c, t, e) => {
                    stack.push(std::mem::replace(c.as_mut(), JqExpr::Empty));
                    stack.push(std::mem::replace(t.as_mut(), JqExpr::Empty));
                    stack.push(std::mem::replace(e.as_mut(), JqExpr::Empty));
                }
                JqExpr::StrInterp(parts) => {
                    for p in std::mem::take(parts).into_vec() {
                        if let JqStrPart::Expr(e) = p {
                            stack.push(*e);
                        }
                    }
                }
            }
        }
        let mut stack = Vec::new();
        drain_children(self, &mut stack);
        while let Some(mut node) = stack.pop() {
            drain_children(&mut node, &mut stack);
        }
    }
}

/// Why a jq filter failed to compile. Boxed to 8 bytes so deep recursive
/// `Result<(JqExpr, usize), JqParseError>` debug stack frames fit inside tight
/// 512 KiB / Windows ARM64 stacks.
#[derive(Clone, Debug, PartialEq)]
enum JqParseErrorKind {
    Syntax(String),
    Unsupported(&'static str),
}

#[derive(Clone, Debug, PartialEq)]
struct JqParseError(Box<JqParseErrorKind>);

impl JqParseError {
    #[allow(non_snake_case)]
    fn Unsupported(what: &'static str) -> Self {
        Self(Box::new(JqParseErrorKind::Unsupported(what)))
    }

    fn kind(&self) -> &JqParseErrorKind {
        &self.0
    }
}

impl From<String> for JqParseError {
    fn from(msg: String) -> Self {
        Self(Box::new(JqParseErrorKind::Syntax(msg)))
    }
}

impl From<&str> for JqParseError {
    fn from(msg: &str) -> Self {
        Self(Box::new(JqParseErrorKind::Syntax(msg.to_string())))
    }
}

impl std::fmt::Display for JqParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind() {
            JqParseErrorKind::Syntax(msg) => f.write_str(msg),
            JqParseErrorKind::Unsupported(what) => {
                write!(f, "jq: unsupported in built-in jq: {what}")
            }
        }
    }
}

const JQ_UNSUPPORTED_UPDATE: &str = "assignment/update operators (=, |=, +=, -=, *=, /=, %=, //=)";
const JQ_UNSUPPORTED_FUNCTION: &str = "a function outside the built-in jq subset";

#[derive(Clone, Debug, PartialEq)]
enum JqStrPartRaw {
    Lit(String),
    Expr(String),
}

#[derive(Clone, Debug, PartialEq)]
enum JqTokKind {
    Dot,
    Tsv,
    Ident(String),
    Var(String),
    Int(i64),
    UInt(u64),
    Float(f64),
    Big(Box<str>),
    Str(String),
    StrInterp(Box<[JqStrPartRaw]>),
    Pipe,
    Comma,
    Colon,
    Question,
    LParen,
    RParen,
    LBrack,
    RBrack,
    LBrace,
    RBrace,
    Eq,
    Ne,
    Le,
    Ge,
    Lt,
    Gt,
    Plus,
    Minus,
    Star,
    Slash,
    Alt,
    Percent,
}

#[derive(Clone, Debug)]
struct JqTok {
    kind: JqTokKind,
    ws_before: bool,
}

fn decode_jq_str_chunk(chunk: &str) -> Result<String, String> {
    serde_json::from_str::<String>(&format!("\"{chunk}\""))
        .map_err(|e| format!("jq: invalid string literal: {e}"))
}

/// Scans a `\(...)` interpolation body starting just after `\(`; returns its raw source
/// and the index just past the matching `)`. Nested strings (which may hold parens or
/// further interpolations) and `#` comments are skipped; nesting is depth-bounded.
fn scan_jq_interp_expr(src: &str, start: usize, depth: usize) -> Result<(String, usize), String> {
    if depth > MAX_JQ_DEPTH {
        return Err("jq: filter nesting exceeds maximum depth".into());
    }
    let bytes = src.as_bytes();
    let mut paren_depth = 1usize;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'"' => {
                let (_, next) = scan_jq_string_literal(src, i, depth + 1)?;
                i = next;
            }
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                paren_depth -= 1;
                i += 1;
                if paren_depth == 0 {
                    return Ok((src[start..i - 1].to_string(), i));
                }
            }
            _ => i += 1,
        }
    }
    Err("jq: unterminated string interpolation".into())
}

/// Scans a jq string starting at `src[start] == '"'`; returns its token (plain `Str`
/// when no unescaped `\(` appears) and the index just past the closing quote.
fn scan_jq_string_literal(src: &str, start: usize, depth: usize) -> Result<(JqTokKind, usize), String> {
    if depth > MAX_JQ_DEPTH {
        return Err("jq: filter nesting exceeds maximum depth".into());
    }
    let bytes = src.as_bytes();
    let mut parts: Vec<JqStrPartRaw> = Vec::new();
    let mut chunk_start = start + 1;
    let mut has_interp = false;
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                if has_interp {
                    if chunk_start < i {
                        parts.push(JqStrPartRaw::Lit(decode_jq_str_chunk(&src[chunk_start..i])?));
                    }
                    return Ok((JqTokKind::StrInterp(parts.into_boxed_slice()), i + 1));
                }
                let s = serde_json::from_str::<String>(&src[start..=i])
                    .map_err(|e| format!("jq: invalid string literal: {e}"))?;
                return Ok((JqTokKind::Str(s), i + 1));
            }
            b'\\' if bytes.get(i + 1) == Some(&b'(') => {
                if chunk_start < i {
                    parts.push(JqStrPartRaw::Lit(decode_jq_str_chunk(&src[chunk_start..i])?));
                }
                has_interp = true;
                let (raw, next) = scan_jq_interp_expr(src, i + 2, depth)?;
                parts.push(JqStrPartRaw::Expr(raw));
                i = next;
                chunk_start = i;
            }
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
    Err("jq: unterminated string literal".into())
}

fn tokenize_jq(src: &str) -> Result<Vec<JqTok>, JqParseError> {
    let mut toks = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut ws_before = true;

    while i < bytes.len() {
        let ch = src[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            ws_before = true;
            i += ch.len_utf8();
            continue;
        }
        if ch == '#' {
            ws_before = true;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        let cur_ws = ws_before;
        ws_before = false;

        if ch == '"' {
            let (kind, next) = scan_jq_string_literal(src, i, 0)?;
            toks.push(JqTok {
                kind,
                ws_before: cur_ws,
            });
            i = next;
            continue;
        }

        if ch.is_ascii_digit() || (ch == '.' && bytes.get(i + 1).is_some_and(|b| b.is_ascii_digit())) {
            let start = i;
            let mut is_float = false;
            if ch == '.' {
                is_float = true;
                i += 1;
            }
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'.' && bytes.get(i + 1).is_some_and(|b| b.is_ascii_digit()) {
                is_float = true;
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
                is_float = true;
                i += 1;
                if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                    i += 1;
                }
                if i >= bytes.len() || !bytes[i].is_ascii_digit() {
                    return Err(format!("jq: invalid number literal '{}'", &src[start..i]).into());
                }
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let num_str = &src[start..i];
            let kind = if num_str.starts_with(|c: char| c.is_ascii_digit()) && is_big_number(num_str) {
                JqTokKind::Big(num_str.into())
            } else if is_float {
                let f = num_str
                    .parse::<f64>()
                    .map_err(|_| format!("jq: invalid number '{num_str}'"))?;
                if !f.is_finite() {
                    return Err(format!("jq: non-finite number '{num_str}'").into());
                }
                JqTokKind::Float(f)
            } else if let Ok(v) = num_str.parse::<i64>() {
                JqTokKind::Int(v)
            } else if let Ok(v) = num_str.parse::<u64>() {
                JqTokKind::UInt(v)
            } else {
                let f = num_str
                    .parse::<f64>()
                    .map_err(|_| format!("jq: invalid number '{num_str}'"))?;
                if !f.is_finite() {
                    return Err(format!("jq: non-finite number '{num_str}'").into());
                }
                JqTokKind::Float(f)
            };
            toks.push(JqTok {
                kind,
                ws_before: cur_ws,
            });
            continue;
        }

        if ch == '$' {
            i += 1;
            let start = i;
            if i < bytes.len() && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                toks.push(JqTok {
                    kind: JqTokKind::Var(src[start..i].to_string()),
                    ws_before: cur_ws,
                });
                continue;
            }
            return Err("jq: expected variable name after '$'".into());
        }

        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            toks.push(JqTok {
                kind: JqTokKind::Ident(src[start..i].to_string()),
                ws_before: cur_ws,
            });
            continue;
        }

        // Real jq syntax outside the built-in subset is `Unsupported` (host-`jq`
        // fallback eligible), never a syntax error.
        let two = src.get(i..i + 2).unwrap_or("");
        if src[i..].starts_with("//=") || matches!(two, "|=" | "+=" | "-=" | "*=" | "/=" | "%=") {
            return Err(JqParseError::Unsupported(JQ_UNSUPPORTED_UPDATE));
        }
        match ch {
            '=' if two != "==" => return Err(JqParseError::Unsupported(JQ_UNSUPPORTED_UPDATE)),
            '.' if two == ".." => {
                return Err(JqParseError::Unsupported("recursive descent `..`"));
            }
            ';' => {
                return Err(JqParseError::Unsupported("multi-argument functions (`;`)"));
            }
            '@' => {
                let format = src[i + 1..].split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next().unwrap_or_default();
                if !matches!(format, "base64" | "base64d" | "uri" | "csv" | "tsv" | "sh" | "html" | "text" | "json") {
                    return Err(format!("jq: unknown format @{format}").into());
                }
                if format == "tsv" {
                    toks.push(JqTok { kind: JqTokKind::Tsv, ws_before: cur_ws });
                    i += 4;
                    continue;
                }
                return Err(JqParseError::Unsupported(
                    "`@format` strings (@csv, @tsv, @json, @base64, @uri, @html, @sh, ...)",
                ));
            }
            _ => {}
        }
        let kind = match two {
            "//" => {
                i += 2;
                JqTokKind::Alt
            }
            "==" => {
                i += 2;
                JqTokKind::Eq
            }
            "!=" => {
                i += 2;
                JqTokKind::Ne
            }
            "<=" => {
                i += 2;
                JqTokKind::Le
            }
            ">=" => {
                i += 2;
                JqTokKind::Ge
            }
            _ => {
                i += ch.len_utf8();
                match ch {
                    '.' => JqTokKind::Dot,
                    '|' => JqTokKind::Pipe,
                    ',' => JqTokKind::Comma,
                    ':' => JqTokKind::Colon,
                    '?' => JqTokKind::Question,
                    '(' => JqTokKind::LParen,
                    ')' => JqTokKind::RParen,
                    '[' => JqTokKind::LBrack,
                    ']' => JqTokKind::RBrack,
                    '{' => JqTokKind::LBrace,
                    '}' => JqTokKind::RBrace,
                    '<' => JqTokKind::Lt,
                    '>' => JqTokKind::Gt,
                    '+' => JqTokKind::Plus,
                    '-' => JqTokKind::Minus,
                    '*' => JqTokKind::Star,
                    '/' => JqTokKind::Slash,
                    '%' => JqTokKind::Percent,
                    other => return Err(format!("jq: unexpected character '{other}'").into()),
                }
            }
        };
        toks.push(JqTok {
            kind,
            ws_before: cur_ws,
        });
    }
    Ok(toks)
}

struct JqParser {
    toks: Vec<JqTok>,
    pos: usize,
}

impl JqParser {
    fn peek(&self) -> Option<&JqTok> {
        self.toks.get(self.pos)
    }

    fn next(&mut self) -> Option<JqTok> {
        let t = self.toks.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn eat(&mut self, expected: &JqTokKind) -> bool {
        if self.peek().is_some_and(|t| &t.kind == expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: &JqTokKind, msg: &str) -> Result<(), String> {
        if self.eat(expected) {
            Ok(())
        } else {
            Err(msg.to_string())
        }
    }

    fn check_height(height: usize) -> Result<usize, String> {
        if height > MAX_JQ_DEPTH {
            Err("jq: filter nesting exceeds maximum depth".into())
        } else {
            Ok(height)
        }
    }

    fn parse_expr(
        &mut self,
        min_bp: u8,
        allow_comma: bool,
        depth: usize,
    ) -> Result<(JqExpr, usize), JqParseError> {
        if depth > MAX_JQ_DEPTH {
            return Err("jq: filter nesting exceeds maximum depth".into());
        }
        let (mut lhs, mut lhs_h) = self.parse_prefix(depth)?;

        while let Some(tok) = self.peek() {
            let (l_bp, r_bp, op_name): (u8, u8, &str) = match &tok.kind {
                JqTokKind::Pipe => (1, 2, "|"),
                JqTokKind::Comma if allow_comma => (3, 4, ","),
                JqTokKind::Alt => (6, 5, "//"),
                JqTokKind::Ident(id) if id == "or" => (7, 8, "or"),
                JqTokKind::Ident(id) if id == "and" => (9, 10, "and"),
                JqTokKind::Eq => (11, 12, "=="),
                JqTokKind::Ne => (11, 12, "!="),
                JqTokKind::Lt => (11, 12, "<"),
                JqTokKind::Le => (11, 12, "<="),
                JqTokKind::Gt => (11, 12, ">"),
                JqTokKind::Ge => (11, 12, ">="),
                JqTokKind::Plus => (13, 14, "+"),
                JqTokKind::Minus => (13, 14, "-"),
                JqTokKind::Star => (15, 16, "*"),
                JqTokKind::Slash => (15, 16, "/"),
                JqTokKind::Percent => (15, 16, "%"),
                JqTokKind::Ident(id) if id == "as" => {
                    return Err(JqParseError::Unsupported("`as` variable bindings / destructuring"));
                }
                _ => break,
            };
            if l_bp < min_bp {
                break;
            }
            self.pos += 1;
            let (rhs, rhs_h) = self.parse_expr(r_bp, allow_comma, depth + 1)?;
            lhs_h = Self::check_height(1 + lhs_h.max(rhs_h))?;
            lhs = match op_name {
                "|" => JqExpr::Pipe(Box::new(lhs), Box::new(rhs)),
                "," => JqExpr::Comma(Box::new(lhs), Box::new(rhs)),
                other => JqExpr::BinOp(other.to_string(), Box::new(lhs), Box::new(rhs)),
            };
        }
        Ok((lhs, lhs_h))
    }

    /// Parses the `\(...)` bodies of an interpolated string token. Each body is
    /// re-tokenized and parsed one level deeper, so nesting stays depth-bounded.
    #[inline(never)]
    fn parse_str_interp(
        &mut self,
        parts: Box<[JqStrPartRaw]>,
        depth: usize,
    ) -> Result<(JqExpr, usize), JqParseError> {
        if depth > MAX_JQ_DEPTH {
            return Err("jq: filter nesting exceeds maximum depth".into());
        }
        let mut out = Vec::with_capacity(parts.len());
        let mut max_child_h = 0usize;
        for part in parts.into_vec() {
            match part {
                JqStrPartRaw::Lit(s) => out.push(JqStrPart::Lit(s)),
                JqStrPartRaw::Expr(raw) => {
                    let toks = tokenize_jq(&raw)?;
                    if toks.is_empty() {
                        return Err("jq: empty string interpolation".into());
                    }
                    let mut sub = JqParser { toks, pos: 0 };
                    let (expr, h) = sub.parse_expr(0, true, depth + 1)?;
                    if sub.pos != sub.toks.len() {
                        return Err("jq: syntax error in string interpolation".into());
                    }
                    max_child_h = max_child_h.max(h);
                    out.push(JqStrPart::Expr(Box::new(expr)));
                }
            }
        }
        Ok((JqExpr::StrInterp(out.into_boxed_slice()), Self::check_height(1 + max_child_h)?))
    }

    /// `."k_\(.id)"` / `.a."k_\(.id)"`: an interpolated key is a dynamic index.
    fn interp_index(
        &mut self,
        parts: Box<[JqStrPartRaw]>,
        depth: usize,
    ) -> Result<(JqExpr, usize), JqParseError> {
        let (key, key_h) = self.parse_str_interp(parts, depth)?;
        let opt = self.eat(&JqTokKind::Question);
        Ok((JqExpr::Index(Box::new(key), opt), Self::check_height(1 + key_h)?))
    }

    #[inline(never)]
    fn parse_dot(&mut self, depth: usize) -> Result<(JqExpr, usize), JqParseError> {
        let Some(next_tok) = self.peek().filter(|t| !t.ws_before) else {
            return Ok((JqExpr::Identity, 1));
        };
        match &next_tok.kind {
            JqTokKind::Ident(name) | JqTokKind::Str(name) => {
                let name = name.clone();
                self.pos += 1;
                let opt = self.eat(&JqTokKind::Question);
                Ok((JqExpr::Field(name, opt), 1))
            }
            JqTokKind::StrInterp(parts) => {
                let parts = parts.clone();
                self.pos += 1;
                self.interp_index(parts, depth)
            }
            _ => Ok((JqExpr::Identity, 1)),
        }
    }

    #[inline(never)]
    fn parse_neg(&mut self, depth: usize) -> Result<(JqExpr, usize), JqParseError> {
        let (rhs, rhs_h) = self.parse_expr(17, true, depth + 1)?;
        match rhs {
            JqExpr::Literal(Value::Number(ref n)) => {
                if n.as_u64() == Some((i64::MAX as u64) + 1) {
                    Ok((JqExpr::Literal(Value::Number(Number::from(i64::MIN))), 1))
                } else if let Some(iv) = n.as_i64().and_then(|x| x.checked_neg()) {
                    Ok((JqExpr::Literal(Value::Number(Number::from(iv))), 1))
                } else {
                    Ok((JqExpr::Literal(jq_float(-n.as_f64().unwrap_or(0.0))), 1))
                }
            }
            other => Ok((JqExpr::Neg(Box::new(other)), Self::check_height(1 + rhs_h)?)),
        }
    }

    #[inline(never)]
    fn parse_array_ctor(&mut self, depth: usize) -> Result<(JqExpr, usize), JqParseError> {
        if self.eat(&JqTokKind::RBrack) {
            Ok((JqExpr::ArrayCtor(None), 1))
        } else {
            let (inner, inner_h) = self.parse_expr(0, true, depth + 1)?;
            self.expect(&JqTokKind::RBrack, "jq: unmatched '['")?;
            Ok((
                JqExpr::ArrayCtor(Some(Box::new(inner))),
                Self::check_height(1 + inner_h)?,
            ))
        }
    }

    /// Parses an object entry's key (and any shorthand value when `:` is absent).
    /// Outlined with `#[inline(never)]` so `parse_obj_ctor` keeps a tiny debug stack frame
    /// with only one `parse_expr` call slot (critical for 512 KiB / ARM64 stacks).
    #[inline(never)]
    fn parse_obj_key(
        &mut self,
        depth: usize,
    ) -> Result<(JqKey, usize, Option<JqExpr>), JqParseError> {
        let key_tok = self.next().ok_or_else(|| "jq: unmatched '{'".to_string())?;
        match key_tok.kind {
            JqTokKind::LParen => {
                let (k_expr, k_h) = self.parse_expr(0, true, depth + 1)?;
                self.expect(&JqTokKind::RParen, "jq: unmatched '(' in object key")?;
                self.expect(&JqTokKind::Colon, "jq: expected ':' after dynamic object key")?;
                Ok((JqKey::Dynamic(Box::new(k_expr)), k_h, None))
            }
            JqTokKind::Ident(name) | JqTokKind::Str(name) => {
                if self.eat(&JqTokKind::Colon) {
                    Ok((JqKey::Static(name), 0, None))
                } else {
                    Ok((JqKey::Static(name.clone()), 1, Some(JqExpr::Field(name, false))))
                }
            }
            JqTokKind::Var(name) => {
                if self.eat(&JqTokKind::Colon) {
                    // `{$k: v}`: the key is the value of `$k` (must be a string at runtime)
                    Ok((JqKey::Dynamic(Box::new(JqExpr::Var(name))), 0, None))
                } else {
                    Ok((JqKey::Static(name.clone()), 1, Some(JqExpr::Var(name))))
                }
            }
            JqTokKind::StrInterp(parts) => {
                let (k_expr, k_h) = self.parse_str_interp(parts, depth + 1)?;
                self.expect(
                    &JqTokKind::Colon,
                    "jq: expected ':' after interpolated object key",
                )?;
                Ok((JqKey::Dynamic(Box::new(k_expr)), k_h, None))
            }
            _ => Err("jq: expected object key".into()),
        }
    }

    #[inline(never)]
    fn parse_obj_ctor(&mut self, depth: usize) -> Result<(JqExpr, usize), JqParseError> {
        let mut entries = Vec::new();
        let mut max_child_h = 0usize;
        if !self.eat(&JqTokKind::RBrace) {
            loop {
                let (key, k_h, shorthand) = self.parse_obj_key(depth)?;
                let (v_expr, v_h) = match shorthand {
                    Some(v) => (v, 1),
                    None => self.parse_expr(0, false, depth + 1)?,
                };
                max_child_h = max_child_h.max(k_h).max(v_h);
                entries.push((key, v_expr));
                if self.eat(&JqTokKind::Comma) {
                    continue;
                }
                self.expect(&JqTokKind::RBrace, "jq: expected '}' or ',' in object")?;
                break;
            }
        }
        let h = if entries.is_empty() {
            1
        } else {
            Self::check_height(1 + max_child_h)?
        };
        Ok((JqExpr::ObjCtor(entries), h))
    }

    #[inline(never)]
    fn parse_if_expr(&mut self, depth: usize) -> Result<(JqExpr, usize), JqParseError> {
        let mut branches: Vec<(JqExpr, usize, JqExpr, usize)> = Vec::new();
        loop {
            if branches.len() >= MAX_JQ_DEPTH {
                return Err("jq: filter nesting exceeds maximum depth".into());
            }
            let (cond, c_h) = self.parse_expr(0, true, depth + 1)?;
            match self.next() {
                Some(t) if matches!(&t.kind, JqTokKind::Ident(s) if s == "then") => {}
                _ => return Err("jq: expected 'then' in if expression".into()),
            }
            let (then_br, t_h) = self.parse_expr(0, true, depth + 1)?;
            branches.push((cond, c_h, then_br, t_h));
            if self.peek().is_some_and(|t| matches!(&t.kind, JqTokKind::Ident(s) if s == "elif")) {
                self.pos += 1;
                continue;
            }
            break;
        }
        let (mut acc, mut acc_h) = if self
            .peek()
            .is_some_and(|t| matches!(&t.kind, JqTokKind::Ident(s) if s == "else"))
        {
            self.pos += 1;
            self.parse_expr(0, true, depth + 1)?
        } else {
            (JqExpr::Identity, 1)
        };
        match self.next() {
            Some(t) if matches!(&t.kind, JqTokKind::Ident(s) if s == "end") => {}
            _ => return Err("jq: expected 'end' to close if expression".into()),
        }
        for (c, c_h, t, t_h) in branches.into_iter().rev() {
            acc_h = Self::check_height(1 + c_h.max(t_h).max(acc_h))?;
            acc = JqExpr::IfElse(Box::new(c), Box::new(t), Box::new(acc));
        }
        Ok((acc, acc_h))
    }

    #[inline(never)]
    fn parse_ident_expr(&mut self, name: String, depth: usize) -> Result<(JqExpr, usize), JqParseError> {
        match name.as_str() {
            "null" => Ok((JqExpr::Literal(Value::Null), 1)),
            "true" => Ok((JqExpr::Literal(Value::Bool(true)), 1)),
            "false" => Ok((JqExpr::Literal(Value::Bool(false)), 1)),
            "empty" => Ok((JqExpr::Empty, 1)),
            "if" => self.parse_if_expr(depth),
            "length" | "keys" | "keys_unsorted" | "values" | "type" | "reverse" | "unique"
            | "add" | "min" | "max" | "to_entries" | "from_entries" | "tojson" | "fromjson"
            | "tonumber" | "tostring" | "not" | "sort" | "ascii_downcase" | "ascii_upcase" => {
                Ok((JqExpr::Builtin(name, None), 1))
            }
            "first" | "last" | "any" | "all" | "flatten" => {
                if self.eat(&JqTokKind::LParen) {
                    let (arg, arg_h) = self.parse_expr(0, true, depth + 1)?;
                    self.expect(&JqTokKind::RParen, &format!("jq: unmatched '(' in '{name}'"))?;
                    Ok((
                        JqExpr::Builtin(name, Some(Box::new(arg))),
                        Self::check_height(1 + arg_h)?,
                    ))
                } else {
                    Ok((JqExpr::Builtin(name, None), 1))
                }
            }
            "select" | "map" | "sort_by" | "group_by" | "has" | "contains"
            | "startswith" | "endswith" | "test" | "split" | "join" | "ltrimstr" | "rtrimstr" => {
                self.expect(&JqTokKind::LParen, &format!("jq: '{name}' requires '(...)' argument"))?;
                let (arg, arg_h) = self.parse_expr(0, true, depth + 1)?;
                self.expect(&JqTokKind::RParen, &format!("jq: unmatched '(' in '{name}'"))?;
                Ok((
                    JqExpr::Builtin(name, Some(Box::new(arg))),
                    Self::check_height(1 + arg_h)?,
                ))
            }
            "reduce" | "foreach" => Err(JqParseError::Unsupported("`reduce` / `foreach`")),
            "try" | "catch" => Err(JqParseError::Unsupported("`try` / `catch`")),
            "def" => Err(JqParseError::Unsupported("function definitions (`def`)")),
            "label" | "break" | "import" | "include" | "module" => Err(JqParseError::Unsupported(
                "`label` / `break` / `import` / `include` / `module`",
            )),
            "then" | "elif" | "else" | "end" | "as" | "and" | "or" => {
                Err(format!("jq: syntax error: unexpected keyword '{name}'").into())
            }
            // Preserve the fork's no-fallback rule for misspelled names.
            "sub" | "gsub" | "match" | "capture" | "scan" | "splits" | "walk"
            | "while" | "until" | "recurse" | "paths" | "leaf_paths" | "getpath"
            | "setpath" | "delpaths" | "del" | "range" | "limit" | "isempty"
            | "indices" | "index" | "rindex" | "transpose" | "combinations" | "floor"
            | "ceil" | "round" | "fabs" | "sqrt" | "pow" | "env" | "input" | "inputs"
            | "debug" | "error" | "builtins" | "nth" | "in" | "map_values" | "unique_by"
            | "min_by" | "max_by" | "numbers" | "strings" | "booleans" | "arrays"
            | "objects" | "nulls" | "iterables" | "scalars" | "normals" | "finites"
            | "inside" | "with_entries" | "explode" | "implode" => {
                Err(JqParseError::Unsupported(JQ_UNSUPPORTED_FUNCTION))
            }
            _ => Err(format!("jq: {name} is not defined").into()),
        }
    }

    #[inline(never)]
    fn parse_postfix_brack(&mut self, depth: usize) -> Result<(JqExpr, usize), JqParseError> {
        if self.eat(&JqTokKind::RBrack) {
            let opt = self.eat(&JqTokKind::Question);
            Ok((JqExpr::Iter(opt), 1))
        } else if self.eat(&JqTokKind::Colon) {
            let (end_e, end_h) = if self.peek().is_some_and(|t| t.kind == JqTokKind::RBrack) {
                (None, 0)
            } else {
                let (e, h) = self.parse_expr(0, true, depth + 1)?;
                (Some(Box::new(e)), h)
            };
            self.expect(&JqTokKind::RBrack, "jq: unmatched '['")?;
            let opt = self.eat(&JqTokKind::Question);
            Ok((JqExpr::Slice(None, end_e, opt), Self::check_height(1 + end_h)?))
        } else {
            let (idx_e, idx_h) = self.parse_expr(0, true, depth + 1)?;
            if self.eat(&JqTokKind::Colon) {
                let (end_e, end_h) = if self.peek().is_some_and(|t| t.kind == JqTokKind::RBrack) {
                    (None, 0)
                } else {
                    let (e, h) = self.parse_expr(0, true, depth + 1)?;
                    (Some(Box::new(e)), h)
                };
                self.expect(&JqTokKind::RBrack, "jq: unmatched '['")?;
                let opt = self.eat(&JqTokKind::Question);
                Ok((
                    JqExpr::Slice(Some(Box::new(idx_e)), end_e, opt),
                    Self::check_height(1 + idx_h.max(end_h))?,
                ))
            } else {
                self.expect(&JqTokKind::RBrack, "jq: unmatched '['")?;
                let opt = self.eat(&JqTokKind::Question);
                Ok((JqExpr::Index(Box::new(idx_e), opt), Self::check_height(1 + idx_h)?))
            }
        }
    }

    #[inline(never)]
    fn parse_postfix_dot(&mut self, depth: usize) -> Result<(JqExpr, usize), JqParseError> {
        let field_tok = self.next().ok_or_else(|| "jq: trailing '.' in path".to_string())?;
        if field_tok.ws_before {
            return Err("jq: unexpected whitespace after '.'".into());
        }
        match field_tok.kind {
            JqTokKind::Ident(n) | JqTokKind::Str(n) => {
                let opt = self.eat(&JqTokKind::Question);
                Ok((JqExpr::Field(n, opt), 1))
            }
            JqTokKind::StrInterp(parts) => self.interp_index(parts, depth),
            _ => Err("jq: expected field name after '.'".into()),
        }
    }

    #[inline(never)]
    fn parse_non_paren(&mut self, depth: usize) -> Result<(JqExpr, usize), JqParseError> {
        let tok = self.next().ok_or_else(|| "jq: unexpected end of filter".to_string())?;
        match tok.kind {
            JqTokKind::Dot => self.parse_dot(depth),
            JqTokKind::Minus => self.parse_neg(depth),
            JqTokKind::LBrack => self.parse_array_ctor(depth),
            JqTokKind::LBrace => self.parse_obj_ctor(depth),
            JqTokKind::Int(i) => Ok((JqExpr::Literal(Value::Number(Number::from(i))), 1)),
            JqTokKind::Big(text) => Ok((JqExpr::Literal(Value::BigNumber(text)), 1)),
            JqTokKind::UInt(u) => Ok((JqExpr::Literal(Value::Number(Number::from(u))), 1)),
            JqTokKind::Float(f) => {
                let num = Number::from_f64(f).ok_or_else(|| "jq: invalid float".to_string())?;
                Ok((JqExpr::Literal(Value::Number(num)), 1))
            }
            JqTokKind::Str(s) => Ok((JqExpr::Literal(Value::String(s)), 1)),
            JqTokKind::StrInterp(parts) => self.parse_str_interp(parts, depth),
            JqTokKind::Var(name) => {
                // `$x?`: a variable lookup cannot raise, so `?` is a no-op
                self.eat(&JqTokKind::Question);
                Ok((JqExpr::Var(name), 1))
            }
            JqTokKind::Tsv => {
                if self.peek().is_some_and(|t| matches!(t.kind, JqTokKind::Str(_) | JqTokKind::StrInterp(_))) {
                    Err(JqParseError::Unsupported("@tsv template strings"))
                } else {
                    Ok((JqExpr::Builtin("@tsv".into(), None), 1))
                }
            }
            JqTokKind::Ident(name) if name == "if" => self.parse_if_expr(depth),
            JqTokKind::Ident(name) => self.parse_ident_expr(name, depth),
            _ => Err("jq: syntax error in filter".into()),
        }
    }

    #[inline(never)]
    fn parse_postfix_loop(
        &mut self,
        mut expr: JqExpr,
        mut expr_h: usize,
        depth: usize,
    ) -> Result<(JqExpr, usize), JqParseError> {
        // Postfix chaining: `[...]`, `.field`, `.field?`, `[]?`
        while let Some(next_tok) = self.peek() {
            match &next_tok.kind {
                JqTokKind::LBrack => {
                    self.pos += 1;
                    let (mut stage, stage_h) = self.parse_postfix_brack(depth)?;
                    if matches!(expr, JqExpr::Identity) {
                        expr = stage;
                        expr_h = stage_h;
                    } else {
                        expr_h = Self::check_height(1 + expr_h.max(stage_h))?;
                        expr = if let JqExpr::Index(ref mut key, opt) = stage {
                            let k = std::mem::replace(key.as_mut(), JqExpr::Empty);
                            JqExpr::Lookup(Box::new((expr, k)), opt)
                        } else {
                            JqExpr::Pipe(Box::new(expr), Box::new(stage))
                        };
                    }
                }
                JqTokKind::Dot if !next_tok.ws_before => {
                    self.pos += 1;
                    let (mut stage, stage_h) = self.parse_postfix_dot(depth)?;
                    if matches!(expr, JqExpr::Identity) {
                        expr = stage;
                        expr_h = stage_h;
                    } else {
                        expr_h = Self::check_height(1 + expr_h.max(stage_h))?;
                        expr = if let JqExpr::Index(ref mut key, opt) = stage {
                            let k = std::mem::replace(key.as_mut(), JqExpr::Empty);
                            JqExpr::Lookup(Box::new((expr, k)), opt)
                        } else {
                            JqExpr::Pipe(Box::new(expr), Box::new(stage))
                        };
                    }
                }
                _ => break,
            }
        }
        Ok((expr, expr_h))
    }

    fn parse_prefix(&mut self, depth: usize) -> Result<(JqExpr, usize), JqParseError> {
        if depth > MAX_JQ_DEPTH {
            return Err("jq: filter nesting exceeds maximum depth".into());
        }
        let (expr, expr_h) = if self.eat(&JqTokKind::LParen) {
            let inner = self.parse_expr(0, true, depth + 1)?;
            self.expect(&JqTokKind::RParen, "jq: unmatched '('")?;
            inner
        } else {
            self.parse_non_paren(depth)?
        };
        let (expr, expr_h) = if matches!(
            self.peek(),
            Some(t) if t.kind == JqTokKind::LBrack || (t.kind == JqTokKind::Dot && !t.ws_before)
        ) {
            self.parse_postfix_loop(expr, expr_h, depth)?
        } else {
            (expr, expr_h)
        };
        // `.a?`, `.[]?`, `.[0]?` and `$x?` consume their own `?`; one left over is jq's
        // generic error-suppression postfix (`keys?`, `(.a | tonumber)?`).
        if self.peek().is_some_and(|t| t.kind == JqTokKind::Question) {
            return Err(JqParseError::Unsupported(
                "postfix `?` error suppression on expressions",
            ));
        }
        Ok((expr, expr_h))
    }
}

fn parse_jq_expr(raw: &str) -> Result<JqExpr, JqParseError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("jq: empty filter".into());
    }
    let toks = tokenize_jq(trimmed)?;
    if toks.is_empty() {
        return Err("jq: empty filter".into());
    }
    let mut parser = JqParser { toks, pos: 0 };
    let (expr, _height) = parser.parse_expr(0, true, 0)?;
    if parser.pos < parser.toks.len() {
        return Err("jq: unexpected trailing tokens in filter".into());
    }
    Ok(expr)
}

fn jq_truthy(v: &Value) -> bool {
    !matches!(v, Value::Null | Value::Bool(false))
}

/// A standalone @tsv filter emits a tab-separated row; null is an empty field.
#[inline(never)]
fn jq_tsv_row(input: &Value) -> Result<String, String> {
    let Value::Array(fields) = input else {
        return Err(format!(
            "jq: {} cannot be tsv-formatted, only an array can be",
            jq_type_name(input)
        ));
    };
    let mut row = String::new();
    for (i, field) in fields.iter().enumerate() {
        if i != 0 {
            row.push('\t');
        }
        match field {
            Value::Null => {}
            Value::String(s) => {
                for c in s.chars() {
                    match c {
                        '\t' => row.push_str("\\t"),
                        '\n' => row.push_str("\\n"),
                        '\r' => row.push_str("\\r"),
                        '\\' => row.push_str("\\\\"),
                        _ => row.push(c),
                    }
                }
            }
            Value::Array(_) | Value::Object(_) => {
                return Err(format!(
                    "jq: {} is not valid in a tsv row",
                    jq_type_name(field)
                ));
            }
            Value::Bool(_) | Value::Number(_) | Value::BigNumber(_) => row.push_str(&jq_value_to_string(field)),
        }
    }
    Ok(row)
}

/// `tostring` / string-interpolation rendering: strings verbatim, everything else as JSON.
fn jq_value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        _ => serde_json::to_string(v).unwrap_or_default(),
    }
}

fn jq_num_to_i128(n: &Number) -> Option<i128> {
    if let Some(i) = n.as_i64() {
        Some(i as i128)
    } else {
        n.as_u64().map(|u| u as i128)
    }
}

fn jq_i128_to_number(v: i128) -> Value {
    if let Ok(i) = i64::try_from(v) {
        Value::Number(Number::from(i))
    } else if let Ok(u) = u64::try_from(v) {
        Value::Number(Number::from(u))
    } else {
        jq_float(v as f64)
    }
}

fn jq_cmp_int_f64(iv: i128, f: f64) -> std::cmp::Ordering {
    if f.is_nan() {
        return std::cmp::Ordering::Greater;
    }
    if f.is_infinite() {
        return if f.is_sign_positive() {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Greater
        };
    }
    // Exact integer range of i128 covered by f64 bounds [-2^63, 2^64)
    if f < -9223372036854775808.0 {
        return std::cmp::Ordering::Greater;
    }
    if f >= 18446744073709551616.0 {
        return std::cmp::Ordering::Less;
    }
    let fl = f.floor() as i128;
    if f.fract() == 0.0 {
        iv.cmp(&fl)
    } else if iv <= fl {
        std::cmp::Ordering::Less
    } else {
        std::cmp::Ordering::Greater
    }
}

fn jq_num_cmp(x: &Number, y: &Number) -> std::cmp::Ordering {
    match (jq_num_to_i128(x), jq_num_to_i128(y)) {
        (Some(ix), Some(iy)) => ix.cmp(&iy),
        (Some(ix), None) => jq_cmp_int_f64(ix, y.as_f64().unwrap_or(0.0)),
        (None, Some(iy)) => jq_cmp_int_f64(iy, x.as_f64().unwrap_or(0.0)).reverse(),
        (None, None) => x
            .as_f64()
            .unwrap_or(0.0)
            .total_cmp(&y.as_f64().unwrap_or(0.0)),
    }
}

fn jq_num_eq(x: &Number, y: &Number) -> bool {
    match (jq_num_to_i128(x), jq_num_to_i128(y)) {
        (Some(ix), Some(iy)) => ix == iy,
        (Some(ix), None) => {
            let f = y.as_f64().unwrap_or(f64::NAN);
            !f.is_nan() && jq_cmp_int_f64(ix, f) == std::cmp::Ordering::Equal
        }
        (None, Some(iy)) => {
            let f = x.as_f64().unwrap_or(f64::NAN);
            !f.is_nan() && jq_cmp_int_f64(iy, f) == std::cmp::Ordering::Equal
        }
        (None, None) => x.as_f64().unwrap_or(f64::NAN) == y.as_f64().unwrap_or(f64::NAN),
    }
}

fn jq_type_rank(v: &Value) -> u8 {
    match v {
        Value::Null => 0,
        Value::Bool(false) => 1,
        Value::Bool(true) => 2,
        Value::Number(_) | Value::BigNumber(_) => 3,
        Value::String(_) => 4,
        Value::Array(_) => 5,
        Value::Object(_) => 6,
    }
}

fn jq_val_cmp(a: &Value, b: &Value) -> std::cmp::Ordering {
    jq_val_cmp_depth(a, b, 0)
}

fn jq_val_cmp_depth(a: &Value, b: &Value, depth: usize) -> std::cmp::Ordering {
    let ra = jq_type_rank(a);
    let rb = jq_type_rank(b);
    if ra != rb {
        return ra.cmp(&rb);
    }
    if depth > MAX_JQ_DEPTH {
        return std::cmp::Ordering::Equal;
    }
    match (a, b) {
        (Value::Null, Value::Null) | (Value::Bool(_), Value::Bool(_)) => std::cmp::Ordering::Equal,
        (Value::Number(x), Value::Number(y)) => jq_num_cmp(x, y),
        (Value::Number(_) | Value::BigNumber(_), Value::Number(_) | Value::BigNumber(_)) => jq_big_cmp(a, b),
        (Value::String(x), Value::String(y)) => x.cmp(y),
        (Value::Array(ax), Value::Array(ay)) => {
            for (x, y) in ax.iter().zip(ay.iter()) {
                let ord = jq_val_cmp_depth(x, y, depth + 1);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            ax.len().cmp(&ay.len())
        }
        (Value::Object(ox), Value::Object(oy)) => {
            let mut kx: Vec<&str> = ox.keys().map(String::as_str).collect();
            let mut ky: Vec<&str> = oy.keys().map(String::as_str).collect();
            kx.sort_unstable();
            ky.sort_unstable();
            let kord = kx.cmp(&ky);
            if kord != std::cmp::Ordering::Equal {
                return kord;
            }
            for k in kx {
                if let (Some(vx), Some(vy)) = (ox.get(k), oy.get(k)) {
                    let ord = jq_val_cmp_depth(vx, vy, depth + 1);
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                }
            }
            std::cmp::Ordering::Equal
        }
        _ => std::cmp::Ordering::Equal,
    }
}

fn jq_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => jq_num_eq(x, y),
        (Value::Number(_) | Value::BigNumber(_), Value::Number(_) | Value::BigNumber(_)) => jq_big_cmp(a, b).is_eq(),
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(ax), Value::Array(ay)) => {
            ax.len() == ay.len() && ax.iter().zip(ay.iter()).all(|(x, y)| jq_eq(x, y))
        }
        (Value::Object(ox), Value::Object(oy)) => {
            ox.len() == oy.len()
                && ox
                    .iter()
                    .all(|(k, vx)| oy.get(k).is_some_and(|vy| jq_eq(vx, vy)))
        }
        _ => false,
    }
}

fn jq_contains(hay: &Value, needle: &Value) -> bool {
    match (hay, needle) {
        (Value::String(h), Value::String(n)) => h.contains(n.as_str()),
        (Value::Array(ha), Value::Array(na)) => na
            .iter()
            .all(|n_elem| ha.iter().any(|h_elem| jq_contains(h_elem, n_elem))),
        (Value::Object(ho), Value::Object(no)) => no
            .iter()
            .all(|(k, nv)| ho.get(k).is_some_and(|hv| jq_contains(hv, nv))),
        _ => jq_eq(hay, needle),
    }
}

/// Containment is defined between values of one type only.
fn jq_contains_checked(hay: &Value, needle: &Value) -> Result<bool, String> {
    if jq_type_rank(hay) == jq_type_rank(needle) {
        return Ok(jq_contains(hay, needle));
    }
    Err(format!(
        "jq: {} and {} cannot have their containment checked",
        jq_type_name(hay),
        jq_type_name(needle)
    ))
}

fn jq_eval_binop(op: &str, lv: &Value, rv: &Value) -> Result<Value, String> {
    const MAX_REPEATED_BYTES: usize = 64 * 1024 * 1024;
    if matches!(op, "+" | "-" | "*" | "/" | "%") && !lv.is_null() && !rv.is_null() {
        // Arithmetic knows doubles only.
        let rounded = |v: &Value| match v {
            Value::BigNumber(text) => Some(jq_float(text.parse().unwrap_or(f64::NAN))),
            _ => None,
        };
        match (rounded(lv), rounded(rv)) {
            (None, None) => {}
            (l, r) => return jq_eval_binop(op, l.as_ref().unwrap_or(lv), r.as_ref().unwrap_or(rv)),
        }
    }
    match op {
        "==" => Ok(Value::Bool(jq_eq(lv, rv))),
        "!=" => Ok(Value::Bool(!jq_eq(lv, rv))),
        "<" => Ok(Value::Bool(jq_val_cmp(lv, rv) == std::cmp::Ordering::Less)),
        "<=" => Ok(Value::Bool(jq_val_cmp(lv, rv) != std::cmp::Ordering::Greater)),
        ">" => Ok(Value::Bool(jq_val_cmp(lv, rv) == std::cmp::Ordering::Greater)),
        ">=" => Ok(Value::Bool(jq_val_cmp(lv, rv) != std::cmp::Ordering::Less)),
        "+" => match (lv, rv) {
            (Value::Number(a), Value::Number(b)) => {
                if let (Some(ia), Some(ib)) = (jq_num_to_i128(a), jq_num_to_i128(b)) {
                    if let Some(s) = ia.checked_add(ib) {
                        return Ok(jq_i128_to_number(s));
                    }
                }
                Ok(jq_float(a.as_f64().unwrap_or(0.0) + b.as_f64().unwrap_or(0.0)))
            }
            (Value::String(a), Value::String(b)) => Ok(Value::String(format!("{a}{b}"))),
            (Value::Array(a), Value::Array(b)) => {
                let mut c = a.clone();
                c.extend(b.clone());
                Ok(Value::Array(c))
            }
            (Value::Object(a), Value::Object(b)) => {
                let mut c = (**a).clone();
                for (k, v) in b.iter() {
                    c.insert(k.clone(), v.clone());
                }
                Ok(Value::Object(Box::new(c)))
            }
            (Value::Null, x) | (x, Value::Null) => Ok(x.clone()),
            _ => Err(format!(
                "jq: {} and {} cannot be added",
                jq_type_name(lv),
                jq_type_name(rv)
            )),
        },
        "-" => match (lv, rv) {
            (Value::Number(a), Value::Number(b)) => {
                if let (Some(ia), Some(ib)) = (jq_num_to_i128(a), jq_num_to_i128(b)) {
                    if let Some(s) = ia.checked_sub(ib) {
                        return Ok(jq_i128_to_number(s));
                    }
                }
                Ok(jq_float(a.as_f64().unwrap_or(0.0) - b.as_f64().unwrap_or(0.0)))
            }
            (Value::Array(a), Value::Array(b)) => Ok(Value::Array(
                a.iter()
                    .filter(|x| !b.iter().any(|y| jq_eq(x, y)))
                    .cloned()
                    .collect(),
            )),
            _ => Err(format!(
                "jq: {} and {} cannot be subtracted",
                jq_type_name(lv),
                jq_type_name(rv)
            )),
        },
        "*" => match (lv, rv) {
            (Value::Number(a), Value::Number(b)) => {
                if let (Some(ia), Some(ib)) = (jq_num_to_i128(a), jq_num_to_i128(b)) {
                    if let Some(s) = ia.checked_mul(ib) {
                        return Ok(jq_i128_to_number(s));
                    }
                }
                Ok(jq_float(a.as_f64().unwrap_or(0.0) * b.as_f64().unwrap_or(0.0)))
            }
            (Value::String(s), Value::Number(n)) | (Value::Number(n), Value::String(s)) => {
                let count = n.as_f64().unwrap_or(0.0) as usize;
                if count == 0 {
                    Ok(Value::Null)
                } else if s.len().saturating_mul(count) > MAX_REPEATED_BYTES {
                    Err("jq: the repeated string would be too long".into())
                } else {
                    Ok(Value::String(s.repeat(count)))
                }
            }
            _ => Err(format!(
                "jq: {} and {} cannot be multiplied",
                jq_type_name(lv),
                jq_type_name(rv)
            )),
        },
        "/" => match (lv, rv) {
            (Value::Number(a), Value::Number(b)) => {
                let d = b.as_f64().unwrap_or(0.0);
                if d == 0.0 {
                    return Err("jq: division by zero".into());
                }
                if let (Some(ia), Some(ib)) = (jq_num_to_i128(a), jq_num_to_i128(b)) {
                    if ib != 0 && ia % ib == 0 {
                        if let Some(q) = ia.checked_div(ib) {
                            return Ok(jq_i128_to_number(q));
                        }
                    }
                }
                Ok(jq_float(a.as_f64().unwrap_or(0.0) / d))
            }
            _ => Err(format!(
                "jq: {} and {} cannot be divided",
                jq_type_name(lv),
                jq_type_name(rv)
            )),
        },
        "%" => match (lv, rv) {
            (Value::Number(a), Value::Number(b)) => {
                let ia = a
                    .as_i64()
                    .or_else(|| a.as_f64().map(|f| f as i64))
                    .unwrap_or(0);
                let ib = b
                    .as_i64()
                    .or_else(|| b.as_f64().map(|f| f as i64))
                    .unwrap_or(0);
                if ib == 0 {
                    return Err("jq: modulo by zero".into());
                }
                Ok(Value::Number(Number::from(ia.wrapping_rem(ib))))
            }
            _ => Err(format!(
                "jq: {} and {} cannot be modulo'd",
                jq_type_name(lv),
                jq_type_name(rv)
            )),
        },
        _ => Err(format!("jq: unsupported operator '{op}'")),
    }
}

fn validate_jq(expr: &JqExpr, vars: &HashMap<String, Value>) -> Result<(), JqParseError> {
    let mut stack = vec![expr];
    while let Some(node) = stack.pop() {
        match node {
            JqExpr::Var(name) => {
                if !vars.contains_key(name) {
                    // jq's own predefined variables are features, not typos.
                    if matches!(name.as_str(), "ENV" | "__loc__" | "__prog_args") {
                        return Err(JqParseError::Unsupported("`$ENV` / `$__loc__` built-in variables"));
                    }
                    return Err(format!("jq: ${name} is not defined").into());
                }
            }
            JqExpr::Identity
            | JqExpr::Empty
            | JqExpr::Literal(_)
            | JqExpr::Field(_, _)
            | JqExpr::Iter(_) => {}
            JqExpr::Pipe(a, b) | JqExpr::Comma(a, b) | JqExpr::BinOp(_, a, b) => {
                stack.push(b);
                stack.push(a);
            }
            JqExpr::Index(a, _) | JqExpr::Neg(a) => stack.push(a),
            JqExpr::Lookup(pair, _) => {
                stack.push(&pair.1);
                stack.push(&pair.0);
            }
            JqExpr::Slice(a, b, _) => {
                if let Some(x) = b {
                    stack.push(x);
                }
                if let Some(x) = a {
                    stack.push(x);
                }
            }
            JqExpr::Builtin(name, opt) => {
                // What is known before any input is read can still go to a real jq.
                let supported = match opt.as_deref() {
                    Some(JqExpr::Literal(Value::String(pattern))) if name == "test" => {
                        jq_regex_test(pattern, "").is_some()
                    }
                    Some(JqExpr::Literal(_) | JqExpr::ArrayCtor(_)) => name != "test",
                    _ => true,
                };
                if !supported {
                    return Err(JqParseError::Unsupported(JQ_UNSUPPORTED_REGEX));
                }
                if let Some(x) = opt {
                    stack.push(x);
                }
            }
            JqExpr::ArrayCtor(opt) => {
                if let Some(x) = opt {
                    stack.push(x);
                }
            }
            JqExpr::ObjCtor(entries) => {
                for (k, v) in entries.iter().rev() {
                    stack.push(v);
                    if let JqKey::Dynamic(ke) = k {
                        stack.push(ke);
                    }
                }
            }
            JqExpr::IfElse(c, t, e) => {
                stack.push(e);
                stack.push(t);
                stack.push(c);
            }
            JqExpr::StrInterp(parts) => {
                for p in parts.iter().rev() {
                    if let JqStrPart::Expr(e) = p {
                        stack.push(e);
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
fn eval_jq(expr: &JqExpr, input: &Value, abort: &AtomicBool) -> Result<Vec<Value>, String> {
    eval_jq_with_vars(expr, input, &HashMap::new(), abort)
}

fn eval_jq_with_vars(
    expr: &JqExpr,
    input: &Value,
    vars: &HashMap<String, Value>,
    abort: &AtomicBool,
) -> Result<Vec<Value>, String> {
    eval_jq_depth(expr, input, 0, vars, abort)
}

/// Like `eval_jq_with_vars`, but `out` keeps what a filter gives before it fails:
/// `.[] | f` prints the results for the elements before the bad one.
fn eval_jq_into(
    expr: &JqExpr,
    input: &Value,
    vars: &HashMap<String, Value>,
    abort: &AtomicBool,
    out: &mut Vec<Value>,
) -> Result<(), String> {
    match expr {
        JqExpr::Pipe(l, r) => {
            let mut mid = Vec::new();
            let ended = eval_jq_into(l, input, vars, abort, &mut mid);
            for m in &mid {
                eval_jq_into(r, m, vars, abort, out)?;
            }
            ended
        }
        JqExpr::Comma(l, r) => {
            eval_jq_into(l, input, vars, abort, out)?;
            eval_jq_into(r, input, vars, abort, out)
        }
        _ => {
            out.append(&mut eval_jq_with_vars(expr, input, vars, abort)?);
            Ok(())
        }
    }
}

/// An index or slice bound; `round` applies to a fraction.
fn jq_index_number(n: &Number, round: fn(f64) -> f64) -> Option<isize> {
    let whole = |f: f64| {
        let f = round(f);
        (f.abs() < 9_007_199_254_740_992.0).then_some(f as i64)
    };
    n.as_i64().or_else(|| n.as_f64().and_then(whole)).map(|i| i as isize)
}

fn jq_slice(input: &Value, start: &Value, end: &Value, opt: bool, out: &mut Vec<Value>) -> Result<(), String> {
    let bound = |v: &Value, round, default: isize, len: isize| match v {
        Value::Null => Some(default),
        Value::Number(n) => {
            jq_index_number(n, round).map(|x| if x < 0 { (len + x).max(0) } else { x.min(len) })
        }
        _ => None,
    };
    let range = |len: usize| {
        let len = len as isize;
        let (a, b) = (bound(start, f64::floor, 0, len)?, bound(end, f64::ceil, len, len)?);
        Some(a as usize..b.max(a) as usize)
    };
    let bad_bound = || if opt { Ok(()) } else { Err("jq: slice bounds must be integers".to_string()) };
    match input {
        Value::Array(arr) => {
            let Some(range) = range(arr.len()) else { return bad_bound() };
            out.push(Value::Array(arr[range].to_vec()));
        }
        Value::String(s) => {
            let Some(range) = range(s.chars().count()) else { return bad_bound() };
            out.push(Value::String(s.chars().skip(range.start).take(range.len()).collect()));
        }
        Value::Null if range(0).is_some() => out.push(Value::Null),
        Value::Null => return bad_bound(),
        _ if opt => {}
        _ => return Err(format!("jq: cannot slice {}", jq_type_name(input))),
    }
    Ok(())
}

fn jq_index_into(
    target: &Value,
    key: &Value,
    opt: bool,
    out: &mut Vec<Value>,
) -> Result<(), String> {
    match (target, key) {
        (Value::Array(arr), Value::Number(n)) => {
            let Some(idx) = jq_index_number(n, f64::trunc) else {
                if opt {
                    return Ok(());
                }
                return Err("jq: invalid array index".into());
            };
            let len = arr.len() as isize;
            let norm = if idx < 0 { len + idx } else { idx };
            if norm >= 0 && (norm as usize) < arr.len() {
                out.push(arr[norm as usize].clone());
            } else {
                out.push(Value::Null);
            }
        }
        (Value::Object(m), Value::String(s)) => {
            out.push(m.get(s).cloned().unwrap_or(Value::Null));
        }
        (Value::Null, Value::String(_) | Value::Number(_) | Value::BigNumber(_)) => out.push(Value::Null),
        _ if opt => {}
        _ => {
            return Err(format!(
                "jq: cannot index {} with {}",
                jq_type_name(target),
                jq_type_name(key)
            ));
        }
    }
    Ok(())
}

// A stream product can be much larger than the number of outputs (for
// example, optional lookups skip inapplicable targets). Reserve a small
// prefix, not the entire Cartesian product. This never caps valid results.
const JQ_PRODUCT_RESERVE: usize = 1024;

fn jq_product_capacity(dimensions: &[usize]) -> usize {
    dimensions.iter().copied().fold(1, usize::saturating_mul).min(JQ_PRODUCT_RESERVE)
}

fn jq_check_cancel(abort: &AtomicBool) -> Result<(), String> {
    if abort.load(Ordering::Relaxed) {
        Err("jq: aborted".into())
    } else {
        Ok(())
    }
}

fn eval_jq_depth(
    expr: &JqExpr,
    input: &Value,
    depth: usize,
    vars: &HashMap<String, Value>,
    abort: &AtomicBool,
) -> Result<Vec<Value>, String> {
    jq_check_cancel(abort)?;
    if depth > MAX_JQ_DEPTH {
        return Err("jq: evaluation exceeded maximum recursion depth".into());
    }
    match expr {
        JqExpr::Identity => Ok(vec![input.clone()]),
        JqExpr::Empty => Ok(Vec::new()),
        JqExpr::Literal(v) => Ok(vec![v.clone()]),
        JqExpr::StrInterp(parts) => {
            // Cartesian product over every part's outputs; as in jq, later parts vary slowest.
            let mut acc = vec![String::new()];
            for part in parts.as_ref() {
                match part {
                    JqStrPart::Lit(s) => {
                        for a in &mut acc {
                            jq_check_cancel(abort)?;
                            a.push_str(s);
                        }
                    }
                    JqStrPart::Expr(sub) => {
                        let vals = eval_jq_depth(sub, input, depth + 1, vars, abort)?;
                        if vals.is_empty() {
                            return Ok(Vec::new());
                        }
                        if let [only] = vals.as_slice() {
                            let s = jq_value_to_string(only);
                            for a in &mut acc {
                                jq_check_cancel(abort)?;
                                a.push_str(&s);
                            }
                        } else {
                            let mut rendered = Vec::with_capacity(vals.len().min(JQ_PRODUCT_RESERVE));
                            for value in vals {
                                jq_check_cancel(abort)?;
                                rendered.push(jq_value_to_string(&value));
                            }
                            let mut next = Vec::with_capacity(jq_product_capacity(&[acc.len(), rendered.len()]));
                            for r in &rendered {
                                for a in &acc {
                                    jq_check_cancel(abort)?;
                                    let mut s = String::with_capacity(a.len() + r.len());
                                    s.push_str(a);
                                    s.push_str(r);
                                    next.push(s);
                                }
                            }
                            acc = next;
                        }
                    }
                }
            }
            acc.into_iter().map(|text| {
                jq_check_cancel(abort)?;
                Ok(Value::String(text))
            }).collect()
        }
        JqExpr::Var(name) => vars
            .get(name)
            .cloned()
            .map(|v| vec![v])
            .ok_or_else(|| format!("jq: ${name} is not defined")),
        JqExpr::Neg(sub) => {
            let vals = eval_jq_depth(sub, input, depth + 1, vars, abort)?;
            let mut out = Vec::with_capacity(vals.len());
            for v in vals {
                match v {
                    Value::Number(_) | Value::BigNumber(_) => {
                        out.push(jq_eval_binop("-", &Value::Number(Number::from(0)), &v)?);
                    }
                    other => {
                        return Err(format!("jq: {} cannot be negated", jq_type_name(&other)));
                    }
                }
            }
            Ok(out)
        }
        JqExpr::Pipe(l, r) => {
            let mid = eval_jq_depth(l, input, depth + 1, vars, abort)?;
            let mut out = Vec::new();
            for m in mid {
                if abort.load(Ordering::Relaxed) {
                    return Err("jq: aborted".into());
                }
                out.append(&mut eval_jq_depth(r, &m, depth + 1, vars, abort)?);
            }
            Ok(out)
        }
        JqExpr::Comma(l, r) => {
            let mut out = eval_jq_depth(l, input, depth + 1, vars, abort)?;
            out.append(&mut eval_jq_depth(r, input, depth + 1, vars, abort)?);
            Ok(out)
        }
        JqExpr::Field(name, opt) => match input {
            Value::Object(m) => Ok(vec![m.get(name).cloned().unwrap_or(Value::Null)]),
            Value::Null => Ok(vec![Value::Null]),
            _ if *opt => Ok(Vec::new()),
            _ => Err(format!(
                "jq: cannot index {} with string \"{name}\"",
                jq_type_name(input)
            )),
        },
        JqExpr::Index(idx_expr, opt) => {
            let idxs = eval_jq_depth(idx_expr, input, depth + 1, vars, abort)?;
            let mut out = Vec::with_capacity(idxs.len().min(JQ_PRODUCT_RESERVE));
            for k in &idxs {
                jq_check_cancel(abort)?;
                jq_index_into(input, k, *opt, &mut out)?;
            }
            Ok(out)
        }
        JqExpr::Lookup(pair, opt) => {
            let (target_expr, key_expr) = pair.as_ref();
            // jq evaluates keys on the original input first. With no key
            // there is no target evaluation, including its potential errors.
            let keys = eval_jq_depth(key_expr, input, depth + 1, vars, abort)?;
            if keys.is_empty() {
                return Ok(Vec::new());
            }
            let targets = eval_jq_depth(target_expr, input, depth + 1, vars, abort)?;
            let mut out = Vec::with_capacity(jq_product_capacity(&[keys.len(), targets.len()]));
            for k in &keys {
                jq_check_cancel(abort)?;
                for t in &targets {
                    jq_check_cancel(abort)?;
                    jq_index_into(t, k, *opt, &mut out)?;
                }
            }
            Ok(out)
        }
        JqExpr::Slice(start, end, opt) => {
            let bounds = |bound: &Option<Box<JqExpr>>| match bound {
                Some(expr) => eval_jq_depth(expr, input, depth + 1, vars, abort),
                None => Ok(vec![Value::Null]),
            };
            let (starts, ends) = (bounds(start)?, bounds(end)?);
            let mut out = Vec::with_capacity(jq_product_capacity(&[starts.len(), ends.len()]));
            for s in &starts {
                for e in &ends {
                    jq_check_cancel(abort)?;
                    jq_slice(input, s, e, *opt, &mut out)?;
                }
            }
            Ok(out)
        }
        JqExpr::Iter(opt) => match input {
            Value::Array(arr) => Ok(arr.clone()),
            Value::Object(m) => Ok(m.values().cloned().collect()),
            _ if *opt => Ok(Vec::new()),
            _ => Err(format!("jq: cannot iterate over {}", jq_type_name(input))),
        },
        JqExpr::ArrayCtor(inner) => {
            let Some(sub) = inner else {
                return Ok(vec![Value::Array(Vec::new())]);
            };
            Ok(vec![Value::Array(eval_jq_depth(sub, input, depth + 1, vars, abort)?)])
        }
        JqExpr::ObjCtor(fields) => {
            let mut objs: Vec<JqMap> = vec![JqMap::new()];
            for (k, v_expr) in fields {
                let key_strs: Vec<String> = match k {
                    JqKey::Static(s) => vec![s.clone()],
                    JqKey::Dynamic(ke) => {
                        let kvals = eval_jq_depth(ke, input, depth + 1, vars, abort)?;
                        let mut ks = Vec::with_capacity(kvals.len());
                        for kv in kvals {
                            jq_check_cancel(abort)?;
                            match kv {
                                Value::String(s) => ks.push(s),
                                other => {
                                    return Err(format!(
                                        "jq: cannot use {} as object key",
                                        jq_type_name(&other)
                                    ));
                                }
                            }
                        }
                        ks
                    }
                };
                let vals = eval_jq_depth(v_expr, input, depth + 1, vars, abort)?;
                let mut next_objs = Vec::with_capacity(jq_product_capacity(&[objs.len(), key_strs.len(), vals.len()]));
                for base in &objs {
                    for ks in &key_strs {
                        for val in &vals {
                            jq_check_cancel(abort)?;
                            let mut cloned = base.clone();
                            cloned.insert(ks.clone(), val.clone());
                            next_objs.push(cloned);
                        }
                    }
                }
                objs = next_objs;
            }
            Ok(objs.into_iter().map(|m| Value::Object(Box::new(m))).collect())
        }
        JqExpr::BinOp(op, l, r) => {
            if op == "//" {
                let l_vals = eval_jq_depth(l, input, depth + 1, vars, abort)?;
                let truthy: Vec<Value> = l_vals.into_iter().filter(jq_truthy).collect();
                if !truthy.is_empty() {
                    return Ok(truthy);
                }
                return eval_jq_depth(r, input, depth + 1, vars, abort);
            }
            if op == "and" {
                let l_vals = eval_jq_depth(l, input, depth + 1, vars, abort)?;
                let mut out = Vec::new();
                for lv in l_vals {
                    if !jq_truthy(&lv) {
                        out.push(Value::Bool(false));
                    } else {
                        for rv in eval_jq_depth(r, input, depth + 1, vars, abort)? {
                            out.push(Value::Bool(jq_truthy(&rv)));
                        }
                    }
                }
                return Ok(out);
            }
            if op == "or" {
                let l_vals = eval_jq_depth(l, input, depth + 1, vars, abort)?;
                let mut out = Vec::new();
                for lv in l_vals {
                    if jq_truthy(&lv) {
                        out.push(Value::Bool(true));
                    } else {
                        for rv in eval_jq_depth(r, input, depth + 1, vars, abort)? {
                            out.push(Value::Bool(jq_truthy(&rv)));
                        }
                    }
                }
                return Ok(out);
            }
            let l_vals = eval_jq_depth(l, input, depth + 1, vars, abort)?;
            let r_vals = eval_jq_depth(r, input, depth + 1, vars, abort)?;
            let mut out = Vec::with_capacity(jq_product_capacity(&[l_vals.len(), r_vals.len()]));
            for rv in &r_vals {
                for lv in &l_vals {
                    jq_check_cancel(abort)?;
                    out.push(jq_eval_binop(op, lv, rv)?);
                }
            }
            Ok(out)
        }
        JqExpr::Builtin(name, arg) => match name.as_str() {
            "length" => {
                let n = match input {
                    Value::String(s) => s.chars().count(),
                    Value::Array(a) => a.len(),
                    Value::Object(m) => m.len(),
                    Value::Null => 0,
                    Value::Number(n) => {
                        return Ok(vec![match n.as_i64() {
                            Some(i) => Value::Number(Number::from(i.unsigned_abs())),
                            None if n.is_u64() => input.clone(),
                            None => jq_float(n.as_f64().unwrap_or(0.0).abs()),
                        }]);
                    }
                    Value::BigNumber(text) => {
                        return Ok(vec![jq_float(text.parse::<f64>().unwrap_or(f64::NAN).abs())]);
                    }
                    _ => return Err(format!("jq: {} has no length", jq_type_name(input))),
                };
                Ok(vec![Value::Number(Number::from(n))])
            }
            "keys" => match input {
                Value::Object(m) => {
                    let mut ks: Vec<String> = m.keys().cloned().collect();
                    ks.sort();
                    Ok(vec![Value::Array(ks.into_iter().map(Value::String).collect())])
                }
                Value::Array(a) => Ok(vec![Value::Array(
                    (0..a.len()).map(|i| Value::Number(Number::from(i))).collect(),
                )]),
                _ => Err("jq: keys requires array or object".into()),
            },
            "keys_unsorted" => match input {
                Value::Object(m) => {
                    Ok(vec![Value::Array(m.keys().cloned().map(Value::String).collect())])
                }
                Value::Array(a) => Ok(vec![Value::Array(
                    (0..a.len()).map(|i| Value::Number(Number::from(i))).collect(),
                )]),
                _ => Err("jq: keys_unsorted requires array or object".into()),
            },
            "values" => Ok(if input.is_null() { Vec::new() } else { vec![input.clone()] }),
            "type" => Ok(vec![Value::String(jq_type_name(input).into())]),
            "not" => Ok(vec![Value::Bool(!jq_truthy(input))]),
            "@tsv" => Ok(vec![Value::String(jq_tsv_row(input)?)]),
            "tostring" => Ok(vec![Value::String(jq_value_to_string(input))]),
            "tojson" => Ok(vec![Value::String(serde_json::to_string(input).unwrap_or_default())]),
            "fromjson" => match input {
                Value::String(s) => parse_jq_json(s)
                    .map(|v| vec![v])
                    .map_err(|e| format!("jq: fromjson: cannot parse {s:?} as JSON: {e}")),
                _ => Err(format!("jq: fromjson requires string, got {}", jq_type_name(input))),
            },
            "tonumber" => match input {
                Value::Number(_) | Value::BigNumber(_) => Ok(vec![input.clone()]),
                Value::String(s) => {
                    let t = s.trim();
                    if let Ok(v @ Value::BigNumber(_)) = parse_jq_json(t) {
                        Ok(vec![v])
                    } else if let Ok(iv) = t.parse::<i64>() {
                        Ok(vec![Value::Number(Number::from(iv))])
                    } else if let Ok(uv) = t.parse::<u64>() {
                        Ok(vec![Value::Number(Number::from(uv))])
                    } else if let Some(num) = t.parse::<f64>().ok().and_then(Number::from_f64) {
                        Ok(vec![Value::Number(num)])
                    } else {
                        Err(format!("jq: cannot convert '{s}' to number"))
                    }
                }
                _ => Err("jq: tonumber failed".into()),
            },
            "reverse" => match input {
                Value::Array(a) => {
                    let mut r = a.clone();
                    r.reverse();
                    Ok(vec![Value::Array(r)])
                }
                Value::Null => Ok(vec![Value::Array(Vec::new())]),
                _ => Err(format!("jq: cannot reverse {}", jq_type_name(input))),
            },
            "sort" => match input {
                Value::Array(a) => {
                    let mut r = a.clone();
                    r.sort_by(jq_val_cmp);
                    Ok(vec![Value::Array(r)])
                }
                _ => Err(format!("jq: {} cannot be sorted, as it is not an array", jq_type_name(input))),
            },
            "unique" => match input {
                Value::Array(a) => {
                    let mut r = a.clone();
                    r.sort_by(jq_val_cmp);
                    r.dedup_by(|x, y| jq_eq(x, y));
                    Ok(vec![Value::Array(r)])
                }
                _ => Err(format!("jq: {} cannot be sorted, as it is not an array", jq_type_name(input))),
            },
            "flatten" => {
                let Value::Array(arr) = input else {
                    return Err(format!("jq: cannot flatten {}", jq_type_name(input)));
                };
                let depths: Vec<Option<usize>> = if let Some(sub) = arg {
                    let dvals = eval_jq_depth(sub, input, depth + 1, vars, abort)?;
                    let mut parsed_depths = Vec::with_capacity(dvals.len());
                    for dv in dvals {
                        let Value::Number(n) = dv else {
                            return Err("jq: flatten depth must be a number".into());
                        };
                        let raw = n
                            .as_i64()
                            .or_else(|| n.as_f64().map(|f| f.ceil() as i64))
                            .unwrap_or(-1);
                        if raw < 0 {
                            return Err("jq: flatten depth must not be negative".into());
                        }
                        parsed_depths.push(Some(raw as usize));
                    }
                    parsed_depths
                } else {
                    vec![None]
                };
                let mut results = Vec::with_capacity(depths.len());
                for max_d in depths {
                    let mut out = Vec::new();
                    let mut stack: Vec<(usize, &Value)> = arr
                        .iter()
                        .rev()
                        .map(|v| (0usize, v))
                        .collect();
                    while let Some((cur_d, item)) = stack.pop() {
                        if abort.load(Ordering::Relaxed) {
                            return Err("jq: aborted".into());
                        }
                        let can_descend = max_d.is_none_or(|limit| cur_d < limit);
                        if can_descend {
                            if let Value::Array(sub_arr) = item {
                                for child in sub_arr.iter().rev() {
                                    stack.push((cur_d + 1, child));
                                }
                                continue;
                            }
                        }
                        out.push(item.clone());
                    }
                    results.push(Value::Array(out));
                }
                Ok(results)
            }
            "add" => match input {
                Value::Array(a) => {
                    let mut acc = Value::Null;
                    for item in a {
                        acc = jq_eval_binop("+", &acc, item)?;
                    }
                    Ok(vec![acc])
                }
                _ => Err(format!("jq: cannot iterate over {}", jq_type_name(input))),
            },
            "min" => match input {
                Value::Array(a) => Ok(vec![a
                    .iter()
                    .min_by(|x, y| jq_val_cmp(x, y))
                    .cloned()
                    .unwrap_or(Value::Null)]),
                _ => Err(format!("jq: {name} requires array, got {}", jq_type_name(input))),
            },
            "max" => match input {
                Value::Array(a) => Ok(vec![a
                    .iter()
                    .max_by(|x, y| jq_val_cmp(x, y))
                    .cloned()
                    .unwrap_or(Value::Null)]),
                _ => Err(format!("jq: {name} requires array, got {}", jq_type_name(input))),
            },
            "to_entries" => {
                let entry = |key, v: &Value| {
                    let mut obj = JqMap::new();
                    obj.insert("key".into(), key);
                    obj.insert("value".into(), v.clone());
                    Value::Object(Box::new(obj))
                };
                let items = match input {
                    Value::Object(m) => m.iter().map(|(k,v)| entry(Value::String(k.clone()),v)).collect(),
                    Value::Array(a) => a.iter().enumerate().map(|(i,v)| entry(Value::Number(i.into()),v)).collect(),
                    _ => return Err("jq: to_entries requires object or array".into()),
                };
                Ok(vec![Value::Array(items)])
            }
            "from_entries" => match input {
                Value::Array(a) => {
                    let mut m = JqMap::new();
                    for item in a {
                        let Value::Object(obj) = item else {
                            return Err(format!("jq: from_entries: cannot index {} with \"key\"", jq_type_name(item)));
                        };
                        let key = ["key", "name", "Name", "Key"]
                            .iter()
                            .find_map(|k| obj.get(k).filter(|v| jq_truthy(v)))
                            .unwrap_or(&Value::Null);
                        let Value::String(key) = key else {
                            return Err(format!("jq: from_entries: cannot use {} as object key", jq_type_name(key)));
                        };
                        let value = obj.get("value").or_else(|| obj.get("Value"));
                        m.insert(key.clone(), value.cloned().unwrap_or(Value::Null));
                    }
                    Ok(vec![Value::Object(Box::new(m))])
                }
                _ => Err("jq: from_entries requires array".into()),
            },
            "select" => {
                let Some(cond) = arg else {
                    return Ok(vec![input.clone()]);
                };
                let conds = eval_jq_depth(cond, input, depth + 1, vars, abort)?;
                let mut out = Vec::new();
                for v in conds {
                    if jq_truthy(&v) {
                        out.push(input.clone());
                    }
                }
                Ok(out)
            }
            "map" => {
                let Some(sub) = arg else {
                    return Ok(vec![input.clone()]);
                };
                let Value::Array(arr) = input else {
                    return Err("jq: map requires array".into());
                };
                let mut out = Vec::new();
                for item in arr {
                    if abort.load(Ordering::Relaxed) {
                        return Err("jq: aborted".into());
                    }
                    out.append(&mut eval_jq_depth(sub, item, depth + 1, vars, abort)?);
                }
                Ok(vec![Value::Array(out)])
            }
            "sort_by" => {
                let Some(sub) = arg else {
                    return Ok(vec![input.clone()]);
                };
                let Value::Array(arr) = input else {
                    return Err("jq: sort_by requires array".into());
                };
                let mut keyed: Vec<(Value, Value)> = Vec::with_capacity(arr.len());
                for item in arr {
                    if abort.load(Ordering::Relaxed) {
                        return Err("jq: aborted".into());
                    }
                    // All outputs together are the key: `sort_by(.a, .b)`.
                    let k = Value::Array(eval_jq_depth(sub, item, depth + 1, vars, abort)?);
                    keyed.push((k, item.clone()));
                }
                keyed.sort_by(|a, b| jq_val_cmp(&a.0, &b.0));
                Ok(vec![Value::Array(keyed.into_iter().map(|p| p.1).collect())])
            }
            "group_by" => {
                let Some(sub) = arg else {
                    return Ok(vec![input.clone()]);
                };
                let Value::Array(arr) = input else {
                    return Err("jq: group_by requires array".into());
                };
                let mut keyed: Vec<(Value, Value)> = Vec::with_capacity(arr.len());
                for item in arr {
                    if abort.load(Ordering::Relaxed) {
                        return Err("jq: aborted".into());
                    }
                    // All outputs together are the key: `sort_by(.a, .b)`.
                    let k = Value::Array(eval_jq_depth(sub, item, depth + 1, vars, abort)?);
                    keyed.push((k, item.clone()));
                }
                // Stable sort preserves original element order within each key group.
                keyed.sort_by(|a, b| jq_val_cmp(&a.0, &b.0));
                let mut groups: Vec<Value> = Vec::new();
                let mut cur_key: Option<Value> = None;
                let mut cur_group: Vec<Value> = Vec::new();
                for (k, v) in keyed {
                    let same = cur_key
                        .as_ref()
                        .is_some_and(|pk| jq_val_cmp(pk, &k) == std::cmp::Ordering::Equal);
                    if same {
                        cur_group.push(v);
                    } else {
                        if !cur_group.is_empty() {
                            groups.push(Value::Array(std::mem::take(&mut cur_group)));
                        }
                        cur_key = Some(k);
                        cur_group.push(v);
                    }
                }
                if !cur_group.is_empty() {
                    groups.push(Value::Array(cur_group));
                }
                Ok(vec![Value::Array(groups)])
            }
            "has" => {
                let Some(sub) = arg else {
                    return Ok(vec![Value::Bool(false)]);
                };
                let ks = eval_jq_depth(sub, input, depth + 1, vars, abort)?;
                let mut out = Vec::with_capacity(ks.len());
                for k in ks {
                    let res = match (input, &k) {
                        (Value::Object(m), Value::String(s)) => m.contains_key(s),
                        (Value::Array(a), Value::Number(n)) => {
                            n.as_f64().is_some_and(|idx| idx > -1.0 && idx.trunc() < a.len() as f64)
                        }
                        (Value::Null, _) => false,
                        _ => {
                            return Err(format!(
                                "jq: cannot check whether {} has a {} key",
                                jq_type_name(input),
                                jq_type_name(&k)
                            ));
                        }
                    };
                    out.push(Value::Bool(res));
                }
                Ok(out)
            }
            "contains" | "startswith" | "endswith" | "test" => {
                let Some(sub) = arg else {
                    return Ok(vec![Value::Bool(false)]);
                };
                let needles = eval_jq_depth(sub, input, depth + 1, vars, abort)?;
                let mut out = Vec::with_capacity(needles.len());
                for needle in needles {
                    if name == "contains" {
                        out.push(Value::Bool(jq_contains_checked(input, &needle)?));
                        continue;
                    }
                    let (Value::String(hay), Value::String(nd)) = (input, &needle) else {
                        return Err(format!(
                            "jq: {name} requires string inputs, got {} and {}",
                            jq_type_name(input),
                            jq_type_name(&needle)
                        ));
                    };
                    let ok = match name.as_str() {
                        "startswith" => hay.starts_with(nd.as_str()),
                        "endswith" => hay.ends_with(nd.as_str()),
                        _ => jq_regex_test(nd, hay).ok_or_else(|| {
                            format!("jq: unsupported in built-in jq: {JQ_UNSUPPORTED_REGEX}: {nd}")
                        })?,
                    };
                    out.push(Value::Bool(ok));
                }
                Ok(out)
            }
            "ltrimstr" | "rtrimstr" => {
                let Some(sub) = arg else {
                    return Ok(vec![input.clone()]);
                };
                let affixes = eval_jq_depth(sub, input, depth + 1, vars, abort)?;
                Ok(affixes
                    .iter()
                    .map(|affix| match (input, affix) {
                        (Value::String(s), Value::String(a)) => {
                            let trimmed = if name == "ltrimstr" {
                                s.strip_prefix(a.as_str())
                            } else {
                                s.strip_suffix(a.as_str())
                            };
                            trimmed.map_or_else(|| input.clone(), |t| Value::String(t.to_string()))
                        }
                        // jq: non-string input or affix passes the input through unchanged
                        _ => input.clone(),
                    })
                    .collect())
            }
            "ascii_downcase" | "ascii_upcase" => match input {
                Value::String(s) => Ok(vec![Value::String(if name == "ascii_downcase" {
                    s.to_ascii_lowercase()
                } else {
                    s.to_ascii_uppercase()
                })]),
                _ => Err(format!("jq: {name} requires string, got {}", jq_type_name(input))),
            },
            "first" | "last" => {
                let is_first = name == "first";
                if let Some(sub) = arg {
                    let mut iter = eval_jq_depth(sub, input, depth + 1, vars, abort)?.into_iter();
                    let picked = if is_first { iter.next() } else { iter.last() };
                    Ok(picked.into_iter().collect())
                } else if let Value::Array(arr) = input {
                    let picked = if is_first { arr.first() } else { arr.last() };
                    Ok(vec![picked.cloned().unwrap_or(Value::Null)])
                } else {
                    Err(format!("jq: {name} requires array, got {}", jq_type_name(input)))
                }
            }
            "split" | "join" => {
                let Some(sub) = arg else {
                    return Err(format!("jq: {name} requires separator argument"));
                };
                let seps: Vec<String> = eval_jq_depth(sub, input, depth + 1, vars, abort)?
                    .into_iter()
                    .map(|v| match v {
                        Value::String(s) => Ok(s),
                        _ => Err(format!("jq: {name} separator must be a string")),
                    })
                    .collect::<Result<_, _>>()?;
                if name == "split" {
                    let Value::String(s) = input else {
                        return Err(format!("jq: split requires string input, got {}", jq_type_name(input)));
                    };
                    Ok(seps
                        .into_iter()
                        .map(|sep| {
                            let parts: Vec<Value> = if s.is_empty() {
                                Vec::new()
                            } else if sep.is_empty() {
                                s.chars().map(|c| Value::String(c.to_string())).collect()
                            } else {
                                s.split(&sep).map(|p| Value::String(p.to_string())).collect()
                            };
                            Value::Array(parts)
                        })
                        .collect())
                } else {
                    let Value::Array(arr) = input else {
                        return Err(format!("jq: join requires array input, got {}", jq_type_name(input)));
                    };
                    let pieces: Vec<String> = arr
                        .iter()
                        .map(|item| match item {
                            Value::Null => Ok(String::new()),
                            Value::String(s) => Ok(s.clone()),
                            Value::Bool(b) => Ok(b.to_string()),
                            Value::Number(_) | Value::BigNumber(_) => Ok(jq_value_to_string(item)),
                            other => Err(format!("jq: cannot join {} element", jq_type_name(other))),
                        })
                        .collect::<Result<_, _>>()?;
                    Ok(seps
                        .into_iter()
                        .map(|sep| Value::String(pieces.join(&sep)))
                        .collect())
                }
            }
            "any" | "all" => {
                let Value::Array(arr) = input else {
                    return Err(format!(
                        "jq: {name} requires array input, got {}",
                        jq_type_name(input)
                    ));
                };
                let is_any = name == "any";
                let mut result = !is_any;
                if let Some(sub) = arg {
                    for item in arr {
                        let vals = eval_jq_depth(sub, item, depth + 1, vars, abort)?;
                        if vals.iter().any(|v| jq_truthy(v) == is_any) {
                            result = is_any;
                            break;
                        }
                    }
                } else {
                    result = if is_any {
                        arr.iter().any(jq_truthy)
                    } else {
                        arr.iter().all(jq_truthy)
                    };
                }
                Ok(vec![Value::Bool(result)])
            }
            _ => Err(format!("jq: unsupported function '{name}'")),
        },
        JqExpr::IfElse(cond, then_br, else_br) => {
            let cond_vals = eval_jq_depth(cond, input, depth + 1, vars, abort)?;
            let mut out = Vec::new();
            for cv in cond_vals {
                let branch = if jq_truthy(&cv) { then_br } else { else_br };
                out.extend(eval_jq_depth(branch, input, depth + 1, vars, abort)?);
            }
            Ok(out)
        }
    }
}

fn jq_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) | Value::BigNumber(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

// ============================================================================
// Built-in: `outline` (multi-language structural code skeleton)
// ============================================================================

pub struct OutlineCommand {
    pub(crate) ctx: ExecCtx,
}

impl ShellCommand for OutlineCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let mut stdout = context.stdout;
            let mut stderr = context.stderr;
            let code = tokio::task::spawn_blocking(move || {
                let (c, out, err) = run_outline_sync(&args, &cwd, &ctx);
                if !out.is_empty() {
                    let _ = stdout.write_all(out.as_bytes());
                }
                if !err.is_empty() {
                    let _ = stderr.write_all(err.as_bytes());
                }
                c
            })
            .await
            .unwrap_or(1);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

fn strip_rust_visibility(s: &str) -> &str {
    if let Some(after) = s.strip_prefix("pub(") {
        if let Some(close) = after.find(')') {
            return after[close + 1..].trim_start();
        }
    }
    if let Some(after) = s.strip_prefix("pub") {
        if after.starts_with(char::is_whitespace) {
            return after.trim_start();
        }
    }
    s
}

fn has_outline_rules(ext: &str) -> bool {
    matches!(
        ext,
        "rs" | "py"
            | "pyi"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "luau"
            | "lua"
            | "go"
            | "c"
            | "cpp"
            | "cc"
            | "h"
            | "hpp"
            | "cs"
            | "java"
            | "kt"
            | "kts"
            | "md"
            | "markdown"
    )
}

fn is_markdown_ext(ext: &str) -> bool {
    matches!(ext, "md" | "markdown")
}

fn strip_leading_keywords<'a>(mut s: &'a str, keywords: &[&str]) -> &'a str {
    loop {
        let mut stripped = false;
        for kw in keywords {
            if let Some(after) = s.strip_prefix(kw) {
                if after.starts_with(char::is_whitespace) {
                    s = after.trim_start();
                    stripped = true;
                    break;
                }
            }
        }
        if !stripped {
            return s;
        }
    }
}

/// Consumes one balanced delimiter group (`[...]`, `(...)`, `<...>`) while respecting
/// C-family string literals (including C# verbatim `@"` / raw `"""`), char literals, and comments.
fn cfamily_group_tail(s: &str, open: u8, close: u8) -> Option<&str> {
    let bytes = s.as_bytes();
    let mut depth = 1;
    let mut i = 1;
    while i < bytes.len() {
        let byte = bytes[i];
        i += 1;
        match byte {
            b if b == open => depth += 1,
            b if b == close => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[i..]);
                }
            }
            b'/' if bytes.get(i) == Some(&b'/') => return None,
            b'/' if bytes.get(i) == Some(&b'*') => {
                i += 1;
                i += s[i..].find("*/")? + 2;
            }
            b'"' | b'\'' => {
                let verbatim = byte == b'"'
                    && bytes[..i - 1]
                        .iter()
                        .rev()
                        .take_while(|&&b| b == b'$' || b == b'@')
                        .any(|&b| b == b'@');
                if !verbatim && byte == b'"' && bytes[i..].starts_with(b"\"\"") {
                    let start = i - 1;
                    i += bytes[i..].iter().take_while(|&&b| b == b'"').count();
                    let delimiter = &s[start..i];
                    i += s[i..].find(delimiter)? + delimiter.len();
                    continue;
                }
                while let Some(&next) = bytes.get(i) {
                    i += 1;
                    if next == byte {
                        if !verbatim || bytes.get(i) != Some(&byte) {
                            break;
                        }
                        i += 1;
                    } else if !verbatim && next == b'\\' {
                        i += 1;
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn cfamily_ident_tail(s: &str) -> Option<&str> {
    static IDENT: std::sync::OnceLock<grep_regex::RegexMatcher> = std::sync::OnceLock::new();
    let ident = IDENT.get_or_init(|| {
        RegexMatcherBuilder::new()
            .build(r"^@?[_\p{L}\p{Nl}][\w\p{Cf}]*")
            .unwrap()
    });
    let end = ident.find(s.as_bytes()).ok()??.end();
    Some(&s[end..])
}

fn strip_at_annotations(mut s: &str) -> &str {
    while let Some(after_at) = s.strip_prefix('@') {
        // Do not strip Java `@interface` declaration keyword.
        if after_at
            .strip_prefix("interface")
            .is_some_and(|t| t.starts_with(char::is_whitespace))
        {
            break;
        }
        let Some(mut tail) = cfamily_ident_tail(after_at) else {
            break;
        };
        while let Some(after_dot) = tail.strip_prefix('.') {
            let Some(next_tail) = cfamily_ident_tail(after_dot) else {
                break;
            };
            tail = next_tail;
        }
        let tail_trim = tail.trim_start();
        if tail_trim.starts_with('(') {
            let Some(after_paren) = cfamily_group_tail(tail_trim, b'(', b')') else {
                break;
            };
            s = after_paren.trim_start();
        } else {
            s = tail_trim;
        }
    }
    s
}

fn cs_delegate_parameter_list(s: &str) -> Option<&str> {
    let mut rest = strip_leading_keywords(s, &["ref", "readonly"]);
    rest = if rest.starts_with('(') {
        cfamily_group_tail(rest, b'(', b')')
    } else {
        cfamily_ident_tail(rest)
    }?;
    loop {
        rest = rest.trim_start();
        rest = match rest.as_bytes().first() {
            Some(b'<') => cfamily_group_tail(rest, b'<', b'>'),
            Some(b'[') => cfamily_group_tail(rest, b'[', b']'),
            Some(b'?' | b'*') => Some(&rest[1..]),
            Some(b'.') => cfamily_ident_tail(rest[1..].trim_start()),
            Some(b':') => cfamily_ident_tail(rest.strip_prefix("::")?.trim_start()),
            _ => break,
        }?;
    }
    let after_name = cfamily_ident_tail(rest)?.trim_start();
    if after_name.starts_with('<') {
        cfamily_group_tail(after_name, b'<', b'>').map(str::trim_start)
    } else {
        Some(after_name)
    }
}

fn is_cs_declaration(line: &str, known_csharp: bool) -> bool {
    const CS_MODS: &[&str] = &[
        "public", "internal", "protected", "private", "static", "sealed", "abstract", "partial",
        "readonly", "unsafe", "file", "new", "ref",
    ];
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("/*") {
        return false;
    }
    if line.len() - trimmed.len() > 8 {
        return false;
    }
    let mut declaration = trimmed;
    while declaration.starts_with('[') {
        let Some(tail) = cfamily_group_tail(declaration, b'[', b']') else {
            return false;
        };
        declaration = tail.trim_start();
    }
    let body = strip_leading_keywords(declaration, CS_MODS);
    let Some((keyword, rest)) = body.split_once(char::is_whitespace) else {
        return false;
    };
    let rest = rest.trim_start();
    let mut name = rest;
    match keyword {
        "namespace" if body == declaration => {}
        "class" | "struct" | "enum" | "interface" => {}
        "delegate" => {
            return cs_delegate_parameter_list(rest).is_some_and(|params| {
                params.starts_with('(') || (params.is_empty() && (known_csharp || trimmed != body))
            });
        }
        "record" => {
            let (kind, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            if matches!(kind, "class" | "struct") {
                name = tail.trim_start();
            }
        }
        _ => return false,
    }
    let Some(tail) = cfamily_ident_tail(name) else {
        return false;
    };
    let tail = tail.trim_start();
    if tail.is_empty() {
        return known_csharp || keyword != "record" || trimmed != body || name != rest;
    }
    tail.starts_with(['{', ';', '(', '<', ':'])
        || tail.starts_with("//")
        || tail.starts_with("/*")
        || (keyword == "namespace" && tail.starts_with('.'))
        || tail
            .strip_prefix("where")
            .is_some_and(|s| s.starts_with(char::is_whitespace))
}

fn is_java_declaration(line: &str) -> bool {
    const JAVA_MODS: &[&str] = &[
        "public", "protected", "private", "static", "final", "abstract", "sealed", "non-sealed",
        "strictfp", "synchronized", "native", "default",
    ];
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
        return false;
    }
    if line.len() - trimmed.len() > 8 {
        return false;
    }
    let decl = strip_at_annotations(trimmed);
    let body = strip_leading_keywords(decl, JAVA_MODS);
    let Some((keyword, rest)) = body.split_once(char::is_whitespace) else {
        return false;
    };
    let rest = rest.trim_start();
    match keyword {
        "package" if body == decl => cfamily_ident_tail(rest).is_some(),
        "class" | "interface" | "enum" | "record" | "@interface" => {
            let Some(tail) = cfamily_ident_tail(rest) else {
                return false;
            };
            let tail = tail.trim_start();
            tail.is_empty()
                || tail.starts_with(['{', '(', '<'])
                || tail.starts_with("//")
                || tail.starts_with("/*")
                || tail.starts_with("extends ")
                || tail.starts_with("implements ")
                || tail.starts_with("permits ")
        }
        _ => false,
    }
}

fn is_kotlin_declaration(line: &str) -> bool {
    const KT_MODS: &[&str] = &[
        "public", "private", "protected", "internal", "open", "final", "abstract", "sealed",
        "data", "enum", "inner", "value", "annotation", "expect", "actual", "external", "inline",
        "suspend", "override", "operator", "infix", "tailrec", "companion",
    ];
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
        return false;
    }
    if line.len() - trimmed.len() > 8 {
        return false;
    }
    let decl = strip_at_annotations(trimmed);
    let body = strip_leading_keywords(decl, KT_MODS);
    let Some((keyword, rest)) = body.split_once(char::is_whitespace) else {
        return false;
    };
    let rest = rest.trim_start();
    match keyword {
        "package" if body == decl => cfamily_ident_tail(rest).is_some(),
        "class" | "interface" | "object" | "fun" | "typealias" => {
            // Kotlin generic functions may start with `<T> funName(...)`.
            let after_gen = if keyword == "fun" && rest.starts_with('<') {
                cfamily_group_tail(rest, b'<', b'>').map(str::trim_start)
            } else {
                Some(rest)
            };
            after_gen.and_then(cfamily_ident_tail).is_some()
        }
        _ => false,
    }
}

fn is_markdown_heading(line: &str) -> bool {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 || !trimmed.starts_with('#') {
        return false;
    }
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return false;
    }
    let rest = &trimmed[hashes..];
    rest.starts_with([' ', '\t']) && !rest.trim().is_empty()
}

pub(crate) fn is_outline_line(ext: &str, line: &str) -> bool {
    if is_markdown_ext(ext) {
        return is_markdown_heading(line);
    }
    if ext == "cs" {
        return is_cs_declaration(line, true);
    }
    if ext == "java" {
        return is_java_declaration(line);
    }
    if matches!(ext, "kt" | "kts") {
        return is_kotlin_declaration(line);
    }
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("--") {
        return false;
    }
    let indent = line.len() - trimmed.len();
    match ext {
        "rs" => {
            if indent > 4 {
                return false;
            }
            let after_vis = strip_rust_visibility(trimmed);
            !after_vis.starts_with("use ")
                && (after_vis.starts_with("fn ")
                    || after_vis.starts_with("async fn ")
                    || after_vis.starts_with("unsafe fn ")
                    || after_vis.starts_with("const fn ")
                    || after_vis.starts_with("async unsafe fn ")
                    || after_vis.starts_with("const unsafe fn ")
                    || after_vis.starts_with("extern ")
                    || after_vis.starts_with("struct ")
                    || after_vis.starts_with("enum ")
                    || after_vis.starts_with("trait ")
                    || after_vis.starts_with("unsafe trait ")
                    || after_vis.starts_with("impl ")
                    || after_vis.starts_with("impl<")
                    || after_vis.starts_with("unsafe impl ")
                    || after_vis.starts_with("unsafe impl<")
                    || after_vis.starts_with("mod ")
                    || after_vis.starts_with("const ")
                    || after_vis.starts_with("static ")
                    || after_vis.starts_with("type ")
                    || after_vis.starts_with("macro_rules! "))
        }
        "py" | "pyi" => {
            indent <= 4
                && (trimmed.starts_with("def ")
                    || trimmed.starts_with("async def ")
                    || trimmed.starts_with("class "))
        }
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => {
            indent <= 4
                && (trimmed.starts_with("export ")
                    || trimmed.starts_with("function ")
                    || trimmed.starts_with("async function ")
                    || trimmed.starts_with("class ")
                    || trimmed.starts_with("interface ")
                    || trimmed.starts_with("type ")
                    || trimmed.starts_with("enum ")
                    || trimmed.starts_with("const ") && trimmed.contains("=>"))
        }
        "luau" | "lua" => {
            indent <= 4
                && (trimmed.starts_with("local function ")
                    || trimmed.starts_with("function ")
                    || trimmed.starts_with("export type ")
                    || trimmed.starts_with("type "))
        }
        "go" => {
            indent == 0 && (trimmed.starts_with("func ") || trimmed.starts_with("type "))
        }
        "c" | "cpp" | "cc" | "h" | "hpp" => {
            indent == 0
                && (trimmed.starts_with("class ")
                    || trimmed.starts_with("struct ")
                    || trimmed.starts_with("enum ")
                    || trimmed.starts_with("namespace ")
                    || (!trimmed.starts_with('#') && trimmed.contains('(') && (trimmed.ends_with('{') || trimmed.ends_with(')'))))
        }
        _ => {
            indent == 0
                && (trimmed.starts_with("fn ")
                    || trimmed.starts_with("def ")
                    || trimmed.starts_with("class ")
                    || trimmed.starts_with("function ")
                    || trimmed.starts_with("struct "))
        }
    }
}

pub(crate) fn looks_like_code_symbol(line: &str) -> bool {
    // Keep Markdown `#` headings strictly out of `looks_like_code_symbol` (used by `digest.rs`).
    is_outline_line("rs", line)
        || is_outline_line("py", line)
        || is_outline_line("ts", line)
        || is_outline_line("go", line)
        || is_outline_line("luau", line)
        || is_cs_declaration(line, false)
}

const OUTLINE_SPECS: &[FlagSpec] = &[
    FlagSpec::usize_range("max_lines", Some('n'), Some("max-lines"), 0, usize::MAX),
    FlagSpec::str("match", None, Some("match")),
    FlagSpec::flag("help", Some('h'), Some("help")),
];

pub(crate) fn run_outline_sync(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
) -> (i32, String, String) {
    let parsed = match PosixArgParser::parse("outline", OUTLINE_SPECS, args, ParseOptions::default()) {
        Ok(p) => p,
        Err(e) => return (1, String::new(), format!("{e}\n")),
    };
    if parsed.has("help") {
        return (
            0,
            PosixArgParser::format_usage(
                "outline",
                "[OPTIONS] [PATH...]",
                "Print structural code outlines for source files or directories. With --match REGEX, only matching declaration lines count toward --max-lines.",
                OUTLINE_SPECS,
            ),
            String::new(),
        );
    }
    let max_lines: usize = parsed.last_usize("max_lines").unwrap_or(200);
    let matcher = match parsed.last_str("match") {
        Some(pattern) => match RegexMatcherBuilder::new().build(pattern) {
            Ok(m) => Some(m),
            Err(e) => {
                return (
                    1,
                    String::new(),
                    format!("outline: invalid --match regex: {e}\n"),
                )
            }
        },
        None => None,
    };
    let mut targets = parsed.into_positionals();
    if targets.is_empty() {
        targets.push(".".to_string());
    }

    let mut files = Vec::new();
    let mut skipped_ignored = 0usize;
    for t in &targets {
        if ctx.stats.abort_flag.load(Ordering::Relaxed) {
            return (124, String::new(), String::new());
        }
        if crate::shell::fence::is_null_device(t) {
            continue;
        }
        let full = match ctx.resolve_path(cwd, t, PathAccess::Read) {
            Ok(p) => p,
            Err(msg) => return (1, String::new(), format!("{msg}\n")),
        };
        if full.is_file() {
            files.push((full, false, true));
        } else if full.is_dir() {
            let walk_root = canonicalize_clean(&full).unwrap_or_else(|_| full.clone());
            let roots = [walk_root];
            let walk_cfg = WalkConfig {
                roots: &roots,
                cwd,
                standard_filters: true,
                hidden: false,
                no_ignore: false,
                max_depth: None,
                globs: &[],
                types: &[],
                names: None,
            };
            let outcome = match WorkspaceWalk::collect_files(&walk_cfg, ctx) {
                Ok(o) => o,
                Err(msg) => return (1, String::new(), format!("outline: {msg}\n")),
            };
            if outcome.aborted {
                return (124, String::new(), String::new());
            }
            skipped_ignored += outcome.skipped_ignored;
            for f in outcome.files {
                files.push((f.abs_path, f.watched, false));
            }
        } else {
            return (1, String::new(), format!("outline: {t}: not found\n"));
        }
    }
    if skipped_ignored > 0 {
        ctx.stats.meta.lock().hint = Some(format!("{skipped_ignored} hidden/ignored skipped"));
    }
    files.sort();

    // In directory walks containing source code, skip Markdown files so `CHANGELOG.md` /
    // `README.md` headings do not crowd out code declarations under `--max-lines`; still
    // outline Markdown when passed explicitly (`outline README.md`) or in docs-only dirs.
    let walk_has_code_files = files.iter().any(|(f, _, explicit)| {
        if *explicit {
            return false;
        }
        let ext = f
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        has_outline_rules(&ext) && !is_markdown_ext(&ext)
    });

    let mut out = String::new();
    let mut err = String::new();
    let mut emitted = 0usize;
    let mut truncated = false;
    let mut walk_outline_hit = false;
    let mut explicit_unsupported: Vec<String> = Vec::new();
    let mut walk_unsupported_exts: BTreeSet<String> = BTreeSet::new();
    let cache = workspace_cache::global();
    for (file, watched, explicit) in files {
        if ctx.stats.abort_flag.load(Ordering::Relaxed) {
            return (124, out, String::new());
        }
        let ext = file
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if !explicit && walk_has_code_files && is_markdown_ext(&ext) {
            continue;
        }
        let supported = has_outline_rules(&ext);
        if truncated && ((explicit && supported) || (!explicit && walk_outline_hit)) {
            continue;
        }
        let bytes = if let Some(b) = watched.then(|| cache.get_cached_bytes(&file)).flatten() {
            if b.len() as u64 > MAX_OUTLINE_FILE_BYTES {
                continue;
            }
            b
        } else {
            if std::fs::metadata(&file).is_ok_and(|m| m.len() > MAX_OUTLINE_FILE_BYTES) {
                continue;
            }
            let Ok(b) = (if watched {
                cache.read_file_for_watched_walk(&file)
            } else {
                cache.read_file_verified(&file)
            }) else {
                continue;
            };
            b
        };
        if memchr::memchr(0, &bytes[..bytes.len().min(8192)]).is_some() {
            continue;
        }
        let decoded = crate::encoding::decode_bytes_smart(&bytes, ctx.fallback_preference(), true);
        ctx.record_lossy_replacements(decoded.invalid_sequences);
        let text = decoded.text.strip_prefix('\u{feff}').unwrap_or(&decoded.text);
        let disp = format_path_display(cwd, &file);
        let mut file_matched_outline = false;
        let is_md = is_markdown_ext(&ext);
        let mut md_fence = crate::digest::FenceTracker::default();
        for (idx, line) in text.lines().enumerate() {
            if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                return (124, out, String::new());
            }
            if is_md && md_fence.feed_line(line) {
                continue;
            }
            if is_outline_line(&ext, line) {
                file_matched_outline = true;
                if !explicit {
                    walk_outline_hit = true;
                }
                if truncated {
                    break;
                }
                let sig = line.trim_end().trim_end_matches('{').trim_end();
                if matcher
                    .as_ref()
                    .is_some_and(|m| !m.is_match(sig.as_bytes()).unwrap_or(false))
                {
                    continue;
                }
                let _ = writeln!(out, "{disp}:{}: {sig}", idx + 1);
                emitted += 1;
                if max_lines > 0 && emitted >= max_lines {
                    truncated = true;
                    break;
                }
            }
        }
        if !file_matched_outline && !supported {
            if explicit {
                let label = if ext.is_empty() {
                    format!("'{disp}'")
                } else {
                    format!(".{ext}")
                };
                if !explicit_unsupported.contains(&label) {
                    explicit_unsupported.push(label);
                }
            } else if !ext.is_empty() {
                walk_unsupported_exts.insert(format!(".{ext}"));
            }
        }
    }
    if truncated {
        let _ = writeln!(out, "... [truncated at {max_lines} outline lines — pass --max-lines 0 for all]");
    }
    for label in &explicit_unsupported {
        let _ = writeln!(err, "outline: no outline rules for {label}");
        walk_unsupported_exts.remove(label);
    }
    if !walk_outline_hit && !walk_unsupported_exts.is_empty() {
        let total = walk_unsupported_exts.len();
        let mut shown: Vec<&str> = walk_unsupported_exts
            .iter()
            .take(8)
            .map(String::as_str)
            .collect();
        if total > 8 {
            shown.push("...");
        }
        let _ = writeln!(err, "outline: no outline rules for {}", shown.join(", "));
    }
    (0, out, err)
}

// ============================================================================
// Built-in: `slice` (multi-file ranged line viewer in 1 call)
// ============================================================================

pub struct SliceCommand {
    pub(crate) ctx: ExecCtx,
}

impl ShellCommand for SliceCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let mut stdout = context.stdout;
            let mut stderr = context.stderr;
            let code = tokio::task::spawn_blocking(move || {
                let (c, out, err) = run_slice_sync(&args, &cwd, &ctx);
                if !out.is_empty() {
                    let _ = stdout.write_all(out.as_bytes());
                }
                if !err.is_empty() {
                    let _ = stderr.write_all(err.as_bytes());
                }
                c
            })
            .await
            .unwrap_or(1);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

fn parse_slice_spec(spec: &str, default_ctx: usize) -> Option<(&str, Vec<(usize, usize)>)> {
    // Handles Windows paths like `C:/foo/bar.rs:10-20` by scanning from the right!
    let colon = spec.rfind(':')?;
    let path_part = &spec[..colon];
    let range_part = &spec[colon + 1..];
    if range_part.is_empty() || path_part.is_empty() {
        return None;
    }
    let ranges = range_part
        .split(',')
        .map(|part| {
            let part = part.trim();
            if part.is_empty() {
                return None;
            }
            if let Some((a, b)) = part.split_once('-') {
                let s = a.trim().parse::<usize>().ok()?.max(1);
                let e = if b.trim().is_empty() {
                    s.saturating_add(50)
                } else {
                    b.trim().parse::<usize>().ok()?.max(s)
                };
                Some((s, e))
            } else {
                let center = part.parse::<usize>().ok()?.max(1);
                Some((
                    center.saturating_sub(default_ctx).max(1),
                    center.saturating_add(default_ctx),
                ))
            }
        })
        .collect::<Option<Vec<_>>>()?;
    (!ranges.is_empty()).then_some((path_part, ranges))
}

fn merge_slice_ranges(ranges: &mut Vec<(usize, usize)>) {
    ranges.sort_unstable_by_key(|(start, _)| *start);
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges.drain(..) {
        if let Some((_, last_end)) = merged.last_mut() {
            if start <= (*last_end).saturating_add(1) {
                *last_end = (*last_end).max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    *ranges = merged;
}

fn render_slice_file_streaming(
    file_str: &str,
    ranges: &[(usize, usize)],
    full: Option<&Path>,
    show_nums: bool,
    dedent: bool,
    max_cols: Option<usize>,
    ctx: &ExecCtx,
) -> Result<String, String> {
    let bytes = match full {
        Some(path) => workspace_cache::global()
            .read_file_verified(path)
            .map_err(|e| format!("slice: {file_str}: {e}"))?,
        None => std::sync::Arc::new(Vec::new()),
    };
    let pref = ctx.fallback_preference();
    let (enc_mode, fallback_enc) = crate::encoding::streaming_encoding_plan(pref);
    let preserve_bom = matches!(pref, crate::encoding::FallbackPreference::Unset);
    let count_lossy = matches!(pref, crate::encoding::FallbackPreference::Unset);
    let mut line_count = 0usize;
    let mut selected: Vec<(usize, String, bool)> = Vec::new();
    let mut range_idx = 0usize;
    {
        let mut on_seg = |seg: &[u8], terminated: bool| {
            line_count += 1;
            while range_idx < ranges.len() && line_count > ranges[range_idx].1 {
                range_idx += 1;
            }
            if range_idx < ranges.len() && line_count >= ranges[range_idx].0 {
                let line_cow = crate::encoding::line_segment_lossy(seg, terminated);
                selected.push((line_count, line_cow.into_owned(), terminated && seg.ends_with(b"\r")));
            }
        };
        let mut pump = SegmentPump::new(&mut on_seg, preserve_bom, count_lossy);
        let bom = preserve_bom && bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
        pump.begin_target(bom);
        crate::encoding::for_each_decoded_slice_line_terminated(
            &bytes,
            enc_mode,
            fallback_enc,
            true,
            |seg, terminated| pump.segment(seg, terminated),
        );
        pump.finish_target();
        pump.finish_all(ctx);
    }

    let valid_ranges: Vec<(usize, usize)> = ranges
        .iter()
        .filter_map(|&(start, end)| (start <= line_count).then_some((start, end.min(line_count))))
        .collect();
    if valid_ranges.is_empty() {
        let range_label = ranges
            .iter()
            .map(|(start, end)| format!("{start}-{end}"))
            .collect::<Vec<_>>()
            .join(",");
        return Ok(format!(
            "==> {file_str}:{range_label} (of {line_count}, past EOF) <==\n"
        ));
    }

    let range_label = valid_ranges
        .iter()
        .map(|(start, end)| format!("{start}-{end}"))
        .collect::<Vec<_>>()
        .join(",");
    let mut out = format!("==> {file_str}:{range_label} (of {line_count}) <==\n");

    let dedents: Vec<&str> = if dedent {
        let mut dedents = Vec::with_capacity(valid_ranges.len());
        let mut selected_index = 0usize;
        for &(start, end) in &valid_ranges {
            let mut common_indent: Option<&str> = None;
            while selected_index < selected.len() && selected[selected_index].0 <= end {
                let (selected_line_number, ref line, _) = selected[selected_index];
                if selected_line_number >= start && !line.trim().is_empty() {
                    let indent_len = line.trim_start_matches([' ', '\t']).len();
                    let indent = &line[..line.len() - indent_len];
                    common_indent = Some(match common_indent {
                        Some(common) => {
                            let common_len = common
                                .bytes()
                                .zip(indent.bytes())
                                .take_while(|(a, b)| a == b)
                                .count();
                            &common[..common_len]
                        }
                        None => indent,
                    });
                }
                selected_index += 1;
            }
            dedents.push(common_indent.unwrap_or(""));
        }
        dedents
    } else {
        vec![""; valid_ranges.len()]
    };

    let mut current_range = 0usize;
    let mut previous_range = None;
    for (line_number, line, crlf) in &selected {
        while current_range < valid_ranges.len() && *line_number > valid_ranges[current_range].1 {
            current_range += 1;
        }
        if current_range >= valid_ranges.len() {
            break;
        }
        if previous_range.is_some_and(|previous| previous != current_range) {
            out.push('\n');
        }
        let line = line
            .strip_prefix(dedents[current_range])
            .unwrap_or(line.as_str());
        let (line, truncated) = match max_cols {
            Some(limit) if line.chars().count() > limit => {
                if limit == 0 {
                    ("", true)
                } else {
                    let end = line
                        .char_indices()
                        .nth(limit - 1)
                        .map_or(line.len(), |(index, _)| index);
                    (&line[..end], true)
                }
            }
            _ => (line, false),
        };
        if show_nums {
            out.push_str(&format!("{line_number}: "));
        }
        out.push_str(line);
        if truncated && max_cols != Some(0) {
            out.push('…');
        }
        if *crlf { out.push('\r'); }
        out.push('\n');
        previous_range = Some(current_range);
    }
    Ok(out)
}

const SLICE_SPECS: &[FlagSpec] = &[
    FlagSpec::usize_range("context", Some('C'), Some("context"), 0, usize::MAX),
    FlagSpec::flag("no_line_number", Some('N'), Some("no-line-number")),
    FlagSpec::flag("dedent", None, Some("dedent")),
    FlagSpec::usize_range("max_cols", None, Some("max-cols"), 0, usize::MAX),
    FlagSpec::flag("help", Some('h'), Some("help")),
];

pub(crate) fn run_slice_sync(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
) -> (i32, String, String) {
    let parsed = match PosixArgParser::parse("slice", SLICE_SPECS, args, ParseOptions::default()) {
        Ok(p) => p,
        Err(e) => return (1, String::new(), format!("{e}\n")),
    };
    if parsed.has("help") {
        return (
            0,
            PosixArgParser::format_usage(
                "slice",
                "[OPTIONS] <file:start-end[,start-end] | file:line> [...]",
                "View line ranges from one or more files.",
                SLICE_SPECS,
            ),
            String::new(),
        );
    }
    let context = parsed.last_usize("context").unwrap_or(10);
    let show_nums = !parsed.has("no_line_number");
    let dedent = parsed.has("dedent");
    let max_cols = parsed.last_usize("max_cols");
    let specs = parsed.into_positionals();

    if specs.is_empty() {
        return (
            1,
            String::new(),
            "slice: usage: slice <file:start-end[,start-end] | file:line> [...]\n".to_string(),
        );
    }

    let mut requests: Vec<(&str, Vec<(usize, usize)>)> = Vec::new();
    let mut err = String::new();
    let mut code = 0;
    for raw in &specs {
        let Some((file_str, mut ranges)) = parse_slice_spec(raw, context) else {
            err.push_str(&format!(
                "slice: invalid spec '{raw}' (expected file:start-end[,start-end] or file:line)\n"
            ));
            code = 1;
            continue;
        };
        if let Some(index) = requests
            .iter()
            .position(|(existing_file, _)| *existing_file == file_str)
        {
            requests[index].1.append(&mut ranges);
        } else {
            requests.push((file_str, ranges));
        }
    }
    for (_, ranges) in &mut requests {
        merge_slice_ranges(ranges);
    }

    let mut out = String::new();
    for (file_str, ranges) in requests {
        let full = if crate::shell::fence::is_null_device(file_str) {
            None
        } else {
            match ctx.resolve_path(cwd, file_str, PathAccess::Read) {
                Ok(p) => Some(p),
                Err(msg) => {
                    err.push_str(&format!("{msg}\n"));
                    code = 1;
                    continue;
                }
            }
        };
        match render_slice_file_streaming(file_str, &ranges, full.as_deref(), show_nums, dedent, max_cols, ctx) {
            Ok(file_out) => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&file_out);
            }
            Err(msg) => {
                err.push_str(&format!("{msg}\n"));
                code = 1;
            }
        }
    }
    (code, out, err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;

    #[test]
    fn jq_precedence_unary_recursion_and_values() {
        let doc: Value = serde_json::json!({"a": 5, "arr": [1, null, "x"]}).into();

        let no_abort = AtomicBool::new(false);
        let mul_mod = parse_jq_expr("10 * 2 % 6").unwrap();
        assert_eq!(eval_jq(&mul_mod, &doc, &no_abort).unwrap(), vec![serde_json::json!(2)]);

        let sub_add = parse_jq_expr("10 - 3 + 2").unwrap();
        assert_eq!(eval_jq(&sub_add, &doc, &no_abort).unwrap(), vec![serde_json::json!(9)]);

        let neg_field = parse_jq_expr("-.a").unwrap();
        assert_eq!(eval_jq(&neg_field, &doc, &no_abort).unwrap(), vec![serde_json::json!(-5)]);

        let sci = parse_jq_expr("1e-5").unwrap();
        let sci_res = eval_jq(&sci, &doc, &no_abort).unwrap();
        assert!((sci_res[0].as_f64().unwrap() - 1e-5).abs() < 1e-12);

        let vals = parse_jq_expr(".arr[] | values").unwrap();
        assert_eq!(
            eval_jq(&vals, &doc, &no_abort).unwrap(),
            vec![serde_json::json!(1), serde_json::json!("x")]
        );

        let deep = format!("{}.{}", "(".repeat(200), ")".repeat(200));
        assert!(parse_jq_expr(&deep).is_err());

        // UTF-8 BOM + jq filter
        let bom_raw = "\u{FEFF}{\"k\":\"ok\"}";
        let clean_raw = bom_raw.strip_prefix('\u{FEFF}').unwrap_or(bom_raw);
        let parsed_doc: Value = serde_json::from_str(clean_raw).unwrap();
        let k_expr = parse_jq_expr(".k").unwrap();
        assert_eq!(
            eval_jq(&k_expr, &parsed_doc, &no_abort).unwrap(),
            vec![serde_json::json!("ok")]
        );
    }

    #[test]
    fn jq_string_interpolation() {
        let no_abort = AtomicBool::new(false);
        let ev = |filter: &str, doc: &Value| {
            eval_jq(&parse_jq_expr(filter).unwrap(), doc, &no_abort).unwrap()
        };
        let doc: Value = serde_json::json!({"a": 5, "b": "x", "id": 7, "v": "ok", "x": {"y": 9}, "obj": {"k_7": 1, "id": 7}, "k_7": "dyn"}).into();

        // Basic and multi-part interpolation.
        assert_eq!(ev(r#""v=\(.a)""#, &doc), vec![serde_json::json!("v=5")]);
        assert_eq!(ev(r#""\(.a):\(.b)""#, &doc), vec![serde_json::json!("5:x")]);

        // All JSON types render like tostring (strings unquoted).
        let typed: Value = serde_json::json!({"n": null, "t": true, "f": false, "i": 3, "fl": 1.5, "s": "str", "arr": [1, 2], "o": {"x": 1}}).into();
        assert_eq!(ev(r#""\(.n)""#, &typed), vec![serde_json::json!("null")]);
        assert_eq!(ev(r#""\(.t)""#, &typed), vec![serde_json::json!("true")]);
        assert_eq!(ev(r#""\(.f)""#, &typed), vec![serde_json::json!("false")]);
        assert_eq!(ev(r#""\(.i)""#, &typed), vec![serde_json::json!("3")]);
        assert_eq!(ev(r#""\(.fl)""#, &typed), vec![serde_json::json!("1.5")]);
        assert_eq!(ev(r#""\(.s)""#, &typed), vec![serde_json::json!("str")]);
        assert_eq!(ev(r#""\(.arr)""#, &typed), vec![serde_json::json!("[1,2]")]);
        assert_eq!(ev(r#""\(.o)""#, &typed), vec![serde_json::json!("{\"x\":1}")]);

        // Escapes decode; `\\(` is a literal backslash + paren, not interpolation.
        assert_eq!(
            ev(r#""line1\n\(.a)\t\"q\"\\""#, &doc),
            vec![serde_json::json!("line1\n5\t\"q\"\\")]
        );
        assert_eq!(ev(r#""\\(.a)""#, &doc), vec![serde_json::json!(r#"\(.a)"#)]);

        // Nested parens, inner string holding a paren, comment inside
        // interpolation, and nested interpolation.
        assert_eq!(ev(r#""\((.a + 1) * 2)""#, &doc), vec![serde_json::json!("12")]);
        assert_eq!(ev(r#""\(.a | "x)y")""#, &doc), vec![serde_json::json!("x)y")]);
        assert_eq!(ev("\"\\(.a # )\n)\"", &doc), vec![serde_json::json!("5")]);
        assert_eq!(
            ev(r#""outer=\(.x | "inner=\(.y)")""#, &doc),
            vec![serde_json::json!("outer=inner=9")]
        );

        // Cartesian product and empty.
        assert_eq!(
            ev(r#""\(1,2)-\(3,4)""#, &Value::Null),
            vec![
                serde_json::json!("1-3"),
                serde_json::json!("2-3"),
                serde_json::json!("1-4"),
                serde_json::json!("2-4")
            ]
        );
        assert!(ev(r#""\(empty)""#, &doc).is_empty());

        // Dynamic object key and dynamic field access (incl. postfix).
        assert_eq!(ev(r#"{"k_\(.id)": .v}"#, &doc), vec![serde_json::json!({"k_7": "ok"})]);
        assert_eq!(ev(r#"."k_\(.id)""#, &doc), vec![serde_json::json!("dyn")]);
        assert_eq!(ev(r#".obj."k_\(.id)""#, &doc), vec![serde_json::json!(1)]);

        // Errors stay builtin: unterminated, empty, bad inner syntax, over-deep.
        assert!(parse_jq_expr(r#""\(.a""#).is_err());
        assert!(parse_jq_expr(r#""\()""#).is_err());
        assert!(parse_jq_expr(r#""\(.a +)""#).is_err());
        let deep = format!("\"{}{}{}\"", "\\(".repeat(80), ".a", ")".repeat(80));
        assert!(parse_jq_expr(&deep).is_err());

        let ctx = ExecCtx {
            stats: Arc::new(crate::shell::ExecStats::default()),
            root: None,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
            wrappers: 0,
        };
        let mut stdin = std::io::Cursor::new(Vec::new());
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        let code = run_jq_sync(
            &[r#""\(.a"#.to_string()],
            std::path::Path::new("."),
            &ctx,
            &mut stdin,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 3);
        assert!(String::from_utf8_lossy(&err).contains("unterminated"));
    }

    #[test]
    fn jq_parse_errors_split_unsupported_features_from_syntax_typos() {
        let reason = |args: &[&str]| {
            match JqPlan::prepare(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>()) {
                JqPlan::Unsupported(_, reason) => Some(reason),
                _ => None,
            }
        };
        let mut base_vars: HashMap<String, Value> = HashMap::new();
        base_vars.insert("ARGS".to_string(), Value::Null);
        let compile = |f: &str| {
            parse_jq_expr(f).and_then(|ast| validate_jq(&ast, &base_vars).map(|()| ast))
        };

        // Real jq features outside the subset: `Unsupported`, fallback-eligible.
        for f in [
            ". as $v | $v",
            "reduce .[] as $x (0; . + $x)",
            "foreach .[] as $x (0; .)",
            "try .a catch .b",
            "def f: .; f",
            "label $out | 1",
            ".[] | @csv",
            "@base64",
            ".a |= 1",
            ".a += 1",
            ".a -= 1",
            ".a *= 2",
            ".a /= 2",
            ".a %= 2",
            ".a //= 3",
            ".a = 1",
            "..",
            ".. | numbers",
            "keys?",
            "(.a | tonumber)?",
            "$ENV.PATH",
            "$__loc__",
            "env",
            r#"sub("a"; "b")"#,
            r#"test("a"; "i")"#,
            "unique_by(.a)",
            r#""\(.a | @csv)""#,
            r#""\(. as $x | $x)""#,
        ] {
            let r = reason(&[f]);
            assert!(
                r.as_deref().is_some_and(|s| s.starts_with("jq: unsupported in built-in jq:")),
                "filter `{f}` -> {r:?}"
            );
            match compile(f) {
                Err(e) if matches!(e.kind(), JqParseErrorKind::Unsupported(_)) => assert!(
                    e.to_string().starts_with("jq: unsupported in built-in jq: "),
                    "{e}"
                ),
                other => panic!("filter `{f}`: expected Unsupported, got {other:?}"),
            }
        }

        // Genuine typos stay fail-closed `Syntax` errors and never fall back.
        for f in [
            ".a +",
            ".[",
            "[1, 2",
            "{a: 1",
            "\"unterminated",
            "select()",
            ".a ]",
            "lenght",
            "1 +* 2",
            "!true",
            "if . then 1",
            ". then",
            "$",
            r#""\(.a""#,
            r#""\()""#,
            r#""\(.a +)""#,
        ] {
            assert_eq!(reason(&[f]), None, "filter `{f}` must not fall back");
            assert!(
                matches!(
                    compile(f).as_ref().map_err(|e| e.kind()),
                    Err(JqParseErrorKind::Syntax(_))
                ),
                "filter `{f}`"
            );
        }

        // Depth limits (here: nested interpolations) are `Syntax`, never fallback.
        let mut nested = ".a".to_string();
        for _ in 0..80 {
            nested = format!("\"\\({nested})\"");
        }
        assert_eq!(reason(&[nested.as_str()]), None);
        assert!(matches!(
            parse_jq_expr(&nested).as_ref().map_err(|e| e.kind()),
            Err(JqParseErrorKind::Syntax(m)) if m.contains("maximum depth")
        ));

        // Supported filters, field lookalikes of keywords, and `--arg`-bound `$ENV`.
        let supported: &[&[&str]] = &[
            &[".a == 1"],
            &[".try"],
            &[".a.reduce"],
            &["{reduce: 1}"],
            &["{try}"],
            &[".a | tostring | ltrimstr(\"x\")"],
            &[r#""\(.a)""#],
            &[".a? // 1"],
            &[".[]?"],
            &["--help"],
            &["--arg", "ENV", "x", "$ENV"],
        ];
        for args in supported {
            assert_eq!(reason(args), None, "args {args:?}");
        }
    }

    #[test]
    fn jq_tojson_fromjson_and_trimstr_builtins() {
        let no_abort = AtomicBool::new(false);
        let ev = |filter: &str, doc: &Value| {
            eval_jq(&parse_jq_expr(filter).unwrap(), doc, &no_abort)
        };
        let doc: Value =
            serde_json::json!({"s": "foobar", "j": "{\"a\":[1,2]}", "n": 3, "bad": "{x"}).into();
        assert_eq!(ev(".n | tojson", &doc).unwrap(), vec![serde_json::json!("3")]);
        assert_eq!(ev(".s | tojson", &doc).unwrap(), vec![serde_json::json!("\"foobar\"")]);
        assert_eq!(
            ev(r#"{a: [1, "x"]} | tojson"#, &doc).unwrap(),
            vec![serde_json::json!("{\"a\":[1,\"x\"]}")]
        );
        assert_eq!(ev(".j | fromjson | .a[1]", &doc).unwrap(), vec![serde_json::json!(2)]);
        assert_eq!(
            ev(r#"[1, "x", null] | tojson | fromjson"#, &doc).unwrap(),
            vec![serde_json::json!([1, "x", null])]
        );
        assert!(ev(".bad | fromjson", &doc).is_err());
        assert!(ev(".n | fromjson", &doc).is_err());
        assert_eq!(
            ev(
                r#".s | ltrimstr("foo"), rtrimstr("bar"), ltrimstr("bar"), rtrimstr("foo"), ltrimstr(1)"#,
                &doc
            )
            .unwrap(),
            vec![
                serde_json::json!("bar"),
                serde_json::json!("foo"),
                serde_json::json!("foobar"),
                serde_json::json!("foobar"),
                serde_json::json!("foobar"),
            ]
        );
        assert_eq!(ev(r#".n | ltrimstr("3")"#, &doc).unwrap(), vec![serde_json::json!(3)]);
        assert!(parse_jq_expr("ltrimstr").is_err(), "ltrimstr requires an argument");
    }

    #[test]
    fn jq_lookup_uses_key_major_order_and_skips_targets_for_empty_keys() {
        let run = |filter: &str| {
            let expr = parse_jq_expr(filter).unwrap();
            eval_jq(&expr, &Value::Null, &AtomicBool::new(false)).unwrap()
        };
        let values = run(r#"({"name":"Ann","city":"NY"},{"name":"Bo","city":"LA"})["name","city"]"#);
        assert_eq!(serde_json::to_string(&values).unwrap(), r#"["Ann","Bo","NY","LA"]"#);
        assert!(run(r#""note" | .name[empty]"#).is_empty());
        let values = run(r#"({"a":"A"},42,{"a":"B"})["a"]?"#);
        assert_eq!(serde_json::to_string(&values).unwrap(), r#"["A","B"]"#);
        assert_eq!(jq_product_capacity(&[3, 4]), 12);
        assert_eq!(jq_product_capacity(&[usize::MAX, 2]), JQ_PRODUCT_RESERVE);
        assert_eq!(jq_product_capacity(&[usize::MAX, 2, 0]), 0);
    }

    #[test]
    fn jq_validates_every_binding_before_input_and_fallback() {
        struct NoRead;
        impl std::io::Read for NoRead {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                panic!("argument and filter diagnostics must precede input")
            }
        }
        let ctx = ExecCtx {
            stats: Arc::new(crate::shell::ExecStats::default()),
            root: None, abort_event: None, allowed_read_files: Arc::new(Vec::new()), wrappers: 0,
        };
        for argv in [
            &["--argjson", "x", "invalid", "reduce .[] as $x (0; .+$x)"][..],
            &["--argjson", "x", "invalid", ".a +"],
            &["--arg", "x", "ok", "--argjson", "x", "invalid", "@csv"],
            &["-j", "--argjson", "x", "invalid", "."],
            &["--argjson", "x"], &["--arg"], &["--arg", "x\0", "s", "."],
        ] {
            let args = argv.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            let plan = JqPlan::prepare(&args);
            assert!(matches!(plan, JqPlan::Error(2, _)), "{argv:?}");
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(run_prepared_jq(plan, Path::new("."), &ctx, &mut NoRead, &mut out, &mut err), 2);
            assert!(out.is_empty() && !err.is_empty());
        }
    }

    /// Compact output of the built-in `jq` for one input text, or its error.
    fn jq_text(filter: &str, input: &str) -> Result<String, String> {
        let args = ["-c".to_string(), filter.to_string()];
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let ctx = ExecCtx {
            stats: Arc::new(crate::shell::ExecStats::default()),
            root: None, abort_event: None, allowed_read_files: Arc::new(Vec::new()),
            wrappers: 0,
        };
        let code = run_jq_sync(&args, Path::new("."), &ctx, &mut input.as_bytes(), &mut out, &mut err);
        if code == 0 {
            Ok(String::from_utf8(out).unwrap().trim_end().replace('\n', " "))
        } else {
            assert!(out.is_empty() && !err.is_empty(), "{filter}: exit {code} without a message");
            Err(String::from_utf8(err).unwrap())
        }
    }

    #[test]
    fn jq_results_match_jq_1_7() {
        let rows = r#"[{"k":1,"v":2},{"k":1,"v":1},{"k":0,"v":3}]"#;
        let id = r#"{"id":123456789012345678901234567890,"n":"x"}"#;
        // Expected output is that of jq 1.7.1.
        for (filter, input, expected) in [
            ("sort_by(.k,.v)", rows, r#"[{"k":0,"v":3},{"k":1,"v":1},{"k":1,"v":2}]"#),
            ("group_by(.k,.v)|length", rows, "3"),
            ("group_by(.k)|length", rows, "2"),
            ("(1,2)+(10,20)", "null", "11 12 21 22"),
            (r#""\(1,2)-\(3,4)""#, "null", r#""1-3" "2-3" "1-4" "2-4""#),
            ("all(.>0,.>5),any(.>0,.>5),all(empty),any(empty)", "[3,1,2]", "false true true false"),
            ("length", "-5", "5"),
            ("length", "-2.5", "2.5"),
            ("1.5+1.5,1.0+0,2.5*2,1e3-1,-(1.0)", "null", "3 1 5 999 -1"),
            (".", "1.0", "1.0"),
            ("from_entries", r#"[{"Name":"a","Value":2},{"name":"b","value":false},{"key":false,"name":"c"}]"#, r#"{"a":2,"b":false,"c":null}"#),
            (r#"split(","),split("")"#, r#""""#, "[] []"),
            ("reverse", "null", "[]"),
            (".[(0,1):(3,4)]", "[1,2,3,4]", "[1,2,3] [1,2,3,4] [2,3] [2,3,4]"),
            (".[1.2:2.7],.[1.7],.[-2:]", "[1,2,3,4]", "[2,3] 2 [3,4]"),
            ("flatten(1.5)", "[1,[2,[3]]]", "[1,2,3]"),
            ("has(1.5),has(2),has(-1)", "[1,2]", "true false false"),
            (r#"has("a"),has(0)"#, "null", "false false"),
            (".[-0.5],.[-1.5]", "[1,2,3]", "1 3"),
            (".[],.[0]+0", "[99999999999999.99,34038.699194035918,123456789012345.67,5.3163e-25]",
                "99999999999999.99 34038.699194035918 123456789012345.67 5.3163e-25 99999999999999.98"),
            (".[0]==34038.699194035918,.[0]==34038.699194035915", "[34038.699194035918]", "true false"),
            (r#""ab"*2.5"#, "null", r#""abab""#),
            // Digits beyond 64 bits and doubles survive unless they are computed with.
            (".", id, id),
            (".id,[.id,1]|tojson", id, r#""123456789012345678901234567890" "[123456789012345678901234567890,1]""#),
            (".id==123456789012345678901234567890,.id==123456789012345678901234567891", id, "true false"),
            ("[.[]|tostring]|join(\",\")", "[18446744073709551616,0.12345678901234567890]", r#""18446744073709551616,0.12345678901234567890""#),
            ("sort", "[1e40,18446744073709551617,-18446744073709551617,18446744073709551616,1,1.5]",
                "[-18446744073709551617,1,1.5,18446744073709551616,18446744073709551617,1e+40]"),
            ("unique", "[18446744073709551616,18446744073709551616.0]", "[18446744073709551616]"),
            (r#""123456789012345678901234567890"|tonumber,fromjson"#, "null", "123456789012345678901234567890 123456789012345678901234567890"),
            ("(.id-.id),(.id>5),(.id|type)", id, r#"0 true "number""#),
            (".id+null", id, "123456789012345678901234567890"),
            ("1.7976931348623157e308*10", "null", "1.7976931348623157e+308"),
        ] {
            assert_eq!(jq_text(filter, input).as_deref(), Ok(expected), "{filter} on {input}");
        }
        for (filter, input) in [
            ("sort", "null"), ("sort", r#""s""#), ("unique", "{}"), ("min", "null"), ("max", "{}"), ("reverse", "{}"),
            ("has(0)", r#"{"a":1}"#), (r#"has("a")"#, "[1]"), ("contains(1)", r#""a""#), ("contains(false)", "true"),
            (r#"startswith("a")"#, "null"), ("endswith(1)", r#""a""#), (r#"test("a")"#, "null"), ("test(.)", "1"),
            ("from_entries", r#"[{"key":1,"value":2}]"#), ("from_entries", r#"[{"key":null}]"#), ("from_entries", "[1]"),
            (".[null]", "null"), (r#".["a":]"#, "[1]"), (r#""abc"*100000000"#, "null"),
        ] {
            assert!(jq_text(filter, input).is_err(), "{filter} on {input}");
        }
    }

    #[tokio::test]
    async fn jq_reports_a_bad_record_and_prints_the_results_of_the_others() {
        for (command, code, stdout, stderr) in [
            (r#"printf '{"n":"xa"}\n{"i":2}\n{"n":"xb"}\n' | jq -c 'select(.n|startswith("x"))'"#, 5,
                "{\"n\":\"xa\"}\n{\"n\":\"xb\"}\n",
                "jq: startswith requires string inputs, got null and string (input 2)\n"),
            // Within a record the rest is lost, as in jq.
            (r#"printf '[1,"a",3]\n[4]' | jq '.[]|(-., 0)'"#, 5, "-1\n0\n-4\n0\n", "jq: string cannot be negated (input 1)\n"),
            (r#"printf '[1,"a",3]' | jq -e '.[]|-.'"#, 5, "-1\n", "jq: string cannot be negated\n"),
            (r#"printf '[1,"a"]' | jq '[.[]|-.]'"#, 5, "", "jq: string cannot be negated\n"),
            ("printf '1\\n{oops\\n2' | jq .", 4, "1\n", "jq: JSON parse error: key must be a string at line 2 column 2\n"),
            ("printf '18446744073709551617\\n{oops\\n2' | jq .", 4, "18446744073709551617\n",
                "jq: JSON parse error: key must be a string at line 2 column 2\n"),
            ("printf '1\\n{oops\\n2' | jq -s .", 4, "", "jq: JSON parse error: key must be a string at line 2 column 2\n"),
        ] {
            let result = crate::shell::run_command(command, None, None).await.unwrap();
            assert_eq!((result.exit_code, result.stdout.as_str(), result.stderr.as_str()), (code, stdout, stderr), "{command}");
        }
    }

    #[test]
    fn jq_regex_answers_like_jq_or_not_at_all() {
        for (pattern, text, expected) in [
            ("a.c", "xabcx", true), ("^b", "a\nb", false), ("(?m)^b", "a\nb", true), ("(?i)ABC", "abc", true),
            ("[]a]", "]", true), ("[^]a]", "]", false), ("a$", "a\n", true), ("(a$|b)", "a\n", true), ("^$", "\n", true),
            ("[$]", "a\n", false), ("a\\$", "a\n", false), ("[[:alpha:]]+", "ab", true), ("[[:alpha:]]", "中", true),
            ("[[:space:]]", "中文 标题", true), ("[[:digit:]x]", "中文", false), ("^[[:^punct:]]+$", "中。", false),
            ("[^[:upper:]0-9]", "É1", false), ("(?i)[[:upper:]]", "é", true), ("^[[:graph:]]+$", "中文 a", false),
            ("[[:alpha:]&]", "&", true), ("[]ab]", "\u{e9}", false), ("\\d{2}\\.", "12.", true),
        ] {
            assert_eq!(jq_regex_test(pattern, text), Some(expected), "{pattern:?} on {text:?}");
        }
        // Read differently, or not at all, by the built-in engine: a real jq has to answer.
        for pattern in [
            "foo(?=bar)", "(a)\\1", "(", "[a&&b]", "[[a]b]", "[a--b]", "a++", "a{2}+", "\\<a", "\\pL", "\\u0041",
            "\\v", "\\Z", "(?P<x>a)", "(?U)a*", "a\\b{start}", "[[:foo:]]", "[[:alpha:]-z]", "[a-[:alpha:]]", "[[:alpha]",
        ] {
            let filter = format!("test({})", serde_json::to_string(pattern).unwrap());
            assert!(matches!(JqPlan::prepare(&[filter]), JqPlan::Unsupported(..)), "{pattern}");
            // Known only while it runs.
            let error = jq_text("test(.)", &serde_json::to_string(pattern).unwrap()).unwrap_err();
            assert!(error.contains("unsupported in built-in jq"), "{error}");
        }
        for filter in [r#"test(["a","i"])"#, "test(1)", "map(select(.x|test(null)))"] {
            assert!(matches!(JqPlan::prepare(&[filter.to_string()]), JqPlan::Unsupported(..)), "{filter}");
        }
        assert_eq!(jq_regex_test("a$\\n", "a\n"), None);
    }

    #[tokio::test]
    async fn jq_dispatch_validates_before_host_lookup_and_keeps_named_keys() {
        let cwd = std::env::current_dir().unwrap();
        for command in [
            "jq --argjson x invalid '@csv'",
            "echo 1 | jq --argjson x invalid 'reduce .[] as $i (0; .+$i)'",
            "PATH='' jq --argjson x invalid '@csv'",
            "jq -j --argjson x invalid '.'",
        ] {
            for root in [None, Some(cwd.as_path())] {
                let result = crate::shell::run_command_with_root(command, cwd.to_str(), None, root).await.unwrap();
                assert_eq!(result.exit_code, 2, "{command}: {}", result.stderr);
                assert!(!result.used_external);
                assert!(result.stderr.contains("invalid JSON"), "{}", result.stderr);
            }
        }
        let cases = [
            (r#"jq -nc --arg '' empty --arg 'team-id' a --argjson '名字' 2 '$ARGS.named'"#,
                r#"{"":"empty","team-id":"a","名字":2}"#),
            (r#"jq -nc --arg x first --argjson x 3 --arg ARGS custom '[$x,$ARGS.named.ARGS]'"#,
                r#"["first","custom"]"#),
            (r#"jq -nc --argjson row '{"a":7}' --arg field a '$row[$field], {$field}, {$field:$row.a}'"#,
                "7\n{\"field\":\"a\"}\n{\"a\":7}"),
            (r#"jq -nc --argjson row '{"a":7}' --arg k a '"\($row[$k])"'"#, r#""7""#),
            (r#"jq -nc --arg k id '{"id":2,"obj":{"2":4}} | .obj["\(.id)"]'"#, "4"),
            (r#"jq -nc '"ababfooabab" | ltrimstr("ab") | rtrimstr("ab")'"#, r#""abfooab""#),
        ];
        for (command, expected) in cases {
            let result = crate::shell::run_command(command, None, None).await.unwrap();
            assert_eq!(result.exit_code, 0, "{command}: {}", result.stderr);
            assert!(!result.used_external);
            assert_eq!(result.stdout.trim(), expected, "{command}");
        }
    }

    #[test]
    fn jq_unsupported_expr_whitelist() {
        let has = |args: &[&str]| {
            matches!(JqPlan::prepare(
                &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            ), JqPlan::Unsupported(_, _))
        };
        // Hits: unsupported flags and known-unsupported features.
        assert!(!has(&["--arg", "x", "1", "."]));
        assert!(has(&["-j", "."]));
        assert!(has(&["reduce .[] as $x (0; . + $x)"]));
        assert!(has(&["try .a catch .b"]));
        assert!(has(&[r#"sub("a"; "b")"#]));
        assert!(has(&["@csv"]));
        assert!(!has(&["$x"]));
        assert!(has(&[".a |= . + 1"]));
        assert!(has(&[".a = 1"]));
        assert!(has(&[r#""\(.a | @csv)""#]));
        // Misses: field lookalikes, interpolation bodies, syntax errors.
        assert!(!has(&[".try"]));
        assert!(!has(&[".sub"]));
        assert!(!has(&["{reduce: 1}"]));
        assert!(!has(&["{ reduce : .reduce }"]));
        assert!(!has(&[r#""\(.a)""#]));
        assert!(!has(&[".a +"]));
        assert!(!has(&["\"\\(.a"]));
        assert!(!has(&["totally_bogus_fn"]));
        assert!(!has(&["--help"]));
        assert!(!has(&[".a == 1"]));
        assert!(!has(&[".a | tostring"]));
    }

    #[test]
    fn outline_max_lines_zero_and_slice_past_eof() {
        let base = std::env::temp_dir().join(format!("fastsh_code_tests_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let rs = base.join("m.rs");
        fs::write(
            &rs,
            "pub fn f1() {}\npub fn f2() {}\npub fn f3() {}\npub fn f4() {}\n",
        )
        .unwrap();

        let ctx = ExecCtx {
            stats: Arc::new(crate::shell::ExecStats::default()),
            root: None,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
            wrappers: 0,
        };
        let (c, out, err) = run_outline_sync(
            &["--max-lines".into(), "0".into(), "m.rs".into()],
            &base,
            &ctx,
        );
        assert_eq!(c, 0, "err: {err}");
        assert!(out.contains("f1"));
        assert!(out.contains("f4"));
        assert!(!out.contains("truncated at"));

        let (sc, sout, serr) = run_slice_sync(&["m.rs:10-20".into()], &base, &ctx);
        assert_eq!(sc, 0, "err: {serr}");
        assert!(sout.contains("past EOF"));

        // Streaming slice edges: CRLF lines, no trailing newline, empty file,
        // and a UTF-8 BOM kept on line 1 exactly like the decoded path.
        fs::write(base.join("crlf.txt"), b"a\r\nb\r\nc").unwrap();
        let (sc, sout, serr) = run_slice_sync(&["crlf.txt:1-9".into()], &base, &ctx);
        assert_eq!(sc, 0, "err: {serr}");
        assert_eq!(sout, "==> crlf.txt:1-3 (of 3) <==\n1: a\r\n2: b\r\n3: c\n");

        // Slice is a line renderer: preserve each source CRLF, keep a bare CR as
        // payload, and terminate the displayed last line even without a source LF.
        fs::write(base.join("mixed.txt"), b"a\r\nb\nc\r").unwrap();
        let (sc, sout, serr) = run_slice_sync(&["mixed.txt:1-3".into()], &base, &ctx);
        assert_eq!(sc, 0, "err: {serr}");
        assert_eq!(sout, "==> mixed.txt:1-3 (of 3) <==\n1: a\r\n2: b\n3: c\r\n");

        fs::write(base.join("empty.txt"), b"").unwrap();
        let (sc, sout, serr) = run_slice_sync(&["empty.txt:1-2".into()], &base, &ctx);
        assert_eq!(sc, 0, "err: {serr}");
        assert_eq!(sout, "==> empty.txt:1-2 (of 0, past EOF) <==\n");

        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(b"a\nb\n");
        fs::write(base.join("bom.txt"), &bom).unwrap();
        let (sc, sout, serr) = run_slice_sync(&["bom.txt:1-1".into()], &base, &ctx);
        assert_eq!(sc, 0, "err: {serr}");
        assert_eq!(sout, "==> bom.txt:1-1 (of 2) <==\n1: \u{FEFF}a\n");

        fs::write(base.join("bomonly.txt"), [0xEF, 0xBB, 0xBF]).unwrap();
        let (sc, sout, serr) = run_slice_sync(&["bomonly.txt:1-1".into()], &base, &ctx);
        assert_eq!(sc, 0, "err: {serr}");
        assert_eq!(sout, "==> bomonly.txt:1-1 (of 1) <==\n1: \u{FEFF}\n");

        // jq i64::MIN % -1 must not panic
        let mod_expr = parse_jq_expr("-9223372036854775808 % -1").unwrap();
        assert_eq!(eval_jq(&mod_expr, &Value::Null, &AtomicBool::new(false)).unwrap(), vec![serde_json::json!(0)]);

        // outline includes Rust pub(crate), pub(super), unsafe fn, const fn, but still excludes pub use
        assert!(is_outline_line("rs", "pub(crate) fn helper() {}"));
        assert!(is_outline_line("rs", "pub(super) struct Inner;"));
        assert!(is_outline_line("rs", "unsafe fn danger() {}"));
        assert!(is_outline_line("rs", "const fn cval() -> usize { 1 }"));
        assert!(!is_outline_line("rs", "pub(crate) use foo::bar;"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn outline_match_filters_declarations_before_the_line_limit() {
        let base = std::env::temp_dir().join(format!("fastsh_outline_match_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let file = "path_only.rs";
        let mut source: String = (0..200).map(|i| format!("fn filler_{i}() {{}}\n")).collect();
        source.push_str("pub fn pick_one() {\n    body_only();\n}\npub fn pick_two() {}\n");
        fs::write(base.join(file), source).unwrap();
        let ctx = ExecCtx {
            stats: Arc::new(crate::shell::ExecStats::default()),
            root: None,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
            wrappers: 0,
        };
        let run = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(|&s| s.to_owned()).collect();
            run_outline_sync(&args, &base, &ctx)
        };

        let (code, out, err) = run(&[file]);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("filler_199") && out.contains("truncated at 200"));
        assert!(!out.contains("pick_one"));

        let pattern = r"^pub fn pick_(one|two)\(\)";
        let (code, out, err) = run(&["--match", pattern, "-n", "1", file]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out.lines().next(), Some("path_only.rs:201: pub fn pick_one()"));
        assert!(out.contains("truncated at 1") && !out.contains("pick_two"));

        let (code, out, err) = run(&["-n", "0", "--match", pattern, file]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(
            out,
            "path_only.rs:201: pub fn pick_one()\npath_only.rs:204: pub fn pick_two() {}\n"
        );
        assert_eq!(
            run(&["--match", "path_only|body_only", file]),
            (0, String::new(), String::new())
        );

        let (code, out, err) = run(&["--match", "[", "missing.rs"]);
        assert_eq!(code, 1);
        assert!(
            out.is_empty() && err.contains("regex") && !err.contains("missing.rs"),
            "{err}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn slice_degenerate_utf16_bom_edges() {
        // A lone UTF-16LE BOM counted as one raw line on the pre-streaming
        // path. It must not read as past EOF. A BOM plus plain ASCII bytes
        // stays raw too. Real UTF-16LE text still decodes.
        let base = std::env::temp_dir().join(format!("fastsh_slice_bom16_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let ctx = ExecCtx {
            stats: Arc::new(crate::shell::ExecStats::default()),
            root: None,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
            wrappers: 0,
        };
        ctx.set_fallback_pref(crate::encoding::FallbackPreference::Unset);

        fs::write(base.join("only.txt"), [0xFF, 0xFE]).unwrap();
        let (sc, sout, serr) = run_slice_sync(&["only.txt:1-1".into()], &base, &ctx);
        assert_eq!(sc, 0, "err: {serr}");
        assert_eq!(sout, "==> only.txt:1-1 (of 1) <==\n1: \u{FFFD}\u{FFFD}\n");

        fs::write(base.join("abc.txt"), [0xFF, 0xFE, b'a', b'b', b'c']).unwrap();
        let (sc, sout, serr) = run_slice_sync(&["abc.txt:1-1".into()], &base, &ctx);
        assert_eq!(sc, 0, "err: {serr}");
        assert_eq!(sout, "==> abc.txt:1-1 (of 1) <==\n1: \u{FFFD}\u{FFFD}abc\n");

        let mut real = vec![0xFF, 0xFE];
        for u in "a\nb\nc\n".encode_utf16() {
            real.extend_from_slice(&u.to_le_bytes());
        }
        fs::write(base.join("real.txt"), &real).unwrap();
        let (sc, sout, serr) = run_slice_sync(&["real.txt:1-2".into()], &base, &ctx);
        assert_eq!(sc, 0, "err: {serr}");
        assert_eq!(sout, "==> real.txt:1-2 (of 3) <==\n1: a\n2: b\n");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn slice_utf16_bom_decoded_nul_stays_raw() {
        // A UTF-16 BOM body that decodes cleanly but contains U+0000 failed
        // the pre-streaming probe in decode_utf16_if_text. It passed text_mode
        // false there, so the decoded NUL rejected the fallback. The body
        // stayed raw and split on byte 0A. Production slice passes text_mode
        // true, so the Auto BOM gate must still pass false to match.
        // Expected output is pinned from the baseline binary bytes.
        let base = std::env::temp_dir().join(format!("fastsh_slice_bom16_nul_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let ctx = ExecCtx {
            stats: Arc::new(crate::shell::ExecStats::default()),
            root: None,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
            wrappers: 0,
        };
        ctx.set_fallback_pref(crate::encoding::FallbackPreference::Unset);

        // LE: FF FE 61 00 00 00 62 00 0A 00 (a, U+0000, b, LF in UTF-16LE).
        // Raw: line 1 is FF FE 61 00 00 00 62 00, line 2 is 00.
        fs::write(
            base.join("le.txt"),
            [0xFF, 0xFE, 0x61, 0x00, 0x00, 0x00, 0x62, 0x00, 0x0A, 0x00],
        )
        .unwrap();
        let (sc, sout, serr) = run_slice_sync(&["le.txt:1-2".into()], &base, &ctx);
        assert_eq!(sc, 0, "err: {serr}");
        assert_eq!(
            sout,
            "==> le.txt:1-2 (of 2) <==\n1: \u{FFFD}\u{FFFD}a\u{0}\u{0}\u{0}b\u{0}\n2: \u{0}\n"
        );

        // BE: FE FF 00 61 00 00 00 62 00 0A. Raw: one line before byte 0A.
        fs::write(
            base.join("be.txt"),
            [0xFE, 0xFF, 0x00, 0x61, 0x00, 0x00, 0x00, 0x62, 0x00, 0x0A],
        )
        .unwrap();
        let (sc, sout, serr) = run_slice_sync(&["be.txt:1-2".into()], &base, &ctx);
        assert_eq!(sc, 0, "err: {serr}");
        assert_eq!(
            sout,
            "==> be.txt:1-1 (of 1) <==\n1: \u{FFFD}\u{FFFD}\u{0}a\u{0}\u{0}\u{0}b\u{0}\n"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn outline_strips_utf8_bom_on_line_one_and_jq_respects_abort() {
        let base = std::env::temp_dir().join(format!("fastsh_code_bom_abort_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let rs = base.join("bom.rs");
        fs::write(&rs, "\u{FEFF}pub fn bom_first_line() {}\npub fn second_line() {}\n").unwrap();

        let ctx = ExecCtx {
            stats: Arc::new(crate::shell::ExecStats::default()),
            root: None,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
            wrappers: 0,
        };
        let (c, out, err) = run_outline_sync(&["bom.rs".into()], &base, &ctx);
        assert_eq!(c, 0, "err: {err}");
        assert!(out.contains("bom.rs:1: pub fn bom_first_line()"), "out: {out}");
        assert!(out.contains("bom.rs:2: pub fn second_line()"), "out: {out}");
        assert!(!out.contains('\u{FEFF}'));

        let expr = parse_jq_expr(".[]").unwrap();
        let doc: Value = serde_json::json!([1, 2, 3]).into();
        let aborted = AtomicBool::new(true);
        assert!(eval_jq(&expr, &doc, &aborted).is_err());

        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn jq_outputs_pretty_compact_and_raw_streams_without_changing_framing() {
        let ctx = ExecCtx {
            stats: Arc::new(crate::shell::ExecStats::default()),
            root: None,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
            wrappers: 0,
        };
        for (args, expected) in [
            (vec![".".into()], "{\n  \"x\": 1\n}\n\"界\"\n"),
            (vec!["-c".into(), ".".into()], "{\"x\":1}\n\"界\"\n"),
            (vec!["-cr".into(), ".".into()], "{\"x\":1}\n界\n"),
        ] {
            let mut input = "{\"x\":1}\n\"界\"\n".as_bytes();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run_jq_sync(&args, Path::new("."), &ctx, &mut input, &mut out, &mut err);
            assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
            assert_eq!(out, expected.as_bytes());
            assert!(err.is_empty());
        }
    }

    #[tokio::test]
    async fn jq_pratt_64bit_streams_and_flag_edge_cases() {
        let no_abort = AtomicBool::new(false);

        // 1. Exact 64-bit integer equality & arithmetic (9007199254740992 != 9007199254740993)
        let neq = parse_jq_expr("9007199254740992 != 9007199254740993").unwrap();
        assert_eq!(eval_jq(&neq, &Value::Null, &no_abort).unwrap(), vec![serde_json::json!(true)]);

        let eq = parse_jq_expr("9007199254740992 == 9007199254740993").unwrap();
        assert_eq!(eval_jq(&eq, &Value::Null, &no_abort).unwrap(), vec![serde_json::json!(false)]);

        let add64 = parse_jq_expr("9007199254740992 + 1 == 9007199254740993").unwrap();
        assert_eq!(eval_jq(&add64, &Value::Null, &no_abort).unwrap(), vec![serde_json::json!(true)]);

        // 2. [1,2,3] | add -> 6 (exact integer, not 6.0)
        let add_expr = parse_jq_expr("[1,2,3] | add").unwrap();
        let add_res = eval_jq(&add_expr, &Value::Null, &no_abort).unwrap();
        assert_eq!(add_res, vec![serde_json::json!(6)]);
        assert_eq!(serde_json::to_string(&add_res[0]).unwrap(), "6");

        // 3. Array subtraction `. - [2]`
        let arr_sub = parse_jq_expr(". - [2]").unwrap();
        let arr_in: Value = serde_json::json!([1, 2, 3, 2]).into();
        assert_eq!(
            eval_jq(&arr_sub, &arr_in, &no_abort).unwrap(),
            vec![serde_json::json!([1, 3])]
        );

        // 4. Multi-value stream BinOp and ObjCtor
        let stream_binop = parse_jq_expr("(1, 2) + (10, 20)").unwrap();
        assert_eq!(
            eval_jq(&stream_binop, &Value::Null, &no_abort).unwrap(),
            vec![
                serde_json::json!(11),
                serde_json::json!(12),
                serde_json::json!(21),
                serde_json::json!(22),
            ]
        );

        let stream_obj = parse_jq_expr("{a: (1, 2), b: (3, 4)}").unwrap();
        assert_eq!(
            eval_jq(&stream_obj, &Value::Null, &no_abort).unwrap(),
            vec![
                serde_json::json!({"a": 1, "b": 3}),
                serde_json::json!({"a": 1, "b": 4}),
                serde_json::json!({"a": 2, "b": 3}),
                serde_json::json!({"a": 2, "b": 4}),
            ]
        );

        // 5. Fail-closed jq syntax errors (exit 3)
        for bad in ["", "1 +", "((1)", "unknown_func", "\"unterminated", "select()"] {
            assert!(parse_jq_expr(bad).is_err(), "expected error for `{bad}`");
        }
        let bad_cli = crate::shell::run_command("printf '{}' | jq '1 +'", None, None)
            .await
            .unwrap();
        assert_eq!(bad_cli.exit_code, 3);

        // 6. jq -rcs short cluster, slice -C5 / --context=5, outline --max-lines invalid numbers
        let jq_rcs = crate::shell::run_command(
            "printf '{\"x\":\"a\"}\\n{\"x\":\"b\"}\\n' | jq -rcs '.[1].x'",
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(jq_rcs.exit_code, 0, "stderr: {}", jq_rcs.stderr);
        assert_eq!(jq_rcs.stdout.trim(), "b");

        let base = std::env::temp_dir().join(format!("fastsh_code_t2_flags_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let file = base.join("sample.rs");
        fs::write(&file, "fn f1() {}\nfn f2() {}\nfn f3() {}\nfn f4() {}\nfn f5() {}\n").unwrap();
        let cwd_str = base.to_string_lossy().into_owned();

        let slice_c5 = crate::shell::run_command("slice -C1 sample.rs:3", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(slice_c5.exit_code, 0, "stderr: {}", slice_c5.stderr);
        assert!(slice_c5.stdout.contains("2: fn f2()"));
        assert!(slice_c5.stdout.contains("4: fn f4()"));
        assert!(!slice_c5.stdout.contains("5: fn f5()"));

        let slice_eq = crate::shell::run_command("slice --context=1 sample.rs:3", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(slice_eq.exit_code, 0, "stderr: {}", slice_eq.stderr);
        assert!(slice_eq.stdout.contains("2: fn f2()"));

        for bad_flag_cmd in [
            "slice -C -1 sample.rs:1",
            "slice --context=abc sample.rs:1",
            "outline --max-lines=-1 sample.rs",
            "outline --max-lines abc sample.rs",
        ] {
            let r = crate::shell::run_command(bad_flag_cmd, Some(&cwd_str), None)
                .await
                .unwrap();
            assert_ne!(r.exit_code, 0, "expected error for `{bad_flag_cmd}`");
        }

        crate::workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn outline_uses_workspace_walk_gitignore_hint_and_root_fence() {
        let base = std::env::temp_dir().join(format!("fastsh_outline_walk_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let outside = base.join("outside");
        fs::create_dir_all(repo.join("src").join("ignored_sub")).unwrap();
        fs::create_dir_all(repo.join("ignored_dir")).unwrap();
        fs::create_dir_all(repo.join(".hidden_dir")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        fs::write(repo.join(".gitignore"), "ignored_dir/\nignored_sub/\n").unwrap();
        fs::write(repo.join("src").join("lib.rs"), "pub fn visible_api() {}\n").unwrap();
        fs::write(
            repo.join("src").join("ignored_sub").join("skip.rs"),
            "pub fn ignored_sub_api() {}\n",
        )
        .unwrap();
        fs::write(
            repo.join("ignored_dir").join("skip.rs"),
            "pub fn ignored_dir_api() {}\n",
        )
        .unwrap();
        fs::write(
            repo.join(".hidden_dir").join("secret.rs"),
            "pub fn hidden_api() {}\n",
        )
        .unwrap();
        fs::write(outside.join("secret.rs"), "pub fn outside_secret() {}\n").unwrap();

        #[cfg(windows)]
        let _ = std::os::windows::fs::symlink_file(
            outside.join("secret.rs"),
            repo.join("src").join("escape.rs"),
        );

        let repo_str = repo.to_string_lossy().into_owned();
        let cold = crate::shell::run_command_with_root("outline .", Some(&repo_str), None, Some(&repo))
            .await
            .unwrap();
        assert_eq!(cold.exit_code, 0, "stderr: {}", cold.stderr);
        assert!(cold.stdout.contains("visible_api"), "cold: {}", cold.stdout);
        assert!(!cold.stdout.contains("ignored_dir_api"), "cold: {}", cold.stdout);
        assert!(!cold.stdout.contains("ignored_sub_api"), "cold: {}", cold.stdout);
        assert!(!cold.stdout.contains("hidden_api"), "cold: {}", cold.stdout);
        assert!(!cold.stdout.contains("outside_secret"), "cold: {}", cold.stdout);
        assert!(
            cold.hint.as_deref().unwrap_or("").contains("hidden/ignored skipped"),
            "hint: {:?}",
            cold.hint
        );

        let warm = crate::shell::run_command_with_root("outline .", Some(&repo_str), None, Some(&repo))
            .await
            .unwrap();
        assert_eq!(warm.exit_code, 0, "stderr: {}", warm.stderr);
        assert_eq!(warm.stdout, cold.stdout);
        assert!(
            warm.hint.as_deref().unwrap_or("").contains("hidden/ignored skipped"),
            "warm hint: {:?}",
            warm.hint
        );

        // Ancestor `.gitignore` discovery when walking subdirectory `src/`
        let sub_str = repo.join("src").to_string_lossy().into_owned();
        let sub = crate::shell::run_command("outline .", Some(&sub_str), None)
            .await
            .unwrap();
        assert_eq!(sub.exit_code, 0, "stderr: {}", sub.stderr);
        assert!(sub.stdout.contains("visible_api"), "sub: {}", sub.stdout);
        assert!(!sub.stdout.contains("ignored_sub_api"), "sub: {}", sub.stdout);

        crate::workspace_cache::global().unwatch_root(&repo);
        crate::workspace_cache::global().unwatch_root(&repo.join("src"));
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn jq_null_input_alternative_operator_and_code_help_flags() {
        let no_abort = AtomicBool::new(false);

        // 1. jq alternative operator `//` semantics, precedence, and short-circuiting
        let doc: Value = serde_json::json!({
            "hooks": null,
            "flag": false,
            "zero": 0,
            "empty_str": "",
            "nested": {"b": "val"}
        })
        .into();
        for (expr, expected) in [
            (r#".hooks // "none""#, vec![serde_json::json!("none")]),
            (r#".flag // "none""#, vec![serde_json::json!("none")]),
            (r#".zero // "none""#, vec![serde_json::json!(0)]),
            (r#".empty_str // "none""#, vec![serde_json::json!("")]),
            (r#".hooks // .flag // .nested.b // "fb""#, vec![serde_json::json!("val")]),
            (r#"empty // "fallback""#, vec![serde_json::json!("fallback")]),
            (r#"(null, 1, false, 2) // 9"#, vec![serde_json::json!(1), serde_json::json!(2)]),
            (r#"(null, false) // 9"#, vec![serde_json::json!(9)]),
            (r#"1 // (1 / 0)"#, vec![serde_json::json!(1)]),
            (r#"{h: (.hooks // "none"), z: .zero // 99}"#, vec![serde_json::json!({"h": "none", "z": 0})]),
            (r#"1, null // 2"#, vec![serde_json::json!(1), serde_json::json!(2)]),
        ] {
            let ast = parse_jq_expr(expr).unwrap();
            assert_eq!(eval_jq(&ast, &doc, &no_abort).unwrap(), expected, "expr: {expr}");
        }

        // 2. jq -n / --null-input via CLI without stdin
        let jq_n = crate::shell::run_command(r#"jq -n '{"a": 1, "b": (null // "fb")}'"#, None, None)
            .await
            .unwrap();
        assert_eq!(jq_n.exit_code, 0, "stderr: {}", jq_n.stderr);
        let parsed_val: Value = serde_json::from_str(&jq_n.stdout).unwrap();
        assert_eq!(parsed_val, serde_json::json!({"a": 1, "b": "fb"}));

        let jq_long_n = crate::shell::run_command(r#"jq --null-input -c '{x: (2 + 3)}'"#, None, None)
            .await
            .unwrap();
        assert_eq!(jq_long_n.exit_code, 0, "stderr: {}", jq_long_n.stderr);
        assert_eq!(jq_long_n.stdout.trim(), r#"{"x":5}"#);

        // 3. --help / -h exits 0 cleanly for jq, outline, slice
        for cmd in [
            "jq --help",
            "jq -h",
            "outline --help",
            "outline -h",
            "slice --help",
            "slice -h",
        ] {
            let r = crate::shell::run_command(cmd, None, None).await.unwrap();
            assert_eq!(r.exit_code, 0, "cmd={cmd} stderr={}", r.stderr);
            assert!(r.stdout.starts_with("usage: "), "cmd={cmd} out={}", r.stdout);
            assert!(r.stderr.is_empty(), "cmd={cmd} stderr={}", r.stderr);
        }
    }

    #[tokio::test]
    async fn jq_deep_chains_reject_cleanly_and_drop_iteratively() {
        // 1. Moderate valid chain succeeds
        let ok_sum = vec!["1"; 33].join("+");
        let r_ok = crate::shell::run_command(&format!("jq -n '{ok_sum}'"), None, None)
            .await
            .unwrap();
        assert_eq!(r_ok.exit_code, 0, "stderr={}", r_ok.stderr);
        assert_eq!(r_ok.stdout.trim(), "33");

        // 2. Reported 13,000 `+` chain + sibling postfix/elif/cross-precedence chains fail cleanly
        let plus_13k = vec!["1"; 13_001].join("+");
        assert!(parse_jq_expr(&plus_13k).is_err());
        let r_plus = crate::shell::run_command(&format!("jq -n '{plus_13k}'"), None, None)
            .await
            .unwrap();
        assert_eq!(r_plus.exit_code, 3, "stderr={}", r_plus.stderr);
        assert!(r_plus.stderr.contains("maximum depth"), "stderr={}", r_plus.stderr);

        let dot_13k = ".a".repeat(13_000);
        assert!(parse_jq_expr(&dot_13k).is_err());

        let idx_13k = format!(".{}", "[0]".repeat(13_000));
        assert!(parse_jq_expr(&idx_13k).is_err());

        let elif_5k = format!(
            "if false then 1 {}else 2 end",
            "elif false then 1 ".repeat(5_000)
        );
        assert!(parse_jq_expr(&elif_5k).is_err());

        // Cross-precedence stacking (40 `*` + 40 `+` = height > MAX_JQ_DEPTH) must not bypass height limit
        let cross_prec = format!(
            "{}+{}",
            vec!["1"; 41].join("*"),
            vec!["1"; 40].join("+")
        );
        assert!(parse_jq_expr(&cross_prec).is_err());

        // 3. Tight-stack guard (512 KiB in debug -> guarantees wide ARM64 2 MiB headroom)
        std::thread::Builder::new()
            .name("jq_tight_stack".into())
            .stack_size(512 * 1024)
            .spawn(|| {
                let parens = format!("{}.{}", "(".repeat(200), ")".repeat(200));
                assert!(parse_jq_expr(&parens).is_err());
                let bracks = format!("{}.{}", "[".repeat(200), "]".repeat(200));
                assert!(parse_jq_expr(&bracks).is_err());
                let negs = format!("{}1", "-".repeat(200));
                assert!(parse_jq_expr(&negs).is_err());
                let objs = format!("{}1{}", "{a:".repeat(200), "}".repeat(200));
                assert!(parse_jq_expr(&objs).is_err());
                let ifs = format!("{}1{}", "if true then ".repeat(200), " end".repeat(200));
                assert!(parse_jq_expr(&ifs).is_err());
            })
            .unwrap()
            .join()
            .unwrap();

        // 4. Synthetic 50,000-deep JqExpr drops iteratively without overflowing the stack
        let mut deep = JqExpr::Literal(Value::Number(Number::from(1)));
        for _ in 0..50_000 {
            deep = JqExpr::BinOp(
                "+".to_string(),
                Box::new(deep),
                Box::new(JqExpr::Literal(Value::Number(Number::from(1)))),
            );
        }
        drop(deep);
    }

    #[tokio::test]
    async fn wave2_jq_order_group_flatten_and_outline_cs_java_kt_md_hints() {
        let dir = std::env::temp_dir().join(format!("fastsh_wave2_code_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cwd_s = dir.to_string_lossy().to_string();

        // 1. jq key insertion order, keys vs keys_unsorted, -S recursive sort, and >16-key map
        let r_ord = crate::shell::run_command(
            r#"printf '{"z":1,"a":2,"m":3}' | jq -c '.'"#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_ord.exit_code, 0, "stderr={}", r_ord.stderr);
        assert_eq!(r_ord.stdout.trim(), r#"{"z":1,"a":2,"m":3}"#);

        let r_unsorted = crate::shell::run_command(
            r#"printf '{"z":1,"a":2,"m":3}' | jq -c 'keys_unsorted'"#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_unsorted.stdout.trim(), r#"["z","a","m"]"#);

        let r_sort = crate::shell::run_command(
            r#"printf '{"z":{"b":1,"a":2},"a":3}' | jq -S -c '.'"#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_sort.stdout.trim(), r#"{"a":3,"z":{"a":2,"b":1}}"#);

        // Large (>16 key) object exercises lazy HashMap index while keeping insertion order
        let pairs: Vec<String> = (0..25).rev().map(|i| format!(r#""k{i:02}":{i}"#)).collect();
        let big_json = format!("{{{}}}", pairs.join(","));
        fs::write(dir.join("big.json"), &big_json).unwrap();
        let r_big = crate::shell::run_command(
            "jq -c 'keys_unsorted[0], .k00, .k24' big.json",
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_big.exit_code, 0, "stderr={}", r_big.stderr);
        assert_eq!(r_big.stdout.replace("\r\n", "\n"), "\"k24\"\n0\n24\n");

        // 2. jq structural group_by (1 vs "1", stable order, object key order equivalence)
        let r_grp = crate::shell::run_command(
            r#"printf '[{"k":"1","v":1},{"k":1,"v":2},{"k":"1","v":3}]' | jq -c 'group_by(.k)'"#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_grp.exit_code, 0, "stderr={}", r_grp.stderr);
        assert_eq!(
            r_grp.stdout.trim(),
            r#"[[{"k":1,"v":2}],[{"k":"1","v":1},{"k":"1","v":3}]]"#
        );

        // 3. jq recursive flatten and flatten(depth) + negative depth error
        let r_flat = crate::shell::run_command(
            r#"printf '[1,[2,[3,[4]]]]' | jq -c 'flatten, flatten(1), flatten(2)'"#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_flat.exit_code, 0, "stderr={}", r_flat.stderr);
        assert_eq!(
            r_flat.stdout.replace("\r\n", "\n"),
            "[1,2,3,4]\n[1,2,[3,[4]]]\n[1,2,3,[4]]\n"
        );

        let r_flat_neg = crate::shell::run_command(
            r#"printf '[1,[2]]' | jq -c 'flatten(-1)'"#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_ne!(r_flat_neg.exit_code, 0);

        // 4. outline C#, Java, Kotlin, Markdown (explicit + fence skip), and unsupported-ext hint
        fs::write(
            dir.join("Sample.cs"),
            "namespace App.Core;\n[Serializable] public sealed class Engine {\n    public record struct Point(int X, int Y);\n    public delegate Task<int> Handler(string s);\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("App.java"),
            "package com.example;\n@SuppressWarnings(\"all\") public record User(String name) {}\n",
        )
        .unwrap();
        fs::write(
            dir.join("Main.kt"),
            "package demo\ndata class Item(val id: Int)\nsuspend fun <T> load(x: T) {}\n",
        )
        .unwrap();
        fs::write(
            dir.join("GUIDE.md"),
            "# Title\n```sh\n# not a heading\n```\n## Section Two\n",
        )
        .unwrap();
        fs::write(dir.join("notes.xyz"), "plain text only\n").unwrap();

        let r_cs = crate::shell::run_command("outline Sample.cs", Some(&cwd_s), None)
            .await
            .unwrap();
        assert_eq!(r_cs.exit_code, 0);
        assert!(r_cs.stdout.contains("namespace App.Core;"), "out={}", r_cs.stdout);
        assert!(r_cs.stdout.contains("class Engine"), "out={}", r_cs.stdout);
        assert!(r_cs.stdout.contains("record struct Point"), "out={}", r_cs.stdout);
        assert!(r_cs.stdout.contains("delegate Task<int> Handler"), "out={}", r_cs.stdout);

        let r_jv = crate::shell::run_command("outline App.java Main.kt GUIDE.md", Some(&cwd_s), None)
            .await
            .unwrap();
        assert_eq!(r_jv.exit_code, 0);
        assert!(r_jv.stdout.contains("record User"), "out={}", r_jv.stdout);
        assert!(r_jv.stdout.contains("data class Item"), "out={}", r_jv.stdout);
        assert!(r_jv.stdout.contains("suspend fun <T> load"), "out={}", r_jv.stdout);
        assert!(r_jv.stdout.contains("# Title"), "out={}", r_jv.stdout);
        assert!(r_jv.stdout.contains("## Section Two"), "out={}", r_jv.stdout);
        assert!(!r_jv.stdout.contains("# not a heading"), "fenced comment leaked: {}", r_jv.stdout);
        assert!(!looks_like_code_symbol("# Title"), "Markdown heading must not pollute looks_like_code_symbol");

        let r_unsup = crate::shell::run_command("outline notes.xyz", Some(&cwd_s), None)
            .await
            .unwrap();
        assert_eq!(r_unsup.exit_code, 0);
        assert!(r_unsup.stdout.is_empty());
        assert!(
            r_unsup.stderr.contains("outline: no outline rules for .xyz"),
            "stderr={}",
            r_unsup.stderr
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn markdown_outline_handles_inline_triple_backticks_and_tabs() {
        let dir = std::env::temp_dir().join(format!(
            "fastsh_md_outline_fix_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("doc.md"),
            "# Intro\n```code``` inline span\n\t# tab indented not heading\n## Section Two\n",
        )
        .unwrap();
        let cwd_s = dir.to_string_lossy().into_owned();
        let r = crate::shell::run_command("outline doc.md", Some(&cwd_s), None)
            .await
            .unwrap();
        assert_eq!(r.exit_code, 0);
        assert!(r.stdout.contains("# Intro"), "out={}", r.stdout);
        assert!(r.stdout.contains("## Section Two"), "out={}", r.stdout);
        assert!(!r.stdout.contains("tab indented"), "tab heading leaked: {}", r.stdout);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn slice_merges_ranges_dedents_and_truncates_utf8_safely() {
        assert_eq!(
            parse_slice_spec("C:/tmp/m.rs:1-2,5", 1),
            Some(("C:/tmp/m.rs", vec![(1, 2), (4, 6)]))
        );
        assert!(parse_slice_spec("m.rs:1-2,", 10).is_none());

        let base =
            std::env::temp_dir().join(format!("fastsh_slice_tests_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("m.rs"),
            "    éabcdef\n    other\nskip\n    last\n",
        )
        .unwrap();
        let ctx = ExecCtx {
            stats: Arc::new(crate::shell::ExecStats::default()),
            root: None,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
            wrappers: 0,
        };
        let args = vec![
            "--dedent".into(),
            "--max-cols".into(),
            "5".into(),
            "m.rs:1-2,2-2".into(),
            "m.rs:4-4".into(),
        ];
        let (code, out, err) = run_slice_sync(&args, &base, &ctx);

        assert_eq!(code, 0, "err: {err}");
        assert_eq!(out.matches("==>").count(), 1);
        assert_eq!(
            out,
            "==> m.rs:1-2,4-4 (of 4) <==\n1: éabc…\n2: other\n\n4: last\n"
        );
        let _ = fs::remove_dir_all(&base);
    }
}
