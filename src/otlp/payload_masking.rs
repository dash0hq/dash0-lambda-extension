//! Masks the payload attributes that the language distros capture (HTTP bodies, headers, query
//! strings, messaging and RPC payloads) on decoded OTLP structs, using the `DASH0_MASK_*`
//! variables. Runs at export time, so it never delays the function's response.
//!
//! Only uses external crates and `super::masking`, so `benchmarks/masking/masking.rs` can include it with `#[path]`.

use std::borrow::Cow;

use opentelemetry_proto::tonic::common::v1::any_value::Value;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};
use opentelemetry_proto::tonic::logs::v1::ResourceLogs;
use opentelemetry_proto::tonic::trace::v1::ResourceSpans;
use regex::Regex;

use super::masking::DEFAULT_MASKING_PATTERNS;

pub const MASKED: &str = "****";
const ENABLE_ENV: &str = "DASH0_MASK_IN_EXTENSION";

/// The rules for one payload type. Cloning shares the compiled regex.
#[derive(Clone)]
pub enum Rule {
    All,
    /// All patterns joined into one alternation: one regex gets literal prefilters that a
    /// `RegexSet` doesn't. `None` for an empty list.
    Keys(Option<Regex>),
}

impl Rule {
    /// `None` when every pattern of a non-empty list is invalid, so the caller falls back to
    /// the next variable instead of masking nothing. `[]` masks nothing.
    fn from_patterns<S: AsRef<str>>(patterns: &[S]) -> Option<Rule> {
        let wrapped: Vec<String> = patterns
            .iter()
            .map(|p| format!("(?:{})", p.as_ref()))
            .collect();
        if wrapped.is_empty() {
            return Some(Rule::Keys(None));
        }
        // Usually every pattern is valid: compile the alternation once.
        if let Ok(re) = Regex::new(&format!("(?i){}", wrapped.join("|"))) {
            return Some(Rule::Keys(Some(re)));
        }
        // Invalid patterns are skipped one by one, as in `masking::patterns_to_rules`. The
        // distros accept JS/Python syntax (look-around, backreferences) that `regex` rejects.
        let valid: Vec<String> = wrapped
            .into_iter()
            .filter(|p| match Regex::new(&format!("(?i){p}")) {
                Ok(_) => true,
                Err(e) => {
                    tracing::warn!("[DASH0] Ignoring masking pattern {}: {}", p, e);
                    false
                }
            })
            .collect();
        if valid.is_empty() {
            return None;
        }
        // Patterns valid one by one can still fail joined, e.g. a repeated group name or the
        // size limit. Fall back to the next variable rather than panic.
        let joined = format!("(?i){}", valid.join("|"));
        match Regex::new(&joined) {
            Ok(re) => Some(Rule::Keys(Some(re))),
            Err(e) => {
                tracing::warn!("[DASH0] Ignoring masking patterns, combined: {}", e);
                None
            }
        }
    }

    /// `all`, or a JSON array of regexes; anything else is invalid.
    fn parse(value: &str) -> Option<Rule> {
        if value == "all" {
            return Some(Rule::All);
        }
        serde_json::from_str::<Vec<String>>(value)
            .ok()
            .and_then(|p| Rule::from_patterns(&p))
    }

    pub fn matches(&self, key: &str) -> bool {
        match self {
            Rule::All => true,
            Rule::Keys(re) => re.as_ref().is_some_and(|re| re.is_match(key)),
        }
    }

    fn is_empty(&self) -> bool {
        matches!(self, Rule::Keys(None))
    }
}

/// One rule per `DASH0_MASK_*` payload variable, each already resolved through
/// `DASH0_MASK_RULES` and the defaults.
pub struct PayloadRules {
    pub request_body: Rule,
    pub response_body: Rule,
    pub request_headers: Rule,
    pub response_headers: Rule,
    pub query_params: Rule,
    pub global: Rule,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    RequestBody,
    ResponseBody,
    RequestHeaders,
    ResponseHeaders,
    QueryParams,
}

impl PayloadRules {
    /// Resolve like `map_masking_env` in `opt/shared.sh`: the per-payload variable if valid,
    /// else `DASH0_MASK_RULES` if valid, else the defaults.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> PayloadRules {
        // Most variables resolve to the same list (the defaults, or DASH0_MASK_RULES); compile
        // each distinct value once. Cold compile of six identical sets was 4.7 ms.
        let compiled = std::cell::RefCell::new(Vec::<(Option<String>, Rule)>::new());
        let compile = |value: Option<&str>| -> Option<Rule> {
            let key = value.map(str::to_string);
            if let Some((_, rule)) = compiled.borrow().iter().find(|(k, _)| *k == key) {
                return Some(rule.clone());
            }
            let rule = match value {
                Some(v) => Rule::parse(v)?,
                None => Rule::from_patterns(DEFAULT_MASKING_PATTERNS)
                    .expect("default patterns are valid"),
            };
            compiled.borrow_mut().push((key, rule.clone()));
            Some(rule)
        };
        let resolve = |name: &str| -> Rule {
            for var in [name, "DASH0_MASK_RULES"] {
                if let Some(value) = get(var) {
                    match compile(Some(&value)) {
                        Some(rule) => return rule,
                        None => tracing::warn!(
                            "[DASH0] Ignoring {}: expected a JSON array of regular expressions or \"all\"",
                            var
                        ),
                    }
                }
            }
            compile(None).expect("default patterns are valid")
        };
        PayloadRules {
            request_body: resolve("DASH0_MASK_REQUEST_BODY"),
            response_body: resolve("DASH0_MASK_RESPONSE_BODY"),
            request_headers: resolve("DASH0_MASK_REQUEST_HEADERS"),
            response_headers: resolve("DASH0_MASK_RESPONSE_HEADERS"),
            query_params: resolve("DASH0_MASK_QUERY_PARAMS"),
            global: resolve("DASH0_MASK_RULES"),
        }
    }

    pub fn rule(&self, kind: Kind) -> &Rule {
        match kind {
            Kind::RequestBody => &self.request_body,
            Kind::ResponseBody => &self.response_body,
            Kind::RequestHeaders => &self.request_headers,
            Kind::ResponseHeaders => &self.response_headers,
            Kind::QueryParams => &self.query_params,
        }
    }
}

static RULES: once_cell::sync::OnceCell<Option<PayloadRules>> = once_cell::sync::OnceCell::new();

/// `None` unless `DASH0_MASK_IN_EXTENSION` is truthy. Resolved once.
pub fn rules() -> Option<&'static PayloadRules> {
    RULES
        .get_or_init(|| {
            let enabled = std::env::var(ENABLE_ENV)
                .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "y"))
                .unwrap_or(false);
            enabled.then(|| PayloadRules::from_lookup(|k| std::env::var(k).ok()))
        })
        .as_ref()
}

/// How an attribute's value is shaped, and so how it is masked.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Shape {
    /// JSON (possibly cut off by the distro's attribute limit), form-encoded or plain text.
    Body,
    /// A URL or `path?query`; only the query string is masked.
    Url,
    /// A raw query string without the `?`.
    Query,
    /// A single header/metadata value whose name is the attribute key suffix.
    Named,
    /// A connection string: the password in `scheme://user:password@host` (matched as the key
    /// `password`) and `name=value` pairs after `?`, `&`, `;` or whitespace.
    Connection,
}

const NAMED_PREFIXES: &[(&str, Kind)] = &[
    ("http.request.header.", Kind::RequestHeaders),
    ("http.response.header.", Kind::ResponseHeaders),
    ("rpc.grpc.request.metadata.", Kind::RequestHeaders),
    ("rpc.grpc.response.metadata.", Kind::ResponseHeaders),
];

/// Which payload variable applies to an attribute, by key. `None` for every other attribute:
/// attribute keys are never matched against the rules themselves (`.*token.*` would hit
/// `gen_ai.usage.input_tokens`).
fn classify<'a>(
    key: &'a str,
    span_attrs: &[KeyValue],
    span_kind: i32,
) -> Option<(Kind, Shape, &'a str)> {
    let found = match key {
        // Java: the direction is only in the span kind (producer 4, consumer 5). Sends follow
        // the query-parameter rules like Node's Kafka/RabbitMQ sends, receives the response body.
        "messaging.message.payload" | "messaging.message.headers" if span_kind == 4 => {
            (Kind::QueryParams, Shape::Body)
        }
        "messaging.message.payload" | "messaging.message.headers" | "messaging.message.body"
            if span_kind == 5 =>
        {
            (Kind::ResponseBody, Shape::Body)
        }
        "messaging.message.body" if span_kind == 4 => (Kind::RequestBody, Shape::Body),
        "http.request.body"
        | "rpc.request.payload"
        | "rpc.grpc.request.payload"
        | "db.request.body" => (Kind::RequestBody, Shape::Body),
        "http.response.body"
        | "messaging.consume.body"
        | "rpc.response.payload"
        | "rpc.grpc.response.payload"
        | "db.response.body" => (Kind::ResponseBody, Shape::Body),
        "http.request.headers" => (Kind::RequestHeaders, Shape::Body),
        "http.response.headers" => (Kind::ResponseHeaders, Shape::Body),
        // FastAPI writes the raw query as a JSON string literal; the body masker unwraps it.
        "http.request.query" | "http.request.query_string" => (Kind::QueryParams, Shape::Body),
        "url.query" => (Kind::QueryParams, Shape::Query),
        "url.full" | "http.url" | "http.target" => (Kind::QueryParams, Shape::Url),
        "db.connection_string" | "messaging.url" => (Kind::QueryParams, Shape::Connection),
        // The Node distro masks messages sent to Kafka and RabbitMQ with the query-parameter
        // rules (docs/masking.md, footnote 2); keep that so the documented examples hold.
        "messaging.produce.body" => (Kind::QueryParams, Shape::Body),
        "messaging.publish.body"
            if string_attr(span_attrs, "messaging.system") == Some("rabbitmq") =>
        {
            (Kind::QueryParams, Shape::Body)
        }
        "messaging.publish.body" => (Kind::RequestBody, Shape::Body),
        // Redis commands and MongoDB command JSON only: masking SQL statements with `all`
        // would hide every query.
        "db.statement" | "db.query.text"
            if matches!(db_system(span_attrs), Some("redis" | "mongodb")) =>
        {
            (Kind::RequestBody, Shape::Body)
        }
        _ => {
            return NAMED_PREFIXES.iter().find_map(|(prefix, kind)| {
                key.strip_prefix(prefix)
                    .map(|name| (*kind, Shape::Named, name))
            })
        }
    };
    Some((found.0, found.1, key))
}

fn string_attr<'a>(attrs: &'a [KeyValue], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|kv| kv.key == key)
        .and_then(|kv| match &kv.value {
            Some(AnyValue {
                value: Some(Value::StringValue(s)),
            }) => Some(s.as_str()),
            _ => None,
        })
}

fn db_system(attrs: &[KeyValue]) -> Option<&str> {
    string_attr(attrs, "db.system").or_else(|| string_attr(attrs, "db.system.name"))
}

/// Mask the payload attributes in place. Allocates only for values that change. `span_kind` is
/// the OTLP span kind, 0 for events and log records.
pub fn mask_attributes(attrs: &mut [KeyValue], rules: &PayloadRules, span_kind: i32) {
    // Indices first: `classify` reads sibling attributes, which a mutable walk can't.
    let mut targets: Vec<(usize, Kind, Shape)> = Vec::new();
    for (i, kv) in attrs.iter().enumerate() {
        if let Some((kind, shape, name)) = classify(&kv.key, attrs, span_kind) {
            if shape == Shape::Named {
                if rules.rule(kind).matches(name) {
                    targets.push((i, kind, shape));
                }
            } else if !rules.rule(kind).is_empty() {
                targets.push((i, kind, shape));
            }
        }
    }
    for (i, kind, shape) in targets {
        let rule = rules.rule(kind);
        if let Some(value) = attrs[i].value.as_mut() {
            mask_any_value(value, rule, shape);
        }
    }
    mask_location_headers(attrs, &rules.query_params);
}

/// A `Location` response header repeats a URL, often the request URL or an OAuth redirect with
/// `code` or `access_token`: mask its query like `url.full`, after the header rules ran.
fn mask_location_headers(attrs: &mut [KeyValue], query: &Rule) {
    if query.is_empty() {
        return;
    }
    for kv in attrs.iter_mut() {
        let in_map = match kv.key.as_str() {
            "http.response.headers" => true,
            "http.response.header.location" => false,
            _ => continue,
        };
        let strings: Vec<&mut String> = match kv.value.as_mut().and_then(|v| v.value.as_mut()) {
            Some(Value::StringValue(s)) => vec![s],
            Some(Value::ArrayValue(arr)) => arr
                .values
                .iter_mut()
                .filter_map(|v| match v.value.as_mut() {
                    Some(Value::StringValue(s)) => Some(s),
                    _ => None,
                })
                .collect(),
            _ => continue,
        };
        for s in strings {
            let masked = if in_map {
                mask_location_in_map(s, query)
            } else {
                mask_str(s, query, Shape::Url)
            };
            if let Cow::Owned(masked) = masked {
                *s = masked;
            }
        }
    }
}

/// Mask the query of every `location` value, a string or an array of strings, in a JSON map or
/// the Python `repr()` of a dict (either quote style).
fn mask_location_in_map<'a>(s: &'a str, rule: &Rule) -> Cow<'a, str> {
    let b = s.as_bytes();
    let skip_ws = |mut i: usize| {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    };
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if !opens_string(b[i], b'\'') {
            i += 1;
            continue;
        }
        // Every string, key or value, is consumed whole, so quotes inside values don't count.
        let Some(key_end) = string_end(b, i) else {
            break;
        };
        let key = &s[i + 1..key_end];
        i = key_end + 1;
        let colon = skip_ws(i);
        if b.get(colon) != Some(&b':') || !key.eq_ignore_ascii_case("location") {
            continue;
        }
        let v = skip_ws(colon + 1);
        let v_end = value_end(b, v, b'\'');
        let mut k = v;
        while k < v_end {
            if !opens_string(b[k], b'\'') {
                k += 1;
                continue;
            }
            let str_end = string_end(b, k).unwrap_or(v_end).min(v_end);
            if let Cow::Owned(url) = mask_str(&s[k + 1..str_end], rule, Shape::Url) {
                edits.push((k + 1, str_end, url));
            }
            k = str_end + 1;
        }
        i = v_end.max(i);
    }
    if edits.is_empty() {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    for (from, to, text) in edits {
        out.push_str(&s[copied..from]);
        out.push_str(&text);
        copied = to;
    }
    out.push_str(&s[copied..]);
    Cow::Owned(out)
}

/// End of `scheme://` when `s` starts with a URL scheme (`postgres://`, `jdbc:sqlserver://`),
/// not when `://` only appears in a later value such as `Url=http://x`.
fn url_scheme_end(s: &str) -> Option<usize> {
    let i = s.find("://")?;
    let mut scheme = s[..i].bytes();
    let first = scheme.next()?;
    (first.is_ascii_alphabetic()
        && scheme.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'.' | b'-' | b':')))
    .then_some(i + 3)
}

/// Whether the text between `://` (or a `,` between hosts) and a candidate `@` can be
/// `user:password`: not when it already holds `name=value` pairs (`;user=app@srv`, `&a=b`)
/// or a path followed by a query (`/db?x@y`). Nor when it is a host and the `@` is in the path:
/// an IPv6 host (`[::1]/u/a@b`), a path before any `:` (`h/t/12:30@utc`) or a port
/// (`localhost:3000/users/jane@x.com`).
fn could_be_userinfo(prefix: &str) -> bool {
    let pairs = prefix
        .find([';', '&', '?'])
        .is_some_and(|i| prefix[i..].contains('='));
    let path_then_query = prefix
        .find('/')
        .is_some_and(|i| prefix[i..].contains(['?', '#']));
    let path_first = prefix
        .find('/')
        .is_some_and(|slash| prefix.find(':').is_none_or(|colon| slash < colon));
    let port = prefix.split_once(':').is_some_and(|(host, rest)| {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        host.bytes().all(is_host_byte)
            && digits > 0
            && matches!(rest.as_bytes().get(digits), Some(b'/' | b'?' | b'#' | b','))
    });
    !pairs && !path_then_query && !path_first && !port && !prefix.starts_with('[')
}

/// A byte of a host name, IPv6 address or port; bytes of non-ASCII (IDN) hosts included.
fn is_host_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric()
        || c >= 0x80
        || matches!(c, b'.' | b'-' | b'_' | b'%' | b':' | b'[' | b']')
}

/// The password ranges of every `user:password@host` in the authority starting at `a`
/// (several hosts separated by `,` each may carry one), and where the authority ends.
/// Passwords are often written unencoded, so `/`, `?`, `#`, `;` and `@` can occur in them:
/// an `@` ends the userinfo only when a host follows it up to `/`, `?`, `#`, `;`, `,`,
/// whitespace or the end. The host may be empty (`u:p@/db?host=/socket`).
fn userinfo_passwords(s: &str, a: usize) -> (Vec<(usize, usize)>, usize) {
    let b = s.as_bytes();
    let region_end = s[a..]
        .bytes()
        .position(|c| c.is_ascii_whitespace())
        .map_or(s.len(), |i| a + i);
    let host_end_after = |at: usize| {
        (at + 1..region_end)
            .find(|&j| !is_host_byte(b[j]))
            .unwrap_or(region_end)
    };
    // Where the host after the `@` at `at` ends, if one does.
    let ends_host = |at: usize| {
        let host_end = host_end_after(at);
        let ends = host_end == region_end
            || matches!(b[host_end], b'/' | b'?')
            || (host_end > at + 1 && matches!(b[host_end], b'#' | b';' | b','));
        ends.then_some(host_end)
    };
    let mut ranges = Vec::new();
    let mut from = a;
    loop {
        let mut at = s[from..region_end]
            .match_indices('@')
            .map(|(i, _)| from + i)
            .find(|&at| ends_host(at).is_some() && could_be_userinfo(&s[from..at]));
        // An unencoded `@` in the password: `u:SE@a,b@db` or `u:SE@x?y@db`. A later `@` wins
        // when only a bare word (no `:`, `/`, `=` …) separates the two.
        while let Some(first) = at {
            let host_end = ends_host(first).unwrap_or(region_end);
            if !matches!(b.get(host_end), Some(b',' | b'?')) {
                break;
            }
            let Some(next) = s[host_end + 1..region_end]
                .find('@')
                .map(|i| host_end + 1 + i)
            else {
                break;
            };
            let gap = &s[host_end + 1..next];
            if gap.is_empty()
                || gap.contains([':', '/', '#', '=', '&', ';', '?', ','])
                || ends_host(next).is_none()
            {
                break;
            }
            at = Some(next);
        }
        let host = match at {
            Some(at) => {
                if let Some(colon) = s[from..at].find(':') {
                    if from + colon + 1 < at {
                        ranges.push((from + colon + 1, at));
                    }
                }
                at + 1
            }
            None => from,
        };
        let host_end = (host..region_end)
            .find(|&j| !is_host_byte(b[j]))
            .unwrap_or(region_end);
        // The next host may carry its own userinfo: `h1:1,u:p@h2:2`.
        if b.get(host_end) == Some(&b',') {
            from = host_end + 1;
            continue;
        }
        let authority_end = s[host..]
            .find(['/', '?', '#', ';'])
            .map_or(s.len(), |i| host + i);
        return (ranges, authority_end);
    }
}

/// Pair names that say where the database is and who connects, not how: `all` keeps them.
const KEPT_BY_ALL: &[&str] = &[
    "server",
    "host",
    "hostaddr",
    "data source",
    "address",
    "addr",
    "network address",
    "port",
    "database",
    "databasename",
    "dbname",
    "initial catalog",
    "user",
    "user id",
    "uid",
    "username",
    "user name",
];

/// Mask a connection string: see [`Shape::Connection`]. Scheme, host, port, path and the
/// user name are kept. With `all`, the password and every pair value except the ones in
/// [`KEPT_BY_ALL`] are replaced.
pub fn mask_connection_string<'a>(s: &'a str, rule: &Rule) -> Cow<'a, str> {
    let b = s.as_bytes();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut pairs_from = 0;
    if let Some(a) = url_scheme_end(s) {
        let (passwords, authority_end) = userinfo_passwords(s, a);
        if rule.matches("password") {
            ranges = passwords;
        }
        pairs_from = authority_end;
    }
    let skip_spaces = |mut i: usize| {
        while i < b.len() && matches!(b[i], b' ' | b'\t') {
            i += 1;
        }
        i
    };
    // ADO.NET and JDBC separate pairs with `;` and allow spaces in names and values
    // (`User Id=app`); libpq separates them with whitespace (`host=db password=x`), and its
    // values may hold a `;` (`password='a;b'`, `password=SE;C`). It is libpq when there is no
    // `;` outside quoted values or the first value is followed by whitespace and another `name=`.
    let unquoted_semicolon = || {
        let mut i = pairs_from;
        while i < b.len() {
            match b[i] {
                b';' => return true,
                b'=' => {
                    let v = skip_spaces(i + 1);
                    i = quoted_end(b, v).unwrap_or(i + 1);
                }
                _ => i += 1,
            }
        }
        false
    };
    let ws_sep = !unquoted_semicolon()
        || s[pairs_from..].find('=').is_some_and(|eq| {
            let v = skip_spaces(pairs_from + eq + 1);
            let mut end = quoted_end(b, v).unwrap_or_else(|| {
                v + s[v..]
                    .bytes()
                    .position(|c| c == b';' || c.is_ascii_whitespace())
                    .unwrap_or(s.len() - v)
            });
            if !b.get(end).is_some_and(u8::is_ascii_whitespace) {
                return false;
            }
            while end < b.len() && b[end].is_ascii_whitespace() {
                end += 1;
            }
            let name_end = end
                + s[end..]
                    .bytes()
                    .position(|c| c == b'=' || c == b';' || c.is_ascii_whitespace())
                    .unwrap_or(s.len() - end);
            name_end > end && b.get(skip_spaces(name_end)) == Some(&b'=')
        });
    let is_sep = |c: u8| {
        matches!(c, b'?' | b'&' | b'#')
            || if ws_sep {
                c.is_ascii_whitespace()
            } else {
                c == b';'
            }
    };
    let mut i = pairs_from;
    while i < b.len() {
        while i < b.len() && (is_sep(b[i]) || b[i].is_ascii_whitespace()) {
            i += 1;
        }
        let start = i;
        while i < b.len() && !is_sep(b[i]) && b[i] != b'=' {
            i += 1;
        }
        let name = s[start..i].trim();
        // `Password = x`: spaces around `=`.
        let eq = skip_spaces(i);
        if b.get(eq) != Some(&b'=') {
            continue;
        }
        let v = skip_spaces(eq + 1);
        let v_end = quoted_end(b, v).unwrap_or_else(|| {
            let mut end = v + s[v..].bytes().position(is_sep).unwrap_or(s.len() - v);
            while end > v && b[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
            end
        });
        i = v_end.max(eq + 1);
        let name = percent_decode(name);
        let kept =
            matches!(rule, Rule::All) && KEPT_BY_ALL.iter().any(|k| k.eq_ignore_ascii_case(&name));
        if v_end > v && !kept && rule.matches(&name) && &s[v..v_end] != MASKED {
            ranges.push((v, v_end));
        }
    }
    splice_masked(s, ranges)
}

/// End (exclusive) of a quoted connection-string value starting at `v`, which may hold the
/// separator: libpq `'a b'` (with `\'`), ADO.NET `"a;b"` and `'a;b'` (with `""` and `''`), JDBC
/// `{a;b}` (with `}}`). `None` when `v` holds no quote or the quote is never closed, so the
/// value is read like an unquoted one.
fn quoted_end(b: &[u8], v: usize) -> Option<usize> {
    let open = *b.get(v)?;
    let close = match open {
        b'\'' | b'"' => open,
        b'{' => b'}',
        _ => return None,
    };
    let mut j = v + 1;
    while j < b.len() {
        match b[j] {
            b'\\' if open == b'\'' => j += 2,
            c if c == close && b.get(j + 1) == Some(&close) => j += 2,
            c if c == close => return Some(j + 1),
            _ => j += 1,
        }
    }
    None
}

/// `s` with each range replaced by `****`; borrowed when there are none.
fn splice_masked(s: &str, ranges: Vec<(usize, usize)>) -> Cow<'_, str> {
    if ranges.is_empty() {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    for (from, to) in ranges {
        out.push_str(&s[copied..from]);
        out.push_str(MASKED);
        copied = to;
    }
    out.push_str(&s[copied..]);
    Cow::Owned(out)
}

/// Mask a URL: the password of `scheme://user:password@host` (as the key `password`) and the
/// query parameters by name. With `all`, the password and the whole query string.
fn mask_url<'a>(s: &'a str, rule: &Rule) -> Cow<'a, str> {
    let passwords = match url_scheme_end(s) {
        Some(a) if rule.matches("password") => userinfo_passwords(s, a).0,
        _ => Vec::new(),
    };
    let url = splice_masked(s, passwords);
    let Some(q) = url.find('?') else {
        return url;
    };
    let query = if matches!(rule, Rule::All) {
        Some(MASKED.to_string())
    } else {
        match mask_query(&url[q + 1..], rule) {
            Cow::Owned(masked) => Some(masked),
            Cow::Borrowed(_) => None,
        }
    };
    match query {
        Some(query) => Cow::Owned(format!("{}?{}", &url[..q], query)),
        None => url,
    }
}

fn mask_any_value(value: &mut AnyValue, rule: &Rule, shape: Shape) {
    match value.value.as_mut() {
        Some(Value::StringValue(s)) => {
            if let Cow::Owned(masked) = mask_str(s, rule, shape) {
                *s = masked;
            }
        }
        Some(Value::ArrayValue(arr)) => {
            for v in arr.values.iter_mut() {
                mask_any_value(v, rule, shape);
            }
        }
        Some(Value::KvlistValue(list)) if shape != Shape::Named => {
            if matches!(rule, Rule::All) {
                *value = masked_value();
                return;
            }
            for kv in list.values.iter_mut() {
                if rule.matches(&kv.key) {
                    kv.value = Some(masked_value());
                } else if let Some(v) = kv.value.as_mut() {
                    mask_any_value(v, rule, shape);
                }
            }
        }
        // The header name matched (checked by the caller): mask whatever the value is.
        Some(_) if shape == Shape::Named => *value = masked_value(),
        Some(Value::BytesValue(_)) | Some(Value::KvlistValue(_)) if matches!(rule, Rule::All) => {
            *value = masked_value();
        }
        _ => {}
    }
}

fn masked_value() -> AnyValue {
    AnyValue {
        value: Some(Value::StringValue(MASKED.to_string())),
    }
}

/// Mask one string value. Returns `Cow::Borrowed` when nothing matched.
pub fn mask_str<'a>(s: &'a str, rule: &Rule, shape: Shape) -> Cow<'a, str> {
    if matches!(rule, Rule::All) {
        return match shape {
            // `all` on a URL hides the password and query string, not the host and path.
            Shape::Url => mask_url(s, rule),
            // `all` on a connection string hides the credentials, not the host.
            Shape::Connection => mask_connection_string(s, rule),
            _ => Cow::Owned(MASKED.to_string()),
        };
    }
    match shape {
        Shape::Named => Cow::Owned(MASKED.to_string()),
        Shape::Url => mask_url(s, rule),
        Shape::Query => mask_query(s, rule),
        Shape::Body => mask_body(s, rule),
        Shape::Connection => mask_connection_string(s, rule),
    }
}

/// Mask a body by key: JSON or a Python dict `repr()` (also when cut off), else form-encoded
/// pairs. Plain text is left alone; only `all` masks it.
pub fn mask_body<'a>(s: &'a str, rule: &Rule) -> Cow<'a, str> {
    mask_body_at(s, rule, 0)
}

/// String literals that hold a body are unwrapped this many times at most.
const MAX_LITERAL_DEPTH: usize = 3;

fn mask_body_at<'a>(s: &'a str, rule: &Rule, depth: usize) -> Cow<'a, str> {
    // Some servers and Node's `buf.toString()` keep a byte order mark.
    let trimmed = s.trim_start_matches('\u{feff}').trim_start();
    match trimmed.as_bytes().first() {
        // The `'` mode reads both quote styles, so it covers JSON and Python reprs alike.
        Some(b'{') | Some(b'[') => mask_quoted(s, rule, b'\''),
        // Node stringifies a body it could not parse, e.g. JSON cut before scrubbing or a form
        // body, into a JSON string literal: `"{\"password\":\"hun`, possibly more than once.
        // Unwrap it and mask the content.
        Some(b'"') if depth < MAX_LITERAL_DEPTH && literal_may_hold_body(&trimmed[1..]) => {
            let inner = unescape_json_string(&trimmed[1..]);
            match mask_body_at(&inner, rule, depth + 1) {
                Cow::Borrowed(_) => Cow::Borrowed(s),
                Cow::Owned(masked) => {
                    Cow::Owned(serde_json::to_string(&masked).unwrap_or_else(|_| MASKED.into()))
                }
            }
        }
        Some(b'"') => Cow::Borrowed(s),
        // Python's `repr()` of a bytes query string: `b'api_token=x'`.
        Some(b'b') if matches!(trimmed.as_bytes().get(1), Some(&(b'\'' | b'"'))) => {
            let start = s.len() - trimmed.len() + 2;
            let quote = s.as_bytes()[start - 1] as char;
            let inner = &s[start..];
            let end = start + inner.trim_end().strip_suffix(quote).unwrap_or(inner).len();
            if looks_form_encoded(&s[start..end]) {
                mask_form(s, start, end, rule)
            } else {
                Cow::Borrowed(s)
            }
        }
        _ if looks_form_encoded(trimmed) => mask_form(s, s.len() - trimmed.len(), s.len(), rule),
        _ => Cow::Borrowed(s),
    }
}

/// Whether the escaped content of a JSON string literal can hold a body worth unwrapping:
/// JSON, another literal (`\"{…`), or form pairs, also after a byte order mark.
fn literal_may_hold_body(escaped: &str) -> bool {
    let t = escaped.trim_start_matches('\u{feff}');
    let t = ["\\ufeff", "\\uFEFF"]
        .iter()
        .find_map(|bom| t.strip_prefix(bom))
        .unwrap_or(t);
    let t = skip_json_whitespace(t);
    t.starts_with(['{', '[', '\\']) || looks_form_encoded(t)
}

/// Mask the form pairs in `s[start..end]`; the text around them, such as leading whitespace
/// or a final newline, is kept.
fn mask_form<'a>(s: &'a str, start: usize, end: usize, rule: &Rule) -> Cow<'a, str> {
    let pairs = s[start..end].trim_end();
    match mask_pairs(pairs, rule) {
        Cow::Borrowed(_) => Cow::Borrowed(s),
        Cow::Owned(masked) => {
            let mut out = String::with_capacity(s.len());
            out.push_str(&s[..start]);
            out.push_str(&masked);
            out.push_str(&s[start + pairs.len()..]);
            Cow::Owned(out)
        }
    }
}

/// Skip whitespace inside a JSON string literal, raw or escaped (`\n`, `\r`, `\t`).
fn skip_json_whitespace(mut s: &str) -> &str {
    loop {
        let t = s.trim_start_matches([' ', '\t', '\n', '\r']);
        let t = ["\\n", "\\r", "\\t"]
            .iter()
            .find_map(|e| t.strip_prefix(e))
            .unwrap_or(t);
        if t.len() == s.len() {
            return t;
        }
        s = t;
    }
}

/// `name=value` pairs: the first name holds no whitespace or quotes and does not start like
/// JSON (`filter[a]=1` and `=a&b=c` count, `INFO password=x` does not), and whitespace other
/// than at the end only occurs together with `&` (`user=john doe&password=x` counts,
/// `token=abc user=bob` and other plain text that starts with a pair do not). A single pair
/// whose value is an array also counts: Java writes each Kafka header as `name=[83, 51]`.
fn looks_form_encoded(s: &str) -> bool {
    let s = s.trim_end();
    let Some(eq) = s.find('=') else {
        return false;
    };
    let (name, value) = (&s[..eq], &s[eq + 1..]);
    !name.starts_with(['{', '['])
        && !name
            .bytes()
            .any(|c| c.is_ascii_whitespace() || matches!(c, b'"' | b'\''))
        && (s.contains('&')
            || !s.bytes().any(|c| c.is_ascii_whitespace())
            || (value.starts_with('[') && value.ends_with(']')))
}

/// Content of a JSON string literal without its opening quote, up to the closing quote or the
/// end of the input (cut off). Invalid escapes are kept as they are.
fn unescape_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('b') => out.push('\u{8}'),
                Some('f') => out.push('\u{c}'),
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    let mut code = u32::from_str_radix(&hex, 16).ok();
                    // A character outside the BMP is a pair: `\ud83d\ude00`.
                    if let Some(hi @ 0xD800..=0xDBFF) = code {
                        let mut ahead = chars.clone();
                        if ahead.next() == Some('\\') && ahead.next() == Some('u') {
                            let low: String = ahead.by_ref().take(4).collect();
                            if let Ok(lo @ 0xDC00..=0xDFFF) = u32::from_str_radix(&low, 16) {
                                code = Some(0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00));
                                chars = ahead;
                            }
                        }
                    }
                    match code.and_then(char::from_u32) {
                        Some(ch) => out.push(ch),
                        None => {
                            out.push_str("\\u");
                            out.push_str(&hex);
                        }
                    }
                }
                Some(other) => out.push(other),
                None => {}
            },
            c => out.push(c),
        }
    }
    out
}

/// Mask `name=value` pairs separated by `&`, keeping a `#fragment`. Names are matched
/// percent-decoded.
pub fn mask_query<'a>(s: &'a str, rule: &Rule) -> Cow<'a, str> {
    let Some(i) = s.find('#') else {
        return mask_pairs(s, rule);
    };
    let (query, fragment) = s.split_at(i);
    match mask_pairs(query, rule) {
        Cow::Owned(mut buf) => {
            buf.push_str(fragment);
            Cow::Owned(buf)
        }
        Cow::Borrowed(_) => Cow::Borrowed(s),
    }
}

/// Mask `name=value` pairs separated by `&`. A `#` is part of the value: in a form body it
/// is not a fragment.
fn mask_pairs<'a>(query: &'a str, rule: &Rule) -> Cow<'a, str> {
    let mut out: Option<String> = None;
    let mut pos = 0;
    for pair in query.split('&') {
        let end = pos + pair.len();
        if let Some(eq) = pair.find('=') {
            let name = &pair[..eq];
            if rule.matches(&percent_decode(name)) {
                let buf = out.get_or_insert_with(|| {
                    let mut b = String::with_capacity(query.len());
                    b.push_str(&query[..pos]);
                    b
                });
                buf.push_str(name);
                buf.push('=');
                buf.push_str(MASKED);
                if end < query.len() {
                    buf.push('&');
                }
                pos = end + 1;
                continue;
            }
        }
        if let Some(buf) = out.as_mut() {
            buf.push_str(pair);
            if end < query.len() {
                buf.push('&');
            }
        }
        pos = end + 1;
    }
    match out {
        Some(buf) => Cow::Owned(buf),
        None => Cow::Borrowed(query),
    }
}

fn percent_decode(s: &str) -> Cow<'_, str> {
    if !s.contains('%') && !s.contains('+') {
        return Cow::Borrowed(s);
    }
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match (
            b[i],
            b.get(i + 1).copied().and_then(hex),
            b.get(i + 2).copied().and_then(hex),
        ) {
            (b'%', Some(hi), Some(lo)) => {
                out.push(hi << 4 | lo);
                i += 3;
            }
            (b'+', _, _) => {
                out.push(b' ');
                i += 1;
            }
            (c, _, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

/// Key-based JSON masking on the raw text, without parsing into a tree, so it also works on
/// JSON cut off by an attribute length limit. Every object key that matches gets its whole
/// value (scalar, object or array) replaced by `"****"`; a value cut off by the end of the
/// input is masked up to the end. Keys inside string values are not looked at.
pub fn mask_json_tolerant<'a>(s: &'a str, rule: &Rule) -> Cow<'a, str> {
    mask_quoted(s, rule, b'"')
}

/// Whether `c` opens a string: `"` for JSON (`q` is `"`); `'` or `"` for the Python `repr()`
/// of a dict (`q` is `'`), which quotes a string holding `'` with `"`: `{'a': "it's"}`.
fn opens_string(c: u8, q: u8) -> bool {
    c == q || (q == b'\'' && c == b'"')
}

/// The scanner behind `mask_json_tolerant`, with `q` as the string quote: `"` for JSON, `'` for
/// the Python `repr()` of a dict, which is how the Python distro writes `requests` headers.
fn mask_quoted<'a>(s: &'a str, rule: &Rule, q: u8) -> Cow<'a, str> {
    let b = s.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0; // bytes of `s` already copied into `out`
                        // Keys repeat across array items; remember the last few verdicts instead of re-running
                        // the regex (half the masking time in the profile).
    let mut seen: [(&str, bool); 8] = [("", false); 8];
    let mut seen_len = 0;
    let mut i = 0;
    while i < b.len() {
        if !opens_string(b[i], q) || (b[i] == b'\'' && !may_open_repr_string(b, i)) {
            i += 1;
            continue;
        }
        let str_start = i;
        let str_end = match string_end(b, i) {
            Some(e) => e, // index of the closing quote
            // A `'` that is never closed is a stray apostrophe (`{'a': 1, 'b, "c": 2}`), or a
            // repr cut off inside a string, which holds no more keys either way.
            None if b[i] == b'\'' => {
                i += 1;
                continue;
            }
            None => break,
        };
        i = str_end + 1;
        // A key is a string followed by `:`.
        let mut j = i;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= b.len() || b[j] != b':' {
            continue;
        }
        let raw_key = &s[str_start + 1..str_end];
        let key: Cow<str> = if b[str_start] == b'"' && raw_key.contains('\\') {
            serde_json::from_str::<String>(&s[str_start..=str_end])
                .map(Cow::Owned)
                .unwrap_or(Cow::Borrowed(raw_key))
        } else {
            Cow::Borrowed(raw_key)
        };
        let hit = match seen[..seen_len].iter().find(|(k, _)| *k == key) {
            Some((_, hit)) => *hit,
            None => {
                let hit = rule.matches(&key);
                // Only unescaped keys borrow from `s` and can be kept.
                if let (Cow::Borrowed(k), true) = (&key, seen_len < seen.len()) {
                    seen[seen_len] = (k, hit);
                    seen_len += 1;
                }
                hit
            }
        };
        if !hit {
            i = j + 1;
            continue;
        }
        let mut v = j + 1;
        while v < b.len() && b[v].is_ascii_whitespace() {
            v += 1;
        }
        let v_end = value_end(b, v, q);
        // Keep the value's own quote; a non-string value takes the key's.
        let quote = match b.get(v) {
            Some(&c) if opens_string(c, q) => c as char,
            _ => b[str_start] as char,
        };
        if s[v..v_end]
            .strip_prefix(quote)
            .and_then(|r| r.strip_suffix(quote))
            == Some(MASKED)
        {
            i = v_end;
            continue;
        }
        let buf = out.get_or_insert_with(|| String::with_capacity(s.len()));
        buf.push_str(&s[copied..v]);
        buf.push(quote);
        buf.push_str(MASKED);
        buf.push(quote);
        copied = v_end;
        i = v_end;
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&s[copied..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(s),
    }
}

/// Whether the `'` at `i` can open a Python string: it follows the start, `{`, `[`, `(`, `,`,
/// `:` or `=` (whitespace and a `b`, `r` or `u` prefix aside), unlike the apostrophe of
/// `// don't` in a JSONC comment.
fn may_open_repr_string(b: &[u8], i: usize) -> bool {
    let mut k = i;
    while i - k < 2 && k > 0 && matches!(b[k - 1], b'b' | b'B' | b'r' | b'R' | b'u' | b'U') {
        k -= 1;
    }
    while k > 0 && b[k - 1].is_ascii_whitespace() {
        k -= 1;
    }
    k == 0 || matches!(b[k - 1], b'{' | b'[' | b'(' | b',' | b':' | b'=')
}

/// Index of the quote that closes the string opening at `start` (with the quote found there), or
/// `None` if cut off.
fn string_end(b: &[u8], start: usize) -> Option<usize> {
    let q = b[start];
    let mut i = start + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            c if c == q => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// End (exclusive) of the JSON value starting at `start`; the input length if cut off.
fn value_end(b: &[u8], start: usize, q: u8) -> usize {
    match b.get(start) {
        Some(&c) if opens_string(c, q) => string_end(b, start).map_or(b.len(), |e| e + 1),
        Some(b'{') | Some(b'[') => {
            let mut depth = 0usize;
            let mut i = start;
            while i < b.len() {
                match b[i] {
                    c if opens_string(c, q) => match string_end(b, i) {
                        Some(e) => i = e,
                        None => return b.len(),
                    },
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return i + 1;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            b.len()
        }
        _ => {
            // A Python repr value can be `b'a,b'`, `('u', 'p')` or `SecretStr('…')`: skip its
            // strings and parentheses before looking for the delimiter.
            let repr = q == b'\'';
            let mut parens = 0usize;
            let mut i = start;
            while i < b.len() {
                match b[i] {
                    c if repr && opens_string(c, q) => match string_end(b, i) {
                        Some(e) => i = e,
                        None => return b.len(),
                    },
                    b'(' if repr => parens += 1,
                    b')' if repr && parens > 0 => parens -= 1,
                    b',' | b'}' | b']' if parens == 0 => break,
                    _ => {}
                }
                i += 1;
            }
            // Keep whitespace before the delimiter out of the masked range.
            while i > start && b[i - 1].is_ascii_whitespace() {
                i -= 1;
            }
            i
        }
    }
}

/// Mask the `message` of a `dash0_payload` log body rendered by `build_payload_body`
/// (`{"message":…,"name":"dash0_payload","type":…}`), leaving the wrapper keys alone.
pub fn mask_payload_log_body<'a>(body: &'a str, rule: &Rule) -> Cow<'a, str> {
    let Some((start, end)) = top_level_value(body, "message") else {
        return Cow::Borrowed(body);
    };
    let message = &body[start..end];
    let masked = if matches!(rule, Rule::All) {
        Cow::Owned(format!("\"{}\"", MASKED))
    } else if let Some(escaped) = message.strip_prefix('"') {
        // A body that was not valid JSON is stored as a string; mask its content. Only JSON
        // and form bodies can match, and escaping keeps `{`, `[` and `=`: skip the copy
        // for plain text.
        if !escaped.contains(['{', '[', '=']) {
            return Cow::Borrowed(body);
        }
        let inner = unescape_json_string(escaped);
        match mask_body(&inner, rule) {
            Cow::Borrowed(_) => Cow::Borrowed(message),
            Cow::Owned(m) => Cow::Owned(serde_json::to_string(&m).unwrap_or_default()),
        }
    } else {
        mask_json_tolerant(message, rule)
    };
    match masked {
        Cow::Borrowed(_) => Cow::Borrowed(body),
        Cow::Owned(m) => Cow::Owned(format!("{}{}{}", &body[..start], m, &body[end..])),
    }
}

/// Byte range of the value of `key` among the top-level keys of the JSON object `s`. Does not
/// depend on key order, so a `message` object that holds its own `message` key is not taken.
fn top_level_value(s: &str, key: &str) -> Option<(usize, usize)> {
    let b = s.as_bytes();
    let skip_ws = |mut i: usize| {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    };
    let mut i = skip_ws(0);
    if b.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    loop {
        i = skip_ws(i);
        if b.get(i) != Some(&b'"') {
            return None;
        }
        let key_end = string_end(b, i)?;
        let this = &s[i + 1..key_end];
        i = skip_ws(key_end + 1);
        if b.get(i) != Some(&b':') {
            return None;
        }
        let v = skip_ws(i + 1);
        let v_end = value_end(b, v, b'"');
        if this == key {
            return Some((v, v_end));
        }
        i = skip_ws(v_end);
        if b.get(i) != Some(&b',') {
            return None;
        }
        i += 1;
    }
}

pub fn mask_resource_spans(resource_spans: &mut [ResourceSpans], rules: &PayloadRules) {
    for rs in resource_spans {
        for ss in rs.scope_spans.iter_mut() {
            for span in ss.spans.iter_mut() {
                mask_attributes(&mut span.attributes, rules, span.kind);
                for event in span.events.iter_mut() {
                    mask_attributes(&mut event.attributes, rules, 0);
                }
            }
        }
    }
}

/// OTLP log records: payload attributes as on spans, plus the body by key with
/// `DASH0_MASK_RULES` when it is a map or JSON text.
pub fn mask_resource_logs(resource_logs: &mut [ResourceLogs], rules: &PayloadRules) {
    for rl in resource_logs {
        for sl in rl.scope_logs.iter_mut() {
            for record in sl.log_records.iter_mut() {
                mask_attributes(&mut record.attributes, rules, 0);
                if let Some(body) = record.body.as_mut() {
                    if !rules.global.is_empty() && !matches!(rules.global, Rule::All) {
                        mask_any_value(body, &rules.global, Shape::Body);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_proto::tonic::common::v1::{ArrayValue, KeyValueList};
    use opentelemetry_proto::tonic::logs::v1::{LogRecord, ScopeLogs};
    use opentelemetry_proto::tonic::trace::v1::{span::Event, ScopeSpans, Span};

    pub(super) const SECRET: &str = "S3CR3T";

    pub(super) fn rules(vars: &[(&str, &str)]) -> PayloadRules {
        PayloadRules::from_lookup(|k| {
            vars.iter()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| v.to_string())
        })
    }

    pub(super) fn kv(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(Value::StringValue(value.to_string())),
            }),
        }
    }

    pub(super) fn get<'a>(attrs: &'a [KeyValue], key: &str) -> &'a str {
        string_attr(attrs, key).unwrap()
    }

    pub(super) fn masked(attrs: Vec<KeyValue>, rules: &PayloadRules, key: &str) -> String {
        let mut attrs = attrs;
        mask_attributes(&mut attrs, rules, 0);
        get(&attrs, key).to_string()
    }

    /// A value of the given shape with a secret under `password` and personal data under `email`.
    pub(super) fn sample(shape: &str) -> String {
        match shape {
            "json" => format!(r#"{{"user":"bob","password":"{SECRET}","email":"jane@example.com"}}"#),
            "url" => format!("https://example.com/orders?password={SECRET}&email=jane%40example.com&user=bob#top"),
            "target" => format!("/orders?password={SECRET}&email=jane%40example.com&user=bob"),
            "query" => format!("password={SECRET}&email=jane%40example.com&user=bob"),
            "named" => format!("Bearer {SECRET}"),
            "redis" => format!("SET session {SECRET}"),
            other => panic!("unknown shape {other}"),
        }
    }

    #[test]
    fn other_variables_do_not_leak_into_a_payload_type() {
        let r = rules(&[("DASH0_MASK_RESPONSE_BODY", "all")]);
        assert_eq!(
            masked(
                vec![kv("http.request.body", &sample("json"))],
                &r,
                "http.request.body"
            ),
            sample("json").replace(SECRET, MASKED)
        );
    }

    #[test]
    fn invalid_variable_falls_back_to_mask_rules_then_defaults() {
        let r = rules(&[
            ("DASH0_MASK_REQUEST_BODY", "not json"),
            ("DASH0_MASK_RULES", r#"[".*email.*"]"#),
        ]);
        let out = masked(
            vec![kv("http.request.body", &sample("json"))],
            &r,
            "http.request.body",
        );
        assert!(!out.contains("jane") && out.contains(SECRET), "{out}");

        let r = rules(&[("DASH0_MASK_REQUEST_BODY", "[null]")]);
        let out = masked(
            vec![kv("http.request.body", &sample("json"))],
            &r,
            "http.request.body",
        );
        assert!(!out.contains(SECRET), "{out}");
    }

    #[test]
    fn patterns_that_only_fail_once_joined_fall_back_instead_of_panicking() {
        // Each compiles alone; joined, the group name repeats.
        let r = rules(&[
            (
                "DASH0_MASK_REQUEST_BODY",
                r#"["(?P<k>email)", "(?P<k>phone)"]"#,
            ),
            ("DASH0_MASK_RULES", r#"[".*email.*"]"#),
        ]);
        let out = masked(
            vec![kv("http.request.body", &sample("json"))],
            &r,
            "http.request.body",
        );
        assert!(!out.contains("jane") && out.contains(SECRET), "{out}");
    }

    #[test]
    fn attribute_keys_are_never_matched() {
        let attrs = vec![
            kv("gen_ai.usage.input_tokens", "12"),
            kv("messaging.kafka.message.key", "order-42"),
            kv("http.request.header.x-request-id", "abc"),
            kv("db.statement", "SELECT password FROM users"),
        ];
        let mut out = attrs.clone();
        mask_attributes(&mut out, &rules(&[("DASH0_MASK_REQUEST_BODY", "all")]), 0);
        assert_eq!(out, attrs);
    }

    #[test]
    fn truncated_json_masks_complete_and_cut_values() {
        let r = rules(&[]);
        let cut = r#"{"user":"bob","apiKey":"abc","nested":{"password":"hun"#;
        assert_eq!(
            mask_body(cut, &r.request_body),
            r#"{"user":"bob","apiKey":"****","nested":{"password":"****""#
        );
        let cut_in_object = r#"{"secrets":{"a":1,"b":[1,2"#;
        assert_eq!(
            mask_body(cut_in_object, &r.request_body),
            r#"{"secrets":"****""#
        );
        // The example in docs/masking.md, "Masking in the extension".
        assert_eq!(
            mask_body(
                r#"{"email":"jane","sessionToken":"XQZSECRET"#,
                &r.response_body
            ),
            r#"{"email":"jane","sessionToken":"****""#
        );
        let cut_in_key = r#"{"user":"bob","passw"#;
        assert_eq!(mask_body(cut_in_key, &r.request_body), cut_in_key);
    }

    #[test]
    fn json_masks_objects_arrays_scalars_and_escaped_keys() {
        let r = rules(&[]);
        let input = r#"[{"token": {"a": "b"}, "keys": [1, "x"], "pin": 1234, "password": "p", "note": "\"password\": x"}]"#;
        assert_eq!(
            mask_body(input, &r.request_body),
            r#"[{"token": "****", "keys": "****", "pin": 1234, "password": "****", "note": "\"password\": x"}]"#
        );
        assert_eq!(
            mask_body(r#"{"apiKey" : 42 , "x":1}"#, &r.request_body),
            r#"{"apiKey" : "****" , "x":1}"#
        );
    }

    #[test]
    fn python_repr_dicts_are_masked_by_key() {
        // `requests` headers as the Python distro writes them (from an integration test run).
        let r = rules(&[]);
        let headers = "{'User-Agent': 'python-requests/2.34.2', 'Accept': '*/*', 'x-api-key': 'XQZ-IT-SECRET', 'Content-Length': '58'}";
        assert_eq!(
            mask_body(headers, &r.request_headers),
            "{'User-Agent': 'python-requests/2.34.2', 'Accept': '*/*', 'x-api-key': '****', 'Content-Length': '58'}"
        );
        // Values that aren't strings, and JSON that merely contains a `'`, keep their own path.
        assert_eq!(
            mask_body("{'password': None, 'n': 1}", &r.request_body),
            "{'password': '****', 'n': 1}"
        );
        assert_eq!(
            mask_body(r#"{"note":"it's","password":"p"}"#, &r.request_body),
            r#"{"note":"it's","password":"****"}"#
        );
    }

    #[test]
    fn form_encoded_and_plain_bodies() {
        let r = rules(&[]);
        assert_eq!(
            mask_body("user=bob&pass%77ord=hunter2&api_key=x", &r.request_body),
            "user=bob&pass%77ord=****&api_key=****"
        );
        assert_eq!(
            mask_body("order 42 password hunter2", &r.request_body),
            "order 42 password hunter2"
        );
        // An unencoded `#` in a form body is part of a value, not a fragment.
        assert_eq!(
            mask_body("note=a#b&password=x", &r.request_body),
            "note=a#b&password=****"
        );
    }

    #[test]
    fn urls_keep_everything_but_matching_query_values() {
        let r = rules(&[]);
        let rule = &r.query_params;
        assert_eq!(
            mask_str("https://u:p@h/a?token=t&x=1#f", rule, Shape::Url),
            "https://u:****@h/a?token=****&x=1#f"
        );
        assert_eq!(mask_str("https://h/a", rule, Shape::Url), "https://h/a");
        assert_eq!(
            mask_str("/a?flag&key=", rule, Shape::Url),
            "/a?flag&key=****"
        );
    }

    #[test]
    fn connection_strings_keep_everything_but_credentials() {
        let masked = |vars: &[(&str, &str)], key: &str, value: &str| {
            let mut attrs = vec![kv(key, value)];
            mask_attributes(&mut attrs, &rules(vars), 0);
            get(&attrs, key).to_string()
        };
        let defaults: &[(&str, &str)] = &[];
        let cases = [
            (
                "postgres://app:S3CR3T@db.internal:5432/orders?sslmode=require&password=x",
                "postgres://app:****@db.internal:5432/orders?sslmode=require&password=****",
            ),
            // `@` in the password: the host starts after the last one.
            (
                "redis://:p@ss@cache.internal:6379/0",
                "redis://:****@cache.internal:6379/0",
            ),
            (
                "Server=tcp:db,1433;Database=orders;User Id=app;Password=S3CR3T;",
                "Server=tcp:db,1433;Database=orders;User Id=app;Password=****;",
            ),
            (
                "host=db user=app password='a b c' dbname=orders",
                "host=db user=app password=**** dbname=orders",
            ),
            (
                "jdbc:sqlserver://db:1433;user=app;password=S3CR3T",
                "jdbc:sqlserver://db:1433;user=app;password=****",
            ),
            // Unencoded delimiters in the password.
            ("postgres://u:p#ss@host/db", "postgres://u:****@host/db"),
            ("postgres://u:pa/ss@host/db", "postgres://u:****@host/db"),
            ("mongodb://u:p?w@host/db", "mongodb://u:****@host/db"),
            ("redis://:a;b@host:6379", "redis://:****@host:6379"),
            // An `@` in a query value is not the end of the userinfo.
            (
                "postgres://u:pa/ss@host/db?email=a@b&x=1",
                "postgres://u:****@host/db?email=a@b&x=1",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(masked(defaults, "db.connection_string", input), expected);
        }
        assert_eq!(
            masked(defaults, "messaging.url", "amqp://guest:S3CR3T@mq:5672/"),
            "amqp://guest:****@mq:5672/"
        );
        // No password, nothing to mask.
        assert!(matches!(
            mask_connection_string(
                "amqp://guest@mq:5672/?heartbeat=10",
                &rules(&[]).query_params
            ),
            Cow::Borrowed(_)
        ));
        // A custom rule replaces the defaults: the userinfo password counts as `password`.
        let email = [("DASH0_MASK_QUERY_PARAMS", r#"[".*email.*"]"#)];
        assert_eq!(
            masked(
                &email,
                "db.connection_string",
                "mongodb://a:pw@h/db?email=jane"
            ),
            "mongodb://a:pw@h/db?email=****"
        );
        let all = [("DASH0_MASK_QUERY_PARAMS", "all")];
        assert_eq!(
            masked(
                &all,
                "db.connection_string",
                "postgres://app:pw@db:5432/orders?sslmode=require"
            ),
            "postgres://app:****@db:5432/orders?sslmode=****"
        );
        let none = [("DASH0_MASK_QUERY_PARAMS", "[]")];
        assert_eq!(
            masked(&none, "db.connection_string", "redis://:pw@h"),
            "redis://:pw@h"
        );
    }

    #[test]
    fn named_values_of_any_type_are_masked() {
        let mut attrs = vec![
            KeyValue {
                key: "http.request.header.authorization".into(),
                value: Some(AnyValue {
                    value: Some(Value::BytesValue(b"S3CR3T".to_vec())),
                }),
            },
            KeyValue {
                key: "http.request.header.x-api-key".into(),
                value: Some(AnyValue {
                    value: Some(Value::IntValue(123456)),
                }),
            },
            KeyValue {
                key: "http.request.header.x-request-id".into(),
                value: Some(AnyValue {
                    value: Some(Value::IntValue(7)),
                }),
            },
        ];
        mask_attributes(&mut attrs, &rules(&[]), 2);
        let value = |i: usize| attrs[i].value.clone().unwrap().value.unwrap();
        assert_eq!(value(0), Value::StringValue(MASKED.into()));
        assert_eq!(value(1), Value::StringValue(MASKED.into()));
        assert_eq!(value(2), Value::IntValue(7));
    }

    #[test]
    fn characters_outside_the_bmp_survive_unwrapping() {
        let r = rules(&[]);
        let body = r#""{\"a\":\"\ud83d\ude00 \u00e9\",\"password\":\"x\"}""#;
        let masked = mask_body(body, &r.request_body);
        let inner: String = serde_json::from_str(&masked).unwrap();
        assert_eq!(inner, "{\"a\":\"\u{1F600} \u{e9}\",\"password\":\"****\"}");
        // A lone high surrogate is kept as written.
        assert_eq!(unescape_json_string(r"\ud83dx"), "\\ud83dx");
    }

    /// Inputs found by probing the masking (round 1). Each one leaked or corrupted data.
    #[test]
    fn probed_connection_strings() {
        let masked = |vars: &[(&str, &str)], value: &str| {
            let mut attrs = vec![kv("db.connection_string", value)];
            mask_attributes(&mut attrs, &rules(vars), 0);
            get(&attrs, "db.connection_string").to_string()
        };
        let cases = [
            // An `@` in a pair value or a query is not the end of the userinfo.
            (
                "jdbc:sqlserver://db.database.windows.net:1433;databaseName=o;user=app@srv;password=S3CR3T;encrypt=true",
                "jdbc:sqlserver://db.database.windows.net:1433;databaseName=o;user=app@srv;password=****;encrypt=true",
            ),
            ("postgres://db:5432/o?x@y", "postgres://db:5432/o?x@y"),
            ("postgres://app:S3CR3T@db/o#a@b", "postgres://app:****@db/o#a@b"),
            // One userinfo per host.
            (
                "kafka://u:S3CR3T@b1:9092,u:S3CR3T2@b2:9092",
                "kafka://u:****@b1:9092,u:****@b2:9092",
            ),
            // A `://` inside a value is not a scheme.
            (
                "Server=db;Password=S3CR3T;Url=http://x/y",
                "Server=db;Password=****;Url=http://x/y",
            ),
            (
                "host=db password=S3CR3T sslrootcert=file:///a/b",
                "host=db password=**** sslrootcert=file:///a/b",
            ),
            // Spaces around `=`.
            (
                "Server=db;User Id=app;Password = S3CR3T;",
                "Server=db;User Id=app;Password = ****;",
            ),
            ("host=db password = S3CR3T dbname=o", "host=db password = **** dbname=o"),
            // Quoted values that hold the separator.
            (
                "jdbc:sqlserver://db;password={SE;C};user=a",
                "jdbc:sqlserver://db;password=****;user=a",
            ),
            ("Server=db;Password=\"SE;C\";", "Server=db;Password=****;"),
            (r"host=db password='SE\'C' dbname=o", "host=db password=**** dbname=o"),
            // ADO.NET keeps spaces in values.
            ("Server=db;Password=a b;", "Server=db;Password=****;"),
            // An empty password stays empty.
            ("postgres://app:@db/o", "postgres://app:@db/o"),
        ];
        for (input, expected) in cases {
            assert_eq!(masked(&[], input), expected, "{input}");
        }
        // `all` keeps where the database is and who connects, for every format.
        let all = [("DASH0_MASK_QUERY_PARAMS", "all")];
        assert_eq!(
            masked(
                &all,
                "Server=db;Database=o;User Id=app;Password=S3CR3T;Encrypt=true;"
            ),
            "Server=db;Database=o;User Id=app;Password=****;Encrypt=****;"
        );
        assert_eq!(
            masked(
                &all,
                "host=db port=5432 dbname=o user=app password = S3CR3T"
            ),
            "host=db port=5432 dbname=o user=app password = ****"
        );
    }

    #[test]
    fn probed_urls_and_location_headers() {
        let r = rules(&[]);
        let rule = &r.query_params;
        // Passwords in URL userinfo, also with `all`.
        assert_eq!(
            mask_str("https://u:S3CR3T@h/p?a=1", rule, Shape::Url),
            "https://u:****@h/p?a=1"
        );
        let all = rules(&[("DASH0_MASK_QUERY_PARAMS", "all")]);
        assert_eq!(
            mask_str("https://u:S3CR3T@h/p?a=1", &all.query_params, Shape::Url),
            "https://u:****@h/p?****"
        );
        // Location in a mixed-quote repr, as an array, and twice.
        let headers = [
            (
                r#"{'Location': "https://app/cb?access_token=S3CR3T&x='y'"}"#,
                r#"{'Location': "https://app/cb?access_token=****&x='y'"}"#,
            ),
            (
                r#"{"location":["https://app/cb?access_token=S3CR3T","/b?token=S3CR3T"]}"#,
                r#"{"location":["https://app/cb?access_token=****","/b?token=****"]}"#,
            ),
            (
                r#"{"location":"/a?token=S3CR3T","x":"it's","Location":"/b?token=S3CR3T"}"#,
                r#"{"location":"/a?token=****","x":"it's","Location":"/b?token=****"}"#,
            ),
        ];
        for (input, expected) in headers {
            assert_eq!(mask_location_in_map(input, rule), expected, "{input}");
        }
    }

    #[test]
    fn probed_bodies() {
        let r = rules(&[]);
        let rule = &r.request_body;
        let cases = [
            // Form bodies with a final newline or spaces in values.
            ("a=1&password=S3CR3T\n", "a=1&password=****\n"),
            (
                "user=john doe&password=S3CR3T",
                "user=john doe&password=****",
            ),
            (r#""a=1&password=S3CR3T\n""#, r#""a=1&password=****\n""#),
            // Plain text that holds a pair is still plain text.
            ("INFO password=S3CR3T", "INFO password=S3CR3T"),
            // A byte order mark before JSON.
            (
                "\u{feff}{\"password\":\"S3CR3T\"}",
                "\u{feff}{\"password\":\"****\"}",
            ),
            // Python repr values that hold delimiters.
            (
                "{'password': b'S3CR,3T', 'a': 1}",
                "{'password': '****', 'a': 1}",
            ),
            (
                "{'password': b'S3CR}3T', 'a': 1}",
                "{'password': '****', 'a': 1}",
            ),
            (
                "{'password': ('u', 'S3CR3T'), 'a': 1}",
                "{'password': '****', 'a': 1}",
            ),
            ("{'password': SecretStr('S3CR,3T')}", "{'password': '****'}"),
            // A repr whose first string uses `"`.
            (
                r#"{"it's": 1, 'password': 'S3CR3T'}"#,
                r#"{"it's": 1, 'password': '****'}"#,
            ),
            // Double-encoded JSON, and a literal holding a repr.
            (
                r#""\"{\\\"password\\\":\\\"S3CR3T\\\"}\"""#,
                r#""\"{\\\"password\\\":\\\"****\\\"}\"""#,
            ),
            (r#""{'password': 'S3CR3T'}""#, r#""{'password': '****'}""#),
        ];
        for (input, expected) in cases {
            assert_eq!(mask_body(input, rule), expected, "{input}");
        }
        // The same form body on the dash0_payload log path.
        assert_eq!(
            mask_payload_log_body(
                r#"{"name":"dash0_payload","type":"http_request_body","message":"a=1&password=S3CR3T\n"}"#,
                rule
            ),
            r#"{"name":"dash0_payload","type":"http_request_body","message":"a=1&password=****\n"}"#
        );
    }

    /// Inputs found by probing the masking (round 2).
    #[test]
    fn probed_round_two() {
        let attr = |key: &str, value: &str| {
            let mut attrs = vec![kv(key, value)];
            mask_attributes(&mut attrs, &rules(&[]), 0);
            get(&attrs, key).to_string()
        };
        let urls = [
            // An `@` in the path after a port, an IPv6 host or a path with `:` is not userinfo.
            "http://localhost:3000/users/jane@example.com",
            "https://api.example.com:443/v1/users/jane@x.com/profile?page=1",
            "https://[::1]/users/jane@x.com",
            "https://h/time/12:30@utc",
        ];
        for url in urls {
            assert_eq!(attr("url.full", url), url);
        }
        assert_eq!(attr("url.full", "https://u:S3CR3T@/p"), "https://u:****@/p");
        let connections = [
            ("postgres://h:5432/db@x", "postgres://h:5432/db@x"),
            (
                "postgres://h1:1,u:S3CR3T@h2:2/o",
                "postgres://h1:1,u:****@h2:2/o",
            ),
            // An empty host (Unix socket) and a non-ASCII host.
            (
                "postgres://u:S3CR3T@/db?host=/var/run/postgresql",
                "postgres://u:****@/db?host=/var/run/postgresql",
            ),
            ("postgres://ü:SÉC@é/ö", "postgres://ü:****@é/ö"),
            // An unencoded `@` in the password, followed by `,` or `?`.
            ("postgres://u:SE@a,b@db/o", "postgres://u:****@db/o"),
            ("postgres://u:SE@x?y@db/o", "postgres://u:****@db/o"),
            // libpq values that hold a `;`.
            (
                "host=db password=SE;C dbname=o",
                "host=db password=**** dbname=o",
            ),
            (
                "host=db password='a;b' dbname=o",
                "host=db password=**** dbname=o",
            ),
            // Doubled quotes inside quoted values.
            (
                "Server=db;Password=\"SE\"\"C\";User=a",
                "Server=db;Password=****;User=a",
            ),
            (
                "Server=db;Password='SE''C';User=a",
                "Server=db;Password=****;User=a",
            ),
            (
                "jdbc:sqlserver://db;password={SE}}C};user=a",
                "jdbc:sqlserver://db;password=****;user=a",
            ),
            // A quote that is never closed does not hide the pairs after it.
            (
                "postgres://h/db?application_name='app&password=S3CR3T",
                "postgres://h/db?application_name='app&password=****",
            ),
            (
                "host=db opt={a password=S3CR3T",
                "host=db opt={a password=****",
            ),
        ];
        for (input, expected) in connections {
            assert_eq!(attr("db.connection_string", input), expected, "{input}");
        }
        // Query strings with brackets in the first name, as FastAPI and Python write them.
        assert_eq!(
            attr(
                "http.request.query_string",
                r#""filter[a]=1&api_key=S3CR3T""#
            ),
            r#""filter[a]=1&api_key=****""#
        );
        assert_eq!(
            attr("http.request.query_string", "b'api_key=S3CR3T'"),
            "b'api_key=****'"
        );

        let r = rules(&[]);
        let rule = &r.request_body;
        let bodies = [
            (
                "user[email]=a&user[password]=S3CR3T",
                "user[email]=a&user[password]=****",
            ),
            ("=a&password=S3CR3T", "=a&password=****"),
            (" a=1&password=S3CR3T", " a=1&password=****"),
            ("\na=1&password=S3CR3T", "\na=1&password=****"),
            // Apostrophes outside strings (JSONC comments, invalid JSON).
            (
                "{\"a\":1, // don't\n \"password\":\"S3CR3T\"}",
                "{\"a\":1, // don't\n \"password\":\"****\"}",
            ),
            (
                r#"{"a":1, /* it's */ "password":"S3CR3T"}"#,
                r#"{"a":1, /* it's */ "password":"****"}"#,
            ),
            (
                r#"{"a":"x", 'b, "password":"S3CR3T"}"#,
                r#"{"a":"x", 'b, "password":"****"}"#,
            ),
            // Plain text that starts with a pair is not a form body.
            (
                "token=abc user=bob action=login",
                "token=abc user=bob action=login",
            ),
            ("Set-Cookie=abc; Path=/", "Set-Cookie=abc; Path=/"),
        ];
        for (input, expected) in bodies {
            assert_eq!(mask_body(input, rule), expected, "{input}");
        }
        // A byte order mark inside a JSON literal, raw or escaped.
        for literal in [
            "\"\u{feff}{\\\"password\\\":\\\"S3CR3T\\\"}\"",
            "\"\\ufeff{\\\"password\\\":\\\"S3CR3T\\\"}\"",
        ] {
            let out = mask_body(literal, rule);
            assert!(
                out.contains("****") && !out.contains("S3CR3T"),
                "{literal}: {out}"
            );
        }
    }

    #[test]
    fn location_headers_mask_their_query_with_the_query_rules() {
        let mask = |vars: &[(&str, &str)], attrs: &mut Vec<KeyValue>| {
            mask_attributes(attrs, &rules(vars), 2)
        };
        let mut attrs = vec![
            kv(
                "http.response.headers",
                r#"{"x-api-key":"k","Location":"https://h/cb?code=c&access_token=S3CR3T#f","x":"y"}"#,
            ),
            kv(
                "http.request.headers",
                r#"{"location":"https://h/cb?access_token=S3CR3T"}"#,
            ),
        ];
        mask(&[], &mut attrs);
        assert_eq!(
            get(&attrs, "http.response.headers"),
            r#"{"x-api-key":"****","Location":"https://h/cb?code=c&access_token=****#f","x":"y"}"#
        );
        // Only response headers carry a Location.
        assert_eq!(
            get(&attrs, "http.request.headers"),
            r#"{"location":"https://h/cb?access_token=S3CR3T"}"#
        );

        // The Python distro's dict repr.
        let mut attrs = vec![kv(
            "http.response.headers",
            "{'Content-Type': 'text/html', 'location': '/next?api_token=S3CR3T&page=2'}",
        )];
        mask(&[], &mut attrs);
        assert_eq!(
            get(&attrs, "http.response.headers"),
            "{'Content-Type': 'text/html', 'location': '/next?api_token=****&page=2'}"
        );

        let mut attrs = vec![kv(
            "http.response.header.location",
            "https://h/cb?state=1&access_token=S3CR3T",
        )];
        mask(&[("DASH0_MASK_QUERY_PARAMS", "all")], &mut attrs);
        assert_eq!(
            get(&attrs, "http.response.header.location"),
            "https://h/cb?****"
        );

        // `[]` for the query turns it off; the header rules still decide the rest.
        let headers = r#"{"location":"https://h/cb?access_token=S3CR3T"}"#;
        let mut attrs = vec![kv("http.response.headers", headers)];
        mask(&[("DASH0_MASK_QUERY_PARAMS", "[]")], &mut attrs);
        assert_eq!(get(&attrs, "http.response.headers"), headers);
    }

    #[test]
    fn nothing_matching_borrows() {
        let r = rules(&[]);
        assert!(matches!(
            mask_body(r#"{"user":"bob","items":[1,2,3]}"#, &r.request_body),
            Cow::Borrowed(_)
        ));
        assert!(matches!(
            mask_query("a=1&b=2", &r.query_params),
            Cow::Borrowed(_)
        ));
        assert!(matches!(
            mask_str("https://h/a?a=1", &r.query_params, Shape::Url),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn header_arrays_and_kvlists() {
        let r = rules(&[]);
        let mut attrs = vec![
            KeyValue {
                key: "http.request.header.authorization".to_string(),
                value: Some(AnyValue {
                    value: Some(Value::ArrayValue(ArrayValue {
                        values: vec![AnyValue {
                            value: Some(Value::StringValue("Bearer x".to_string())),
                        }],
                    })),
                }),
            },
            KeyValue {
                key: "http.request.headers".to_string(),
                value: Some(AnyValue {
                    value: Some(Value::KvlistValue(KeyValueList {
                        values: vec![kv("authorization", "Bearer x"), kv("accept", "*/*")],
                    })),
                }),
            },
        ];
        mask_attributes(&mut attrs, &r, 0);
        let Some(Value::ArrayValue(arr)) = attrs[0].value.as_ref().unwrap().value.as_ref() else {
            panic!()
        };
        assert_eq!(arr.values[0], masked_value());
        let Some(Value::KvlistValue(list)) = attrs[1].value.as_ref().unwrap().value.as_ref() else {
            panic!()
        };
        assert_eq!(get(&list.values, "authorization"), MASKED);
        assert_eq!(get(&list.values, "accept"), "*/*");
    }

    #[test]
    fn rabbitmq_publish_uses_query_param_rules() {
        let r = rules(&[("DASH0_MASK_QUERY_PARAMS", "all")]);
        let attrs = vec![
            kv("messaging.publish.body", "hello"),
            kv("messaging.system", "rabbitmq"),
        ];
        assert_eq!(masked(attrs, &r, "messaging.publish.body"), MASKED);
        let sqs = vec![
            kv("messaging.publish.body", "hello"),
            kv("messaging.system", "aws_sqs"),
        ];
        assert_eq!(masked(sqs, &r, "messaging.publish.body"), "hello");
    }

    #[test]
    fn resource_spans_and_events_are_masked() {
        let mut spans = vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![Span {
                    attributes: vec![kv("url.full", "https://h/?api_key=k")],
                    events: vec![Event {
                        attributes: vec![kv("http.request.body", r#"{"secret":1}"#)],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }];
        mask_resource_spans(&mut spans, &rules(&[]));
        let span = &spans[0].scope_spans[0].spans[0];
        assert_eq!(get(&span.attributes, "url.full"), "https://h/?api_key=****");
        assert_eq!(
            get(&span.events[0].attributes, "http.request.body"),
            r#"{"secret":"****"}"#
        );
    }

    #[test]
    fn log_bodies_and_attributes_are_masked() {
        let mut logs = vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: vec![
                    LogRecord {
                        body: Some(AnyValue {
                            value: Some(Value::StringValue(
                                r#"{"msg":"login","password":"p"}"#.to_string(),
                            )),
                        }),
                        attributes: vec![
                            kv("http.request.header.cookie", "c"),
                            kv("http.request.header.authorization", "a"),
                        ],
                        ..Default::default()
                    },
                    LogRecord {
                        body: Some(AnyValue {
                            value: Some(Value::KvlistValue(KeyValueList {
                                values: vec![kv("token", "t"), kv("msg", "hi")],
                            })),
                        }),
                        ..Default::default()
                    },
                    LogRecord {
                        body: Some(AnyValue {
                            value: Some(Value::StringValue(
                                "user logged in with password hunter2".to_string(),
                            )),
                        }),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        }];
        mask_resource_logs(&mut logs, &rules(&[]));
        let records = &logs[0].scope_logs[0].log_records;
        let body = |i: usize| records[i].body.clone().unwrap().value.unwrap();
        assert_eq!(
            body(0),
            Value::StringValue(r#"{"msg":"login","password":"****"}"#.to_string())
        );
        assert_eq!(
            get(&records[0].attributes, "http.request.header.cookie"),
            "****"
        );
        assert_eq!(
            get(&records[0].attributes, "http.request.header.authorization"),
            MASKED
        );
        let Value::KvlistValue(list) = body(1) else {
            panic!()
        };
        assert_eq!(get(&list.values, "token"), MASKED);
        // Plain text is not parsed; key-based masking can't see secrets in prose.
        assert_eq!(
            body(2),
            Value::StringValue("user logged in with password hunter2".to_string())
        );
    }

    #[test]
    fn every_cut_of_a_body_hides_the_secret() {
        let r = rules(&[]);
        let body = r#"{"user":"bob","nested":{"apiKey":"XQZSECRET","list":[{"password":"XQZSECRET"}]},"token":"XQZSECRET"}"#;
        for cut in 1..=body.len() {
            let input = &body[..cut];
            let out = mask_body(input, &r.request_body);
            assert!(!out.contains("XQ"), "cut at {cut}: {input} -> {out}");
            // Node wraps bodies it could not parse in a JSON string literal.
            let literal = serde_json::to_string(input).unwrap();
            let literal = &literal[..literal.len() - 1]; // cut-off literals have no closing quote
            let out = mask_body(literal, &r.request_body);
            assert!(
                !out.contains("XQ"),
                "literal cut at {cut}: {literal} -> {out}"
            );
        }
    }

    #[test]
    fn json_string_literal_bodies_are_unwrapped_once() {
        let r = rules(&[]);
        let literal = serde_json::to_string(r#"{"password":"p","id":1}"#).unwrap();
        let out = mask_body(&literal, &r.request_body);
        let inner: String = serde_json::from_str(&out).unwrap();
        assert_eq!(inner, r#"{"password":"****","id":1}"#);
        // Whitespace before the object, raw or escaped, doesn't hide it.
        for body in [" {\"password\":\"p\"}", "\n\t{\"password\":\"p\"}"] {
            let literal = serde_json::to_string(body).unwrap();
            let out = mask_body(&literal, &r.request_body);
            let inner: String = serde_json::from_str(&out).unwrap();
            assert!(inner.contains(r#""password":"****""#), "{inner}");
        }
        // Node writes form bodies as a string literal: masked by field name, still a literal.
        assert_eq!(
            mask_body(r#""email=jane&password=x""#, &r.request_body),
            r#""email=jane&password=****""#
        );
        // Any other string literal stays as it is: strings are not parsed.
        assert_eq!(
            mask_body(r#""order 42 password=x""#, &r.request_body),
            r#""order 42 password=x""#
        );
    }

    #[test]
    fn escaped_keys_are_decoded_before_matching() {
        let r = rules(&[]);
        assert_eq!(
            mask_body(r#"{"password":"p"}"#, &r.request_body),
            r#"{"password":"****"}"#
        );
    }

    #[test]
    fn list_of_only_invalid_patterns_falls_back() {
        let r = rules(&[("DASH0_MASK_REQUEST_BODY", r#"["(?<!x-)email"]"#)]);
        let out = masked(
            vec![kv("http.request.body", &sample("json"))],
            &r,
            "http.request.body",
        );
        assert!(!out.contains(SECRET), "defaults should apply: {out}");
    }

    #[test]
    fn url_all_hides_only_the_query() {
        let r = rules(&[("DASH0_MASK_QUERY_PARAMS", "all")]);
        assert_eq!(
            masked(vec![kv("url.full", "https://h/a?x=1")], &r, "url.full"),
            "https://h/a?****"
        );
        assert_eq!(
            masked(vec![kv("url.full", "https://h/a")], &r, "url.full"),
            "https://h/a"
        );
    }

    #[test]
    fn java_messaging_payload_direction_comes_from_span_kind() {
        let r = rules(&[("DASH0_MASK_QUERY_PARAMS", "all")]);
        let attrs = || vec![kv("messaging.message.payload", "hello")];
        let mut producer = attrs();
        mask_attributes(&mut producer, &r, 4);
        assert_eq!(get(&producer, "messaging.message.payload"), MASKED);
        let mut consumer = attrs();
        mask_attributes(&mut consumer, &r, 5);
        assert_eq!(get(&consumer, "messaging.message.payload"), "hello");
        let mut unknown = attrs();
        mask_attributes(&mut unknown, &r, 0);
        assert_eq!(get(&unknown, "messaging.message.payload"), "hello");
    }

    #[test]
    fn python_reprs_with_both_quote_styles() {
        let r = rules(&[]);
        assert_eq!(
            mask_body(
                r#"{'a': "it's", 'password': 'S3CR3T', "o'k": 1, 'token': "x'y"}"#,
                &r.request_headers
            ),
            r#"{'a': "it's", 'password': '****', "o'k": 1, 'token': "****"}"#
        );
    }

    #[test]
    fn payload_log_message_is_found_in_any_key_order() {
        let r = rules(&[]);
        let rule = &r.request_body;
        assert_eq!(
            mask_payload_log_body(
                r#"{"name":"dash0_payload","type":"http_request_body","message":{"message":"m","password":"S3CR3T"}}"#,
                rule
            ),
            r#"{"name":"dash0_payload","type":"http_request_body","message":{"message":"m","password":"****"}}"#
        );
        // A `message` key inside another top-level value is not the message.
        let body = r#"{"name":{"message":{"password":"S3CR3T"}},"type":"t"}"#;
        assert_eq!(mask_payload_log_body(body, rule), body);
        // Plain text can't match: returned as is.
        let text = r#"{"message":"login failed: password S3CR3T","name":"dash0_payload"}"#;
        assert!(matches!(
            mask_payload_log_body(text, rule),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn payload_log_bodies_mask_only_the_message() {
        let r = rules(&[("DASH0_MASK_REQUEST_BODY", r#"[".*name.*", ".*password.*"]"#)]);
        let body = r#"{"message":{"username":"bob","password":"p"},"name":"dash0_payload","type":"http_request_body"}"#;
        assert_eq!(
            mask_payload_log_body(body, &r.request_body),
            r#"{"message":{"username":"****","password":"****"},"name":"dash0_payload","type":"http_request_body"}"#
        );
        let cut = r#"{"message":"{\"password\":\"hun","name":"dash0_payload","type":"http_request_body"}"#;
        assert_eq!(
            mask_payload_log_body(cut, &r.request_body),
            r#"{"message":"{\"password\":\"****\"","name":"dash0_payload","type":"http_request_body"}"#
        );
        assert_eq!(
            mask_payload_log_body(body, &Rule::All),
            r#"{"message":"****","name":"dash0_payload","type":"http_request_body"}"#
        );
    }
}

#[cfg(test)]
#[path = "payload_masking_inventory_tests.rs"]
mod inventory_tests;

#[cfg(test)]
#[path = "payload_masking_docs_tests.rs"]
mod docs_tests;
