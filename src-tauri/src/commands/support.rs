//! Support bundle export — PHI- and privacy-redacted log file concatenation
//! for troubleshooting. The user triggers this from Settings → About →
//! "Share logs for support".

use std::path::Path;

use medical_core::error::{AppError, AppResult};
use medical_security::audit_logger::AuditLogger;

/// Common system, log, placeholder, and app words that must not be redacted
/// when they appear as bare standalone words (only when they appear inside
/// paths, home directories, `user=<name>`, or `@<name>` / `<name>@`).
const COMMON_NON_UNIQUE_USERNAMES: &[&str] = &[
    "root",
    "user",
    "users",
    "admin",
    "administrator",
    "guest",
    "test",
    "owner",
    "staff",
    "local",
    "localhost",
    "default",
    "system",
    "daemon",
    "nobody",
    "runner",
    "build",
    "info",
    "warn",
    "error",
    "debug",
    "trace",
    "true",
    "false",
    "none",
    "null",
    "main",
    "home",
    "temp",
    "temp_dir",
    "logs",
    "data",
    "file",
    "files",
    "path",
    "audio",
    "model",
    "soap",
    "note",
    "sync",
    "init",
    "done",
    "open",
    "save",
    "load",
    "read",
    "write",
    "start",
    "stop",
    "exit",
    "quit",
    "version",
    "generated",
    "support",
    "bundle",
    "unknown",
    "redacted",
    "email",
    "phone",
    "address",
    "postal",
    "ferri",
    "scribe",
    "ferriscribe",
    "medical",
    "tauri",
    "rust",
    "cargo",
    "linux",
    "macos",
    "windows",
    "apple",
    "ubuntu",
    "debian",
    "fedora",
    "docker",
];

/// Explicit key names whose immediate value identifies an OS/account username.
const USER_KV_KEYS: &[&str] = &[
    "user",
    "username",
    "user_name",
    "user-name",
    "os_user",
    "os-user",
    "login",
    "logname",
    "owner",
    "account",
    "whoami",
];

/// Runtime host identity (home directory paths + OS usernames) gathered from
/// the current process environment for explicit scrubbing in support bundles.
#[derive(Debug, Clone, Default)]
struct RuntimeIdentity {
    /// `(needle, replacement)` home directory path variants, sorted longest-first.
    home_variants: Vec<(String, String)>,
    /// OS usernames collected from environment variables and home path leaves,
    /// sorted longest-first.
    usernames: Vec<String>,
}

impl RuntimeIdentity {
    /// Build runtime identity from the current process environment (`dirs::home_dir()`,
    /// `HOME`, `USERPROFILE`, `HOMEDRIVE`+`HOMEPATH`, `USER`, `USERNAME`, `LOGNAME`).
    fn from_env() -> Self {
        let mut homes = Vec::new();
        if let Some(dir) = dirs::home_dir() {
            homes.push(dir.to_string_lossy().into_owned());
        }
        for key in ["HOME", "USERPROFILE"] {
            if let Ok(val) = std::env::var(key) {
                homes.push(val);
            }
        }
        if let (Ok(drive), Ok(path)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH"))
            && !drive.is_empty()
            && !path.is_empty()
        {
            homes.push(format!("{drive}{path}"));
        }

        let mut users = Vec::new();
        for key in ["USER", "USERNAME", "LOGNAME"] {
            if let Ok(val) = std::env::var(key) {
                users.push(val);
            }
        }

        Self::from_parts(&homes, &users)
    }

    fn from_parts(home_paths: &[String], usernames: &[String]) -> Self {
        let mut variants: Vec<(String, String)> = Vec::new();
        let mut collected_users: Vec<String> = Vec::new();

        for raw in usernames {
            let trimmed = raw.trim();
            if trimmed.len() >= 2 {
                collected_users.push(trimmed.to_string());
            }
        }

        for raw in home_paths {
            let trimmed = raw.trim().trim_end_matches(['/', '\\']);
            // Skip empty, root (`/`, `\`), or bare drive root (`C:`) paths.
            if trimmed.len() < 3 {
                continue;
            }

            let is_win_drive =
                trimmed.as_bytes()[0].is_ascii_alphabetic() && trimmed.as_bytes()[1] == b':';

            // Extract leaf username candidate when the home path has a normal final segment.
            if let Some(leaf) = trimmed
                .rsplit(['/', '\\'])
                .next()
                .filter(|s| s.len() >= 2 && *s != "." && *s != "..")
            {
                collected_users.push(leaf.to_string());
            }

            let mut push_variant = |needle: String, repl: String| {
                if needle.len() >= 3
                    && !variants
                        .iter()
                        .any(|(existing, _)| existing.eq_ignore_ascii_case(&needle))
                {
                    if needle.contains(' ') {
                        let encoded = needle.replace(' ', "%20");
                        if !variants
                            .iter()
                            .any(|(existing, _)| existing.eq_ignore_ascii_case(&encoded))
                        {
                            variants.push((encoded, repl.clone()));
                        }
                    }
                    variants.push((needle, repl));
                }
            };

            if let Some(rest) = strip_ascii_prefix(trimmed, "/private/Users/")
                && !rest.is_empty()
                && !rest.contains('/')
            {
                push_variant(trimmed.to_string(), "/Users/<redacted>".to_string());
                push_variant(format!("/Users/{rest}"), "/Users/<redacted>".to_string());
            } else if let Some(rest) = strip_ascii_prefix(trimmed, "/Users/")
                && !rest.is_empty()
                && !rest.contains('/')
            {
                push_variant(
                    format!("/private/Users/{rest}"),
                    "/Users/<redacted>".to_string(),
                );
                push_variant(trimmed.to_string(), "/Users/<redacted>".to_string());
            } else if let Some(rest) = trimmed.strip_prefix("/home/")
                && !rest.is_empty()
                && !rest.contains('/')
            {
                push_variant(trimmed.to_string(), "/home/<redacted>".to_string());
            } else if is_win_drive {
                let drive = &trimmed[..1];
                let fwd = trimmed.replace('\\', "/");
                let bwd = trimmed.replace('/', "\\");
                let is_win_users = strip_ascii_prefix(&fwd[2..], "/Users/")
                    .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'));

                if is_win_users {
                    push_variant(
                        bwd.replace('\\', "\\\\\\\\"),
                        format!("{drive}:\\\\\\\\Users\\\\\\\\<redacted>"),
                    );
                    push_variant(
                        bwd.replace('\\', "\\\\"),
                        format!("{drive}:\\\\Users\\\\<redacted>"),
                    );
                    push_variant(bwd, format!("{drive}:\\Users\\<redacted>"));
                    push_variant(fwd, format!("{drive}:/Users/<redacted>"));
                } else {
                    push_variant(bwd.replace('\\', "\\\\\\\\"), "<home>".to_string());
                    push_variant(bwd.replace('\\', "\\\\"), "<home>".to_string());
                    push_variant(bwd, "<home>".to_string());
                    push_variant(fwd, "<home>".to_string());
                }
            } else {
                push_variant(trimmed.to_string(), "<home>".to_string());
                if trimmed.contains('\\') {
                    push_variant(trimmed.replace('\\', "/"), "<home>".to_string());
                    push_variant(trimmed.replace('\\', "\\\\"), "<home>".to_string());
                }
            }
        }

        // Longest-first ensures `/private/Users/foo` beats `/Users/foo`,
        // `C:\\Users\\foo` beats `C:\Users\foo`, etc.
        variants.sort_by_key(|a| std::cmp::Reverse(a.0.len()));

        // Deduplicate usernames case-insensitively and sort longest-first.
        let mut dedup_users: Vec<String> = Vec::new();
        for user in collected_users {
            if !dedup_users
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&user))
            {
                dedup_users.push(user);
            }
        }
        dedup_users.sort_by_key(|a| std::cmp::Reverse(a.len()));

        Self {
            home_variants: variants,
            usernames: dedup_users,
        }
    }
}

fn strip_ascii_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s.is_char_boundary(prefix.len()) {
        let (head, tail) = s.split_at(prefix.len());
        if head.eq_ignore_ascii_case(prefix) {
            return Some(tail);
        }
    }
    None
}

fn is_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_unix_path_prefix_blocker(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

/// Returns `true` when `index` is a valid start boundary for a Unix root path
/// like `/Users/...`, `/home/...`, or `/var/folders/...` — preventing false
/// positives on HTTP URLs such as `https://example.com/users/12345` while
/// allowing `file:///Users/...`, `file://localhost/Users/...`, `path=/Users/...`,
/// quotes, whitespace, and line start.
fn is_valid_unix_path_start(input: &str, index: usize) -> bool {
    if index == 0 {
        return true;
    }
    let prev = input.as_bytes()[index - 1];
    if !is_unix_path_prefix_blocker(prev) {
        return true;
    }
    let prefix = "file://localhost";
    index >= prefix.len()
        && input.is_char_boundary(index - prefix.len())
        && input[index - prefix.len()..index].eq_ignore_ascii_case(prefix)
}

fn is_path_segment_terminator(b: u8) -> bool {
    matches!(
        b,
        b'/' | b'\\'
            | b' '
            | b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b'`'
            | b')'
            | b']'
            | b'}'
            | b'>'
            | b','
            | b';'
            | b':'
            | b'?'
            | b'#'
            | b'|'
    )
}

fn is_home_path_end_boundary(bytes: &[u8], end: usize) -> bool {
    if end >= bytes.len() {
        return true;
    }
    let next = bytes[end];
    if is_path_segment_terminator(next) {
        return true;
    }
    // Allow sentence-ending period right after a bare home path (`home is /Users/alice.`).
    next == b'.' && (end + 1 == bytes.len() || !bytes[end + 1].is_ascii_alphanumeric())
}

/// Scan a single path component starting at `start` and return its end byte
/// offset. Trailing sentence periods are excluded when not followed by a path
/// separator.
fn scan_path_segment_end(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    let mut end = start;
    while end < bytes.len() && !is_path_segment_terminator(bytes[end]) {
        end += 1;
    }
    let followed_by_sep = end < bytes.len() && matches!(bytes[end], b'/' | b'\\');
    if !followed_by_sep {
        while end > start && bytes[end - 1] == b'.' {
            end -= 1;
        }
    }
    end
}

/// If the path beginning at `path_start` is immediately wrapped in an opening
/// quote (`"`, `'`, or `` ` ``) — including right before `file://`,
/// `file://localhost`, `\\?\`, or `\\.\` — return that quote byte.
fn opening_quote_for_path(input: &str, path_start: usize) -> Option<u8> {
    let bytes = input.as_bytes();
    if path_start > 0 && matches!(bytes[path_start - 1], b'"' | b'\'' | b'`') {
        return Some(bytes[path_start - 1]);
    }
    for prefix in [
        "file://localhost",
        "file://",
        r"\\?\",
        r"\\.\",
        r"\\\\?\\",
        r"\\\\.\\",
    ] {
        if path_start >= prefix.len()
            && input.is_char_boundary(path_start - prefix.len())
            && input[path_start - prefix.len()..path_start].eq_ignore_ascii_case(prefix)
        {
            let q_pos = path_start - prefix.len();
            if q_pos > 0 && matches!(bytes[q_pos - 1], b'"' | b'\'' | b'`') {
                return Some(bytes[q_pos - 1]);
            }
        }
    }
    None
}

fn is_spaced_username_blocker(b: u8, expected_sep: u8) -> bool {
    matches!(
        b,
        b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b'`'
            | b'='
            | b':'
            | b';'
            | b','
            | b'('
            | b')'
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'<'
            | b'>'
            | b'?'
            | b'#'
            | b'|'
    ) || (expected_sep == b'/' && b == b'\\')
        || (expected_sep == b'\\' && b == b'/')
}

/// Scan an OS username path segment starting at `user_start`, extending across
/// spaces when the path is either wrapped in quotes (stopping at `expected_sep`
/// or the matching closing quote) or followed by `expected_sep` plus a path
/// component without intervening `=`/`:`/quotes/newlines/punctuation/new roots.
fn scan_username_segment_end(
    input: &str,
    path_start: usize,
    user_start: usize,
    expected_sep: u8,
) -> usize {
    const MAX_SPACED_USERNAME_BYTES: usize = 64;
    const MAX_SPACED_USERNAME_SPACES: usize = 3;

    let bytes = input.as_bytes();
    let plain_end = scan_path_segment_end(input, user_start);
    if plain_end == user_start {
        return plain_end;
    }

    let mut raw_end = user_start;
    while raw_end < bytes.len() && !is_path_segment_terminator(bytes[raw_end]) {
        raw_end += 1;
    }
    if raw_end >= bytes.len() || bytes[raw_end] != b' ' {
        return plain_end;
    }

    let opening_quote = opening_quote_for_path(input, path_start);
    // For unquoted Unix paths, never cross a sentence-ending period (e.g.
    // `/Users/alice. Check src/main.rs`). Inside quotes or Windows backslash
    // paths, spaced titles like `Dr. Jane Doe` are unambiguous.
    if opening_quote.is_none() && expected_sep == b'/' && plain_end != raw_end {
        return plain_end;
    }

    let mut pos = raw_end;
    let mut spaces = 0usize;
    let limit = (user_start + MAX_SPACED_USERNAME_BYTES).min(bytes.len());

    while pos < limit {
        let b = bytes[pos];
        if b == expected_sep {
            // A space immediately preceding the separator (` /Users/bob`) marks
            // a new root path, not the end of a spaced username.
            if pos > user_start && bytes[pos - 1] == b' ' {
                return plain_end;
            }
            if opening_quote.is_none() {
                let mut after_sep = pos + 1;
                if expected_sep == b'\\' {
                    while after_sep < bytes.len()
                        && bytes[after_sep] == b'\\'
                        && after_sep - pos < 4
                    {
                        after_sep += 1;
                    }
                }
                if after_sep >= bytes.len() || is_path_segment_terminator(bytes[after_sep]) {
                    return plain_end;
                }
            }
            return pos;
        }

        if let Some(q) = opening_quote
            && b == q
        {
            let mut end = pos;
            while end > user_start && bytes[end - 1] == b' ' {
                end -= 1;
            }
            return if end > user_start { end } else { plain_end };
        }

        if b == b' ' {
            if (pos > user_start && bytes[pos - 1] == b' ')
                || (pos + 1 < bytes.len() && matches!(bytes[pos + 1], b'/' | b'\\'))
            {
                return plain_end;
            }
            spaces += 1;
            if spaces > MAX_SPACED_USERNAME_SPACES {
                return plain_end;
            }
            pos += 1;
            continue;
        }

        if is_spaced_username_blocker(b, expected_sep) {
            return plain_end;
        }

        pos += 1;
    }

    plain_end
}

fn is_valid_segment(seg: &str) -> bool {
    !seg.is_empty() && seg != "." && seg != ".."
}

/// Stage 1a: replace the current runtime process's actual home directory
/// variants (verbatim, `/private`, forward/backslash, JSON-escaped, `%20`).
fn scrub_runtime_home_paths(input: &str, identity: &RuntimeIdentity) -> String {
    if identity.home_variants.is_empty() {
        return input.to_string();
    }

    let mut current = input.to_string();
    for (needle, replacement) in &identity.home_variants {
        let needle_bytes = needle.as_bytes();
        let needle_len = needle_bytes.len();
        if needle_len == 0 || current.len() < needle_len {
            continue;
        }
        let needle_starts_alnum = needle_bytes[0].is_ascii_alphanumeric();
        let mut out = String::with_capacity(current.len());
        let mut i = 0;
        let bytes = current.as_bytes();
        let mut changed = false;

        while i < bytes.len() {
            if i + needle_len <= bytes.len()
                && bytes[i..i + needle_len].eq_ignore_ascii_case(needle_bytes)
                && is_home_path_end_boundary(bytes, i + needle_len)
            {
                let start_ok = if needle_starts_alnum {
                    i == 0 || !bytes[i - 1].is_ascii_alphanumeric()
                } else {
                    is_valid_unix_path_start(&current, i)
                };
                if start_ok {
                    out.push_str(replacement);
                    i += needle_len;
                    changed = true;
                    continue;
                }
            }
            let ch = current[i..].chars().next().expect("valid UTF-8 boundary");
            out.push(ch);
            i += ch.len_utf8();
        }

        if changed {
            current = out;
        }
    }
    current
}

/// Stage 1b: scrub OS home directory paths and macOS per-user temp paths
/// across all platforms (macOS, Linux, Windows + JSON-escaped variants).
fn scrub_generic_platform_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let tail = &input[i..];

        // 1. macOS per-user temp/cache directories:
        //    /private/var/folders/<bucket>/<hash> and /var/folders/<bucket>/<hash>
        if bytes[i] == b'/' && is_valid_unix_path_start(input, i) {
            if let Some((prefix_len, rest)) = strip_ascii_prefix(tail, "/private/var/folders/")
                .map(|r| ("/private/var/folders/".len(), r))
                .or_else(|| {
                    strip_ascii_prefix(tail, "/var/folders/").map(|r| ("/var/folders/".len(), r))
                })
            {
                let bucket_start = i + prefix_len;
                let bucket_end = scan_path_segment_end(input, bucket_start);
                if bucket_end > bucket_start
                    && is_valid_segment(&input[bucket_start..bucket_end])
                    && bucket_end < bytes.len()
                    && bytes[bucket_end] == b'/'
                {
                    let hash_start = bucket_end + 1;
                    let hash_end = scan_path_segment_end(input, hash_start);
                    if hash_end > hash_start
                        && is_valid_segment(&input[hash_start..hash_end])
                        && !rest.starts_with("<temp_dir>")
                    {
                        out.push_str("<temp_dir>");
                        i = hash_end;
                        continue;
                    }
                }
            }

            // 2. macOS home paths: /private/Users/<username> and /Users/<username>
            if let Some((prefix_len, rest)) = strip_ascii_prefix(tail, "/private/Users/")
                .map(|r| ("/private/Users/".len(), r))
                .or_else(|| strip_ascii_prefix(tail, "/Users/").map(|r| ("/Users/".len(), r)))
            {
                if rest.starts_with("<redacted>") {
                    out.push_str("/Users/<redacted>");
                    i += prefix_len + "<redacted>".len();
                    continue;
                }
                let user_start = i + prefix_len;
                let user_end = scan_username_segment_end(input, i, user_start, b'/');
                if user_end > user_start && is_valid_segment(&input[user_start..user_end]) {
                    out.push_str("/Users/<redacted>");
                    i = user_end;
                    continue;
                }
            }

            // 3. Linux home paths: /home/<username>
            if let Some(rest) = tail.strip_prefix("/home/") {
                let prefix_len = "/home/".len();
                if rest.starts_with("<redacted>") {
                    out.push_str("/home/<redacted>");
                    i += prefix_len + "<redacted>".len();
                    continue;
                }
                let user_start = i + prefix_len;
                let user_end = scan_username_segment_end(input, i, user_start, b'/');
                if user_end > user_start && is_valid_segment(&input[user_start..user_end]) {
                    out.push_str("/home/<redacted>");
                    i = user_end;
                    continue;
                }
            }
        }

        // 4. Windows home paths:
        //    [A-Za-z]:\Users\<username>, [A-Za-z]:/Users/<username>,
        //    [A-Za-z]:\\Users\\<username>, [A-Za-z]:\\\\Users\\\\<username>
        if bytes[i].is_ascii_alphabetic()
            && i + 2 < bytes.len()
            && bytes[i + 1] == b':'
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && let Some((sep1_len, sep2_start, sep2_len)) = match_windows_users_prefix(input, i + 2)
        {
            let sep1 = &input[i + 2..i + 2 + sep1_len];
            let sep2 = &input[sep2_start..sep2_start + sep2_len];
            let expected_sep = if sep2.starts_with('/') { b'/' } else { b'\\' };
            let user_start = sep2_start + sep2_len;
            let rest = &input[user_start..];
            if rest.starts_with("<redacted>") {
                out.push_str(&input[i..i + 2]);
                out.push_str(sep1);
                out.push_str("Users");
                out.push_str(sep2);
                out.push_str("<redacted>");
                i = user_start + "<redacted>".len();
                continue;
            }
            let user_end = scan_username_segment_end(input, i, user_start, expected_sep);
            if user_end > user_start && is_valid_segment(&input[user_start..user_end]) {
                out.push_str(&input[i..i + 2]);
                out.push_str(sep1);
                out.push_str("Users");
                out.push_str(sep2);
                out.push_str("<redacted>");
                i = user_end;
                continue;
            }
        }

        // 5. Windows UNC paths (raw, JSON-escaped, extended `\\?\UNC\`, admin share `C$`):
        //    \\fileserver\Users\<username>, \\fileserver\C$\Users\<username>,
        //    \\?\UNC\fileserver\Users\<username>, //fileserver/Users/<username>
        let unc_start_ok = if bytes[i] == b'\\' {
            let is_after_drive_colon = i >= 2
                && bytes[i - 1] == b':'
                && bytes[i - 2].is_ascii_alphabetic()
                && (i == 2 || !bytes[i - 3].is_ascii_alphanumeric());
            !is_after_drive_colon
                && (i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'\\'))
        } else if bytes[i] == b'/' {
            // Forward-slash UNC (`//server/Users/...`): never match `http://`, `https://`, `file:///`.
            i == 0
                || matches!(
                    bytes[i - 1],
                    b' ' | b'\t' | b'=' | b'"' | b'\'' | b'`' | b'(' | b'[' | b'{' | b',' | b';'
                )
        } else {
            false
        };
        if unc_start_ok
            && let Some((user_start, expected_sep)) = match_windows_unc_users_prefix(input, i)
        {
            let rest = &input[user_start..];
            if rest.starts_with("<redacted>") {
                out.push_str(&input[i..user_start]);
                out.push_str("<redacted>");
                i = user_start + "<redacted>".len();
                continue;
            }
            let user_end = scan_username_segment_end(input, i, user_start, expected_sep);
            if user_end > user_start && is_valid_segment(&input[user_start..user_end]) {
                out.push_str(&input[i..user_start]);
                out.push_str("<redacted>");
                i = user_end;
                continue;
            }
        }

        let ch = tail.chars().next().expect("valid UTF-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Match `<sep1>Users<sep2>` starting at `pos` (immediately after `<drive>:`).
/// Supports `/` and 1..=4 backslashes (`\`, `\\`, `\\\\`) for raw and JSON-escaped
/// Windows paths. Returns `(sep1_len, sep2_start, sep2_len)`.
fn match_windows_users_prefix(input: &str, pos: usize) -> Option<(usize, usize, usize)> {
    let bytes = input.as_bytes();
    let sep1_len = match_win_sep(bytes, pos)?;
    let users_start = pos + sep1_len;
    let users_len = "Users".len();
    if users_start + users_len > bytes.len()
        || !bytes[users_start..users_start + users_len].eq_ignore_ascii_case(b"Users")
    {
        return None;
    }
    let sep2_start = users_start + users_len;
    let sep2_len = match_win_sep(bytes, sep2_start)?;
    Some((sep1_len, sep2_start, sep2_len))
}

fn match_win_sep(bytes: &[u8], pos: usize) -> Option<usize> {
    if pos >= bytes.len() {
        return None;
    }
    if bytes[pos] == b'/' {
        return Some(1);
    }
    if bytes[pos] == b'\\' {
        let mut len = 0;
        while pos + len < bytes.len() && bytes[pos + len] == b'\\' && len < 4 {
            len += 1;
        }
        return Some(len);
    }
    None
}

/// Match a Windows UNC path prefix up through `\Users\` (raw or JSON-escaped),
/// supporting:
/// - `\\server\Users\` (and `\\\\server\\Users\\`, `\\\\\\\\server\\\\Users\\\\`)
/// - `\\server\<share>\Users\` (e.g. `\\server\C$\Users\`)
/// - `\\?\UNC\server\Users\` and `\\?\UNC\server\<share>\Users\` (plus `\\.\UNC\...`)
/// - Forward-slash UNC `//server/Users/` and `//server/<share>/Users/`
///
/// Returns `(user_start, expected_sep)` where `user_start` is the byte offset
/// immediately after the separator following `Users`.
fn match_windows_unc_users_prefix(input: &str, pos: usize) -> Option<(usize, u8)> {
    let bytes = input.as_bytes();
    if pos + 2 > bytes.len() {
        return None;
    }

    let (sep_byte, sep_unit, mut cursor) = if bytes[pos] == b'\\' {
        let mut lead = 0;
        while pos + lead < bytes.len() && bytes[pos + lead] == b'\\' && lead < 8 {
            lead += 1;
        }
        let unit = match lead {
            2 => 1,
            4 => 2,
            8 => 4,
            _ => return None,
        };
        (b'\\', unit, pos + lead)
    } else if bytes[pos] == b'/' && bytes[pos + 1] == b'/' {
        if pos + 2 < bytes.len() && bytes[pos + 2] == b'/' {
            return None;
        }
        (b'/', 1, pos + 2)
    } else {
        return None;
    };

    let consume_sep = |c: usize| -> Option<usize> {
        if c + sep_unit > bytes.len() {
            return None;
        }
        if bytes[c..c + sep_unit].iter().all(|&b| b == sep_byte)
            && (c + sep_unit == bytes.len() || bytes[c + sep_unit] != sep_byte)
        {
            Some(c + sep_unit)
        } else {
            None
        }
    };

    // Optional extended-length UNC prefix: `?\UNC\` or `.\UNC\` (backslash UNC only).
    if sep_byte == b'\\'
        && cursor < bytes.len()
        && matches!(bytes[cursor], b'?' | b'.')
        && let Some(after_q_sep) = consume_sep(cursor + 1)
    {
        let unc_len = "UNC".len();
        if after_q_sep + unc_len <= bytes.len()
            && bytes[after_q_sep..after_q_sep + unc_len].eq_ignore_ascii_case(b"UNC")
            && let Some(after_unc_sep) = consume_sep(after_q_sep + unc_len)
        {
            cursor = after_unc_sep;
        } else {
            // e.g. `\\?\D:\Users\...` — not a UNC path; let the drive-letter rule handle it.
            return None;
        }
    }

    // Hostname / IP segment: non-empty, valid segment, not `?`.
    let host_end = scan_path_segment_end(input, cursor);
    let host = &input[cursor..host_end];
    if !is_valid_segment(host) || host == "?" {
        return None;
    }
    cursor = consume_sep(host_end)?;

    // Either `Users<sep>` directly, or `<share><sep>Users<sep>` (e.g. `C$\Users\`).
    let users_len = "Users".len();
    if cursor + users_len <= bytes.len()
        && bytes[cursor..cursor + users_len].eq_ignore_ascii_case(b"Users")
        && let Some(user_start) = consume_sep(cursor + users_len)
    {
        return Some((user_start, sep_byte));
    }

    let share_end = scan_path_segment_end(input, cursor);
    let share = &input[cursor..share_end];
    if !is_valid_segment(share) {
        return None;
    }
    cursor = consume_sep(share_end)?;

    if cursor + users_len <= bytes.len()
        && bytes[cursor..cursor + users_len].eq_ignore_ascii_case(b"Users")
        && let Some(user_start) = consume_sep(cursor + users_len)
    {
        return Some((user_start, sep_byte));
    }

    None
}

/// Returns `true` when `index` is immediately preceded by an explicit user
/// key-value prefix such as `user=`, `username="`, `owner: `, or JSON
/// `"username": "`.
fn preceded_by_user_kv_prefix(input: &str, index: usize) -> bool {
    let bytes = input.as_bytes();
    let mut p = index;

    // Optional opening quote around the value.
    if p > 0 && matches!(bytes[p - 1], b'"' | b'\'') {
        p -= 1;
    }
    // Optional horizontal whitespace after `=` or `:`.
    while p > 0 && matches!(bytes[p - 1], b' ' | b'\t') {
        p -= 1;
    }
    // Required key-value delimiter.
    if p == 0 || !matches!(bytes[p - 1], b'=' | b':') {
        return false;
    }
    p -= 1;
    // Optional horizontal whitespace before `=` or `:`.
    while p > 0 && matches!(bytes[p - 1], b' ' | b'\t') {
        p -= 1;
    }
    // Optional closing quote on a JSON key (`"username": "..."`).
    if p > 0 && matches!(bytes[p - 1], b'"' | b'\'') {
        p -= 1;
    }

    let key_end = p;
    while p > 0 && (bytes[p - 1].is_ascii_alphanumeric() || matches!(bytes[p - 1], b'_' | b'-')) {
        p -= 1;
    }
    if p == key_end {
        return false;
    }
    let key = &input[p..key_end];
    USER_KV_KEYS.iter().any(|k| key.eq_ignore_ascii_case(k))
}

/// Stage 3: scrub remaining word-bounded occurrences of the current process's
/// OS username(s). Short (<4 chars) or common/log-keyword usernames are only
/// scrubbed in explicit identity contexts (`user=<name>`, `@<name>`, `<name>@`)
/// so normal log keywords (`INFO`, `WARN`, `user`, `root`, module paths) are
/// never corrupted.
fn scrub_runtime_usernames(input: &str, identity: &RuntimeIdentity) -> String {
    if identity.usernames.is_empty() {
        return input.to_string();
    }

    let mut current = input.to_string();
    for uname in &identity.usernames {
        let uname_bytes = uname.as_bytes();
        let uname_len = uname_bytes.len();
        if uname_len < 2 || current.len() < uname_len {
            continue;
        }
        let uname_lower = uname.to_ascii_lowercase();
        let allow_bare =
            uname_len >= 4 && !COMMON_NON_UNIQUE_USERNAMES.contains(&uname_lower.as_str());

        let mut out = String::with_capacity(current.len());
        let bytes = current.as_bytes();
        let mut i = 0;
        let mut changed = false;

        while i < bytes.len() {
            if i + uname_len <= bytes.len()
                && bytes[i..i + uname_len].eq_ignore_ascii_case(uname_bytes)
            {
                let end = i + uname_len;
                let left_ok = i == 0 || !is_word_char(bytes[i - 1]);
                let right_ok = end == bytes.len() || !is_word_char(bytes[end]);
                if left_ok && right_ok {
                    let at_context = (i > 0 && bytes[i - 1] == b'@')
                        || (end < bytes.len() && bytes[end] == b'@');
                    let kv_context = preceded_by_user_kv_prefix(&current, i);
                    if allow_bare || at_context || kv_context {
                        out.push_str("<redacted>");
                        i = end;
                        changed = true;
                        continue;
                    }
                }
            }
            let ch = current[i..].chars().next().expect("valid UTF-8 boundary");
            out.push(ch);
            i += ch.len_utf8();
        }

        if changed {
            current = out;
        }
    }

    current
}

/// Scrub a single support-bundle line for sensitive key=value fields, OS home
/// directory paths across all platforms, structured PHI, and the current
/// process's OS username(s).
fn scrub_log_line(line: &str, identity: &RuntimeIdentity) -> String {
    let lower = line.to_ascii_lowercase();
    let has_sensitive_kv = lower.contains("filename=")
        || lower.contains("patient_name=")
        || lower.contains("transcript=")
        || lower.contains("soap_note=");
    if has_sensitive_kv {
        return "[REDACTED_SENSITIVE_LOG_LINE]".to_string();
    }

    // Order is load-bearing:
    // 1. Runtime home paths (handles spaces and non-standard $HOME cleanly)
    // 2. Generic cross-platform paths (/Users, /home, C:\Users, /var/folders)
    // 3. Structured PHI redaction (redacts full emails like `drsmith@clinic.org`
    //    into `[EMAIL]` before username scrubbing could fragment them)
    // 4. Runtime OS username redaction (word-bounded, safe for short/common names)
    let after_home = scrub_runtime_home_paths(line, identity);
    let after_paths = scrub_generic_platform_paths(&after_home);
    let after_phi = AuditLogger::redact_for_log(&after_paths);
    scrub_runtime_usernames(&after_phi, identity)
}

/// Generate a PHI- and path-redacted support bundle from all log files in
/// `log_dir`.
///
/// Reads every regular `.log` file (sorted oldest-first by modified time),
/// concatenates them with basename-only `=== <filename> ===` separators,
/// prepends a bundle header with app version + timestamp (never embedding
/// `log_dir`), and runs every line through path, PHI, and username scrubbing.
pub fn export_support_bundle_inner(log_dir: &Path) -> AppResult<String> {
    let identity = RuntimeIdentity::from_env();
    export_support_bundle_inner_with_identity(log_dir, &identity)
}

fn export_support_bundle_inner_with_identity(
    log_dir: &Path,
    identity: &RuntimeIdentity,
) -> AppResult<String> {
    // 1. Collect all regular log files sorted by modified time (oldest first).
    // tracing-appender names files `ferri-scribe.log.2026-06-27` (prefix
    // + date), so we match filenames containing `.log` rather than checking
    // the final extension (which would be the date, not "log").
    // Use `symlink_metadata` so symlinks and subdirectories in `log_dir` are
    // never followed or read into the support bundle.
    let mut log_files: Vec<(std::time::SystemTime, std::path::PathBuf)> = Vec::new();
    let entries = std::fs::read_dir(log_dir)?;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_log = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.contains(".log"));
        if is_log
            && let Ok(meta) = std::fs::symlink_metadata(&path)
            && meta.file_type().is_file()
            && let Ok(modified) = meta.modified()
        {
            log_files.push((modified, path));
        }
    }

    if log_files.is_empty() {
        return Err(AppError::Other(
            "No log files found in the log directory.".into(),
        ));
    }

    log_files.sort_by_key(|(time, _)| *time);

    // 2. Concatenate with basename-only file separators (never embed `log_dir`).
    let mut bundle = String::new();
    bundle.push_str("FerriScribe Support Bundle\n");
    bundle.push_str(&format!("Version: {}\n", env!("CARGO_PKG_VERSION")));
    bundle.push_str(&format!(
        "Generated: {}\n",
        chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ")
    ));
    bundle.push_str(&format!("Log files: {}\n\n", log_files.len()));

    for (_, path) in &log_files {
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");
        bundle.push_str(&format!("=== {filename} ===\n"));
        match std::fs::read_to_string(path) {
            Ok(content) => bundle.push_str(&content),
            Err(e) => bundle.push_str(&format!(
                "[read error: {}]\n",
                crate::phi_safe_log::io_error_kind(&e)
            )),
        }
        bundle.push('\n');
    }

    // 3. Scrub every line for sensitive key=value fields, OS home directory
    //    paths, macOS per-user temp directories, structured PHI, and the
    //    current host's OS username.
    let mut scrubbed = String::with_capacity(bundle.len());
    for line in bundle.lines() {
        scrubbed.push_str(&scrub_log_line(line, identity));
        scrubbed.push('\n');
    }
    Ok(scrubbed)
}

/// Validate `file_path` via [`crate::commands::validate_user_path`], generate
/// the redacted support bundle from `log_dir`, and atomically write it to disk
/// via a private (`0o600` on Unix) sibling temp file + fsync + rename (with
/// RAII cleanup on failure and symlink rejection).
fn export_support_bundle_to_path(log_dir: &Path, file_path: &str) -> AppResult<()> {
    let validated_path = crate::commands::validate_user_path(file_path)?;
    let bundle = export_support_bundle_inner(log_dir)?;
    crate::commands::export::write_export_bytes_atomically(&validated_path, bundle.as_bytes())
}

/// Export all app logs as a PHI- and path-redacted plain-text file.
///
/// Reads every `.log` file from the log directory, concatenates them,
/// redacts OS usernames/home paths and PHI (phone numbers, SSNs, emails,
/// DOBs, MRNs, addresses), and atomically writes the result (`0o600` on Unix)
/// to `file_path`. The user chooses the path via a frontend save-file dialog.
#[tauri::command]
pub async fn export_support_bundle(file_path: String) -> AppResult<()> {
    let log_dir = crate::log_dir();

    // Same in-flight tracking as export_audio: the bundle is written via a
    // private sibling temporary file before atomic rename; coordinated quit
    // uses `_exit` (skipping Drop cleanup), so it refuses to terminate while
    // this export runs rather than leave an orphan temp file behind.
    let _export = crate::commands::quit::track_file_export();

    // Path validation, log reading, AND atomic file write all run on
    // spawn_blocking so none block the Tauri IPC thread (P1-20).
    tokio::task::spawn_blocking(move || export_support_bundle_to_path(&log_dir, &file_path))
        .await
        .map_err(crate::commands::join_err)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn temp_files_in(dir: &Path) -> Vec<std::path::PathBuf> {
        fs::read_dir(dir)
            .expect("read_dir")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".tmp"))
            })
            .collect()
    }

    #[test]
    fn bundle_includes_header_and_file_separators() {
        let dir = TempDir::new().unwrap();
        // tracing-appender names files `ferri-scribe.log.2026-06-27` (the
        // .log prefix + date suffix), so the test must use that pattern.
        fs::write(
            dir.path().join("ferri-scribe.log.2026-06-26"),
            "2026-06-26 INFO Old log entry\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("ferri-scribe.log.2026-06-27"),
            "2026-06-27 INFO New log entry\n",
        )
        .unwrap();

        let bundle = export_support_bundle_inner(dir.path()).unwrap();

        assert!(
            bundle.contains("FerriScribe Support Bundle"),
            "must have bundle header"
        );
        assert!(bundle.contains("=== "), "must have file separators");
        assert!(
            bundle.contains("Old log entry"),
            "must include older file content"
        );
        assert!(
            bundle.contains("New log entry"),
            "must include newer file content"
        );
    }

    #[test]
    fn bundle_redacts_phi() {
        let dir = TempDir::new().unwrap();
        let phi_line = "2026-06-27 INFO Called patient at (604) 555-0199\n";
        fs::write(dir.path().join("ferri-scribe.log.2026-06-27"), phi_line).unwrap();

        let bundle = export_support_bundle_inner(dir.path()).unwrap();

        assert!(
            !bundle.contains("(604) 555-0199"),
            "phone number must be redacted: got:\n{bundle}"
        );
    }

    #[test]
    fn bundle_errors_when_no_logs() {
        let dir = TempDir::new().unwrap();
        let result = export_support_bundle_inner(dir.path());
        assert!(result.is_err(), "empty directory should error");
    }

    #[test]
    fn scrubs_macos_home_and_private_users_paths_without_corrupting_urls() {
        let identity = RuntimeIdentity::default();
        let line = concat!(
            "2026-06-27T12:00:00Z INFO opened ",
            "/Users/dr.jane.doe/Library/Application Support/FerriScribe/db.sqlite ",
            "and /private/Users/dr.jane.doe/Desktop/scan.pdf ",
            "url=file:///Users/dr.jane.doe/doc.pdf ",
            "url2=file://localhost/Users/dr.jane.doe/doc2.pdf ",
            "api=https://example.com/users/profile"
        );
        let scrubbed = scrub_log_line(line, &identity);

        assert!(
            !scrubbed.contains("dr.jane.doe"),
            "macOS username must be scrubbed: {scrubbed}"
        );
        assert!(
            scrubbed
                .contains("/Users/<redacted>/Library/Application Support/FerriScribe/db.sqlite"),
            "macOS path structure should be preserved: {scrubbed}"
        );
        assert!(
            scrubbed.contains("/Users/<redacted>/Desktop/scan.pdf"),
            "/private/Users path must be scrubbed: {scrubbed}"
        );
        assert!(
            scrubbed.contains("file:///Users/<redacted>/doc.pdf"),
            "file:///Users URL must be scrubbed: {scrubbed}"
        );
        assert!(
            scrubbed.contains("file://localhost/Users/<redacted>/doc2.pdf"),
            "file://localhost/Users URL must be scrubbed: {scrubbed}"
        );
        assert!(
            scrubbed.contains("api=https://example.com/users/profile"),
            "unrelated HTTP URL path must not be corrupted: {scrubbed}"
        );
    }

    #[test]
    fn scrubs_linux_home_paths() {
        let identity = RuntimeIdentity::default();
        let line = concat!(
            "2026-06-27T12:00:00Z WARN failed reading ",
            "/home/clinician42/.local/share/com.ferriscribe.app/logs/ferri-scribe.log ",
            "and /home/dr_patel/Documents/notes.txt."
        );
        let scrubbed = scrub_log_line(line, &identity);

        assert!(
            !scrubbed.contains("clinician42") && !scrubbed.contains("dr_patel"),
            "Linux usernames must be scrubbed: {scrubbed}"
        );
        assert!(
            scrubbed.contains(
                "/home/<redacted>/.local/share/com.ferriscribe.app/logs/ferri-scribe.log"
            ),
            "Linux home path should be replaced cleanly: {scrubbed}"
        );
        assert!(
            scrubbed.contains("/home/<redacted>/Documents/notes.txt."),
            "second Linux path should be replaced cleanly: {scrubbed}"
        );
    }

    #[test]
    fn scrubs_windows_paths_raw_forward_slash_verbatim_and_json_escaped() {
        let identity = RuntimeIdentity::default();
        let lines = [
            (
                r"2026-06-27 INFO path=C:\Users\DrSmith\AppData\Local\FerriScribe\logs",
                r"C:\Users\<redacted>\AppData\Local\FerriScribe\logs",
            ),
            (
                "2026-06-27 INFO path=C:/Users/DrSmith/AppData/Local/FerriScribe/logs",
                "C:/Users/<redacted>/AppData/Local/FerriScribe/logs",
            ),
            (
                r#"{"path":"C:\\Users\\DrSmith\\AppData\\Local\\FerriScribe"}"#,
                r#"{"path":"C:\\Users\\<redacted>\\AppData\\Local\\FerriScribe"}"#,
            ),
            (
                r#"{"nested":"C:\\\\Users\\\\DrSmith\\\\Documents\\\\out.txt"}"#,
                r#"{"nested":"C:\\\\Users\\\\<redacted>\\\\Documents\\\\out.txt"}"#,
            ),
            (
                r"2026-06-27 WARN canonical=\\?\D:\Users\DrSmith\AppData\Local\visit.wav",
                r"\\?\D:\Users\<redacted>\AppData\Local\visit.wav",
            ),
        ];

        for (input, expected_fragment) in lines {
            let scrubbed = scrub_log_line(input, &identity);
            assert!(
                !scrubbed.contains("DrSmith"),
                "Windows username leaked in `{scrubbed}` from `{input}`"
            );
            assert!(
                scrubbed.contains(expected_fragment),
                "expected `{expected_fragment}` in `{scrubbed}`"
            );
        }
    }

    #[test]
    fn scrubs_macos_var_folders_temp_paths() {
        let identity = RuntimeIdentity::default();
        let line = concat!(
            "2026-06-27 INFO tmp=/var/folders/2b/9k4x7m1n0000gn/T/ocr-capture.png ",
            "cache=/private/var/folders/ab/cdef1234567890_xyz/C/com.ferriscribe/cache.bin"
        );
        let scrubbed = scrub_log_line(line, &identity);

        assert!(
            !scrubbed.contains("9k4x7m1n0000gn") && !scrubbed.contains("cdef1234567890_xyz"),
            "macOS per-user temp hash must be scrubbed: {scrubbed}"
        );
        assert!(
            scrubbed.contains("tmp=<temp_dir>/T/ocr-capture.png"),
            "expected <temp_dir> for /var/folders: {scrubbed}"
        );
        assert!(
            scrubbed.contains("cache=<temp_dir>/C/com.ferriscribe/cache.bin"),
            "expected <temp_dir> for /private/var/folders: {scrubbed}"
        );
    }

    #[test]
    fn scrubs_runtime_home_and_username_without_mangling_log_keywords() {
        // 1. Standard unique username + non-standard home + spaced home path.
        let identity = RuntimeIdentity::from_parts(
            &[
                "/opt/clinic/profiles/clinician42".to_string(),
                r"C:\Users\Jane Doe".to_string(),
                "/Users/Jane Doe".to_string(),
            ],
            &["clinician42".to_string()],
        );
        let dir = TempDir::new().unwrap();
        let log_content = concat!(
            "2026-06-27T14:32:01Z INFO rust_medical_assistant::commands::support: startup ok\n",
            "2026-06-27T14:32:02Z WARN host=clinician42-workstation home=/opt/clinic/profiles/clinician42/data\n",
            "2026-06-27T14:32:03Z INFO spaced=\"C:\\Users\\Jane Doe\\AppData\\Local\\FerriScribe\" url=file:///Users/Jane%20Doe/notes.txt\n",
            "2026-06-27T14:32:04Z INFO mail=clinician42@hospital.example.org owner=clinician42\n",
        );
        fs::write(dir.path().join("ferri-scribe.log.2026-06-27"), log_content).unwrap();

        let bundle = export_support_bundle_inner_with_identity(dir.path(), &identity).unwrap();
        assert!(
            !bundle.contains("clinician42"),
            "runtime username must not leak: {bundle}"
        );
        assert!(
            !bundle.contains("/opt/clinic/profiles"),
            "non-standard runtime home must not leak: {bundle}"
        );
        assert!(
            !bundle.contains("Jane Doe") && !bundle.contains("Jane%20Doe"),
            "spaced runtime home (raw or URL-encoded) must not leak: {bundle}"
        );
        assert!(
            bundle.contains("url=file:///Users/<redacted>/notes.txt"),
            "URL-encoded spaced runtime home should be scrubbed cleanly: {bundle}"
        );
        assert!(
            bundle.contains(
                "2026-06-27T14:32:01Z INFO rust_medical_assistant::commands::support: startup ok"
            ),
            "normal timestamps, log levels, and module paths must remain intact: {bundle}"
        );
        assert!(
            bundle.contains("home=<home>/data"),
            "non-standard home path should become <home>: {bundle}"
        );
        assert!(
            bundle.contains("mail=[EMAIL] owner=<redacted>"),
            "full email should stay [EMAIL] while bare username becomes <redacted>: {bundle}"
        );

        // 2. Short/common usernames (`root`, `user`, `info`, `jd`) must NOT mangle
        //    log levels or prose, while STILL being scrubbed in explicit user= / @ contexts
        //    and full home paths.
        let common_identity = RuntimeIdentity::from_parts(
            &["/Users/info".to_string(), "/home/jd".to_string()],
            &[
                "info".to_string(),
                "root".to_string(),
                "user".to_string(),
                "jd".to_string(),
            ],
        );
        let common_line = concat!(
            "2026-06-27T14:32:05Z INFO ferriscribe::app: user opened root menu ",
            "user=info username=\"root\" owner: jd host=jd@macbook ",
            "path=/Users/info/Library/Logs/app.log home=/home/jd/work"
        );
        let scrubbed_common = scrub_log_line(common_line, &common_identity);
        assert!(
            scrubbed_common
                .starts_with("2026-06-27T14:32:05Z INFO ferriscribe::app: user opened root menu "),
            "common/short usernames must not corrupt INFO, user, root, or module paths: {scrubbed_common}"
        );
        assert!(
            scrubbed_common.contains(
                "user=<redacted> username=\"<redacted>\" owner: <redacted> host=<redacted>@macbook"
            ),
            "short/common usernames must still be scrubbed in explicit KV and @ contexts: {scrubbed_common}"
        );
        assert!(
            scrubbed_common
                .contains("path=/Users/<redacted>/Library/Logs/app.log home=/home/<redacted>/work"),
            "full home paths for short/common usernames must always be scrubbed: {scrubbed_common}"
        );
    }

    #[test]
    fn scrubs_actual_process_runtime_home_and_user_from_env() {
        let dir = TempDir::new().unwrap();
        let actual_home = dirs::home_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| std::env::var("HOME").ok())
            .or_else(|| std::env::var("USERPROFILE").ok());
        let actual_user = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .or_else(|_| std::env::var("LOGNAME"))
            .ok();

        let mut sample = String::from("2026-06-27T09:00:00Z INFO ferriscribe::boot: started\n");
        if let Some(ref home) = actual_home {
            sample.push_str(&format!(
                "2026-06-27T09:00:01Z WARN data_dir={home}/ferriscribe\n"
            ));
        }
        if let Some(ref user) = actual_user
            && user.len() >= 2
        {
            sample.push_str(&format!(
                "2026-06-27T09:00:02Z WARN user={user} session={user}@localbox\n"
            ));
        }

        fs::write(dir.path().join("ferri-scribe.log.2026-06-27"), &sample).unwrap();
        let bundle = export_support_bundle_inner(dir.path()).unwrap();

        assert!(
            bundle.contains("2026-06-27T09:00:00Z INFO ferriscribe::boot: started"),
            "normal log line must be preserved: {bundle}"
        );
        if let Some(ref home) = actual_home {
            let trimmed = home.trim_end_matches(['/', '\\']);
            if trimmed.len() >= 3 {
                assert!(
                    !bundle.contains(trimmed),
                    "actual runtime home `{trimmed}` leaked in bundle:\n{bundle}"
                );
            }
        }
        if let Some(ref user) = actual_user
            && user.len() >= 2
        {
            assert!(
                !bundle.contains(&format!("user={user}")),
                "actual runtime user KV `{user}` leaked in bundle:\n{bundle}"
            );
            assert!(
                !bundle.contains(&format!("{user}@localbox")),
                "actual runtime user@host `{user}` leaked in bundle:\n{bundle}"
            );
        }
    }

    #[test]
    fn bundle_header_uses_basenames_only_and_never_embeds_log_dir() {
        let parent = TempDir::new().unwrap();
        let named_log_dir = parent.path().join("secret-clinic-username-dir");
        fs::create_dir_all(&named_log_dir).unwrap();
        fs::write(
            named_log_dir.join("ferri-scribe.log.2026-06-27"),
            "2026-06-27 INFO healthy\n",
        )
        .unwrap();

        let bundle = export_support_bundle_inner(&named_log_dir).unwrap();
        assert!(
            !bundle.contains("secret-clinic-username-dir"),
            "log_dir path must never appear in bundle header or separators:\n{bundle}"
        );
        assert!(
            bundle.contains("=== ferri-scribe.log.2026-06-27 ==="),
            "basename separator must be present:\n{bundle}"
        );

        // Non-UTF-8 log file emits a PHI-safe static io error kind without leaking paths.
        fs::write(
            named_log_dir.join("ferri-scribe.log.2026-06-28"),
            [0xff, 0xfe, 0x00],
        )
        .unwrap();
        let bundle_with_err = export_support_bundle_inner(&named_log_dir).unwrap();
        assert!(
            bundle_with_err.contains("[read error: invalid_data]"),
            "read errors must emit static io_error_kind:\n{bundle_with_err}"
        );
        assert!(
            !bundle_with_err.contains("secret-clinic-username-dir"),
            "read error must never leak log_dir path:\n{bundle_with_err}"
        );
    }

    #[test]
    fn scrubs_panic_backtraces_across_all_platforms() {
        let identity = RuntimeIdentity::from_parts(
            &["/Users/dr.alice".to_string()],
            &["dr.alice".to_string()],
        );
        let dir = TempDir::new().unwrap();
        let backtrace = concat!(
            "2026-06-27T15:00:00Z ERROR thread 'main' panicked at ",
            "/Users/dr.alice/.cargo/registry/src/foo/src/lib.rs:42:9\n",
            "   0: /home/bob_dev/src/ferriscribe/src-tauri/src/lib.rs:100\n",
            "   1: C:\\Users\\DrSmith\\projects\\ferriscribe\\src\\main.rs:17\n",
            "   2: /var/folders/2b/9k4x7m1n0000gn/T/scratch.rs:5\n",
        );
        fs::write(dir.path().join("ferri-scribe.log.2026-06-27"), backtrace).unwrap();

        let bundle = export_support_bundle_inner_with_identity(dir.path(), &identity).unwrap();
        for leaked in ["dr.alice", "bob_dev", "DrSmith", "9k4x7m1n0000gn"] {
            assert!(
                !bundle.contains(leaked),
                "backtrace leaked `{leaked}`:\n{bundle}"
            );
        }
        assert!(bundle.contains("/Users/<redacted>/.cargo/registry/src/foo/src/lib.rs:42:9"));
        assert!(bundle.contains("/home/<redacted>/src/ferriscribe/src-tauri/src/lib.rs:100"));
        assert!(bundle.contains(r"C:\Users\<redacted>\projects\ferriscribe\src\main.rs:17"));
        assert!(bundle.contains("<temp_dir>/T/scratch.rs:5"));
    }

    /// #139.3 regression: Stage 1b (`scrub_generic_platform_paths`) must scrub
    /// spaced OS usernames completely across Windows, macOS, and Linux — even
    /// when the username does not match the current process's runtime home —
    /// without corrupting normal sentences or HTTP URLs.
    #[test]
    fn scrubs_spaced_usernames_across_platforms_without_corrupting_sentences_or_urls() {
        let identity = RuntimeIdentity::default();

        let cases = [
            // Windows raw, alternate drive, forward-slash, dotted title, JSON-escaped, bare quoted
            (
                r"2026-06-27 INFO path=C:\Users\Jane Doe\AppData\Local\FerriScribe",
                r"2026-06-27 INFO path=C:\Users\<redacted>\AppData\Local\FerriScribe",
            ),
            (
                r"2026-06-27 WARN alt=D:\Users\Dr. Jane Doe\AppData\Local\visit.wav",
                r"2026-06-27 WARN alt=D:\Users\<redacted>\AppData\Local\visit.wav",
            ),
            (
                "2026-06-27 INFO fwd=C:/Users/Jane Doe/AppData/Local/FerriScribe",
                "2026-06-27 INFO fwd=C:/Users/<redacted>/AppData/Local/FerriScribe",
            ),
            (
                r#"{"path":"C:\\Users\\Jane Doe\\AppData\\Local\\FerriScribe"}"#,
                r#"{"path":"C:\\Users\\<redacted>\\AppData\\Local\\FerriScribe"}"#,
            ),
            (
                r#"{"home":"C:\\Users\\Jane Doe"}"#,
                r#"{"home":"C:\\Users\\<redacted>"}"#,
            ),
            (
                r#"2026-06-27 INFO verbatim="\\?\D:\Users\Jane Doe""#,
                r#"2026-06-27 INFO verbatim="\\?\D:\Users\<redacted>""#,
            ),
            // macOS unquoted, /private/Users, quoted with subpath, quoted bare home, file:// URL
            (
                "2026-06-27 INFO open /Users/Jane Doe/Library/Application Support/FerriScribe",
                "2026-06-27 INFO open /Users/<redacted>/Library/Application Support/FerriScribe",
            ),
            (
                "2026-06-27 INFO scan /private/Users/Dr Jane Doe/Desktop/scan.pdf",
                "2026-06-27 INFO scan /Users/<redacted>/Desktop/scan.pdf",
            ),
            (
                r#"2026-06-27 INFO file="/Users/Jane Doe/Documents/note.pdf""#,
                r#"2026-06-27 INFO file="/Users/<redacted>/Documents/note.pdf""#,
            ),
            (
                r#"2026-06-27 INFO home="/Users/Jane Doe""#,
                r#"2026-06-27 INFO home="/Users/<redacted>""#,
            ),
            (
                r#"2026-06-27 INFO url="file:///Users/Jane Doe""#,
                r#"2026-06-27 INFO url="file:///Users/<redacted>""#,
            ),
            // Linux unquoted and quoted spaced usernames
            (
                "2026-06-27 INFO cfg=/home/Jane Doe/.local/share/ferriscribe/config.json",
                "2026-06-27 INFO cfg=/home/<redacted>/.local/share/ferriscribe/config.json",
            ),
            (
                "2026-06-27 INFO home='/home/Jane Doe'",
                "2026-06-27 INFO home='/home/<redacted>'",
            ),
            // Multi-byte UTF-8 spaced username
            (
                "2026-06-27 INFO doc=/Users/José García/Documents/note.pdf",
                "2026-06-27 INFO doc=/Users/<redacted>/Documents/note.pdf",
            ),
            // Sentence / multi-path / URL preservation (no false-positive swallowing)
            (
                "2026-06-27 INFO opened /Users/alice and /Users/bob/Desktop",
                "2026-06-27 INFO opened /Users/<redacted> and /Users/<redacted>/Desktop",
            ),
            (
                "2026-06-27 INFO checked /Users/alice. See src/main.rs for details",
                "2026-06-27 INFO checked /Users/<redacted>. See src/main.rs for details",
            ),
            (
                "2026-06-27 INFO home=/Users/alice status=ok api=https://example.com/users/12345",
                "2026-06-27 INFO home=/Users/<redacted> status=ok api=https://example.com/users/12345",
            ),
            (
                r#"{"msg":"home is /Users/alice and ok"}"#,
                r#"{"msg":"home is /Users/<redacted> and ok"}"#,
            ),
        ];

        for (input, expected) in cases {
            let scrubbed = scrub_log_line(input, &identity);
            assert_eq!(
                scrubbed, expected,
                "spaced-username scrub mismatch for `{input}`"
            );
            // Idempotency check
            assert_eq!(
                scrub_log_line(&scrubbed, &identity),
                expected,
                "scrubbing must be idempotent for `{input}`"
            );
        }
    }

    /// #139.3 regression: Stage 1b must scrub Windows UNC paths (direct share,
    /// administrative drive share `C$`, extended `\\?\UNC\`, spaced usernames,
    /// JSON-escaped, and forward-slash UNC) without corrupting HTTP/HTTPS URLs.
    #[test]
    fn scrubs_windows_unc_paths_raw_extended_admin_share_and_json_escaped() {
        let identity = RuntimeIdentity::default();

        let cases = [
            (
                r"2026-06-27 INFO unc=\\fileserver\Users\DrSmith\AppData\Local\FerriScribe",
                r"2026-06-27 INFO unc=\\fileserver\Users\<redacted>\AppData\Local\FerriScribe",
            ),
            (
                r"2026-06-27 INFO unc=\\?\UNC\fileserver\Users\DrSmith\Documents\note.txt",
                r"2026-06-27 INFO unc=\\?\UNC\fileserver\Users\<redacted>\Documents\note.txt",
            ),
            (
                r"2026-06-27 INFO unc=\\fileserver\C$\Users\DrSmith\Documents\note.txt",
                r"2026-06-27 INFO unc=\\fileserver\C$\Users\<redacted>\Documents\note.txt",
            ),
            (
                r"2026-06-27 INFO unc=\\?\UNC\fileserver\C$\Users\Jane Doe\AppData\Local\app.log",
                r"2026-06-27 INFO unc=\\?\UNC\fileserver\C$\Users\<redacted>\AppData\Local\app.log",
            ),
            (
                r"2026-06-27 INFO unc=\\10.0.0.5\Users\Jane Doe\Desktop\visit.wav",
                r"2026-06-27 INFO unc=\\10.0.0.5\Users\<redacted>\Desktop\visit.wav",
            ),
            // JSON-escaped (2x backslashes -> 4 leading) and double-escaped (4x -> 8 leading)
            (
                r#"{"path":"\\\\fileserver\\Users\\DrSmith\\AppData\\Local"}"#,
                r#"{"path":"\\\\fileserver\\Users\\<redacted>\\AppData\\Local"}"#,
            ),
            (
                r#"{"path":"\\\\?\\UNC\\fileserver\\Users\\DrSmith\\Documents\\a.txt"}"#,
                r#"{"path":"\\\\?\\UNC\\fileserver\\Users\\<redacted>\\Documents\\a.txt"}"#,
            ),
            (
                r#"{"path":"\\\\fileserver\\C$\\Users\\Jane Doe\\Documents\\a.txt"}"#,
                r#"{"path":"\\\\fileserver\\C$\\Users\\<redacted>\\Documents\\a.txt"}"#,
            ),
            (
                r#"{"home":"\\\\fileserver\\Users\\Jane Doe"}"#,
                r#"{"home":"\\\\fileserver\\Users\\<redacted>"}"#,
            ),
            (
                r#"{"nested":"\\\\\\\\fileserver\\\\Users\\\\DrSmith\\\\Documents\\\\a.txt"}"#,
                r#"{"nested":"\\\\\\\\fileserver\\\\Users\\\\<redacted>\\\\Documents\\\\a.txt"}"#,
            ),
            // Forward-slash UNC
            (
                "2026-06-27 INFO unc=//fileserver/Users/DrSmith/Documents/a.txt",
                "2026-06-27 INFO unc=//fileserver/Users/<redacted>/Documents/a.txt",
            ),
            (
                "2026-06-27 INFO unc=//fileserver/C$/Users/Jane Doe/Documents/a.txt",
                "2026-06-27 INFO unc=//fileserver/C$/Users/<redacted>/Documents/a.txt",
            ),
            // HTTP/HTTPS URLs with `/Users/` must remain completely untouched
            (
                "2026-06-27 INFO api=https://fileserver/Users/DrSmith/profile",
                "2026-06-27 INFO api=https://fileserver/Users/DrSmith/profile",
            ),
        ];

        for (input, expected) in cases {
            let scrubbed = scrub_log_line(input, &identity);
            assert_eq!(scrubbed, expected, "UNC scrub mismatch for `{input}`");
            assert_eq!(
                scrub_log_line(&scrubbed, &identity),
                expected,
                "UNC scrubbing must be idempotent for `{input}`"
            );
        }
    }

    #[test]
    fn export_support_bundle_atomic_write_and_failure_preservation_cross_platform() {
        let log_dir = TempDir::new().unwrap();
        fs::write(
            log_dir.path().join("ferri-scribe.log.2026-06-27"),
            "2026-06-27 INFO path=/home/clinician42/notes.txt\n",
        )
        .unwrap();

        let out_dir = TempDir::new().unwrap();
        let dest = out_dir.path().join("bundle.txt");
        export_support_bundle_to_path(log_dir.path(), &dest.to_string_lossy())
            .expect("initial export should succeed");
        let body = fs::read_to_string(&dest).unwrap();
        assert!(body.contains("/home/<redacted>/notes.txt"));
        assert!(!body.contains("clinician42"));
        assert!(temp_files_in(out_dir.path()).is_empty());

        // Overwrite existing file cleanly with zero .tmp leftovers.
        export_support_bundle_to_path(log_dir.path(), &dest.to_string_lossy())
            .expect("atomic overwrite should succeed");
        assert!(temp_files_in(out_dir.path()).is_empty());

        // Failure on empty log dir preserves existing destination untouched.
        let sentinel = "EXISTING_CROSS_PLATFORM_BUNDLE";
        fs::write(&dest, sentinel).unwrap();
        let empty = TempDir::new().unwrap();
        assert!(export_support_bundle_to_path(empty.path(), &dest.to_string_lossy()).is_err());
        assert_eq!(fs::read_to_string(&dest).unwrap(), sentinel);
        assert!(temp_files_in(out_dir.path()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn bundle_skips_symlinks_in_log_dir() {
        let secret_dir = TempDir::new().unwrap();
        let secret_file = secret_dir.path().join("secret.txt");
        fs::write(&secret_file, "TOP_SECRET_EXTERNAL_CONTENT\n").unwrap();

        let log_dir = TempDir::new().unwrap();
        fs::write(
            log_dir.path().join("ferri-scribe.log.2026-06-27"),
            "2026-06-27 INFO regular log\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&secret_file, log_dir.path().join("evil.log")).unwrap();

        let bundle = export_support_bundle_inner(log_dir.path()).unwrap();
        assert!(bundle.contains("regular log"));
        assert!(
            !bundle.contains("TOP_SECRET_EXTERNAL_CONTENT"),
            "symlinks inside log_dir must not be read into support bundle:\n{bundle}"
        );
    }

    /// P1-20 regression + atomic 0o600 export check: support bundle export must
    /// enforce `validate_user_path`, write atomically with owner-only `0o600`
    /// permissions on Unix, leave zero `.tmp` leftovers, reject symlinks without
    /// modifying targets, and preserve existing destinations on failure.
    #[cfg(unix)]
    #[test]
    fn export_support_bundle_validates_path_writes_atomic_0600_and_preserves_dest_on_failure() {
        use std::os::unix::fs::PermissionsExt;

        let log_dir = TempDir::new().unwrap();
        fs::write(
            log_dir.path().join("ferri-scribe.log.2026-06-27"),
            "2026-06-27 INFO path=/Users/dr.jane.doe/Documents/visit.wav\n",
        )
        .unwrap();

        assert!(
            export_support_bundle_to_path(log_dir.path(), "relative/bundle.txt").is_err(),
            "relative path must be rejected"
        );
        assert!(
            export_support_bundle_to_path(log_dir.path(), "/etc/ferriscribe-bundle.txt").is_err(),
            "system path must be rejected"
        );

        let out_dir = tempfile::tempdir_in("/tmp").unwrap();
        let bashrc = out_dir.path().join(".bashrc");
        assert!(
            export_support_bundle_to_path(log_dir.path(), &bashrc.to_string_lossy()).is_err(),
            "blocked dotfile must be rejected"
        );

        // Dangling symlink must be rejected.
        let dangling = out_dir.path().join("dangling.txt");
        std::os::unix::fs::symlink("/etc/ferriscribe_dangling_bundle", &dangling).unwrap();
        assert!(
            export_support_bundle_to_path(log_dir.path(), &dangling.to_string_lossy()).is_err(),
            "dangling symlink must be rejected"
        );

        // Symlink to an existing file must be rejected without touching the target.
        let victim = out_dir.path().join("victim.txt");
        fs::write(&victim, b"PRECIOUS_EXISTING_DATA").unwrap();
        let live_link = out_dir.path().join("live-link.txt");
        std::os::unix::fs::symlink(&victim, &live_link).unwrap();
        assert!(
            export_support_bundle_to_path(log_dir.path(), &live_link.to_string_lossy()).is_err(),
            "symlink to existing file must be rejected"
        );
        assert_eq!(fs::read(&victim).unwrap(), b"PRECIOUS_EXISTING_DATA");

        // Directory destination must be rejected with zero temp files left behind.
        assert!(
            export_support_bundle_to_path(log_dir.path(), &out_dir.path().to_string_lossy())
                .is_err(),
            "directory destination must be rejected"
        );
        assert!(temp_files_in(out_dir.path()).is_empty());

        // Valid user path writes atomically with 0o600 permissions and scrubs paths.
        let good = out_dir.path().join("support-bundle.txt");
        export_support_bundle_to_path(log_dir.path(), &good.to_string_lossy())
            .expect("valid user path should succeed");
        let mode = fs::symlink_metadata(&good)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "support bundle must be owner-only 0o600");
        assert!(
            temp_files_in(out_dir.path()).is_empty(),
            "no .tmp leftovers after successful export"
        );
        let written = fs::read_to_string(&good).unwrap();
        assert!(written.contains("FerriScribe Support Bundle"));
        assert!(!written.contains("dr.jane.doe"));
        assert!(written.contains("/Users/<redacted>/Documents/visit.wav"));

        // Failure (empty log dir) must preserve existing destination untouched.
        let sentinel = "EXISTING_BUNDLE_MUST_REMAIN_INTACT";
        fs::write(&good, sentinel).unwrap();
        let empty_log_dir = TempDir::new().unwrap();
        assert!(
            export_support_bundle_to_path(empty_log_dir.path(), &good.to_string_lossy()).is_err(),
            "empty log_dir must error"
        );
        assert_eq!(
            fs::read_to_string(&good).unwrap(),
            sentinel,
            "existing destination must remain intact on bundle generation failure"
        );
        assert!(temp_files_in(out_dir.path()).is_empty());

        // Failure during atomic temp creation (read-only parent dir, when non-root)
        // must also preserve existing destination untouched with zero .tmp leftovers.
        // SAFETY: `geteuid(2)` is always safe.
        if unsafe { libc::geteuid() } != 0 {
            let ro_dir = tempfile::tempdir_in("/tmp").unwrap();
            let existing = ro_dir.path().join("existing.txt");
            fs::write(&existing, sentinel).unwrap();
            fs::set_permissions(ro_dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
            let res = export_support_bundle_to_path(log_dir.path(), &existing.to_string_lossy());
            // Restore perms before assertions so TempDir cleanup always succeeds.
            fs::set_permissions(ro_dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
            assert!(res.is_err(), "write to read-only dir must fail");
            assert_eq!(
                fs::read_to_string(&existing).unwrap(),
                sentinel,
                "existing destination must remain intact when atomic write fails"
            );
            assert!(temp_files_in(ro_dir.path()).is_empty());
        }
    }
}
