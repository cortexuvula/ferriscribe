use medical_core::types::rag::RagResult;
use std::collections::HashMap;
use uuid::Uuid;

/// Combine multiple ranked result sets using Reciprocal Rank Fusion.
///
/// `k` is the RRF constant (typically 60). Each document's score is the sum
/// over all sets of `1 / (k + rank + 1)` where `rank` is 0-based.
/// Ties are broken deterministically by `chunk_id` ascending.
pub fn reciprocal_rank_fusion(result_sets: &[Vec<RagResult>], k: f32) -> Vec<RagResult> {
    if !k.is_finite() || k < 0.0 {
        return Vec::new();
    }

    let mut scores: HashMap<Uuid, f32> = HashMap::new();
    let mut by_id: HashMap<Uuid, RagResult> = HashMap::new();

    for set in result_sets {
        for (rank, result) in set.iter().enumerate() {
            let id = result.chunk_id;
            let rrf_score = 1.0 / (k + rank as f32 + 1.0);
            *scores.entry(id).or_insert(0.0) += rrf_score;
            by_id.entry(id).or_insert_with(|| result.clone());
        }
    }

    let mut results: Vec<RagResult> = by_id
        .into_iter()
        .map(|(id, mut r)| {
            r.score = scores[&id];
            r
        })
        .collect();

    results.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.chunk_id.cmp(&b.chunk_id))
    });
    results
}

/// Combine multiple ranked result sets using Weighted Reciprocal Rank Fusion.
///
/// Each set `(results, weight)` contributes `weight / (k + rank + 1)` to its
/// members' scores. Allows primary query terms to strictly dominate
/// tie-breaking context terms (e.g. Turn 2+ clinical topic switches).
/// Ignores non-finite or non-positive weights, rejects invalid `k`, and breaks
/// ties deterministically by `chunk_id` ascending.
pub fn weighted_reciprocal_rank_fusion(
    weighted_sets: &[(&[RagResult], f32)],
    k: f32,
) -> Vec<RagResult> {
    if !k.is_finite() || k < 0.0 {
        return Vec::new();
    }

    let mut scores: HashMap<Uuid, f32> = HashMap::new();
    let mut by_id: HashMap<Uuid, RagResult> = HashMap::new();

    for &(set, weight) in weighted_sets {
        if !weight.is_finite() || weight <= 0.0 {
            continue;
        }
        for (rank, result) in set.iter().enumerate() {
            let id = result.chunk_id;
            let rrf_score = weight / (k + rank as f32 + 1.0);
            *scores.entry(id).or_insert(0.0) += rrf_score;
            by_id.entry(id).or_insert_with(|| result.clone());
        }
    }

    let mut results: Vec<RagResult> = by_id
        .into_iter()
        .map(|(id, mut r)| {
            r.score = scores[&id];
            r
        })
        .collect();

    results.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.chunk_id.cmp(&b.chunk_id))
    });
    results
}

/// Combine vector, BM25, and graph result sets using explicit weights.
///
/// For each document the combined score is the sum of `score * weight` across
/// whichever sets contain it. Results are sorted by combined score descending,
/// breaking ties deterministically by `chunk_id` ascending.
pub fn weighted_fusion(
    vector_results: &[RagResult],
    bm25_results: &[RagResult],
    graph_results: &[RagResult],
    vector_weight: f32,
    bm25_weight: f32,
    graph_weight: f32,
) -> Vec<RagResult> {
    let mut scores: HashMap<Uuid, f32> = HashMap::new();
    let mut by_id: HashMap<Uuid, RagResult> = HashMap::new();

    let sets: [(&[RagResult], f32); 3] = [
        (vector_results, vector_weight),
        (bm25_results, bm25_weight),
        (graph_results, graph_weight),
    ];

    for (set, weight) in &sets {
        if !weight.is_finite() {
            continue;
        }
        for result in set.iter() {
            let id = result.chunk_id;
            let contribution = if result.score.is_finite() {
                result.score * weight
            } else {
                0.0
            };
            *scores.entry(id).or_insert(0.0) += contribution;
            by_id.entry(id).or_insert_with(|| result.clone());
        }
    }

    let mut results: Vec<RagResult> = by_id
        .into_iter()
        .map(|(id, mut r)| {
            r.score = scores[&id];
            r
        })
        .collect();

    results.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.chunk_id.cmp(&b.chunk_id))
    });
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::rag::{RagChunkMetadata, SearchSource};

    fn make_result(id: u128, score: f32, content: &str) -> RagResult {
        RagResult {
            chunk_id: Uuid::from_u128(id),
            document_id: Uuid::from_u128(0),
            content: content.to_string(),
            score,
            source: SearchSource::Vector,
            metadata: RagChunkMetadata {
                document_title: None,
                chunk_index: 0,
                total_chunks: 1,
                page_number: None,
            },
        }
    }

    #[test]
    fn rrf_combines_two_sets() {
        // Result with id=1 appears at rank 0 in both sets — should have highest score
        let set_a = vec![make_result(1, 1.0, "doc 1"), make_result(2, 0.8, "doc 2")];
        let set_b = vec![make_result(1, 0.9, "doc 1"), make_result(3, 0.7, "doc 3")];

        let fused = reciprocal_rank_fusion(&[set_a, set_b], 60.0);
        assert!(!fused.is_empty());
        // id=1 appears at rank 0 in both sets, so it should be first
        assert_eq!(fused[0].chunk_id, Uuid::from_u128(1));
    }

    #[test]
    fn rrf_empty() {
        let result = reciprocal_rank_fusion(&[], 60.0);
        assert!(result.is_empty());

        let result2 = reciprocal_rank_fusion(&[vec![]], 60.0);
        assert!(result2.is_empty());
    }

    #[test]
    fn weighted_respects_weights() {
        // Only vector result with high weight — that result should win
        let vector = vec![make_result(1, 1.0, "vector doc")];
        let bm25 = vec![make_result(2, 1.0, "bm25 doc")];
        let graph: Vec<RagResult> = vec![];

        let fused = weighted_fusion(&vector, &bm25, &graph, 0.9, 0.1, 0.0);
        assert_eq!(fused.len(), 2);
        // id=1 score=0.9, id=2 score=0.1 — id=1 wins
        assert_eq!(fused[0].chunk_id, Uuid::from_u128(1));
    }

    #[test]
    fn weighted_combines_overlapping() {
        // id=1 appears in both vector and bm25
        let vector = vec![make_result(1, 0.8, "overlap doc")];
        let bm25 = vec![
            make_result(1, 0.6, "overlap doc"),
            make_result(2, 1.0, "other"),
        ];
        let graph: Vec<RagResult> = vec![];

        let fused = weighted_fusion(&vector, &bm25, &graph, 0.5, 0.5, 0.0);
        // id=1 combined: 0.8*0.5 + 0.6*0.5 = 0.7; id=2: 1.0*0.5 = 0.5
        assert_eq!(fused[0].chunk_id, Uuid::from_u128(1));
        let score_1 = fused[0].score;
        assert!((score_1 - 0.7).abs() < 1e-5, "score was {}", score_1);
    }

    #[test]
    fn weighted_rrf_lets_primary_term_beat_many_low_weight_prior_terms() {
        // Primary hit matches 1 list at weight 1.0; prior-only hit matches 15 lists
        // sharing a total weight budget of 0.25 (0.25 / 15 each).
        let primary = vec![make_result(1, 0.8, "endocrine TSH 6.8")];
        let prior_hit = vec![make_result(2, 0.9, "cardiology echo")];
        let prior_weight = 0.25_f32 / 15.0;

        let mut weighted_sets: Vec<(&[RagResult], f32)> = vec![(primary.as_slice(), 1.0)];
        for _ in 0..15 {
            weighted_sets.push((prior_hit.as_slice(), prior_weight));
        }

        let fused = weighted_reciprocal_rank_fusion(&weighted_sets, 60.0);
        assert_eq!(fused.len(), 2);
        assert_eq!(
            fused[0].chunk_id,
            Uuid::from_u128(1),
            "single primary term must outrank 15 bounded prior-turn terms"
        );
    }

    #[test]
    fn rrf_and_weighted_rrf_tie_break_deterministically_by_chunk_id() {
        // Equal RRF scores across disjoint sets must always order by chunk_id ascending.
        let set_a = vec![make_result(30, 0.9, "c30")];
        let set_b = vec![make_result(10, 0.9, "c10")];
        let set_c = vec![make_result(20, 0.9, "c20")];

        let expected = vec![
            Uuid::from_u128(10),
            Uuid::from_u128(20),
            Uuid::from_u128(30),
        ];
        for _ in 0..8 {
            let fused =
                reciprocal_rank_fusion(&[set_a.clone(), set_b.clone(), set_c.clone()], 60.0);
            let ids: Vec<Uuid> = fused.iter().map(|r| r.chunk_id).collect();
            assert_eq!(ids, expected);

            let w_fused = weighted_reciprocal_rank_fusion(
                &[
                    (set_a.as_slice(), 1.0),
                    (set_b.as_slice(), 1.0),
                    (set_c.as_slice(), 1.0),
                ],
                60.0,
            );
            let w_ids: Vec<Uuid> = w_fused.iter().map(|r| r.chunk_id).collect();
            assert_eq!(w_ids, expected);
        }
    }

    #[test]
    fn rrf_guards_nan_weights_and_invalid_k() {
        let valid = vec![make_result(1, 0.8, "valid")];
        let poisoned = vec![make_result(2, 0.9, "poisoned")];

        // Non-finite or non-positive weights are ignored rather than poisoning scores.
        let fused = weighted_reciprocal_rank_fusion(
            &[
                (valid.as_slice(), 1.0),
                (poisoned.as_slice(), f32::NAN),
                (poisoned.as_slice(), f32::INFINITY),
                (poisoned.as_slice(), -0.5),
                (poisoned.as_slice(), 0.0),
            ],
            60.0,
        );
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].chunk_id, Uuid::from_u128(1));
        assert!(fused[0].score.is_finite());

        // Invalid `k` (NaN, Inf, negative) returns empty safely.
        for bad_k in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0] {
            assert!(reciprocal_rank_fusion(std::slice::from_ref(&valid), bad_k).is_empty());
            assert!(weighted_reciprocal_rank_fusion(&[(valid.as_slice(), 1.0)], bad_k).is_empty());
        }
    }
}
