# Runbook — backup source qualification (Stage07 B2b2)

Marker FERRISCRIBE-DB-SAFETY-STAGE07-20261106. How a source operator
imports the admin trust export, saves the remote target configuration,
and what the source job then does — with NO schedule installation and
NO verifier privilege on the source side.

## Roles

- **Target/agent operator (admin)** — provisions the qualified target
  and its verifier identity; exports the NONSECRET source
  qualification JSON (below).
- **Source operator (this runbook)** — imports that export into the
  app and saves the target configuration.
- **Independent verifier operator** — separately provisioned and
  invoked; the source NEVER launches, schedules or calls it. See
  `verifier-offline-provisioning.md`.

## 1. The admin trust export (nonsecret)

```json
{
  "version": 1,
  "target_url": "https://backup.example.com",
  "target_id": "0f0e0d0c-0b0a-4901-8201-030405060708",
  "recovery_domain": "<64 lowercase hex>",
  "key_epoch": 1,
  "verifier_epoch": 1,
  "scope": "DEVICE",
  "trust_root_pem": "<single CA PEM or null>"
}
```

- snake_case, version 1, unknown/duplicate fields REJECTED.
- `target_url` must be an HTTPS origin equal to the configured source
  target URL (no userinfo/query/fragment/path).
- `recovery_domain` must equal the domain of THIS machine's actual
  wrapping key — checked locally before any upload.
- Max 64 KiB JSON / 32 KiB PEM. It contains NO verifier token, state
  key, wrapping key or admin secret — it is safe to paste as text.

## 2. Import + save (app, no schedule required)

1. Settings → Backup → **Switch to remote target**.
2. Paste the target URL, the append token, and the admin trust export
   into the "trust export" textarea.
3. **Save target configuration** — this validates and persists the
   destination, token (encrypted, existing setting) and expectations
   in ONE transaction. It does NOT install, modify or remove any
   schedule; the macOS schedule remains an explicit separate action.
   - Re-saving the SAME target with a blank token preserves the stored
     token and expectations (time-only reinstall).
   - Switching to a different URL requires a new token + new export.
   - Switching back to a folder destination clears remote
     expectations.
   - An invalid/oversized/duplicate-field export is refused and leaves
     the stored config untouched.

## 3. Probe (optional)

`Test target` performs a checked HTTPS capability probe with the
stored append credential and the imported expectations. It never
enrolls anything, mutates no anchors/config, and never accepts a
legacy listing as capability certification.

## 4. Run now

`Back up now` drives the real source job: drill → local durable commit
→ qualified upload → bounded CURRENT readback. Outcomes are rendered
honestly:

- `awaitingVerification` — upload accepted and durable, NOT yet
  verified. CLI exit 0 means QUEUED, never verified.
- `verified` — the independently operated verifier promoted this
  candidate and the readback observed it as CURRENT.
- `failed` / `skipped` — honest failure/skip; the local lastgood is
  retained (KEEP_N=1 pending successors never evict it).

## 5. CLI

The sidecar CLI reads the SAME saved configuration (read-only) under
the existing-only key and a BackupReader lease; no migration, no
source-side key minting, and a command-line URL override that does not
match the saved expectations is refused by the job itself.

## 6. What the source will never do

- No verifier/admin/target-state secret on any source path, argv, log
  or DTO.
- No POST to `/qualify` or `/challenges` (append credential is
  refused with 403 on every verifier-only route).
- No remote prune; no verifier launch/schedule/call; no trust-on-
  first-use from live capabilities.
