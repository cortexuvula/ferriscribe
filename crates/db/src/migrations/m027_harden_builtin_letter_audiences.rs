//! Migration 027: harden the 6 seeded built-in `letter_audiences` rows.
//!
//! Updates each built-in audience's `system_prompt` and `user_template` ONLY
//! when the stored column still matches its original `m006` seeded text (so
//! any clinician customisation made prior to this migration is preserved):
//!
//! - **Insurance Company** (`00000000-0000-0000-0000-000000000002`): removes
//!   the hardcoded demand for ICD-10 and CPT codes and instructs the model to
//!   include only diagnosis or billing codes explicitly present in the source
//!   note (never inventing codes).
//! - **Tax Authority** (`00000000-0000-0000-0000-000000000003`): instructs
//!   the model to include only dates, treatments, and costs explicitly present
//!   in the source note — never inventing costs or dates.
//! - **All 6 built-in audiences**: adds clear anti-fabrication (`[NOT IN SOURCE: ...]`)
//!   and plain-text output guardrails.

use rusqlite::Connection;

use crate::DbResult;

const MIGRATION_TIMESTAMP: &str = "2026-12-21T00:00:00Z";

struct BuiltinAudienceUpgrade {
    id: &'static str,
    old_system_prompt: &'static str,
    new_system_prompt: &'static str,
    old_user_template: Option<&'static str>,
    new_user_template: Option<&'static str>,
}

const UPGRADES: &[BuiltinAudienceUpgrade] = &[
    BuiltinAudienceUpgrade {
        id: "00000000-0000-0000-0000-000000000001",
        old_system_prompt: "You are a medical scribe assistant helping to write patient-friendly correspondence. Use clear, plain language the patient can understand. Avoid unexplained medical jargon. Be empathetic and professional.",
        new_system_prompt: "You are a medical scribe assistant helping to write patient-friendly correspondence. Use clear, plain language the patient can understand. Avoid unexplained medical jargon. Be empathetic and professional. Rely strictly on facts present in the source note; never invent diagnoses, medications, dosages, dates, or clinical details — omit missing details or use [NOT IN SOURCE: ...] placeholders. Do not use markdown formatting; write in plain text only.",
        old_user_template: None,
        new_user_template: None,
    },
    BuiltinAudienceUpgrade {
        id: "00000000-0000-0000-0000-000000000002",
        old_system_prompt: "You are a medical scribe assistant writing formal correspondence for insurance companies. Use precise medical necessity language, reference ICD-10 and CPT codes where applicable, and structure the letter to justify medical necessity for the requested service or treatment.",
        new_system_prompt: "You are a medical scribe assistant writing formal correspondence for insurance companies. Use precise medical necessity language and structure the letter to justify medical necessity for the requested service or treatment. Include only diagnosis or billing codes explicitly present in the source note — never invent or guess ICD-9, ICD-10, or CPT codes, dosages, dates, or clinical findings; omit missing details or mark them with [NOT IN SOURCE: ...]. Do not use markdown formatting; write in plain text only.",
        old_user_template: Some(
            "Please write a {letter_type} letter for the insurance company based on the following SOAP note. Include a medical necessity statement, relevant diagnosis codes (ICD-10), and procedure codes (CPT) if applicable:\n\n{time_date}\n\n{soap_note}",
        ),
        new_user_template: Some(
            "Please write a {letter_type} letter for the insurance company based on the following SOAP note. Include a medical necessity statement and include only diagnosis or billing codes explicitly present in the source note (do not invent codes; omit or mark missing required details with [NOT IN SOURCE: ...]):\n\n{time_date}\n\n{soap_note}",
        ),
    },
    BuiltinAudienceUpgrade {
        id: "00000000-0000-0000-0000-000000000003",
        old_system_prompt: "You are a medical scribe assistant writing correspondence for tax authorities or disability benefit agencies. Focus on factual timeline, expense justification, and medical necessity. Use formal, objective language.",
        new_system_prompt: "You are a medical scribe assistant writing correspondence for tax authorities or disability benefit agencies. Focus on factual timeline, treatment summary, and medical necessity using formal, objective language. Include only dates, treatments, and costs explicitly present in the source note — never invent costs, fees, dates, diagnoses, or clinical details; omit missing details or mark them with [NOT IN SOURCE: ...]. Do not use markdown formatting; write in plain text only.",
        old_user_template: Some(
            "Please write a {letter_type} letter for the tax authority based on the following SOAP note. Include service dates, cost justification, and medical necessity for the expenses or disability claim:\n\n{time_date}\n\n{soap_note}",
        ),
        new_user_template: Some(
            "Please write a {letter_type} letter for the tax authority based on the following SOAP note. Include only service dates, treatments, costs, and medical necessity facts explicitly present in the source note — never invent costs or dates (mark missing required details with [NOT IN SOURCE: ...]):\n\n{time_date}\n\n{soap_note}",
        ),
    },
    BuiltinAudienceUpgrade {
        id: "00000000-0000-0000-0000-000000000004",
        old_system_prompt: "You are a medical scribe assistant writing professional referral correspondence to a specialist or consultant. Use clinical detail, professional peer tone, and include relevant history, findings, and specific questions for the consultant.",
        new_system_prompt: "You are a medical scribe assistant writing professional referral correspondence to a specialist or consultant. Use clinical detail, professional peer tone, and include relevant history, findings, and specific questions for the consultant. Rely strictly on facts present in the source note — never invent diagnoses, findings, medications, dosages, dates, or provider names; omit missing details or use [NOT IN SOURCE: ...] placeholders. Do not use markdown formatting; write in plain text only.",
        old_user_template: Some(
            "Please write a {letter_type} referral letter to the specialist based on the following SOAP note. Include relevant medical history, objective findings, and specific questions or requests for the consultant:\n\n{time_date}\n\n{soap_note}",
        ),
        new_user_template: Some(
            "Please write a {letter_type} referral letter to the specialist based on the following SOAP note. Include only relevant medical history, objective findings, and specific questions or requests present in the source note (do not invent clinical details):\n\n{time_date}\n\n{soap_note}",
        ),
    },
    BuiltinAudienceUpgrade {
        id: "00000000-0000-0000-0000-000000000005",
        old_system_prompt: "You are a medical scribe assistant writing correspondence for employers or educational institutions. Focus on functional limitations, recommended accommodations, and fitness-for-duty. Keep medical details minimal and HIPAA-compliant.",
        new_system_prompt: "You are a medical scribe assistant writing correspondence for employers or educational institutions. Focus on functional limitations, recommended accommodations, and fitness-for-duty. Keep medical details minimal and HIPAA-compliant. Rely strictly on facts present in the source note — never invent dates, work restrictions, accommodations, or clinical details; omit missing details or use [NOT IN SOURCE: ...] placeholders. Do not use markdown formatting; write in plain text only.",
        old_user_template: Some(
            "Please write a {letter_type} letter for the employer or school based on the following SOAP note. Focus on functional limitations and recommended accommodations. Avoid unnecessary medical details:\n\n{time_date}\n\n{soap_note}",
        ),
        new_user_template: Some(
            "Please write a {letter_type} letter for the employer or school based on the following SOAP note. Focus on functional limitations and recommended accommodations explicitly supported by the source note, avoiding unnecessary medical details and never inventing dates or restrictions:\n\n{time_date}\n\n{soap_note}",
        ),
    },
    BuiltinAudienceUpgrade {
        id: "00000000-0000-0000-0000-000000000006",
        old_system_prompt: "You are a medical scribe assistant writing formal medical opinion letters for legal proceedings or court. Use objective, factual language. Include chronological timeline, clinical findings, and professional medical opinion.",
        new_system_prompt: "You are a medical scribe assistant writing formal medical opinion letters for legal proceedings or court. Use objective, factual language. Include chronological timeline, clinical findings, and professional medical opinion strictly grounded in the source note — never invent dates, findings, diagnoses, or conclusions not present in the source; omit missing details or use [NOT IN SOURCE: ...] placeholders. Do not use markdown formatting; write in plain text only.",
        old_user_template: Some(
            "Please write a {letter_type} letter for legal or court purposes based on the following SOAP note. Include a chronological timeline, objective clinical findings, and your professional medical opinion:\n\n{time_date}\n\n{soap_note}",
        ),
        new_user_template: Some(
            "Please write a {letter_type} letter for legal or court purposes based on the following SOAP note. Include only chronological timeline items, objective clinical findings, and medical opinions supported by the source note (never invent dates or findings):\n\n{time_date}\n\n{soap_note}",
        ),
    },
];

pub fn up(conn: &Connection) -> DbResult<()> {
    for upgrade in UPGRADES {
        conn.execute(
            "UPDATE letter_audiences
                SET system_prompt = ?1,
                    updated_at = ?2
              WHERE id = ?3
                AND is_builtin = 1
                AND system_prompt = ?4",
            rusqlite::params![
                upgrade.new_system_prompt,
                MIGRATION_TIMESTAMP,
                upgrade.id,
                upgrade.old_system_prompt,
            ],
        )?;

        if let (Some(old_tmpl), Some(new_tmpl)) =
            (upgrade.old_user_template, upgrade.new_user_template)
        {
            conn.execute(
                "UPDATE letter_audiences
                    SET user_template = ?1,
                        updated_at = ?2
                  WHERE id = ?3
                    AND is_builtin = 1
                    AND user_template = ?4",
                rusqlite::params![new_tmpl, MIGRATION_TIMESTAMP, upgrade.id, old_tmpl],
            )?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;
    use uuid::Uuid;

    use crate::LetterAudiencesRepo;
    use crate::migrations::{MigrationEngine, all_migrations};

    #[test]
    fn hardens_all_six_builtin_audiences_on_fresh_migration() {
        let conn = Connection::open_in_memory().unwrap();
        MigrationEngine::migrate(&conn).expect("migrate");

        let audiences = LetterAudiencesRepo::list_all(&conn).expect("list_all");
        assert_eq!(audiences.len(), 6);

        for aud in &audiences {
            assert!(aud.is_builtin);
            assert!(
                aud.system_prompt.contains("[NOT IN SOURCE: ...]"),
                "built-in '{}' should include anti-fabrication placeholder guidance",
                aud.name
            );
            assert!(
                aud.system_prompt.contains("plain text only"),
                "built-in '{}' should include plain-text guidance",
                aud.name
            );
        }

        // Insurance Company: no hardcoded demand for ICD-10/CPT codes.
        let insurance_id = Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap();
        let insurance = LetterAudiencesRepo::get_by_id(&conn, &insurance_id).unwrap();
        assert!(
            !insurance
                .system_prompt
                .contains("reference ICD-10 and CPT codes"),
            "Insurance system prompt must not demand ICD-10/CPT codes"
        );
        assert!(
            insurance
                .system_prompt
                .contains("explicitly present in the source note")
        );
        let ins_tmpl = insurance
            .user_template
            .as_deref()
            .expect("Insurance should have user_template");
        assert!(!ins_tmpl.contains("(ICD-10)") && !ins_tmpl.contains("(CPT)"));
        assert!(ins_tmpl.contains("{letter_type}"));
        assert!(ins_tmpl.contains("{time_date}"));
        assert!(ins_tmpl.contains("{soap_note}"));

        // Tax Authority: source-only dates, treatments, and costs.
        let tax_id = Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap();
        let tax = LetterAudiencesRepo::get_by_id(&conn, &tax_id).unwrap();
        assert!(
            tax.system_prompt
                .contains("never invent costs, fees, dates")
        );
        let tax_tmpl = tax
            .user_template
            .as_deref()
            .expect("Tax Authority should have user_template");
        assert!(tax_tmpl.contains("never invent costs or dates"));
        assert!(tax_tmpl.contains("{letter_type}"));
        assert!(tax_tmpl.contains("{time_date}"));
        assert!(tax_tmpl.contains("{soap_note}"));

        // Patient keeps NULL user_template.
        let patient_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let patient = LetterAudiencesRepo::get_by_id(&conn, &patient_id).unwrap();
        assert!(patient.user_template.is_none());
    }

    #[test]
    fn preserves_user_customized_builtin_row_when_upgrading_from_v26() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_version (
                version INTEGER NOT NULL,
                name TEXT NOT NULL,
                applied_at TEXT NOT NULL DEFAULT (datetime('now'))
            );",
        )
        .unwrap();

        // Run migrations 1..=26 manually to simulate an existing v26 database.
        for m in all_migrations().iter().filter(|m| m.version <= 26) {
            (m.up)(&conn).expect("apply migration <= 26");
            conn.execute(
                "INSERT INTO schema_version (version, name) VALUES (?1, ?2)",
                rusqlite::params![m.version, m.name],
            )
            .unwrap();
        }

        // Simulate a clinician who customised Insurance Company's system_prompt
        // prior to v27, while leaving its user_template and Tax Authority untouched.
        conn.execute(
            "UPDATE letter_audiences SET system_prompt = ?1 WHERE id = ?2",
            rusqlite::params![
                "My custom insurance prompt.",
                "00000000-0000-0000-0000-000000000002"
            ],
        )
        .unwrap();

        let applied = MigrationEngine::migrate(&conn).expect("upgrade from v26");
        assert_eq!(
            applied,
            all_migrations().iter().filter(|m| m.version > 26).count() as u32
        );

        let insurance_id = Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap();
        let insurance = LetterAudiencesRepo::get_by_id(&conn, &insurance_id).unwrap();
        assert_eq!(
            insurance.system_prompt, "My custom insurance prompt.",
            "customised system_prompt must not be clobbered"
        );
        assert!(
            insurance
                .user_template
                .as_deref()
                .unwrap()
                .contains("do not invent codes"),
            "unmodified user_template should still be upgraded"
        );

        let tax_id = Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap();
        let tax = LetterAudiencesRepo::get_by_id(&conn, &tax_id).unwrap();
        assert!(
            tax.system_prompt
                .contains("never invent costs, fees, dates")
        );

        // Idempotent re-run.
        super::up(&conn).expect("idempotent re-run");
        let insurance_after = LetterAudiencesRepo::get_by_id(&conn, &insurance_id).unwrap();
        assert_eq!(insurance_after.system_prompt, "My custom insurance prompt.");
    }
}
