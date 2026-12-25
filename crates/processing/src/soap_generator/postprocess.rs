//! Post-processing pipeline applied to AI output: strip markdown markers and
//! ensure section headers are separated by blank lines.
//!
//! Two-stage cleanup:
//!
//! 1. **`clean_text`** — unwraps fenced code blocks (dropping fence delimiter
//!    lines while keeping inner text), strips inline code, markdown headings
//!    (`##`), bold/italic markers (`**`, `*`, `__`, `_`), and citation markers
//!    (`[1]`, `[2]`).
//! 2. **`format_soap_paragraphs`** — ensures each SOAP section header
//!    (Subjective, Objective, Assessment, Plan, etc.) appears on its own line
//!    preceded by a blank line, splits concatenated bullet points, and handles
//!    headers that appear mid-line.
//!
//! The combined pipeline is exposed via [`postprocess_soap`].

use regex::Regex;
use serde::Serialize;
use std::sync::LazyLock;

static INLINE_CODE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`([^`\n]+)`").unwrap());
static MARKDOWN_HEADING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*#+\s*").unwrap());
static BOLD_STAR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*(.*?)\*\*").unwrap());
static BOLD_UNDER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"__(.*?)__").unwrap());
static ITALIC_STAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\*([^\s*\n](?:[^*\n]*[^\s*\n])?)\*").unwrap());
static ITALIC_UNDER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b_([^_]+?)_\b").unwrap());
static CITATION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\[\d+\])+").unwrap());

struct SectionHeaderMatcher {
    is_icd: bool,
    mid_colon: Regex,
    mid_colon_after_punct: Regex,
    end_anchor: Regex,
    end_anchor_after_punct: Regex,
    header_bullet: Regex,
}

/// Build a case-sensitive regex matching only capitalized / Title Case /
/// ALL-CAPS header forms of `header` (never all-lowercase prose words such as
/// `"plan"`, `"follow-up"`, or `"assessment"`).
fn header_case_pattern(header: &str) -> String {
    let all_caps = regex::escape(&header.to_ascii_uppercase());
    if let Some(rest) = header.strip_prefix("icd") {
        let mut title = String::from("ICD");
        let mut at_word_start = false;
        for ch in rest.chars() {
            if ch.is_ascii_alphabetic() {
                if at_word_start {
                    let up = ch.to_ascii_uppercase();
                    let lo = ch.to_ascii_lowercase();
                    title.push_str(&format!("[{up}{lo}]"));
                } else {
                    title.push(ch);
                }
                at_word_start = false;
            } else {
                title.push_str(&regex::escape(&ch.to_string()));
                at_word_start = ch == ' ' || ch == '-';
            }
        }
        format!("(?:{title}|{all_caps})")
    } else {
        let mut title = String::new();
        let mut first_word = true;
        let mut at_word_start = true;
        for ch in header.chars() {
            if ch.is_ascii_alphabetic() {
                if at_word_start {
                    if first_word {
                        title.push(ch.to_ascii_uppercase());
                    } else {
                        let up = ch.to_ascii_uppercase();
                        let lo = ch.to_ascii_lowercase();
                        title.push_str(&format!("[{up}{lo}]"));
                    }
                    first_word = false;
                    at_word_start = false;
                } else {
                    title.push(ch);
                }
            } else {
                title.push_str(&regex::escape(&ch.to_string()));
                at_word_start = ch == ' ' || ch == '-';
            }
        }
        format!("(?:{title}|{all_caps})")
    }
}

/// Precomputed per-header regex matchers. One entry per `SECTION_HEADERS`,
/// same order.
///
/// Matches ONLY capitalized / ALL-CAPS header forms (not lowercase prose like
/// `"management plan"`, `"for follow-up"`, `"for assessment"`, `"Treatment plan:"`).
/// On bulleted lines, non-ICD headers only split mid-line when preceded by
/// sentence-ending punctuation (`[.!?]`), so sub-labels like
/// `"- Treatment Plan: continue metformin"` stay intact while mid-line ICD code
/// lines (`"- Exam ok ICD-9 Code: v70.0"`) are still promoted for extraction.
static SECTION_HEADER_RES: LazyLock<Vec<SectionHeaderMatcher>> = LazyLock::new(|| {
    SECTION_HEADERS
        .iter()
        .map(|header| {
            let pat = header_case_pattern(header);
            SectionHeaderMatcher {
                is_icd: header.starts_with("icd"),
                mid_colon: Regex::new(&format!(r"([^\s\-*+•])[ \t]+({pat}:)")).unwrap(),
                mid_colon_after_punct: Regex::new(&format!(r"([.!?])[ \t]+({pat}:)")).unwrap(),
                end_anchor: Regex::new(&format!(r"(?m)([^\s\-*+•])[ \t]+({pat})[ \t]*$")).unwrap(),
                end_anchor_after_punct: Regex::new(&format!(r"(?m)([.!?])[ \t]+({pat})[ \t]*$"))
                    .unwrap(),
                header_bullet: Regex::new(&format!(r"(?m)^[ \t]*({pat}:)[ \t]*(- )")).unwrap(),
            }
        })
        .collect()
});

static BULLET_SPLIT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" (- [A-Z])").unwrap());

/// SOAP section headers (lowercase) that should be separated by blank lines.
const SECTION_HEADERS: &[&str] = &[
    "icd-11 codes",
    "icd-11 code",
    "icd-9 codes",
    "icd-9 code",
    "icd-10 codes",
    "icd-10 code",
    "icd codes",
    "icd code",
    "subjective",
    "objective",
    "assessment",
    "differential diagnosis",
    "plan",
    "follow up",
    "follow-up",
    "clinical synopsis",
];

/// Line-oriented fenced code block unwrapper (#86.5).
///
/// Drops opening and closing backtick fence delimiter lines (length `N >= 3`)
/// while preserving all inner clinical content. Handles:
/// - Mid-line `` ``` `` inside a fenced block (closing fences must match
///   `^[ \t]*`{N,}[ \t\r]*$`, never mid-line backticks)
/// - Nested / 4+-backtick outer fences (unwraps iteratively so an outer
///   ```` ````markdown ```` block closes only on `>= 4` backticks, and any
///   inner ```` ``` ```` block is then cleanly unwrapped on the next pass)
/// - Single-line fences (```` ```code``` ````)
/// - `max_tokens`-truncated unclosed fences (unwraps through EOF)
fn unwrap_fenced_code_blocks(text: &str) -> String {
    fn unwrap_once(input: &str) -> (String, bool) {
        let mut out: Vec<&str> = Vec::new();
        let mut open_fence: Option<usize> = None;
        let mut changed = false;

        for raw_line in input.split('\n') {
            let line_no_cr = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let trimmed_start = line_no_cr.trim_start_matches([' ', '\t']);
            let leading_ticks = trimmed_start.bytes().take_while(|&b| b == b'`').count();

            if let Some(fence_len) = open_fence {
                if leading_ticks >= fence_len
                    && trimmed_start[leading_ticks..]
                        .bytes()
                        .all(|b| b == b' ' || b == b'\t')
                {
                    open_fence = None;
                    continue;
                }
                out.push(raw_line);
            } else if leading_ticks >= 3 {
                let after_open = &trimmed_start[leading_ticks..];
                let after_open_trimmed = after_open.trim_end_matches([' ', '\t']);
                let trailing_ticks = after_open_trimmed
                    .bytes()
                    .rev()
                    .take_while(|&b| b == b'`')
                    .count();

                // Single-line fence: `^[ \t]*`{N}[^`]*`{N}[ \t\r]*$`
                if trailing_ticks == leading_ticks && after_open_trimmed.len() >= leading_ticks {
                    let inner = &after_open_trimmed[..after_open_trimmed.len() - leading_ticks];
                    if !inner.contains('`') {
                        changed = true;
                        if !inner.is_empty() {
                            out.push(inner);
                        }
                        continue;
                    }
                }

                // Multi-line fence opener: info string after opening backticks
                // cannot contain backticks (CommonMark §4.5).
                if !after_open.contains('`') {
                    open_fence = Some(leading_ticks);
                    changed = true;
                    continue;
                }

                out.push(raw_line);
            } else {
                out.push(raw_line);
            }
        }

        if !changed {
            return (input.to_string(), false);
        }
        (out.join("\n"), true)
    }

    let mut current = text.to_string();
    loop {
        let (next, changed) = unwrap_once(&current);
        current = next;
        if !changed {
            return current;
        }
    }
}

/// Remove markdown formatting and citation markers from AI output.
///
/// `pub(crate)` so the anti-drift contract suite in [`crate::markdown`]
/// can pin its behavior alongside `document_generator::strip_markdown`.
pub(crate) fn clean_text(text: &str) -> String {
    let mut result = unwrap_fenced_code_blocks(text);
    result = INLINE_CODE_RE.replace_all(&result, "$1").into_owned();
    result = MARKDOWN_HEADING_RE.replace_all(&result, "").into_owned();
    result = BOLD_STAR_RE.replace_all(&result, "$1").into_owned();
    result = BOLD_UNDER_RE.replace_all(&result, "$1").into_owned();
    result = ITALIC_STAR_RE.replace_all(&result, "$1").into_owned();
    result = ITALIC_UNDER_RE.replace_all(&result, "$1").into_owned();
    result = CITATION_RE.replace_all(&result, "").into_owned();
    result.trim().to_string()
}

/// Ensure proper paragraph separation between SOAP note sections.
///
/// - Splits section headers that appear mid-line onto their own line
/// - Ensures a blank line before each major section header
/// - Splits concatenated bullet points onto separate lines
fn format_soap_paragraphs(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");

    // Handle section headers that appear mid-line — split them onto their own
    // line while preserving bulleted/lowercase clinical prose.
    let mut split_lines: Vec<String> = Vec::new();
    for raw_line in normalized.split('\n') {
        let is_bullet_line = raw_line
            .trim_start()
            .starts_with(['-', '*', '+', '\u{2022}']);
        let mut line_buf = raw_line.to_string();
        for matcher in SECTION_HEADER_RES.iter() {
            if !is_bullet_line || matcher.is_icd {
                line_buf = matcher
                    .mid_colon
                    .replace_all(&line_buf, "$1\n$2")
                    .into_owned();
                line_buf = matcher
                    .end_anchor
                    .replace_all(&line_buf, "$1\n$2")
                    .into_owned();
            } else {
                line_buf = matcher
                    .mid_colon_after_punct
                    .replace_all(&line_buf, "$1\n$2")
                    .into_owned();
                line_buf = matcher
                    .end_anchor_after_punct
                    .replace_all(&line_buf, "$1\n$2")
                    .into_owned();
            }
            line_buf = matcher
                .header_bullet
                .replace_all(&line_buf, "$1\n$2")
                .into_owned();
        }
        split_lines.push(line_buf);
    }

    let mut result = split_lines.join("\n");

    // Split concatenated bullet points: " - Text" where preceded by content
    result = BULLET_SPLIT_RE.replace_all(&result, "\n$1").into_owned();

    // Now ensure blank lines before each section header
    let lines: Vec<&str> = result.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + 20);

    for (i, line) in lines.iter().enumerate() {
        let stripped = line.trim();
        let is_bullet = stripped.starts_with(['-', '\u{2022}', '*', '+']);
        let starts_upper = stripped
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_uppercase);
        let is_header = if !is_bullet && starts_upper {
            let lower = stripped.to_lowercase();
            SECTION_HEADERS.iter().any(|h| {
                if let Some(rest) = lower.strip_prefix(h) {
                    if h.starts_with("icd") {
                        rest.is_empty() || rest.starts_with(':') || rest.starts_with(' ')
                    } else {
                        let rest_trimmed = rest.trim_start();
                        rest_trimmed.is_empty() || rest_trimmed.starts_with(':')
                    }
                } else {
                    false
                }
            })
        } else {
            false
        };

        // Insert blank line before header if previous line isn't blank
        if is_header
            && i > 0
            && let Some(last) = out.last()
            && !last.trim().is_empty()
        {
            out.push(String::new());
        }

        out.push(line.to_string());
    }

    out.join("\n")
}

/// Full post-processing pipeline: clean markdown, extract ICD codes, format
/// paragraphs.
///
/// Applies `clean_text` (unwrap fenced code blocks, strip bold/italic markers, citation
/// markers, markdown headings), then [`extract_icd_codes`], then
/// `format_soap_paragraphs` (ensure blank lines before section headers,
/// split mid-line headers, split concatenated bullets).
///
/// # Why extraction runs twice
///
/// Codes are extracted BEFORE `format_soap_paragraphs` so the bullet
/// splitter (`" - Capitalized"` → newline) cannot tear a hyphen-separated
/// code line (`ICD-9 Code: 719.43 - Pain in ankle`) in two — extracting
/// only after formatting would lose the description and strand an orphan
/// `- Pain in ankle` bullet in the stored note. A second extraction pass
/// AFTER formatting then catches codes the model emitted mid-line: the
/// mid-line header split only promotes them onto their own line during
/// formatting. Captures from both passes are deduplicated by code, under
/// the same first-occurrence-wins rule [`extract_icd_codes`] applies
/// within a single pass (a code legitimately captured twice — once from a
/// standalone line in pass 1, once from a mid-line/bulleted occurrence
/// promoted by the formatter in pass 2 — must not be emitted twice into
/// `metadata.icd_codes`).
///
/// This is the final transformation step before the generated SOAP note is
/// persisted and displayed to the user; the returned codes go to
/// `recordings.metadata["icd_codes"]`.
pub fn postprocess_soap(raw: &str) -> (String, Vec<ExtractedIcdCode>) {
    let cleaned = clean_text(raw);
    let (stripped, mut codes) = extract_icd_codes(&cleaned);
    let formatted = format_soap_paragraphs(&stripped);
    let (note, late_codes) = extract_icd_codes(&formatted);
    for late in late_codes {
        match codes
            .iter_mut()
            .find(|c| c.code.eq_ignore_ascii_case(&late.code) && c.kind == late.kind)
        {
            Some(existing) => {
                if existing.description.is_none() {
                    existing.description = late.description;
                }
            }
            None => codes.push(late),
        }
    }
    (note, codes)
}

// ─── ICD code extraction ────────────────────────────────────────────────────

/// One ICD billing code captured from a generated SOAP note.
///
/// Serialized into `recordings.metadata["icd_codes"]` — the frontend's
/// billing-code list renders from there, keeping the note body itself
/// free of code lines (cleaner to read, copy, and export).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ExtractedIcdCode {
    /// Bare code as the model emitted it (e.g. "847.2", "V70.0", "Z00.00").
    pub code: String,
    /// Model-written title from the note's " — <description>" suffix,
    /// when the line carried one.
    pub description: Option<String>,
    /// Which ICD revision the note carried the code as.
    pub kind: IcdKind,
}

/// ICD revision a note's code line was tagged with.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum IcdKind {
    Icd9,
    Icd10,
    Icd11,
}

/// Matches a line beginning with an optional bullet/list prefix (`- `, `* `,
/// `+ `, `• `, `1. `, `1) `) followed by an ICD-9 / ICD-10 / ICD-11 label
/// (`ICD-9:`, `ICD9`, `ICD-10 Code:`, `ICD-11 Codes:`, etc.) and a non-empty payload.
/// Mirrors the frontend extractor's tolerance (`src/lib/icd.ts`).
static ICD_LINE_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^[ \t]*(?:(?:[-*+•]|[0-9]+[.)])[ \t]*)?ICD[-\s]?(?P<ver>9|10|11)(?:\s+Codes?)?[\s:—–-]+(?P<rest>.+?)[ \t\r]*$",
    )
    .unwrap()
});

/// Matches one code item's code token (alphanumeric, `.`, `&`, `/`) followed by
/// an optional description delimited by an em/en-dash (`—`/`–`), whitespace-preceded
/// ASCII hyphen (` -`), colon (`:` not immediately followed by a digit, so ratios
/// like `2:1` / `100:1` never match), or outer parentheses (`(...)`). Version-specific
/// code validity is checked by [`normalize_and_validate_token`] so stray prose and
/// malformed tokens never match.
static ICD_SINGLE_ITEM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?P<code>[A-Z0-9][A-Z0-9.&/]*)(?:(?:[ \t]*[—–]|[ \t]+-)[ \t]*(?P<dash_desc>.*)|[ \t]*:(?:[ \t]+(?P<colon_desc>.*)|(?P<colon_tight_desc>[^0-9 \t].*))?|[ \t]*\((?P<paren_desc>[^)]*)\))?$",
    )
    .unwrap()
});

/// ICD-9 bare code token shape matching all 7,122 BC MSP ICD-9 codes:
/// 3-digit numeric (`401`, `847.2`, `719.43`), `V`/`E` + 2–3 digits (`V70.0`,
/// `E01`, `E880.9`), or 2-digit + alpha (`01A`–`66B`). Rejects 1- and 2-digit
/// prose numbers (`1`, `2`, `38.5`).
static ICD9_CODE_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\d{3}(?:\.\d{1,2})?|[VE]\d{2,3}(?:\.\d{1,2})?|\d{2}[A-Z])$").unwrap()
});

/// Validate and canonicalize a single candidate code token for `kind`.
fn normalize_and_validate_token(kind: IcdKind, raw: &str) -> Option<String> {
    let upper = raw.trim().to_ascii_uppercase();
    match kind {
        IcdKind::Icd9 => {
            if !upper.contains(['&', '/']) && ICD9_CODE_TOKEN_RE.is_match(&upper) {
                Some(upper)
            } else {
                None
            }
        }
        IcdKind::Icd10 => {
            if upper.contains(['&', '/']) {
                return None;
            }
            let normalized = medical_core::icd::normalize_icd10_code(&upper);
            if medical_core::icd::is_valid_icd10_syntax(&normalized) {
                Some(normalized)
            } else {
                None
            }
        }
        IcdKind::Icd11 => {
            if medical_core::icd::is_valid_icd11_cluster_syntax(&upper) {
                Some(upper)
            } else {
                None
            }
        }
    }
}

/// Returns `true` if `after` (trimmed start) opens with a valid code token for
/// `kind` immediately followed by end-of-string or a valid delimiter.
fn starts_with_next_code_item(kind: IcdKind, after: &str) -> bool {
    let Some(token_end) = after
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '&' | '/')))
        .or(Some(after.len()))
    else {
        return false;
    };
    if token_end == 0 {
        return false;
    }
    let token = &after[..token_end];
    if normalize_and_validate_token(kind, token).is_none() {
        return false;
    }
    let rest = &after[token_end..];
    let tail = rest.trim_start_matches([' ', '\t']);
    let had_ws = tail.len() < rest.len();
    if tail.is_empty() || tail.starts_with([',', ';', '—', '–', '(']) {
        return true;
    }
    if tail.starts_with('-') {
        // ASCII hyphen must be preceded by whitespace so numeric ranges and
        // hyphenated modifiers ("1-2 weeks", "140-150 mmHg", "300-mg") inside
        // descriptions are never split as separate code items.
        return had_ws;
    }
    if let Some(after_colon) = tail.strip_prefix(':') {
        // Disallow tight `digit:digit` ratios ("2:1 conduction", "100:1 ratio")
        // while still accepting `"401.9: Essential hypertension"`.
        return after_colon.is_empty()
            || after_colon.starts_with([' ', '\t'])
            || !after_colon.as_bytes()[0].is_ascii_digit();
    }
    false
}

/// Split a multi-code payload at commas/semicolons that lie outside
/// parentheses and are immediately followed by another valid code item.
fn split_icd_items(kind: IcdKind, rest: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut paren_depth: usize = 0;
    for (idx, ch) in rest.char_indices() {
        match ch {
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            ',' | ';' if paren_depth == 0 => {
                let after = rest[idx + ch.len_utf8()..].trim_start();
                if starts_with_next_code_item(kind, after) {
                    parts.push(rest[start..idx].trim());
                    start = idx + ch.len_utf8();
                }
            }
            _ => {}
        }
    }
    parts.push(rest[start..].trim());
    parts
}

/// Parse one SOAP line into one or more canonical [`ExtractedIcdCode`] items,
/// or `None` if the line is regular prose rather than an ICD code line.
fn parse_icd_line(line: &str) -> Option<Vec<ExtractedIcdCode>> {
    let caps = ICD_LINE_PREFIX_RE.captures(line)?;
    let kind = match &caps["ver"] {
        "11" => IcdKind::Icd11,
        "10" => IcdKind::Icd10,
        _ => IcdKind::Icd9,
    };
    let rest = caps["rest"].trim();
    let items = split_icd_items(kind, rest);
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let item_caps = ICD_SINGLE_ITEM_RE.captures(item)?;
        let code = normalize_and_validate_token(kind, &item_caps["code"])?;
        let description = item_caps
            .name("dash_desc")
            .or_else(|| item_caps.name("colon_desc"))
            .or_else(|| item_caps.name("colon_tight_desc"))
            .or_else(|| item_caps.name("paren_desc"))
            .map(|d| d.as_str().trim().to_string())
            .filter(|d| !d.is_empty());
        parsed.push(ExtractedIcdCode {
            code,
            description,
            kind,
        });
    }
    if parsed.is_empty() {
        None
    } else {
        Some(parsed)
    }
}

/// Extract the per-line ICD codes from a generated SOAP note and return
/// the note with those lines removed.
///
/// The stored note carries no code lines — billing codes live in
/// `recordings.metadata["icd_codes"]` and render in the UI's
/// billing-code list. Removal also collapses the blank-line runs the
/// stripped block leaves behind and trims leading/trailing blanks. A
/// note with no matching lines is returned byte-for-byte unchanged.
pub fn extract_icd_codes(note: &str) -> (String, Vec<ExtractedIcdCode>) {
    let mut codes: Vec<ExtractedIcdCode> = Vec::new();
    let mut kept: Vec<&str> = Vec::new();
    let mut matched_any = false;

    for line in note.split('\n') {
        if let Some(items) = parse_icd_line(line) {
            matched_any = true;
            for item in items {
                // Deduplicate case-insensitively by (code, kind) so e.g.
                // `v70.0` and `V70.0` collapse while an ICD-9 and ICD-10
                // entry in `both` mode stay distinct. First occurrence wins,
                // adopting a later duplicate's description if the first had none.
                if let Some(existing) = codes
                    .iter_mut()
                    .find(|c| c.code.eq_ignore_ascii_case(&item.code) && c.kind == item.kind)
                {
                    if existing.description.is_none() {
                        existing.description = item.description;
                    }
                } else {
                    codes.push(item);
                }
            }
        } else {
            kept.push(line);
        }
    }

    if !matched_any {
        return (note.to_string(), Vec::new());
    }

    // Collapse consecutive blank lines (the removed block's separator
    // blanks) and trim blanks from both ends of the note.
    let mut collapsed: Vec<&str> = Vec::with_capacity(kept.len());
    let mut prev_blank = true;
    for line in kept {
        let blank = line.trim().is_empty();
        if blank {
            if !prev_blank {
                collapsed.push(line);
            }
        } else {
            collapsed.push(line);
        }
        prev_blank = blank;
    }
    while collapsed.last().is_some_and(|l| l.trim().is_empty()) {
        collapsed.pop();
    }

    (collapsed.join("\n"), codes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_text_strips_markdown() {
        let input = "## Heading\n**bold** and *italic* text [1][2]";
        let result = clean_text(input);
        assert!(!result.contains("##"));
        assert!(!result.contains("**"));
        assert!(!result.contains("[1]"));
        assert!(result.contains("bold"));
        assert!(result.contains("italic"));
    }

    #[test]
    fn format_soap_paragraphs_adds_blank_lines() {
        let input = "Some intro\nSubjective:\n- Chief complaint\nObjective:\n- Vitals";
        let result = format_soap_paragraphs(input);
        // There should be a blank line before Objective
        assert!(result.contains("\n\nObjective:"));
    }

    #[test]
    fn format_splits_midline_headers() {
        let input = "some content Subjective: - Chief complaint: pain";
        let result = format_soap_paragraphs(input);
        assert!(result.contains("\nSubjective:\n- Chief complaint: pain"));
    }

    #[test]
    fn postprocess_full_pipeline() {
        let raw = "## Heading\n**Subjective:**\n- complaint\nObjective:\n- vitals [1]";
        let (result, codes) = postprocess_soap(raw);
        assert!(!result.contains("##"));
        assert!(!result.contains("**"));
        assert!(!result.contains("[1]"));
        assert!(result.contains("\n\nObjective:"));
        assert!(codes.is_empty(), "no ICD lines in this fixture");
    }

    #[test]
    fn postprocess_hyphen_description_survives_bullet_split() {
        // Regression (bug review 2026-08-31): format_soap_paragraphs' bullet
        // splitter tears " - Capitalized" onto a new line. Extracting only
        // after formatting lost the description and stranded an orphan
        // "- Pain in ankle" bullet in the note. The pre-format extraction
        // pass must capture code AND description, and the note must carry
        // neither the code line nor the orphaned bullet.
        let raw =
            "ICD-9 Code: 719.43 - Pain in ankle\n\nSubjective:\n- Chief complaint: ankle pain";
        let (note, codes) = postprocess_soap(raw);
        assert!(!note.contains("ICD-9"), "note must be code-free: {note}");
        assert!(
            !note.contains("- Pain in ankle"),
            "description bullet must not be orphaned: {note}"
        );
        assert!(note.contains("- Chief complaint: ankle pain"));
        assert_eq!(codes.len(), 1);
        assert_eq!(codes[0].code, "719.43");
        assert_eq!(codes[0].description.as_deref(), Some("Pain in ankle"));
    }

    #[test]
    fn postprocess_extracts_midline_code_promoted_by_header_split() {
        // The model embedded a code mid-line; format_soap_paragraphs'
        // mid-line header split promotes it onto its own line only during
        // formatting, so the post-format extraction pass must catch it.
        let raw =
            "Assessment: strain improving ICD-9 Code: 847.2 — Sprain of lumbar\n\nPlan:\n- Rest";
        let (note, codes) = postprocess_soap(raw);
        assert!(!note.contains("ICD-9"), "note must be code-free: {note}");
        assert!(note.contains("Assessment"));
        assert!(note.contains("- Rest"));
        assert_eq!(codes.len(), 1);
        assert_eq!(codes[0].code, "847.2");
        assert_eq!(codes[0].description.as_deref(), Some("Sprain of lumbar"));
    }

    #[test]
    fn postprocess_dedupes_code_captured_by_both_extraction_passes() {
        // Regression (SOAP pipeline review 2026-09-04): the same code emitted
        // both as a standalone line (captured by the pre-format pass) and
        // mid-line (promoted onto its own line by the formatter, captured by
        // the post-format pass) was extend()ed into metadata twice. The
        // merge must keep one entry, preserving the first pass's description.
        let raw = "ICD-9 Code: 847.2 — Sprain of lumbar\n\nAssessment: strain improving ICD-9 Code: 847.2\n\nPlan:\n- Rest";
        let (note, codes) = postprocess_soap(raw);
        assert!(!note.contains("ICD-9"), "note must be code-free: {note}");
        assert_eq!(codes.len(), 1, "duplicate code collapsed: {codes:?}");
        assert_eq!(codes[0].code, "847.2");
        assert_eq!(
            codes[0].description.as_deref(),
            Some("Sprain of lumbar"),
            "first pass's description preserved"
        );
    }

    #[test]
    fn postprocess_backfills_description_from_late_duplicate() {
        // Mirror of the dedup test with the description on the LATE capture
        // only: the standalone line carries no description, the mid-line
        // occurrence does — the merge adopts it (same backfill rule
        // extract_icd_codes applies to repeats within a single pass).
        let raw = "ICD-9 Code: 847.2\n\nAssessment: strain improving ICD-9 Code: 847.2 — Sprain of lumbar\n\nPlan:\n- Rest";
        let (_, codes) = postprocess_soap(raw);
        assert_eq!(codes.len(), 1, "duplicate code collapsed: {codes:?}");
        assert_eq!(
            codes[0].description.as_deref(),
            Some("Sprain of lumbar"),
            "late duplicate's description adopted"
        );
    }

    #[test]
    fn format_does_not_tear_bullet_starting_with_header_word() {
        // Regression (SOAP pipeline review 2026-09-04): the mid-line header
        // split matched the bullet dash of "- Follow up: …" itself, tearing
        // the line into an orphaned "-" plus the de-bulleted text. The char
        // before a promoted header must not be a list marker.
        let raw = "Follow up:\n- Follow up: return in two weeks\n- Return sooner if worsening";
        let (note, _) = postprocess_soap(raw);
        let lines: Vec<&str> = note.lines().collect();
        assert!(
            lines.contains(&"- Follow up: return in two weeks"),
            "bullet must stay intact on one line: {note}"
        );
        assert!(!lines.contains(&"-"), "no orphaned bullet dash: {note}");
        assert!(
            lines.contains(&"- Return sooner if worsening"),
            "sibling bullet untouched: {note}"
        );
    }

    #[test]
    fn extract_dedupes_repeated_codes_adopting_description() {
        let (_, codes) =
            extract_icd_codes("ICD-9 Code: 847.2\nICD-9 Code: 847.2 — Sprain of lumbar");
        assert_eq!(codes.len(), 1, "duplicate code collapsed");
        assert_eq!(
            codes[0].description.as_deref(),
            Some("Sprain of lumbar"),
            "later duplicate's description adopted"
        );
    }

    #[test]
    fn extract_strips_code_lines_and_captures_descriptions() {
        let note = "ICD-9 Code: 847.2 — Sprain of lumbar\nICD-9 Code: 724.5 — Lumbago\n\nSubjective:\n- Chief complaint: back pain";
        let (clean, codes) = extract_icd_codes(note);
        assert!(
            !clean.contains("ICD-9"),
            "note body must be code-free: {clean}"
        );
        assert!(
            clean.starts_with("Subjective:"),
            "leading blanks trimmed: {clean}"
        );
        assert!(clean.contains("- Chief complaint: back pain"));
        assert_eq!(codes.len(), 2);
        assert_eq!(codes[0].code, "847.2");
        assert_eq!(codes[0].description.as_deref(), Some("Sprain of lumbar"));
        assert_eq!(codes[0].kind, IcdKind::Icd9);
        assert_eq!(codes[1].code, "724.5");
    }

    #[test]
    fn extract_handles_descriptionless_and_icd10_lines() {
        let note = "ICD-9 Code: 401.9\nICD-10 Code: Z00.00 — Encounter for general exam";
        let (clean, codes) = extract_icd_codes(note);
        assert!(clean.is_empty(), "only code lines were present: {clean}");
        assert_eq!(codes.len(), 2);
        assert_eq!(codes[0].description, None);
        assert_eq!(codes[0].kind, IcdKind::Icd9);
        assert_eq!(codes[1].code, "Z00.00");
        assert_eq!(codes[1].kind, IcdKind::Icd10);
        assert_eq!(
            codes[1].description.as_deref(),
            Some("Encounter for general exam")
        );
    }

    #[test]
    fn extract_tolerates_prompt_separator_variants() {
        for note in [
            "ICD-9: 847.2 — Sprain of lumbar",
            "ICD9 847.2 — Sprain of lumbar",
            "ICD-9 - 847.2 - Sprain of lumbar",
            "icd-9 code: 847.2 — Sprain of lumbar",
        ] {
            let (clean, codes) = extract_icd_codes(note);
            assert!(clean.is_empty(), "line must be stripped: {note} -> {clean}");
            assert_eq!(codes.len(), 1, "line must be captured: {note}");
            assert_eq!(codes[0].code, "847.2", "code captured: {note}");
            assert_eq!(
                codes[0].description.as_deref(),
                Some("Sprain of lumbar"),
                "description captured: {note}"
            );
        }
    }

    #[test]
    fn extract_leaves_prose_and_code_free_notes_untouched() {
        // Stray prose mentioning ICD-9 without a code body must not match;
        // a note with no code lines is returned byte-for-byte identical.
        let note = "Assessment:\n- ICD-9 codes were reviewed.\n- Strain, improving.";
        let (clean, codes) = extract_icd_codes(note);
        assert!(codes.is_empty());
        assert_eq!(clean, note);
    }

    #[test]
    fn extract_collapses_blank_runs_left_by_mid_note_block() {
        let note = "Subjective:\n- pain\n\nICD-9 Code: 847.2 — Sprain\n\nAssessment:\n- strain";
        let (clean, codes) = extract_icd_codes(note);
        assert_eq!(codes.len(), 1);
        assert!(!clean.contains("ICD-9"));
        // The two blanks around the removed line collapse to one.
        assert!(
            clean.contains("- pain\n\nAssessment:"),
            "single blank preserved: {clean}"
        );
        assert!(!clean.contains("\n\n\n"));
    }

    #[test]
    fn extract_serializes_to_metadata_shape() {
        // Wire contract with the frontend's `metadata.icd_codes` reader
        // (src/lib/icd.ts) — pinned here so a rename fails loudly.
        let (_, codes) =
            extract_icd_codes("ICD-9 Code: 847.2 — Sprain of lumbar\nICD-10 Code: I10");
        let json = serde_json::to_value(&codes).unwrap();
        let arr = json.as_array().unwrap();
        assert_eq!(arr[0]["code"], "847.2");
        assert_eq!(arr[0]["description"], "Sprain of lumbar");
        assert_eq!(arr[0]["kind"], "icd9");
        assert_eq!(arr[1]["kind"], "icd10");
        assert!(arr[1]["description"].is_null());
    }

    #[test]
    fn extract_tolerates_leading_bullets_and_numbered_prefixes() {
        let note = "\
- ICD-9 Code: 847.2 — Lumbar sprain
* ICD-9 Code: 401.9 — Essential hypertension
• ICD-9 Code: 250.0 — Diabetes mellitus
1. ICD-9 Code: 786.5 — Chest pain

Subjective:
- Chief complaint: back pain";
        let (clean, codes) = postprocess_soap(note);
        assert!(
            !clean.contains("ICD-9"),
            "all bulleted/numbered ICD lines must be stripped: {clean}"
        );
        assert!(
            clean.starts_with("Subjective:"),
            "no orphaned bullets or numbers left behind: {clean}"
        );
        let extracted: Vec<(&str, Option<&str>)> = codes
            .iter()
            .map(|c| (c.code.as_str(), c.description.as_deref()))
            .collect();
        assert_eq!(
            extracted,
            vec![
                ("847.2", Some("Lumbar sprain")),
                ("401.9", Some("Essential hypertension")),
                ("250.0", Some("Diabetes mellitus")),
                ("786.5", Some("Chest pain")),
            ]
        );
    }

    #[test]
    fn extract_tolerates_parenthesized_and_colon_descriptions() {
        let note = "\
ICD-9 Code: 847.2 (Lumbar sprain)
ICD-9 Code: 401.9: Essential hypertension
ICD-9 Code: 250.3 — Diabetes with renal manifestations (chronic)
ICD-9 Code: 780.6 ()

Subjective:
- Chief complaint: fever";
        let (clean, codes) = postprocess_soap(note);
        assert!(!clean.contains("ICD-9"), "note must be code-free: {clean}");
        assert_eq!(codes.len(), 4);
        assert_eq!(codes[0].code, "847.2");
        assert_eq!(codes[0].description.as_deref(), Some("Lumbar sprain"));
        assert_eq!(codes[1].code, "401.9");
        assert_eq!(
            codes[1].description.as_deref(),
            Some("Essential hypertension")
        );
        // Dash-delimited description keeps internal parentheses intact.
        assert_eq!(codes[2].code, "250.3");
        assert_eq!(
            codes[2].description.as_deref(),
            Some("Diabetes with renal manifestations (chronic)")
        );
        // Empty parens normalize to None.
        assert_eq!(codes[3].code, "780.6");
        assert_eq!(codes[3].description, None);
    }

    #[test]
    fn extract_tolerates_plural_codes_and_comma_separated_lists() {
        let note = "\
ICD-9 Codes: 401.9, 250.0
- ICD-9 Codes: 847.2 (Lumbar sprain), 724.2 (Lumbago)
ICD-9 Codes: 786.5 — Chest pain, unspecified, 780.6 — Fever
ICD-9 Codes: V77.0 — Thyroid screening

Subjective:
- Chief complaint: checkup";
        let (clean, codes) = postprocess_soap(note);
        assert!(!clean.contains("ICD-9"), "note must be code-free: {clean}");
        assert!(clean.starts_with("Subjective:"), "clean body: {clean}");
        let extracted: Vec<(&str, Option<&str>)> = codes
            .iter()
            .map(|c| (c.code.as_str(), c.description.as_deref()))
            .collect();
        assert_eq!(
            extracted,
            vec![
                ("401.9", None),
                ("250.0", None),
                ("847.2", Some("Lumbar sprain")),
                ("724.2", Some("Lumbago")),
                ("786.5", Some("Chest pain, unspecified")),
                ("780.6", Some("Fever")),
                ("V77.0", Some("Thyroid screening")),
            ]
        );
    }

    #[test]
    fn extract_rejects_stray_icd_prose_even_with_bullets() {
        let note = "\
Assessment:
- ICD-9 codes were reviewed.
- ICD-9 code 401.9 was discussed with the patient.
- ICD-9 Code: 847.2 (Lumbar sprain) was ruled out today.";
        let (clean, codes) = extract_icd_codes(note);
        assert!(codes.is_empty(), "prose must not be extracted: {codes:?}");
        assert_eq!(clean, note, "prose note returned byte-for-byte unchanged");
    }

    #[test]
    fn extract_uppercases_and_dedupes_codes_case_insensitively() {
        let note = "\
ICD-9 Code: v70.0
ICD-9 Code: V70.0 — Routine general medical examination
ICD-9 Code: 01a — Dizziness
ICD-10 Code: z00.00 — General exam

Assessment:
- Exam ok ICD-9 Code: v70.0 — Ignored duplicate";
        let (clean, codes) = postprocess_soap(note);
        assert!(!clean.contains("ICD-9"), "note must be code-free: {clean}");
        assert_eq!(codes.len(), 3, "v70.0/V70.0 must collapse: {codes:?}");
        assert_eq!(codes[0].code, "V70.0");
        assert_eq!(
            codes[0].description.as_deref(),
            Some("Routine general medical examination")
        );
        assert_eq!(codes[0].kind, IcdKind::Icd9);
        assert_eq!(codes[1].code, "01A");
        assert_eq!(codes[1].description.as_deref(), Some("Dizziness"));
        assert_eq!(codes[2].code, "Z00.00");
        assert_eq!(codes[2].kind, IcdKind::Icd10);
    }

    #[test]
    fn extract_icd10_and_icd11_codes_including_clusters_and_dotless_normalization() {
        let note = "\
- ICD-10 Code: U07.1 — COVID-19
- ICD-10 Code: s060x1a (Concussion, initial encounter)
- ICD-10 Code: QA0.0101: SCN2A-related neurodevelopmental disorder
1. ICD-11 Code: 1A00 — Cholera
2. ICD-11 Code: BA41.0&XA7RE3&XA7NQ7 — Acute STEMI of anterior wall and LAD
3. ICD-11 Codes: 5A11, BA00/8B20; GC08.Z&XN6P4

Subjective:
- Chief complaint: chest pain";
        let (clean, codes) = postprocess_soap(note);
        assert!(!clean.contains("ICD-10"), "ICD-10 lines stripped: {clean}");
        assert!(!clean.contains("ICD-11"), "ICD-11 lines stripped: {clean}");
        assert!(clean.contains("Subjective:"));
        assert_eq!(codes.len(), 8, "expected 8 extracted codes: {codes:?}");
        assert_eq!(codes[0].code, "U07.1");
        assert_eq!(codes[0].kind, IcdKind::Icd10);
        assert_eq!(codes[1].code, "S06.0X1A");
        assert_eq!(
            codes[1].description.as_deref(),
            Some("Concussion, initial encounter")
        );
        assert_eq!(codes[2].code, "QA0.0101");
        assert_eq!(codes[3].code, "1A00");
        assert_eq!(codes[3].kind, IcdKind::Icd11);
        assert_eq!(codes[4].code, "BA41.0&XA7RE3&XA7NQ7");
        assert_eq!(codes[4].kind, IcdKind::Icd11);
        assert_eq!(codes[5].code, "5A11");
        assert_eq!(codes[6].code, "BA00/8B20");
        assert_eq!(codes[7].code, "GC08.Z&XN6P4");
    }

    #[test]
    fn extract_rejects_invalid_icd10_and_icd11_syntax_and_malformed_clusters() {
        let note = "\
Assessment:
- ICD-11 Code: 1I00 — forbidden I
- ICD-11 Code: BA0O — forbidden O
- ICD-11 Code: BAA0 — letter in stem position 3
- ICD-11 Code: XK9K — standalone extension
- ICD-11 Code: XK9K&BA00 — misplaced extension at root
- ICD-11 Code: BA00/XK9K — extension after slash
- ICD-11 Code: BA00&5A11 — stem after ampersand
- ICD-11 Code: BA00& — empty extension
- ICD-11 Code: BA00//5A11 — empty branch
- ICD-11 Code: BA00&&XK9K — double ampersand
- ICD-11 codes were reviewed today.
- ICD-10 Code: NOTACODE — prose";
        let (clean, codes) = extract_icd_codes(note);
        assert!(
            codes.is_empty(),
            "malformed ICD-10/11 tokens must not be extracted: {codes:?}"
        );
        assert_eq!(clean, note);
    }

    #[test]
    fn postprocess_unwraps_whole_soap_note_in_fenced_text_block() {
        let raw = "\
```text
ICD-9 Code: 847.2 — Sprain of lumbar

Subjective:
- Lower back pain for 3 days after lifting.

Objective:
- Paraspinal tenderness, no neurological deficits.

Assessment:
- Acute lumbar strain.

Plan:
- Rest, ice, and ibuprofen 400 mg PRN.
```";
        let (note, codes) = postprocess_soap(raw);
        assert!(
            !note.contains("```"),
            "fence lines must be stripped: {note}"
        );
        assert!(
            !note.contains("``"),
            "no stray backticks may remain: {note}"
        );
        assert!(
            note.starts_with("Subjective:"),
            "note body preserved: {note}"
        );
        assert!(note.contains("Lower back pain for 3 days after lifting."));
        assert!(note.contains("\n\nObjective:"));
        assert!(note.contains("\n\nAssessment:"));
        assert!(note.contains("\n\nPlan:"));
        assert!(note.contains("Rest, ice, and ibuprofen 400 mg PRN."));
        assert_eq!(codes.len(), 1);
        assert_eq!(codes[0].code, "847.2");
        assert_eq!(codes[0].description.as_deref(), Some("Sprain of lumbar"));
    }

    #[test]
    fn postprocess_unwraps_fenced_clinical_section_preserving_content() {
        let raw = "\
Subjective:
- Persistent dry cough for 1 week.

Objective:
- Lungs clear bilaterally.

```
Plan:
- Honey and warm fluids for cough relief.
- Return if fever or dyspnea develops.
```";
        let (note, codes) = postprocess_soap(raw);
        assert!(
            !note.contains("```"),
            "fence lines must be stripped: {note}"
        );
        assert!(
            !note.contains("``"),
            "no stray backticks may remain: {note}"
        );
        assert!(note.contains("Subjective:\n- Persistent dry cough for 1 week."));
        assert!(note.contains("\n\nPlan:\n- Honey and warm fluids for cough relief."));
        assert!(note.contains("- Return if fever or dyspnea develops."));
        assert!(codes.is_empty());
    }

    #[test]
    fn postprocess_preserves_consecutive_star_bullets_in_assessment_and_plan() {
        let raw = "\
Assessment:
* Essential hypertension, well controlled
* Type 2 diabetes mellitus, stable

Plan:
* Continue **Lisinopril** 10 mg daily
* Continue *Metformin* 500 mg *with meals*
* Repeat HbA1c in 3 months";
        let (note, codes) = postprocess_soap(raw);
        let expected = "\
Assessment:
* Essential hypertension, well controlled
* Type 2 diabetes mellitus, stable

Plan:
* Continue Lisinopril 10 mg daily
* Continue Metformin 500 mg with meals
* Repeat HbA1c in 3 months";
        assert_eq!(note, expected);
        assert!(codes.is_empty());
    }

    #[test]
    fn clean_text_strips_inline_star_emphasis_without_mangling_bullets_or_multiline() {
        assert_eq!(
            clean_text("Patient reports *mild* to *moderate* pain with *A* grade relief."),
            "Patient reports mild to moderate pain with A grade relief."
        );
        assert_eq!(
            clean_text("* First item\n* Second item\n* Third *emphasized* item"),
            "* First item\n* Second item\n* Third emphasized item"
        );
        assert_eq!(
            clean_text("Dose: 2 * 3 = 6 mg\nNext: 4 * 5 = 20 mg"),
            "Dose: 2 * 3 = 6 mg\nNext: 4 * 5 = 20 mg"
        );
    }

    /// Regression (#86.5a): a line inside a fenced SOAP note ending with mid-line
    /// `` ``` `` must NOT terminate the fence early or leave an orphaned closing
    /// fence rewritten into a stray backtick.
    #[test]
    fn clean_text_does_not_close_fence_on_midline_triple_backticks() {
        let raw = "\
```text
Subjective:
- Patient diary noted literal ```
Plan:
- Follow up in 2 weeks.
```";
        let cleaned = clean_text(raw);
        assert!(
            cleaned.contains("Subjective:\n- Patient diary noted literal ```"),
            "mid-line backticks preserved without early close: {cleaned}"
        );
        assert!(
            cleaned.contains("Plan:\n- Follow up in 2 weeks."),
            "trailing section preserved: {cleaned}"
        );
        assert!(
            !cleaned.ends_with('`'),
            "real closing fence must be stripped, not orphaned: {cleaned}"
        );
    }

    /// Regression (#86.5b): a 4-backtick outer fence wrapping a 3-backtick block
    /// must close on the matching 4-backtick line and unwrap the inner block
    /// without leaving stray `` `text `` or `` `` `` artifacts.
    #[test]
    fn clean_text_unwraps_four_backtick_outer_fence_with_nested_three_backtick_block() {
        let raw = "\
````markdown
Subjective:
- Persistent knee pain.

```text
X-ray: Mild medial compartment narrowing.
```

Plan:
- Physiotherapy referral.
````";
        let cleaned = clean_text(raw);
        assert!(
            !cleaned.contains('`'),
            "no stray backticks may remain: {cleaned}"
        );
        assert!(
            !cleaned.contains("markdown") && !cleaned.contains("text"),
            "fence info strings must be stripped: {cleaned}"
        );
        assert!(cleaned.contains("Subjective:\n- Persistent knee pain."));
        assert!(cleaned.contains("X-ray: Mild medial compartment narrowing."));
        assert!(cleaned.contains("Plan:\n- Physiotherapy referral."));
    }

    /// Regression (#86.5c): single-line fenced blocks (```` ```code``` ````) must
    /// unwrap cleanly without leaving stray backticks.
    #[test]
    fn clean_text_unwraps_single_line_fenced_blocks() {
        assert_eq!(
            clean_text("```Subjective: Mild headache```"),
            "Subjective: Mild headache"
        );
        assert_eq!(
            clean_text("````Plan: Ibuprofen 400 mg````"),
            "Plan: Ibuprofen 400 mg"
        );
        // Tightened INLINE_CODE_RE must not span across newlines.
        assert_eq!(
            clean_text("Note with unclosed `tick\nNext line with `other"),
            "Note with unclosed `tick\nNext line with `other"
        );
    }

    /// Regression (#86.5d): a `max_tokens`-truncated unclosed fenced block must
    /// strip the opening fence line and preserve all clinical text through EOF.
    #[test]
    fn clean_text_unwraps_max_tokens_truncated_unclosed_fence() {
        let raw = "\
```text
Subjective:
- Chest tightness on exertion.

Objective:
- BP 138/84, HR 76";
        let (note, codes) = postprocess_soap(raw);
        assert!(
            !note.contains('`'),
            "unclosed opening fence must not leave stray backticks: {note}"
        );
        assert!(
            !note.starts_with("text"),
            "fence info string must be stripped: {note}"
        );
        assert!(note.starts_with("Subjective:\n- Chest tightness on exertion."));
        assert!(note.contains("\n\nObjective:\n- BP 138/84, HR 76"));
        assert!(codes.is_empty());
    }

    /// Regression (#28.2): everyday lowercase and bulleted clinical prose
    /// containing or ending in `plan`, `follow-up`, `follow up`, `assessment`,
    /// `objective`, or `subjective` must NOT be split into broken paragraphs or
    /// receive spurious blank lines.
    #[test]
    fn format_preserves_everyday_clinical_prose_and_bullets() {
        let raw = "\
Subjective:
- Patient reports headache and subjective warmth.
- Discussed management plan
- Return in 2 weeks for follow-up
- Refer to cardiology for assessment
- Treatment plan: continue metformin 500 mg BID
- Treatment Plan: continue lisinopril 10 mg daily
- Discussed Management Plan
- Follow up in 2 weeks
- Plan discussed with patient

Objective:
- Objective findings unremarkable

Plan:
- Return in 4 weeks for follow up
- Schedule follow-up";
        let (note, codes) = postprocess_soap(raw);
        assert!(codes.is_empty());
        assert_eq!(
            note, raw,
            "routine clinical prose and bullets must survive format_soap_paragraphs intact"
        );
    }

    /// Regression (#28.2): non-bullet prose sentences starting with a header
    /// word followed by prose (no colon, not standalone) must NOT receive a
    /// spurious blank line, while real capitalized / ALL-CAPS headers still do.
    #[test]
    fn format_distinguishes_real_headers_from_prose_sentences() {
        let input = "\
Plan:
Plan to return in 2 weeks.
Assessment of left knee unremarkable.
Follow up in 4 weeks.
OBJECTIVE:
- Vitals stable";
        let formatted = format_soap_paragraphs(input);
        assert!(
            formatted.contains(
                "Plan:\nPlan to return in 2 weeks.\nAssessment of left knee unremarkable.\nFollow up in 4 weeks."
            ),
            "prose sentences must not be separated as headers:\n{formatted}"
        );
        assert!(
            formatted.contains("Follow up in 4 weeks.\n\nOBJECTIVE:\n- Vitals stable"),
            "ALL-CAPS header must still receive blank-line separation:\n{formatted}"
        );
    }

    /// Regression (#28.3): `ICD9_CODE_TOKEN_RE` must accept every single one of
    /// the 7,122 bundled BC MSP ICD-9 codes in `crates/core/icd9_codes.json`
    /// while rejecting 1- and 2-digit prose numbers.
    #[test]
    fn icd9_token_regex_matches_all_bundled_bc_msp_codes_and_rejects_short_numbers() {
        let entries = medical_core::icd9::entries();
        assert_eq!(
            entries.len(),
            7122,
            "expected all 7,122 bundled BC MSP ICD-9 codes"
        );
        let non_matching: Vec<&str> = entries
            .iter()
            .filter(|e| !ICD9_CODE_TOKEN_RE.is_match(&e.code.trim().to_ascii_uppercase()))
            .map(|e| e.code.as_str())
            .collect();
        assert!(
            non_matching.is_empty(),
            "all bundled ICD-9 codes must match ICD9_CODE_TOKEN_RE, missed: {non_matching:?}"
        );

        for bogus in [
            "1", "2", "12", "38.5", "1.2", "99.9", "A12", "1234", "401.123",
        ] {
            assert!(
                !ICD9_CODE_TOKEN_RE.is_match(bogus),
                "bogus non-ICD-9 token must be rejected: {bogus}"
            );
        }
    }

    /// Regression (#28.3): comma-separated numeric clauses inside valid ICD-9
    /// descriptions (both 1–2 digit numbers like `1-2 weeks`, `38.5-39.0 C`,
    /// `1-year history`, `2:1 conduction` and 3-digit ranges/ratios like
    /// `140-150 mmHg`, `100:1 ratio`, `300-mg dose`) must NEVER fabricate bogus
    /// codes or truncate descriptions, while legitimate multi-code lines still
    /// split cleanly.
    #[test]
    fn extract_does_not_fabricate_codes_from_numeric_clauses_in_descriptions() {
        let note = "\
ICD-9 Code: 250.0 — Diabetes mellitus, 1-2 weeks follow-up
ICD-9 Code: 780.6 — Fever, 38.5-39.0 C
ICD-9 Code: 401.9 — Hypertension, 1-year history
ICD-9 Code: 426.13 — Mobitz block, 2:1 conduction
ICD-9 Code: 401.1 — Benign hypertension, 140-150 mmHg systolic
ICD-9 Code: 786.5 — Chest pain, 100:1 ratio
ICD-9 Code: 724.5 — Backache, 300-mg dose
ICD-9 Codes: 847.2 - Lumbar sprain, 724.2 - Lumbago
ICD-9 Codes: 401.0: Malignant hypertension, 250.3: Diabetes with renal manifestations

Subjective:
- Follow up visit";
        let (clean, codes) = postprocess_soap(note);
        assert!(!clean.contains("ICD-9"), "note must be code-free: {clean}");
        let extracted: Vec<(&str, Option<&str>)> = codes
            .iter()
            .map(|c| (c.code.as_str(), c.description.as_deref()))
            .collect();
        assert_eq!(
            extracted,
            vec![
                ("250.0", Some("Diabetes mellitus, 1-2 weeks follow-up")),
                ("780.6", Some("Fever, 38.5-39.0 C")),
                ("401.9", Some("Hypertension, 1-year history")),
                ("426.13", Some("Mobitz block, 2:1 conduction")),
                ("401.1", Some("Benign hypertension, 140-150 mmHg systolic")),
                ("786.5", Some("Chest pain, 100:1 ratio")),
                ("724.5", Some("Backache, 300-mg dose")),
                ("847.2", Some("Lumbar sprain")),
                ("724.2", Some("Lumbago")),
                ("401.0", Some("Malignant hypertension")),
                ("250.3", Some("Diabetes with renal manifestations")),
            ]
        );
    }
}
