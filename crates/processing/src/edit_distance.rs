//! Word-level Levenshtein for the training-corpus edit-distance signal.
//!
//! Operates on whitespace-split tokens, not characters — the curate
//! UI surfaces "you changed 20% of the words," which is more
//! intuitive for clinicians than character delta. ~O(m·n) where m
//! and n are token counts; for typical 200-800-word SOAPs that's a
//! sub-millisecond computation.
//!
//! # Use Case
//!
//! After a physician edits an AI-generated SOAP note, the edit distance
//! ratio indicates how much was changed. A low ratio (< 0.1) suggests the
//! AI output was close; a high ratio (> 0.5) suggests significant
//! hallucination or misalignment. This signal feeds the training-corpus
//! quality filter.

/// Strip matching leading and trailing tokens from both slices — identical
/// affixes contribute zero edits and shrink the DP table dramatically on
/// localized edits.
fn strip_common_affixes<'a, 'b, 's1, 's2>(
    mut a: &'a [&'s1 str],
    mut b: &'b [&'s2 str],
) -> (&'a [&'s1 str], &'b [&'s2 str]) {
    let prefix = a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count();
    a = &a[prefix..];
    b = &b[prefix..];

    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    a = &a[..a.len() - suffix];
    b = &b[..b.len() - suffix];

    (a, b)
}

/// Bounded word-level Levenshtein distance over pre-tokenized word slices
/// using Ukkonen's banded DP (`O(min(m, n) * max_dist)` time).
///
/// Returns `Some(distance)` when the exact edit distance is `<= max_dist`,
/// or `None` as soon as the distance is proven to exceed `max_dist`.
pub fn word_edit_distance_bounded(a: &[&str], b: &[&str], max_dist: usize) -> Option<usize> {
    let (a, b) = strip_common_affixes(a, b);
    let (a, b) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let m = a.len();
    let n = b.len();

    if n - m > max_dist {
        return None;
    }
    if m == 0 {
        return Some(n);
    }
    if max_dist == 0 {
        // Common affixes were already stripped and `m > 0`, so `a[0] != b[0]`.
        return None;
    }

    let inf = max_dist.saturating_add(1);
    let mut prev = vec![inf; n + 1];
    let mut curr = vec![inf; n + 1];
    for (j, slot) in prev.iter_mut().enumerate().take(max_dist.min(n) + 1) {
        *slot = j;
    }

    for i in 1..=m {
        let j_start = i.saturating_sub(max_dist);
        let j_end = i.saturating_add(max_dist).min(n);
        let prev_end = (i - 1).saturating_add(max_dist).min(n);
        let mut row_min = inf;

        if j_start == 0 {
            curr[0] = i;
            row_min = row_min.min(i);
        }

        for j in j_start.max(1)..=j_end {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            // `(i - 1, j - 1)` is always inside row `i - 1`'s band since `|i - j| <= max_dist`.
            let sub = prev[j - 1].saturating_add(cost);
            let del = if j <= prev_end {
                prev[j].saturating_add(1)
            } else {
                inf
            };
            let ins = if j > j_start {
                curr[j - 1].saturating_add(1)
            } else {
                inf
            };
            let val = sub.min(del).min(ins);
            curr[j] = val;
            row_min = row_min.min(val);
        }

        if row_min > max_dist {
            return None;
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    let dist = prev[n];
    (dist <= max_dist).then_some(dist)
}

/// Word-level Levenshtein distance and ratio.
///
/// Splits both inputs on whitespace, strips any identical prefix/suffix tokens,
/// then computes the standard Levenshtein edit distance over the remaining
/// token sequences using a two-row DP algorithm (`O(min(m,n))` memory).
///
/// # Returns
///
/// `(distance, ratio)` where:
/// - `distance` is the number of single-token insertions, deletions, and
///   substitutions needed to transform `a` into `b`.
/// - `ratio = distance / max(a_words, b_words)`, clamped to `[0.0, 1.0]`.
///
/// Empty inputs both return `(0, 0.0)`.
///
/// # Performance
///
/// For typical 200–800-word SOAP notes, computation is sub-millisecond.
pub fn word_edit_distance(a: &str, b: &str) -> (usize, f64) {
    let a_words: Vec<&str> = a.split_whitespace().collect();
    let b_words: Vec<&str> = b.split_whitespace().collect();

    let m = a_words.len();
    let n = b_words.len();
    if m == 0 && n == 0 {
        return (0, 0.0);
    }

    let (a_mid, b_mid) = strip_common_affixes(&a_words, &b_words);
    let distance = if a_mid.is_empty() {
        b_mid.len()
    } else if b_mid.is_empty() {
        a_mid.len()
    } else {
        // Two-row DP, O(min(m',n')) memory after the swap.
        let (short, long) = if a_mid.len() <= b_mid.len() {
            (a_mid, b_mid)
        } else {
            (b_mid, a_mid)
        };
        let s_len = short.len();
        let l_len = long.len();

        let mut prev: Vec<usize> = (0..=s_len).collect();
        let mut curr: Vec<usize> = vec![0; s_len + 1];

        for i in 1..=l_len {
            curr[0] = i;
            for j in 1..=s_len {
                let cost = usize::from(long[i - 1] != short[j - 1]);
                curr[j] = (curr[j - 1] + 1) // insertion
                    .min(prev[j] + 1) // deletion
                    .min(prev[j - 1] + cost); // substitution
            }
            std::mem::swap(&mut prev, &mut curr);
        }

        prev[s_len]
    };

    let denom = m.max(n) as f64;
    let ratio = (distance as f64 / denom).clamp(0.0, 1.0);
    (distance, ratio)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_strings_return_zero() {
        let (d, r) = word_edit_distance("hello world", "hello world");
        assert_eq!(d, 0);
        assert_eq!(r, 0.0);
    }

    #[test]
    fn empty_strings_return_zero() {
        let (d, r) = word_edit_distance("", "");
        assert_eq!(d, 0);
        assert_eq!(r, 0.0);
    }

    #[test]
    fn single_word_substitution() {
        let (d, r) = word_edit_distance("hello world", "hello there");
        assert_eq!(d, 1);
        assert!((r - 0.5).abs() < 1e-9, "expected ratio 0.5, got {r}");
    }

    #[test]
    fn complete_replacement_returns_max_ratio() {
        let (d, r) = word_edit_distance("a b c", "d e f");
        assert_eq!(d, 3);
        assert!((r - 1.0).abs() < 1e-9);
    }

    #[test]
    fn insertion_at_end() {
        let (d, _) = word_edit_distance("a b", "a b c d");
        assert_eq!(d, 2);
    }

    #[test]
    fn deletion_at_start() {
        let (d, _) = word_edit_distance("a b c d", "c d");
        assert_eq!(d, 2);
    }

    #[test]
    fn typical_soap_edit_is_moderate_ratio() {
        let draft = "S: Patient reports cough. O: temp 98.6. A: viral URI. P: rest.";
        let edited = "S: Patient reports productive cough. O: temp 99.1, mild rhonchi. A: viral URI. P: rest, fluids.";
        let (_d, r) = word_edit_distance(draft, edited);
        assert!(r > 0.1 && r < 0.6, "expected moderate edit ratio, got {r}");
    }

    #[test]
    fn bounded_matches_exact_distance_across_all_thresholds() {
        let pairs: &[(&str, &str)] = &[
            ("", ""),
            ("", "a b c"),
            ("a b c", ""),
            ("same words here", "same words here"),
            ("a b c d e", "a x c y e"),
            ("the quick brown fox jumps", "the slow brown dog jumps over"),
            ("x y x", "x"),
            ("a b c d", "b c d e f"),
            ("one two three four five six", "six five four three two one"),
        ];
        for &(a, b) in pairs {
            let a_w: Vec<&str> = a.split_whitespace().collect();
            let b_w: Vec<&str> = b.split_whitespace().collect();
            let (exact, _) = word_edit_distance(a, b);
            let max_k = a_w.len().max(b_w.len()) + 1;
            for k in 0..=max_k {
                let got = word_edit_distance_bounded(&a_w, &b_w, k);
                let expected = (exact <= k).then_some(exact);
                assert_eq!(
                    got, expected,
                    "mismatch for ({a:?}, {b:?}) with max_dist={k}: exact={exact}"
                );
            }
        }
    }
}
