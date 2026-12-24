//! ICD diagnostic code lookup tool.
//!
//! Searches the bundled offline ICD catalogs:
//! - BC MSP ICD-9 (7,122 codes)
//! - CDC/CMS FY2026 ICD-10-CM (~74,719 billable codes)
//! - WHO ICD-11 MMS 2025-01 (~35,339 entries, preserving official WHO URIs)
//!
//! Honors the `version` parameter (`ICD-9`, `ICD-10`, `ICD-11`, `both`, `all`)
//! case-insensitively and tolerantly (`icd9`, `icd-9`, `icd10`, `icd-11`, etc.).

use std::collections::HashSet;

use async_trait::async_trait;
use medical_core::{
    error::AppResult,
    icd::{self, IcdCodeSystem},
    icd9,
    traits::Tool,
    types::{ToolDef, ToolOutput},
};
use serde_json::json;

/// Tool for looking up ICD diagnostic codes across all bundled offline catalogs.
///
/// Registered as `search_icd_codes`. Kept stateless (unit struct) so
/// `ToolRegistry::with_defaults()` remains simple; per-request default ICD
/// version routing is injected by `AgentOrchestrator::execute` from
/// `AgentContext.icd_version`.
pub struct IcdLookupTool;

/// Maximum results returned per code system for a single chat lookup.
const MAX_RESULTS_PER_SYSTEM: usize = 25;

fn system_label(system: IcdCodeSystem) -> &'static str {
    match system {
        IcdCodeSystem::Icd9 => "ICD-9",
        IcdCodeSystem::Icd10 => "ICD-10",
        IcdCodeSystem::Icd11 => "ICD-11",
    }
}

fn search_catalog(system: IcdCodeSystem, query: &str) -> Vec<serde_json::Value> {
    let cat = icd::catalog(system);
    let entries = cat.entries();
    let qualified = cat.qualified_descriptions();
    let query_trimmed = query.trim();
    let query_lower = query_trimmed.to_lowercase();
    let query_upper = query_trimmed.to_ascii_uppercase();
    let query_tokens: Vec<String> = query_lower.split_whitespace().map(str::to_string).collect();

    // Candidate index gathering: exact normalized code lookup + inverted index
    // token hits (avoids O(74k) linear scan on large ICD-10-CM / ICD-11 catalogs),
    // with substring fallback only when token_index finds no short-token hits.
    let mut candidate_indices: HashSet<usize> = HashSet::new();
    for form in icd::normalized_forms(system, query_trimmed) {
        if let Some(&idx) = cat.code_to_idx().get(&form) {
            candidate_indices.insert(idx);
        }
    }
    let token_index = cat.token_index();
    for tok in icd9::tokenize_desc(&query_lower) {
        if let Some(indices) = token_index.get(&tok) {
            candidate_indices.extend(indices.iter().copied());
        }
    }

    // Fallback prefix/substring scan if query is a short prefix or code stem
    // that did not produce 3+-char description tokens (e.g. "I10", "BA00", "401").
    if candidate_indices.is_empty() {
        for (idx, entry) in entries.iter().enumerate() {
            if entry.code.starts_with(&query_upper)
                || qualified[idx].to_lowercase().contains(&query_lower)
            {
                candidate_indices.insert(idx);
            }
        }
    } else if query_upper
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.')
    {
        // Also surface code prefix matches (e.g. querying "401" finds 401.9).
        for (idx, entry) in entries.iter().enumerate() {
            if entry.code.starts_with(&query_upper) {
                candidate_indices.insert(idx);
            }
        }
    }

    let querying_extension = system == IcdCodeSystem::Icd11 && query_upper.starts_with('X');
    let normalized_set: HashSet<String> = icd::normalized_forms(system, query_trimmed)
        .into_iter()
        .collect();

    let mut scored: Vec<(usize, &str, serde_json::Value)> = Vec::new();
    for idx in candidate_indices {
        let entry = &entries[idx];
        // Exclude WHO Chapter X extension codes from diagnosis searches unless
        // the caller explicitly queried an extension code (e.g. "XK9K").
        if entry.is_extension && !querying_extension {
            continue;
        }
        let qdesc = &qualified[idx];
        let searchable = format!("{} {}", entry.code, qdesc).to_lowercase();
        let mut score: usize = 0;

        if normalized_set.contains(&entry.code) || entry.code.eq_ignore_ascii_case(query_trimmed) {
            score += 20;
        } else if entry.code.starts_with(&query_upper) {
            score += 6;
        }
        if searchable.contains(&query_lower) {
            score += 8;
        }
        score += query_tokens
            .iter()
            .filter(|w| searchable.contains(w.as_str()))
            .count()
            * 2;

        if score > 0 {
            let mut obj = json!({
                "code": entry.code,
                "description": entry.description,
                "category": entry.category,
                "version": system_label(system),
            });
            if qdesc != &entry.description {
                obj["display_description"] = json!(qdesc);
            }
            if let Some(ref uri) = entry.uri {
                obj["uri"] = json!(uri);
            }
            scored.push((score, entry.code.as_str(), obj));
        }
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    scored
        .into_iter()
        .take(MAX_RESULTS_PER_SYSTEM)
        .map(|(_, _, v)| v)
        .collect()
}

#[async_trait]
impl Tool for IcdLookupTool {
    fn definition(&self) -> ToolDef {
        ToolDef {
            name: "search_icd_codes".into(),
            description: "Search for ICD diagnostic codes matching a clinical query across the bundled offline ICD-9 (BC MSP), ICD-10-CM, and WHO ICD-11 MMS catalogs. Returns matching codes with official descriptions.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Clinical term, condition, or keyword to search for"
                    },
                    "version": {
                        "type": "string",
                        "enum": ["ICD-9", "ICD-10", "ICD-11", "both", "all"],
                        "description": "ICD version to search. Defaults to ICD-9 (BC MSP billing standard) unless overridden by user settings.",
                        "default": "ICD-9"
                    }
                },
                "required": ["query"]
            }),
        }
    }

    async fn execute(&self, arguments: serde_json::Value) -> AppResult<ToolOutput> {
        let query = arguments
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();

        if query.is_empty() {
            return Ok(ToolOutput::error("query parameter is required"));
        }

        let raw_version = arguments
            .get("version")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("ICD-9");
        let version_norm: String = raw_version
            .chars()
            .filter(|c| !matches!(c, '-' | '_' | ' '))
            .map(|c| c.to_ascii_lowercase())
            .collect();

        let (version, systems): (&str, &[IcdCodeSystem]) = match version_norm.as_str() {
            "icd9" | "9" => ("ICD-9", &[IcdCodeSystem::Icd9]),
            "icd10" | "10" | "icd10cm" => ("ICD-10", &[IcdCodeSystem::Icd10]),
            "icd11" | "11" | "icd11mms" => ("ICD-11", &[IcdCodeSystem::Icd11]),
            "both" => ("both", &[IcdCodeSystem::Icd9, IcdCodeSystem::Icd10]),
            "all" => (
                "all",
                &[
                    IcdCodeSystem::Icd9,
                    IcdCodeSystem::Icd10,
                    IcdCodeSystem::Icd11,
                ],
            ),
            _ => (raw_version, &[]),
        };

        if systems.is_empty() {
            return Ok(ToolOutput::error(format!(
                "Unsupported ICD version '{raw_version}'. Valid values are 'ICD-9', 'ICD-10', 'ICD-11', 'both', or 'all'."
            )));
        }

        // Offload catalog initialization and scans (~75k ICD-10 / ~35k ICD-11
        // entries) onto the blocking pool so async runtime workers never stall.
        let systems_vec = systems.to_vec();
        let query_owned = query.clone();
        let results = tokio::task::spawn_blocking(move || {
            let mut results = Vec::new();
            for system in systems_vec {
                results.extend(search_catalog(system, &query_owned));
            }
            results
        })
        .await
        .map_err(|e| {
            medical_core::error::AppError::agent(format!("ICD lookup task failed: {e}"))
        })?;

        if results.is_empty() {
            Ok(ToolOutput::success(format!(
                "No {} codes found matching '{}'. Consider refining your search terms.",
                version,
                query.to_lowercase()
            )))
        } else {
            let content = serde_json::to_string_pretty(&json!({
                "query": query.to_lowercase(),
                "version": version,
                "count": results.len(),
                "results": results
            }))
            .unwrap_or_else(|_| "serialization error".into());
            Ok(ToolOutput::success(content))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lookup_icd9_hypertension_finds_401() {
        let tool = IcdLookupTool;
        let result = tool
            .execute(json!({"query": "hypertension", "version": "ICD-9"}))
            .await
            .unwrap();
        assert!(!result.is_error);
        assert!(result.content.contains("401"));
        assert!(result.content.contains("ICD-9"));
    }

    #[tokio::test]
    async fn lookup_icd10_hypertension_and_covid_use_real_catalog() {
        let tool = IcdLookupTool;
        let result = tool
            .execute(json!({"query": "hypertension", "version": "ICD-10"}))
            .await
            .unwrap();
        assert!(!result.is_error);
        assert!(result.content.contains("I10"));
        assert!(result.content.contains("ICD-10"));
        assert!(!result.content.contains("\"version\": \"ICD-9\""));

        // Proves real 74k catalog is used (U07.1 was never in the old 10-code stub).
        let covid = tool
            .execute(json!({"query": "U07.1", "version": "icd10"}))
            .await
            .unwrap();
        assert!(!covid.is_error);
        assert!(covid.content.contains("COVID-19"));
    }

    #[tokio::test]
    async fn lookup_icd11_finds_real_who_codes_with_uris() {
        let tool = IcdLookupTool;
        let result = tool
            .execute(json!({"query": "hypertension", "version": "ICD-11"}))
            .await
            .unwrap();
        assert!(!result.is_error);
        assert!(result.content.contains("BA00"));
        assert!(result.content.contains("ICD-11"));
        assert!(result.content.contains("http://id.who.int/icd/"));

        // Case-insensitive variant "icd-11" and exact stem code lookup "1A00".
        let cholera = tool
            .execute(json!({"query": "1A00", "version": "icd-11"}))
            .await
            .unwrap();
        assert!(!cholera.is_error);
        assert!(cholera.content.contains("Cholera"));
        assert!(cholera.content.contains("http://id.who.int/icd/"));
    }

    #[tokio::test]
    async fn lookup_default_version_is_icd9() {
        let tool = IcdLookupTool;
        let result = tool.execute(json!({"query": "asthma"})).await.unwrap();
        assert!(!result.is_error);
        assert!(result.content.contains("ICD-9"));
        assert!(result.content.contains("493"));
    }

    #[tokio::test]
    async fn lookup_both_and_all_return_expected_versions() {
        let tool = IcdLookupTool;
        let both = tool
            .execute(json!({"query": "diabetes", "version": "both"}))
            .await
            .unwrap();
        assert!(!both.is_error);
        assert!(both.content.contains("ICD-9"));
        assert!(both.content.contains("ICD-10"));
        assert!(!both.content.contains("ICD-11"));

        let all = tool
            .execute(json!({"query": "diabetes", "version": "all"}))
            .await
            .unwrap();
        assert!(!all.is_error);
        assert!(all.content.contains("ICD-9"));
        assert!(all.content.contains("ICD-10"));
        assert!(all.content.contains("ICD-11"));
    }

    #[tokio::test]
    async fn lookup_unknown_returns_empty() {
        let tool = IcdLookupTool;
        let result = tool
            .execute(json!({"query": "xyzzy_nonexistent_condition_12345", "version": "ICD-9"}))
            .await
            .unwrap();
        assert!(!result.is_error);
        assert!(result.content.contains("No ICD-9 codes found"));
    }

    #[tokio::test]
    async fn lookup_empty_query_returns_error() {
        let tool = IcdLookupTool;
        let result = tool.execute(json!({"query": ""})).await.unwrap();
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn lookup_invalid_version_returns_actionable_error() {
        let tool = IcdLookupTool;
        let result = tool
            .execute(json!({"query": "hypertension", "version": "SNOMED"}))
            .await
            .unwrap();
        assert!(result.is_error, "invalid version must return error");
        assert!(result.content.contains("Unsupported ICD version"));
        assert!(result.content.contains("ICD-9"));
    }

    #[tokio::test]
    async fn lookup_icd9_caps_results() {
        let tool = IcdLookupTool;
        let result = tool
            .execute(json!({"query": "pain", "version": "ICD-9"}))
            .await
            .unwrap();
        assert!(!result.is_error);
        let parsed: serde_json::Value = serde_json::from_str(&result.content).unwrap_or_default();
        let count = parsed.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
        assert!(count <= MAX_RESULTS_PER_SYSTEM as u64);
    }

    #[tokio::test]
    async fn lookup_exact_code_match_ranks_first() {
        let tool = IcdLookupTool;
        let result = tool
            .execute(json!({"query": "401.9", "version": "ICD-9"}))
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result.content).unwrap_or_default();
        let first = parsed
            .get("results")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first());
        assert_eq!(
            first.and_then(|r| r.get("code")).and_then(|c| c.as_str()),
            Some("401.9")
        );
    }

    #[tokio::test]
    async fn lookup_case_insensitive_version_variants_across_all_three_systems() {
        let tool = IcdLookupTool;
        for (v, expected_ver) in [
            ("icd9", "ICD-9"),
            ("icd-9", "ICD-9"),
            ("ICD-9", "ICD-9"),
            ("icd10", "ICD-10"),
            ("icd-10", "ICD-10"),
            ("ICD-10", "ICD-10"),
            ("icd11", "ICD-11"),
            ("icd-11", "ICD-11"),
            ("ICD-11", "ICD-11"),
        ] {
            let res = tool
                .execute(json!({"query": "hypertension", "version": v}))
                .await
                .unwrap();
            assert!(!res.is_error, "variant {v} must succeed");
            assert!(
                res.content
                    .contains(&format!("\"version\": \"{expected_ver}\"")),
                "variant {v} must return {expected_ver}: {}",
                res.content
            );
        }
    }

    #[tokio::test]
    async fn lookup_icd9_searches_parent_qualified_descriptions_and_preserves_official_title() {
        let tool = IcdLookupTool;
        let res = tool
            .execute(json!({"query": "lumbar sprain", "version": "ICD-9"}))
            .await
            .unwrap();
        assert!(!res.is_error);
        let parsed: serde_json::Value = serde_json::from_str(&res.content).unwrap_or_default();
        let rows = parsed["results"].as_array().expect("results");
        let row = rows
            .iter()
            .find(|r| r["code"].as_str() == Some("847.2"))
            .expect("847.2 must appear for lumbar sprain");
        assert_eq!(row["description"].as_str(), Some("LUMBAR"));
        assert!(
            row["display_description"]
                .as_str()
                .is_some_and(|d| d.contains("SPRAINS AND STRAINS") && d.contains("LUMBAR"))
        );
    }
}
