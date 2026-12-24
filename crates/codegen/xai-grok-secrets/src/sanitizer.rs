use regex::{Regex, RegexSet};
use std::borrow::Cow;
use std::sync::LazyLock;

const REDACTED: &str = "[REDACTED_SECRET]";
const REDACTED_URL_VALUE: &str = "redacted";
/// Overlap window scanned past each head/tail truncation cut seam so secrets
/// spanning a boundary are still matched and redacted before slicing.
pub const SECRET_SCRUB_SEAM_OVERLAP_BYTES: usize = 4 * 1024;

static PEM_BEGIN_REGEX: LazyLock<Regex> =
    LazyLock::new(|| compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----"));
static PEM_END_REGEX: LazyLock<Regex> =
    LazyLock::new(|| compile(r"-----END [A-Z ]*PRIVATE KEY-----"));

/// Vendor API keys with `sk-`/`sk_` prefixes and xAI (`xai-`) keys.
/// The `\b` anchor keeps the `sk-` inside `task-`/`disk-`/`risk-` from matching.
static API_KEY_PREFIX_REGEX: LazyLock<Regex> =
    LazyLock::new(|| compile(r"\b(?:sk[-_]|xai-)[A-Za-z0-9_-]{20,}"));
/// AWS long-term (`AKIA`) and temporary (`ASIA`) access-key IDs.
static AWS_ACCESS_KEY_REGEX: LazyLock<Regex> =
    LazyLock::new(|| compile(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"));
/// GitHub PATs: classic (`ghp_`/`gho_`/`ghu_`/`ghs_`/`ghr_`) and fine-grained (`github_pat_`).
static GITHUB_TOKEN_REGEX: LazyLock<Regex> =
    LazyLock::new(|| compile(r"\b(?:gh[opusr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})"));
/// GitLab (`glpat-`) and Slack (`xoxa-`/`xoxb-`/`xoxp-`/`xapp-`) tokens.
static VENDOR_TOKEN_REGEX: LazyLock<Regex> =
    LazyLock::new(|| compile(r"\b(?:glpat-|xox[abp]-|xapp-)[A-Za-z0-9-]{10,}"));
/// Google API keys (`AIza` + 35 chars).
static GOOGLE_API_KEY_REGEX: LazyLock<Regex> =
    LazyLock::new(|| compile(r"\bAIza[0-9A-Za-z_-]{35}"));
/// PEM private-key block (any key type), base64 body included.
/// The `(?s)` flag lets `.` span the newline-delimited body.
static PEM_PRIVATE_KEY_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    compile(r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----")
});
static BEARER_TOKEN_REGEX: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?i)\bBearer\s+[A-Za-z0-9._\-]{16,}\b"));
/// Bare JWT (`eyJ...header.payload.signature`) with no `Bearer`/`sk-` prefix, the shape used by deployment keys and OIDC tokens.
static JWT_REGEX: LazyLock<Regex> =
    LazyLock::new(|| compile(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b"));
/// 8-char value floor to avoid false positives on short values.
static SECRET_ASSIGNMENT_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"(?ix)
        \b(
            api[_-]?key
          | (?:access|refresh|id)[_-]token
          | token
          | secret
          | client[_-]secret
          | password
        )\b
        (\s*[:=]\s*)
        (["']?)
        [^\s"',&]{8,}
        "#,
    )
});

static SENSITIVE_QUERY_PARAMS: &[&str] = &[
    "access_token",
    "api_key",
    "assertion",
    "auth",
    "client_secret",
    "code",
    "code_verifier",
    "id_token",
    "key",
    "password",
    "refresh_token",
    "requested_token",
    "session_id",
    "state",
    "subject_token",
    "token",
];

/// Excludes trailing punctuation so backticks/brackets in surrounding text don't get folded into the URL match.
static URL_REGEX: LazyLock<Regex> = LazyLock::new(|| compile(r#"https?://[^\s"'<>(){}\[\],;`]+"#));

static MATCH_ANY: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        API_KEY_PREFIX_REGEX.as_str(),
        AWS_ACCESS_KEY_REGEX.as_str(),
        GITHUB_TOKEN_REGEX.as_str(),
        VENDOR_TOKEN_REGEX.as_str(),
        GOOGLE_API_KEY_REGEX.as_str(),
        PEM_PRIVATE_KEY_REGEX.as_str(),
        BEARER_TOKEN_REGEX.as_str(),
        JWT_REGEX.as_str(),
        URL_REGEX.as_str(),
        SECRET_ASSIGNMENT_REGEX.as_str(),
    ])
    .expect("redact_secrets RegexSet")
});

pub fn redact_secrets(input: &str) -> Cow<'_, str> {
    if !MATCH_ANY.is_match(input) {
        return Cow::Borrowed(input);
    }
    let s = PEM_PRIVATE_KEY_REGEX.replace_all(input, REDACTED);
    let s = API_KEY_PREFIX_REGEX.replace_all(&s, REDACTED);
    let s = AWS_ACCESS_KEY_REGEX.replace_all(&s, REDACTED);
    let s = GITHUB_TOKEN_REGEX.replace_all(&s, REDACTED);
    let s = VENDOR_TOKEN_REGEX.replace_all(&s, REDACTED);
    let s = GOOGLE_API_KEY_REGEX.replace_all(&s, REDACTED);
    let s = BEARER_TOKEN_REGEX.replace_all(&s, format!("Bearer {REDACTED}"));
    let s = JWT_REGEX.replace_all(&s, REDACTED);
    let s = redact_urls_in(&s);
    let s = SECRET_ASSIGNMENT_REGEX
        .replace_all(&s, format!("$1$2$3{REDACTED}"))
        .into_owned();
    Cow::Owned(s)
}

fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

#[derive(Clone, Copy)]
enum SeamSide {
    Head,
    Tail,
}

/// Apply one regex redaction pass over `text` while tracking the kept slice
/// `[keep_start..keep_end]`. Matches completely outside the kept slice are
/// ignored; matches crossing either cut boundary redact the kept fragment so
/// secrets straddling a truncation seam never leak.
fn apply_regex_pass_for_keep(
    text: &mut String,
    keep_start: &mut usize,
    keep_end: &mut usize,
    re: &Regex,
    mut build_replacement: impl FnMut(&regex::Captures<'_>, bool, bool) -> Option<String>,
) {
    let orig_start = *keep_start;
    let orig_end = *keep_end;
    if orig_start >= orig_end {
        return;
    }

    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for caps in re.captures_iter(text) {
        let Some(m) = caps.get(0) else {
            continue;
        };
        let m_start = m.start();
        let m_end = m.end();
        if m_end <= orig_start || m_start >= orig_end {
            continue;
        }
        let crosses_start = m_start < orig_start;
        let crosses_end = m_end > orig_end;
        let Some(replacement) = build_replacement(&caps, crosses_start, crosses_end) else {
            continue;
        };
        let rep_start = m_start.max(orig_start);
        let rep_end = m_end.min(orig_end);
        edits.push((rep_start, rep_end, replacement));
    }

    if edits.is_empty() {
        return;
    }

    let mut rebuilt = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut new_end = orig_end;
    for (rep_start, rep_end, replacement) in edits {
        if rep_start < cursor {
            continue;
        }
        rebuilt.push_str(text.get(cursor..rep_start).unwrap_or(""));
        rebuilt.push_str(&replacement);
        let old_len = rep_end.saturating_sub(rep_start);
        new_end = new_end.saturating_add(replacement.len()).saturating_sub(old_len);
        cursor = rep_end;
    }
    rebuilt.push_str(text.get(cursor..).unwrap_or(""));
    *text = rebuilt;
    *keep_end = new_end;
}

fn redact_window_slice(window: &str, keep_start: usize, keep_end: usize, side: SeamSide) -> String {
    let mut text = window.to_owned();
    let mut start = keep_start.min(text.len());
    let mut end = keep_end.min(text.len());

    if MATCH_ANY.is_match(&text) {
        let simple_redactors: [&Regex; 7] = [
            &PEM_PRIVATE_KEY_REGEX,
            &API_KEY_PREFIX_REGEX,
            &AWS_ACCESS_KEY_REGEX,
            &GITHUB_TOKEN_REGEX,
            &VENDOR_TOKEN_REGEX,
            &GOOGLE_API_KEY_REGEX,
            &JWT_REGEX,
        ];
        for re in simple_redactors {
            apply_regex_pass_for_keep(&mut text, &mut start, &mut end, re, |_, _, _| {
                Some(REDACTED.to_owned())
            });
        }

        apply_regex_pass_for_keep(
            &mut text,
            &mut start,
            &mut end,
            &BEARER_TOKEN_REGEX,
            |_, crosses_start, _| {
                if crosses_start {
                    Some(REDACTED.to_owned())
                } else {
                    Some(format!("Bearer {REDACTED}"))
                }
            },
        );

        apply_regex_pass_for_keep(
            &mut text,
            &mut start,
            &mut end,
            &URL_REGEX,
            |caps, crosses_start, crosses_end| {
                let raw = caps.get(0)?.as_str();
                let mut parsed = url::Url::parse(raw).ok()?;
                redact_url(&mut parsed);
                let redacted = parsed.to_string();
                if redacted == raw {
                    return None;
                }
                if crosses_start || crosses_end {
                    Some(REDACTED.to_owned())
                } else {
                    Some(redacted)
                }
            },
        );

        let orig_end = end;
        apply_regex_pass_for_keep(
            &mut text,
            &mut start,
            &mut end,
            &SECRET_ASSIGNMENT_REGEX,
            |caps, crosses_start, crosses_end| {
                if crosses_start {
                    return Some(REDACTED.to_owned());
                }
                let g1 = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let g2 = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                let g3 = caps.get(3).map(|m| m.as_str()).unwrap_or("");
                if crosses_end {
                    // Only keep the prefix (`key=`) when it fits before the cut seam.
                    let prefix_end = caps.get(3).map(|m| m.end()).unwrap_or(0);
                    if prefix_end > orig_end {
                        return Some(REDACTED.to_owned());
                    }
                }
                Some(format!("{g1}{g2}{g3}{REDACTED}"))
            },
        );
    }

    let mut kept = text.get(start..end).unwrap_or("").to_owned();

    // Cross-gap PEM private-key defense: when a multi-KiB PEM block opens in
    // the head and closes past the omitted middle (or in the tail), redact the
    // exposed partial block on each side.
    match side {
        SeamSide::Head => {
            if let Some(begin) = PEM_BEGIN_REGEX.find(&kept) {
                let prefix = kept.get(..begin.start()).unwrap_or("");
                kept = format!("{prefix}{REDACTED}");
            }
        }
        SeamSide::Tail => {
            if let Some(end_match) = PEM_END_REGEX.find(&kept) {
                let suffix = kept.get(end_match.end()..).unwrap_or("");
                kept = format!("{REDACTED}{suffix}");
            }
        }
    }

    kept
}

/// Scrub secrets from `input` while keeping up to `head_bytes` from the start
/// and `tail_bytes` from the end separated by `marker`.
///
/// Before slicing, scans an extra [`SECRET_SCRUB_SEAM_OVERLAP_BYTES`] (4 KiB)
/// past each cut boundary so secrets straddling either truncation seam are
/// matched and redacted rather than leaking truncated fragments.
pub fn redact_secrets_head_tail(
    input: &str,
    head_bytes: usize,
    tail_bytes: usize,
    marker: &str,
) -> String {
    if input.len() <= head_bytes.saturating_add(tail_bytes) {
        return redact_secrets(input).into_owned();
    }

    let head_end = floor_char_boundary(input, head_bytes);
    let raw_tail_start = input.len().saturating_sub(tail_bytes);
    let tail_start = ceil_char_boundary(input, raw_tail_start);

    if tail_start <= head_end {
        return redact_secrets(input).into_owned();
    }

    let head_win_end = ceil_char_boundary(
        input,
        head_end
            .saturating_add(SECRET_SCRUB_SEAM_OVERLAP_BYTES)
            .min(input.len()),
    );
    let head_window = input.get(..head_win_end).unwrap_or("");
    let scrubbed_head = redact_window_slice(head_window, 0, head_end, SeamSide::Head);

    let tail_win_start = floor_char_boundary(
        input,
        tail_start.saturating_sub(SECRET_SCRUB_SEAM_OVERLAP_BYTES),
    );
    let tail_window = input.get(tail_win_start..).unwrap_or("");
    let rel_tail_start = tail_start.saturating_sub(tail_win_start);
    let scrubbed_tail = redact_window_slice(
        tail_window,
        rel_tail_start,
        tail_window.len(),
        SeamSide::Tail,
    );

    let mut out = String::with_capacity(scrubbed_head.len() + marker.len() + scrubbed_tail.len());
    out.push_str(&scrubbed_head);
    out.push_str(marker);
    out.push_str(&scrubbed_tail);
    out
}

/// Use [`redact_json_string_values`] for the standard scrub; use this directly only when composing a custom one.
pub fn walk_json_strings(value: &mut serde_json::Value, f: &mut impl FnMut(&mut String)) {
    match value {
        serde_json::Value::String(s) => f(s),
        serde_json::Value::Array(arr) => arr.iter_mut().for_each(|v| walk_json_strings(v, f)),
        serde_json::Value::Object(map) => map.values_mut().for_each(|v| walk_json_strings(v, f)),
        _ => {}
    }
}

pub fn redact_json_string_values(value: &mut serde_json::Value) {
    walk_json_strings(value, &mut |s| {
        if let Cow::Owned(replaced) = redact_secrets(s) {
            *s = replaced;
        }
    });
}

fn redact_urls_in(text: &str) -> String {
    URL_REGEX
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let Some(raw) = caps.get(0).map(|m| m.as_str()) else {
                return String::new();
            };
            url::Url::parse(raw).map_or_else(
                |_| raw.to_owned(),
                |mut url| {
                    redact_url(&mut url);
                    url.to_string()
                },
            )
        })
        .into_owned()
}

const REDACTED_USER_SEGMENT: &str = "<user>";

/// Env home dir (`HOME`/`USERPROFILE`), cached for the export hot path.
static HOME_DIR: LazyLock<Option<String>> = LazyLock::new(|| {
    std::env::var("HOME")
        .ok()
        .or_else(|| std::env::var("USERPROFILE").ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
});

/// Env usernames (`USERNAME`/`USER`), deduped; the 3-char floor avoids folding short generic segments.
static USERNAMES: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut names: Vec<String> = Vec::new();
    for var in ["USERNAME", "USER"] {
        if let Ok(name) = std::env::var(var) {
            let trimmed = name.trim();
            if trimmed.len() >= 3 && !names.iter().any(|u| u.eq_ignore_ascii_case(trimmed)) {
                names.push(trimmed.to_owned());
            }
        }
    }
    names
});

/// True for any char that can't continue a path/username segment: alphanumerics
/// and `_`/`-`/`.` continue one (`/Users/bob` won't fold into `/Users/bobby`),
/// everything else ends it (so `/Users/bob: denied` still collapses).
fn is_segment_boundary(c: char) -> bool {
    !(c.is_alphanumeric() || c == '_' || c == '-' || c == '.')
}

/// Backstop for headless contexts where `$HOME`/`$USER` are unset.
/// The match is case-sensitive (`/Users`, `/home`, `\Users`) so it won't mangle REST `/users/` paths.
static HOME_ROOT_USER_REGEX: LazyLock<Regex> =
    LazyLock::new(|| compile(r"([/\\](?:Users|home)[/\\])([^/\\]+)"));

/// Collapse `$HOME` to `~` and whole path segments equal to the OS username to `<user>`.
pub fn redact_user_paths(input: &str) -> Cow<'_, str> {
    redact_user_paths_with_backstop(input, HOME_DIR.as_deref(), USERNAMES.as_slice())
}

fn redact_user_paths_with_backstop<'a>(
    input: &'a str,
    home: Option<&str>,
    usernames: &[String],
) -> Cow<'a, str> {
    let env_scrubbed = redact_user_paths_env(input, home, usernames);
    // The regex backstop runs ONLY when env is unavailable
    // Otherwise the pass above is authoritative and the regex would over-redact (`/Users/Shared`, REST `/users/<id>`, etc.)
    if home.is_some() || !usernames.is_empty() {
        return env_scrubbed;
    }
    match HOME_ROOT_USER_REGEX.replace_all(env_scrubbed.as_ref(), "${1}<user>") {
        Cow::Owned(o) => Cow::Owned(o),
        Cow::Borrowed(_) => env_scrubbed,
    }
}

fn redact_user_paths_env<'a>(
    input: &'a str,
    home: Option<&str>,
    usernames: &[String],
) -> Cow<'a, str> {
    let stage1 = match home {
        Some(home) if !home.is_empty() && input.contains(home) => {
            Cow::Owned(replace_home_prefix(input, home))
        }
        _ => Cow::Borrowed(input),
    };
    if !usernames.is_empty() {
        let stage2 = redact_username_segments(stage1.as_ref(), usernames);
        if stage2 != stage1.as_ref() {
            return Cow::Owned(stage2);
        }
    }
    match stage1 {
        Cow::Owned(s) if s != input => Cow::Owned(s),
        _ => Cow::Borrowed(input),
    }
}

/// Whole-segment `home` -> `~` so `/Users/bob` doesn't fold over `/Users/bobby/...`.
fn replace_home_prefix(input: &str, home: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(home) {
        let Some((before, tail)) = rest.split_at_checked(idx) else {
            break;
        };
        let Some(after) = tail.get(home.len()..) else {
            break;
        };
        let prev_ok = before.chars().last().is_none_or(is_segment_boundary);
        let next_ok = after.chars().next().is_none_or(is_segment_boundary);
        out.push_str(before);
        if prev_ok && next_ok {
            out.push('~');
        } else {
            out.push_str(home);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Replace whole `/`- or `\`-delimited segments equal to a username with `<user>`.
/// Case-insensitive on Windows (NTFS), case-sensitive elsewhere.
fn redact_username_segments(value: &str, usernames: &[String]) -> String {
    let mut out = String::with_capacity(value.len());
    let mut buf = String::new();
    for ch in value.chars() {
        if is_segment_boundary(ch) {
            push_username_segment(&mut out, &buf, usernames);
            buf.clear();
            out.push(ch);
        } else {
            buf.push(ch);
        }
    }
    push_username_segment(&mut out, &buf, usernames);
    out
}

fn push_username_segment(out: &mut String, segment: &str, usernames: &[String]) {
    let matches = if cfg!(windows) {
        usernames.iter().any(|u| u.eq_ignore_ascii_case(segment))
    } else {
        usernames.iter().any(|u| u == segment)
    };
    out.push_str(if matches {
        REDACTED_USER_SEGMENT
    } else {
        segment
    });
}

/// Uses `form_urlencoded::Serializer` so the placeholder isn't percent-encoded.
pub fn redact_url(url: &mut url::Url) {
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_fragment(None);

    let Some(query) = url.query().map(str::to_owned) else {
        return;
    };
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| {
            let key = k.into_owned();
            let value = if SENSITIVE_QUERY_PARAMS
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&key))
            {
                REDACTED_URL_VALUE.to_owned()
            } else {
                v.into_owned()
            };
            (key, value)
        })
        .collect();
    if pairs.is_empty() {
        url.set_query(None);
        return;
    }
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in &pairs {
        serializer.append_pair(k, v);
    }
    url.set_query(Some(&serializer.finish()));
}

fn compile(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|e| panic!("invalid regex `{pattern}`: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// If you add a regex to `MATCH_ANY`, also add a redaction pass in `redact_secrets` and update this count.
    #[test]
    fn match_any_count_matches_redact_secrets_passes() {
        assert_eq!(MATCH_ANY.patterns().len(), 10);
    }

    #[test]
    fn no_match_returns_borrowed() {
        assert!(matches!(
            redact_secrets("just a normal log line"),
            Cow::Borrowed(_)
        ));
        assert!(matches!(redact_secrets("model=grok-3"), Cow::Borrowed(_)));
    }

    /// Joins fixture fragments at runtime so realistic-looking fake tokens never appear whole in the source text.
    /// Secret scanners (e.g. GitHub push protection) would otherwise flag them.
    fn fixture(parts: &[&str]) -> String {
        parts.concat()
    }

    #[test]
    fn redacts_known_secret_shapes() {
        let cases = [
            (
                fixture(&["key: xai-", "abc123XYZdef456GHIjkl789"]),
                "xai api key",
            ),
            (
                fixture(&["aws AKIA", "ABCDEFGHIJKLMNOP key"]),
                "aws access key",
            ),
            (
                fixture(&["Authorization: Bearer ", "eyJhbGciOiJIUzI1NiJ9", ".foo.bar.baz"]),
                "bearer token",
            ),
            (fixture(&["api_key=", "ABCDEFGHIJ"]), "key=value"),
            (
                fixture(&["refresh_token: \"rt_", "abc1234567\""]),
                "compound token name",
            ),
            (
                fixture(&[
                    "deployment key eyJhbGciOiJIUzI1NiJ9",
                    ".eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4f",
                ]),
                "bare jwt without prefix",
            ),
        ];
        for (input, label) in cases {
            let out = redact_secrets(&input);
            assert!(out.contains("[REDACTED_SECRET]"), "{label}: {out:?}");
        }
    }

    #[test]
    fn redacts_additional_provider_prefixes() {
        let cases = [
            (
                fixture(&["token ghp_", "0123456789abcdefghijABCDEFGHIJ012345"]),
                "github classic pat",
            ),
            (
                fixture(&[
                    "github_pat_",
                    "11ABCDE0123456789_abcdefghijklmnopqrstuvwxyz0123456789",
                ]),
                "github fine-grained pat",
            ),
            (
                fixture(&["glpat-", "0123456789abcdefABCD here"]),
                "gitlab pat",
            ),
            (
                fixture(&["xoxb-", "2420837490-2420837490-AbCdEfGhIjKlMnOpQr"]),
                "slack bot token",
            ),
            (
                fixture(&["xapp-1-", "A0123BCDEF-0123456789-abcdef0123"]),
                "slack app token",
            ),
            (
                fixture(&["AIza", "SyD0123456789abcdefghijklmnopqrstuvw"]),
                "google api key",
            ),
            (
                fixture(&["aws ASIA", "ABCDEFGHIJKLMNOP creds"]),
                "aws temporary access key",
            ),
            (
                fixture(&["stripe sk_live_", "0123456789abcdefghijABCD"]),
                "vendor sk_ key",
            ),
        ];
        for (input, label) in cases {
            let out = redact_secrets(&input);
            assert!(out.contains(REDACTED), "{label} not redacted: {out:?}");
        }
    }

    #[test]
    fn does_not_over_redact_sk_lookalikes() {
        // `\b` anchor: a stray `sk-`/`sk_` mid-word must not fold the suffix.
        for input in [
            "task-deadbeefdeadbeefdeadbeef0123",
            "disk-0123456789abcdefghijklmno",
            "risk-0123456789abcdefghijklmno",
        ] {
            assert_eq!(redact_secrets(input), input, "over-redacted: {input}");
        }
    }

    #[test]
    fn redacts_pem_private_key_block() {
        let input = concat!(
            "key:\n-----BEGIN ", "PRIVATE KEY-----\n",
            "MIIabc123def456\nMIIxyz789\n-----END PRIVATE KEY-----\ndone"
        );
        let out = redact_secrets(input);
        assert!(out.contains(REDACTED), "PEM not redacted: {out}");
        assert!(!out.contains("MIIabc123"), "PEM body leaked: {out}");
        assert!(
            !out.contains("BEGIN PRIVATE KEY"),
            "PEM header leaked: {out}"
        );
    }

    #[test]
    fn redacts_bare_jwt_leaving_no_token() {
        let out = redact_secrets(
            "deployment key eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4f",
        );
        assert!(!out.contains("eyJ"), "bare JWT survived redaction: {out}");
    }

    #[test]
    fn redacts_sensitive_url_query_params() {
        let out = redact_secrets("callback https://x.ai/cb?code=ABC123XYZ&state=xyz789 failed");
        assert!(!out.contains("ABC123XYZ"), "OAuth code leaked: {out}");
        assert!(!out.contains("xyz789"), "state leaked: {out}");
    }

    #[test]
    fn url_regex_excludes_trailing_punctuation() {
        let out = redact_secrets("see `https://x.ai/cb?code=ABCD12345`");
        assert!(out.ends_with('`'), "trailing backtick lost: {out}");
    }

    #[test]
    fn leaves_unrelated_strings_alone() {
        let input = "https://api.example.com/v1/health?region=us-east-1";
        assert_eq!(redact_secrets(input), input);
    }

    #[test]
    fn redact_user_paths_collapses_home_and_username_segments() {
        let usernames = vec!["alice".to_owned()];
        let out = redact_user_paths_env(
            "/Users/alice/work/alice/file",
            Some("/Users/alice"),
            &usernames,
        );
        assert_eq!(out, "~/work/<user>/file");
    }

    #[test]
    fn redact_user_paths_home_prefix_matches_whole_segment_only() {
        // "/Users/bob" must not collapse inside "/Users/bobby".
        let out = redact_user_paths_env("/Users/bobby/x", Some("/Users/bob"), &[]);
        assert_eq!(out, "/Users/bobby/x");
    }

    #[test]
    fn redact_user_paths_collapses_home_and_username_before_punctuation() {
        let home = Some("/Users/alice");
        let cases = [
            ("open '/Users/alice'", "open '~'"),
            ("/Users/alice: permission denied", "~: permission denied"),
            ("/Users/alice, retrying", "~, retrying"),
            ("path /Users/alice ok", "path ~ ok"),
        ];
        for (input, want) in cases {
            assert_eq!(
                redact_user_paths_env(input, home, &[]),
                want,
                "input: {input}"
            );
        }
        assert_eq!(
            redact_user_paths_env("/data/alice: denied", None, &["alice".to_owned()]),
            "/data/<user>: denied"
        );
        // The longer `alicia` must not fold to the `alice` home
        assert_eq!(
            redact_user_paths_env("/Users/alicia/x", home, &[]),
            "/Users/alicia/x"
        );
    }

    #[test]
    fn redact_user_paths_backstop_anonymizes_when_env_unset() {
        let out = redact_user_paths_with_backstop("/Users/realname/secret/file", None, &[]);
        assert_eq!(out, "/Users/<user>/secret/file");
    }

    #[test]
    fn redact_user_paths_backstop_skipped_when_env_known() {
        // Regression guard: when env is known the regex backstop must NOT run.
        // The backstop *would* collapse `/Users/Shared`, so it must survive here.
        let out = redact_user_paths_with_backstop(
            "/Users/Shared/cfg",
            Some("/Users/alice"),
            &["alice".to_owned()],
        );
        assert_eq!(out, "/Users/Shared/cfg");
    }

    #[test]
    fn redact_url_strips_credentials_and_fragment() {
        let mut url = url::Url::parse(
            "https://user:pw@idp.example.com/cb?code=ABC123XYZ&page=2#access_token=DEF456",
        )
        .unwrap();
        redact_url(&mut url);
        let out = url.to_string();
        assert!(!out.contains("user"), "userinfo leaked: {out}");
        assert!(!out.contains("pw"), "password leaked: {out}");
        assert!(!out.contains("ABC123XYZ"), "OAuth code leaked: {out}");
        assert!(!out.contains("DEF456"), "fragment token leaked: {out}");
        assert!(out.contains("idp.example.com/cb"), "lost host/path: {out}");
        assert!(out.contains("page=2"), "lost benign param: {out}");
        assert!(
            !out.contains("%5B") && !out.contains("%5D"),
            "placeholder bracket-encoded: {out}"
        );
    }

    #[test]
    fn redact_secrets_head_tail_scrubs_secrets_spanning_head_and_tail_seams() {
        let head_secret = fixture(&["sk-HeadSeam", "0123456789abcdefghij"]);
        let tail_secret_prefix = "Bearer ";
        let tail_secret_val = fixture(&["TailSeamToken", "9876543210zyxwvutsrq"]);
        let tail_secret = format!("{tail_secret_prefix}{tail_secret_val}");

        // Place `head_secret` so it straddles `head_bytes = 64` (11 bytes inside head,
        // remaining bytes in the omitted middle within the 4 KiB overlap).
        let head_pad = format!("{} ", "a".repeat(64 - 12));
        // Large omitted middle (> 8 KiB) so the overlap windows do not meet.
        let mid_pad = format!(" {} ", "m".repeat(12 * 1024));
        // Place `tail_secret` so `Bearer ` sits just before `tail_start` and the token
        // body sits inside `tail_bytes = 64`.
        let tail_pad = format!(" {}", "z".repeat(64 - tail_secret_val.len() - 1));

        let input = format!("{head_pad}{head_secret}{mid_pad}{tail_secret}{tail_pad}");
        let out = redact_secrets_head_tail(&input, 64, 64, "\n...[omitted]...\n");

        assert!(
            !out.contains("sk-HeadSeam"),
            "head seam leaked secret prefix: {out}"
        );
        assert!(
            !out.contains("TailSeamToken"),
            "tail seam leaked bearer token body: {out}"
        );
        assert!(
            out.contains("[REDACTED_SECRET]"),
            "expected redaction marker in seam output: {out}"
        );
        assert!(
            out.contains("...[omitted]..."),
            "expected truncation marker: {out}"
        );
    }

    #[test]
    fn redact_secrets_head_tail_scrubs_assignment_url_and_pem_across_seams() {
        let assign_val = fixture(&["SuperSecret", "Assignment99"]);
        let assign_full = format!("api_key={assign_val}");
        let url_secret = fixture(&["OAuthSeam", "CodeXYZ789"]);
        let url_full = format!("https://idp.example.com/cb?token={url_secret}&ok=1");
        let mid_pad = "x".repeat(10 * 1024);

        // Cut right inside `assign_val` at head boundary and right inside `url_secret` at tail boundary.
        let head_budget = "api_key=Super".len();
        let tail_budget = "CodeXYZ789&ok=1".len();
        let input = format!("{assign_full}{mid_pad}{url_full}");
        let out = redact_secrets_head_tail(&input, head_budget, tail_budget, "|CUT|");
        assert!(!out.contains("Super"), "head assignment seam leaked: {out}");
        assert!(
            !out.contains("CodeXYZ789"),
            "tail URL query seam leaked: {out}"
        );
        assert!(out.contains("api_key=[REDACTED_SECRET]"), "got: {out}");

        // PEM block spanning an omitted 16 KiB gap.
        let pem_begin = fixture(&["-----BEGIN ", "PRIVATE KEY-----\n"]);
        let pem_end = fixture(&["\n-----END ", "PRIVATE KEY-----"]);
        let pem_body = "K".repeat(16 * 1024);
        let pem_input = format!("prefix\n{pem_begin}{pem_body}{pem_end}\nsuffix");
        let pem_out = redact_secrets_head_tail(&pem_input, 128, 128, "|CUT|");
        assert!(
            !pem_out.contains("BEGIN PRIVATE KEY"),
            "unclosed PEM head leaked: {pem_out}"
        );
        assert!(
            !pem_out.contains("END PRIVATE KEY"),
            "orphan PEM tail leaked: {pem_out}"
        );
        assert!(!pem_out.contains("KKKK"), "PEM body leaked: {pem_out}");
        assert!(pem_out.contains("prefix\n[REDACTED_SECRET]"));
        assert!(pem_out.contains("[REDACTED_SECRET]\nsuffix"));
    }

    #[test]
    fn redact_secrets_head_tail_handles_utf8_boundaries_and_short_inputs() {
        let token = fixture(&["xai-", "Utf8SeamSecret0123456789"]);
        let short = format!("hi {token}");
        let short_out = redact_secrets_head_tail(&short, 500, 500, "|CUT|");
        assert_eq!(short_out, "hi [REDACTED_SECRET]");

        // Multi-byte chars around head/tail cut boundaries must never panic.
        let emojis = "🦀".repeat(50);
        let middle = "b".repeat(10 * 1024);
        let input = format!("{emojis}{token}{middle}{token}{emojis}");
        let out = redact_secrets_head_tail(&input, 203, 203, "|CUT|");
        assert!(!out.contains("Utf8SeamSecret"), "utf8 seam leaked: {out}");
        assert!(out.contains("|CUT|"));
    }
}
