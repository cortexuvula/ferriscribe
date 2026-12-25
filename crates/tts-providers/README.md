# medical-tts-providers

Text-to-speech provider implementation for FerriScribe.

AGENTS.md forbids hosted AI/TTS APIs (ElevenLabs, OpenAI, etc.) for HIPAA
compliance. Only local OS speech synthesis is supported:

| Provider | Module | Backend | Returns audio bytes? |
|---|---|---|---|
| **Local** | [`local_tts`] | macOS AVFoundation & Windows WinRT (`tts` crate); Linux runtime-probed CLI (`spd-say` → `espeak-ng` → `espeak`) via [`linux_tts`] | No — plays directly through speakers |

## Crate Features

| Feature | Default | Effect |
|---|---|---|
| `local-tts` | **off** | Enables real local OS speech synthesis on all platforms (enabled unconditionally by `src-tauri`). |

When `local-tts` is **disabled** (the default), [`LocalTtsProvider`] is exported
as a zero-sized stub so downstream code can reference the type unconditionally.

## Platform Backends

- **macOS / Windows**: Uses the `tts` crate (scoped under
  `[target.'cfg(not(target_os = "linux"))'.dependencies]`), pinned to a
  dedicated `"local-tts"` OS thread so thread-affine COM/ObjC APIs never run on
  a Tokio worker.
- **Linux**: Zero external C/shared-library dependencies (`libspeechd` is NOT
  linked). Probes installed local speech binaries at runtime in order:
  `spd-say` → `espeak-ng` → `espeak`. Utterance text is always delivered via
  `stdin` (never CLI `argv`) with `stdout`/`stderr` redirected to `/dev/null`
  so PHI cannot leak via process listings or terminal output. If no engine is
  installed, `try_new()` returns an actionable installation hint and is not
  cached so installing an engine works without restarting the app.

## Testing

```sh
cargo test -p medical-tts-providers
cargo test -p medical-tts-providers --features local-tts
```
