# FerriScribe backup verifier — protected offline provisioning runbook (Stage06 B2b1)

Status: **implementation runbook**. The native verifier/launcher binaries are
authored and BUILT in this repository but are **not executed by the writer**;
native execution (J8) happens only after independent exact-byte qualification
of launcher/policy/build/entrypoint in the SAME-card Codie review. This
runbook is the production provisioning contract for a separate-principal
verifier host.

## 1. Trust model (what the verifier is and is not)

- The verifier is a **key-free third party** on the TARGET side of the
  backup relationship. It holds: its own verifier token (a TARGET-issued
  capability), the snapshot WRAPPING key, and its identity. It NEVER holds
  source app credentials, admin tokens, the clinical DB key, or any OS
  keychain secret. The enabled entrypoint never touches the clinical
  keychain (proven by counting-provider sentinel in `j1`/`j7`).
- Same-UID mode-0600 directories are **not** production isolation. The
  launcher demonstrates an isolated synthetic principal-ROLE on one UID;
  production runs the verifier as a **different principal** (separate UID
  or separate host) per §5.
- No same-trust source self-attestation: every qualification the verifier
  reports is derived from a literal private target COPY it pulled, hashed,
  recomputed the target-bound envelope digest on, and exhaustively
  drilled — never from a source-side boolean.

## 2. Offline provisioning steps (on the verifier host, offline)

1. **Create the principal**: a dedicated local account (or separate host)
   whose only role is verification. It can read nothing of the source
   machine's stores.
2. **Create the state directory** (canonical path, no symlink components):
   ```sh
   install -d -m 0700 /var/lib/ferriscribe-verifier
   ```
   `LoadedVerifier::load_checked` refuses any state dir that is not
   owner-only 0700 after canonicalization.
3. **Generate the wrapping key file** (hex, trailing newline tolerated):
   ```sh
   umask 077
   openssl rand -hex 32 > /var/lib/ferriscribe-verifier/wrapping-key.hex
   ```
   Must be mode 0600, regular file, owner uid, no symlink
   (`open_protected_file`: O_NOFOLLOW secure open + fstat revalidation,
   read from the OPENED descriptor — never stat-then-reopen).
4. **Compute the recovery domain** from the actual key (the config refuses
   to load otherwise — the domain is bound to the key, not asserted):
   the domain is `retention::recovery_domain(&wrapping_key)`; on the
   source machine the same wrapping key yields the same domain — copy it
   into the config from a trusted derivation, do not hand-edit.
5. **Write the verifier config** (strict JSON, unknown keys refuse):
   ```json
   {
     "version": 1,
     "target_url": "https://backup.example.internal/",
     "target_id": "<uuid of the target>",
     "recovery_domain": "<64 hex from step 4>",
     "key_epoch": 1,
     "verifier_id": "<fresh uuid for this verifier>",
     "verifier_epoch": 1,
     "allowed_scopes": ["DEVICE"],
     "verifier_token": "<target-issued verifier capability>",
     "wrapping_key_file": "/var/lib/ferriscribe-verifier/wrapping-key.hex",
     "state_dir": "/var/lib/ferriscribe-verifier",
     "max_candidates": 16
   }
   ```
   Mode 0600, owner uid, no symlink. Production builds accept **only**
   `https://` origins — there is no runtime allow-insecure switch.
6. **Obtain the verifier token** from the target's admin during the same
   offline provisioning window (the target's `/v1/retention/candidates`,
   `/v1/retention/challenges`, `/v1/retention/qualify`, anchors and
   snapshot-read routes authorize `ClientRole::Verifier`).

## 3. Launcher policy (synthetic/qualification runs)

`crates/backup/src/launcher.rs` defines policy v1: exact SHA-256 pins for
the verifier binary, the config file, and the policy itself (self-hash =
SHA-256 of the canonical JSON with the digest field zeroed — minted and
validated over the SAME form). The policy declares one owned synthetic
root (the only read+write tree), a fixed loopback endpoint allowlist, and
explicit harmless runtime-path allows; everything else — writes outside
the root, unintended network, listen sockets, IPC, credential paths — is
denied. Validation failure of any pin/path/endpoint refuses and starts
nothing (fail closed). The sandbox is applied in-process
(`sandbox_init`, flags=0, after dyld boot); `sandbox-exec` is not used
(see the module docs for the empirical reason). The policy handoff
between launcher and child is env-bound; `--config` must equal the pinned
config path exactly.

## 4. Running (post-qualification)

```text
ferriscribe-backup-verifier --config /var/lib/ferriscribe-verifier/verifier-config.json \
                            [--snapshot-id <UUID>]
```

- Exit 0: completed run (including benign no-work and benign SUPERSEDED).
- Exit 2: usage refusal (unknown flags, relative paths, non-UUID ids).
- Exit 3: busy state dir (another verifier invocation owns it).
- Nonzero otherwise: any refused/failed work. PHI-free JSON summary on
  stdout; stable stage enum (`Capabilities|Discovery|Config|Challenge|
  Transfer|Envelope|Drill|Journal|Evidence|Submit|Ack|Readback`).
- Journal (private, HMAC-bound to target/verifier/epoch/snapshot identity):
  ambiguous submits stay pinned and resolve by EXACT original-request
  retry (same process and after restart); corrupt/torn/foreign journals
  refuse with bytes preserved, never repaired.

### 4a. Synthetic/qualification runs (adapter flags)

The launcher's `verifier_args` vocabulary permits only the production
flags `--config`/`--snapshot-id` (the `--config` value must equal the
pinned config path), so a synthetic adapter flag such as
`--synthetic-trust-root-ca` CANNOT be expressed through the launcher.
For synthetic/qualification runs (J8 pattern):

1. Mint the policy for the verifier binary + config + synthetic root
   (`mint` step of §3 — the policy still pins binary/config hashes and
   the generated profile still confines the process, including the
   ancestor `file-read-metadata` chain the protected-config check
   needs).
2. Bind the policy via the environment —
   `FERRISCRIBE_VERIFIER_SANDBOX_POLICY=/path/to/policy.json` — and
   invoke the pinned verifier binary DIRECTLY with the adapter flags:

   ```text
   FERRISCRIBE_VERIFIER_SANDBOX_POLICY=/opt/fv/policy.json \
     /opt/fv/ferriscribe-backup-verifier \
       --config /opt/fv/verifier-config.json \
       --synthetic-trust-root-ca /opt/fv/fixture-ca.pem
   ```

   The `synthetic-verifier` build validates the policy binding
   (exact-byte binary/config pins) and applies the generated profile
   in-process at startup, before any secret/work/network IO; a
   production build ignores the variable entirely.

## 5. Production isolation contract

The synthetic launcher proves the ROLE boundary on one UID. Production
substitutes the OS principal boundary: different UID (or host) for the
verifier, the target reachable only over verified TLS, credentials never
on the source machine. Keychain denial in synthetic evidence uses
static/mock counters only — never real keychain probes.

## 6. Verification of this runbook's claims

All enforced-behavior statements above map to inspected Cargo tests:
`verifier_tests::j1..j7` (+`j2b`, `j2c`), `launcher` tests, the J9 causal
mutation controls (see `stage06/evidence/j9/`), and the in-sandbox
pinned-root TLS regression inside `j7_sandbox_narrow_policy_enforced_with_sentinels`
(Stage06 R2: the checked transports construct and complete a REAL TLS
exchange under the launcher's own profile with the pinned CA as the ONLY
trust root).
