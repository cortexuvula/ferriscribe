//! System and user prompt builders for SOAP note generation.
//!
//! The system prompt uses a default template with placeholder tokens
//! (`{icd_label}`, `{icd_instruction}`, `{template_guidance}`). A user-supplied
//! `custom_prompt` overrides the default template; placeholders in either are
//! resolved at generation time via [`prompt_resolver::resolve_prompt`](crate::prompt_resolver::resolve_prompt).
//!
//! # Module layout
//!
//! - `prompt_template` — the built-in default prompt and [`build_soap_prompt`].
//! - `user_prompt` — [`build_user_prompt`], plus the `sanitize_prompt` helper.
//! - `postprocess` — markdown cleanup, section formatting, and ICD code
//!   extraction (codes are stripped from the note and returned for
//!   `metadata.icd_codes`) on AI output.
//!
//! # Critical Constraint: Anti-Fabrication
//!
//! The default SOAP system prompt is a precision instrument (~280 lines).
//! Background-supplied patient context (medications, allergies, conditions,
//! supplementary notes) populates **historical Subjective fields only** —
//! it must never alter today's Objective findings, Assessment, Differential
//! Diagnosis, or Plan. The prompt contains explicit guards, a FORBIDDEN
//! INFERENCES block, two few-shot examples demonstrating disciplined
//! extraction, and a 10-point self-check checklist.
//!
//! If you modify the prompt, run the full test suite for this module — the
//! tests encode dozens of invariants about prompt structure, section ordering,
//! and fabrication guards.

use medical_core::icd::IcdEntry;
use medical_core::types::settings::{IcdVersion, SoapTemplate};

mod postprocess;
mod prompt_template;
pub(crate) mod user_prompt;

pub mod icd_selector;

pub use postprocess::{ExtractedIcdCode, IcdKind, extract_icd_codes, postprocess_soap};
// Crate-visible in test builds only, for the anti-drift suite in
// `crate::markdown` (pins clean_text's contract next to strip_markdown's).
#[cfg(test)]
pub(crate) use postprocess::clean_text;
pub use prompt_template::{build_soap_prompt, default_soap_prompt};
pub use user_prompt::build_user_prompt;

/// Inputs to [`build_soap_prompt`].
///
/// Controls which template variant, ICD version, and optional custom override
/// are used when constructing the SOAP system prompt.
#[derive(Debug, Clone)]
pub struct SoapPromptConfig {
    /// Template variant that selects template-specific guidance text
    /// (e.g., "focus on changes since last visit" for FollowUp).
    pub template: SoapTemplate,
    /// ICD version used to select the ICD code label and instruction
    /// placeholders. Threaded as an enum rather than a display string so
    /// a typo in one of the three call sites cannot silently disable
    /// ICD-9 selection.
    pub icd_version: IcdVersion,
    /// User-supplied override for the entire system prompt. Empty string is
    /// treated as absent and falls back to the default template.
    pub custom_prompt: Option<String>,
    /// The selected specialty pack's SOAP prompt body (`soap_prompt.md`),
    /// when a specialty is selected and its pack provides one. Assembled
    /// with the compiled-in safety block; loses to `custom_prompt`, wins
    /// over the built-in default. `None` falls back to the default.
    pub specialty_prompt: Option<String>,
    /// Clinically relevant diagnostic code candidates selected from the
    /// visit's source text for the configured `icd_version` (BC MSP ICD-9,
    /// CDC/CMS ICD-10-CM, or WHO ICD-11 MMS). Injected into the prompt as a
    /// constrained vocabulary so the model selects from accepted codes rather
    /// than fabricating.
    pub icd_candidates: Vec<IcdEntry>,
}

impl Default for SoapPromptConfig {
    fn default() -> Self {
        Self {
            template: SoapTemplate::FollowUp,
            icd_version: IcdVersion::Icd9,
            custom_prompt: None,
            specialty_prompt: None,
            icd_candidates: vec![],
        }
    }
}
