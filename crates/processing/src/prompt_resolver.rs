//! Placeholder substitution for user-editable prompt templates.
//!
//! Replaces `{key}` tokens in a template with values from a placeholder map in
//! a single deterministic left-to-right pass. Unknown tokens pass through
//! unchanged so typos remain visible to the user, and substituted values are
//! never re-scanned (preventing cross-substitution when a value itself
//! contains `{other_key}`).

use std::collections::HashMap;

/// Substitute `{key}` tokens in `template` with values from `placeholders`.
///
/// Uses a single left-to-right pass over `template`: each `{key}` token in the
/// template is replaced with its corresponding value from `placeholders`
/// without re-scanning the inserted value. As a result:
/// - Output is completely deterministic (independent of `HashMap` iteration order).
/// - Values containing `{other_key}` tokens (e.g., clinical text or a letter
///   type mentioning `{soap_note}`) never cross-substitute.
/// - Unknown tokens (keys not present in the map) pass through unchanged,
///   which makes typos in user-editable custom templates visible rather than
///   silently swallowed.
///
/// # Examples
///
/// ```ignore
/// let mut map = HashMap::new();
/// map.insert("recipient_type", "Cardiologist".into());
/// map.insert("urgency", "routine".into());
/// let result = resolve_prompt("Refer to {recipient_type} ({urgency})", &map);
/// assert_eq!(result, "Refer to Cardiologist (routine)");
/// ```
pub fn resolve_prompt(template: &str, placeholders: &HashMap<&str, String>) -> String {
    if placeholders.is_empty() || !template.contains('{') {
        return template.to_string();
    }

    let mut out = String::with_capacity(template.len());
    let mut pos = 0;

    while let Some(rel_open) = template[pos..].find('{') {
        let open = pos + rel_open;
        out.push_str(&template[pos..open]);

        let after_open = open + 1;
        match template[after_open..].find(['{', '}']) {
            Some(rel_delim) => {
                let delim = after_open + rel_delim;
                if template.as_bytes()[delim] == b'{' {
                    // Unclosed `{` before another `{`: emit up to the inner `{` literally.
                    out.push_str(&template[open..delim]);
                    pos = delim;
                } else {
                    let key = &template[after_open..delim];
                    if let Some(value) = placeholders.get(key) {
                        out.push_str(value);
                    } else {
                        out.push_str(&template[open..=delim]);
                    }
                    pos = delim + 1;
                }
            }
            None => {
                out.push_str(&template[open..]);
                pos = template.len();
                break;
            }
        }
    }

    if pos < template.len() {
        out.push_str(&template[pos..]);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_placeholders_returns_template_unchanged() {
        let tmpl = "Hello {name}, you are {age}.";
        let result = resolve_prompt(tmpl, &HashMap::new());
        assert_eq!(result, "Hello {name}, you are {age}.");
    }

    #[test]
    fn substitutes_all_known_placeholders() {
        let tmpl = "Referral to {recipient_type} with {urgency} urgency.";
        let mut map = HashMap::new();
        map.insert("recipient_type", "Cardiologist".into());
        map.insert("urgency", "routine".into());
        let result = resolve_prompt(tmpl, &map);
        assert_eq!(result, "Referral to Cardiologist with routine urgency.");
    }

    #[test]
    fn unknown_placeholder_passes_through() {
        let tmpl = "Hello {name}, {missing_token} should stay.";
        let mut map = HashMap::new();
        map.insert("name", "Alice".into());
        let result = resolve_prompt(tmpl, &map);
        assert_eq!(result, "Hello Alice, {missing_token} should stay.");
    }

    #[test]
    fn literal_braces_without_known_keys_stay() {
        let tmpl = "Use { like this } is fine.";
        let mut map = HashMap::new();
        map.insert("name", "Alice".into());
        let result = resolve_prompt(tmpl, &map);
        assert_eq!(result, "Use { like this } is fine.");
    }

    #[test]
    fn same_placeholder_replaced_multiple_times() {
        let tmpl = "{name} went to see {name}.";
        let mut map = HashMap::new();
        map.insert("name", "Bob".into());
        let result = resolve_prompt(tmpl, &map);
        assert_eq!(result, "Bob went to see Bob.");
    }

    #[test]
    fn empty_value_substituted_correctly() {
        let tmpl = "Start\n{optional_line}\nEnd";
        let mut map = HashMap::new();
        map.insert("optional_line", "".into());
        let result = resolve_prompt(tmpl, &map);
        assert_eq!(result, "Start\n\nEnd");
    }

    #[test]
    fn single_pass_prevents_cross_substitution() {
        let tmpl = "Type: {letter_type}\nNote: {soap_note}";
        let mut map = HashMap::new();
        map.insert("letter_type", "see {soap_note}".into());
        map.insert("soap_note", "CONFIDENTIAL SOAP CONTENT".into());
        let result = resolve_prompt(tmpl, &map);
        assert_eq!(
            result,
            "Type: see {soap_note}\nNote: CONFIDENTIAL SOAP CONTENT"
        );
    }

    #[test]
    fn mutual_placeholder_values_are_deterministic() {
        let tmpl = "{a} and {b}";
        let mut map = HashMap::new();
        map.insert("a", "{b}".into());
        map.insert("b", "{a}".into());
        assert_eq!(resolve_prompt(tmpl, &map), "{b} and {a}");
    }

    #[test]
    fn nested_and_unclosed_braces_handled_safely() {
        let mut map = HashMap::new();
        map.insert("name", "Dr. Müller".into());
        assert_eq!(resolve_prompt("{{name}}", &map), "{Dr. Müller}");
        assert_eq!(resolve_prompt("Hello {unclosed", &map), "Hello {unclosed");
        assert_eq!(
            resolve_prompt("Prefix { not closed {name} tail", &map),
            "Prefix { not closed Dr. Müller tail"
        );
    }
}
