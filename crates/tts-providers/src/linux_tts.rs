//! Runtime-probed local CLI speech synthesis backend for Linux.
//!
//! Avoids compile-time and runtime `libspeechd` / `speech-dispatcher-sys`
//! dependencies (which broke Linux release builds and AppImage portability) by
//! probing locally installed OS speech binaries at runtime in priority order:
//!
//! 1. `spd-say` (Speech Dispatcher CLI)
//! 2. `espeak-ng`
//! 3. `espeak`
//!
//! # PHI & Security Invariants
//!
//! - Utterance text is ALWAYS written to the child process's `stdin` and NEVER
//!   passed via CLI `argv` (which is readable by local users via `/proc/<pid>/cmdline`).
//! - Child `stdout` and `stderr` are always redirected to `Stdio::null()`
//!   (crucial for `spd-say -e`, which echoes stdin to stdout by default).
//! - Utterance text and audio are never written to disk or `/tmp`, and text is
//!   never logged.
//! - Voice IDs and language tags are validated before being passed as CLI arguments.
//!
//! This module is compiled and unit-tested on **all** platforms (macOS, Linux,
//! Windows) so CI and local macOS development catch regressions continuously;
//! it is wired as the active `LocalTtsProvider` backend on `target_os = "linux"`
//! when the `local-tts` feature is enabled.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tracing::{debug, info};

use medical_core::types::tts::VoiceInfo;

use crate::local_tts::TtsBackend;

/// Actionable error returned when no supported Linux speech CLI is installed
/// or usable on the host.
pub const NO_LINUX_ENGINE_ERROR: &str = "No local speech engine found on this Linux system. \
Install espeak-ng or speech-dispatcher (e.g. sudo apt install espeak-ng) to enable read-aloud.";

/// Bounded timeout for voice-enumeration probes (`spd-say -L`, `espeak-ng --voices`)
/// so a wedged `speech-dispatcher` daemon falls through cleanly instead of
/// hanging `translation_speak`.
#[cfg_attr(not(all(feature = "local-tts", target_os = "linux")), allow(dead_code))]
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Bounded timeout for fire-and-wait cancel commands (`spd-say -C`).
#[cfg_attr(not(all(feature = "local-tts", target_os = "linux")), allow(dead_code))]
const STOP_CMD_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum stdout bytes captured from a voice-listing probe (1 MiB).
#[cfg_attr(not(all(feature = "local-tts", target_os = "linux")), allow(dead_code))]
const MAX_PROBE_STDOUT_BYTES: u64 = 1024 * 1024;

/// Supported local Linux CLI TTS engines, probed in priority order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinuxTtsEngine {
    SpdSay,
    EspeakNg,
    Espeak,
}

impl LinuxTtsEngine {
    const PROBE_ORDER: [Self; 3] = [Self::SpdSay, Self::EspeakNg, Self::Espeak];

    pub(crate) const fn program(self) -> &'static str {
        match self {
            Self::SpdSay => "spd-say",
            Self::EspeakNg => "espeak-ng",
            Self::Espeak => "espeak",
        }
    }

    const fn probe_args(self) -> &'static [&'static str] {
        match self {
            Self::SpdSay => &["-L"],
            Self::EspeakNg | Self::Espeak => &["--voices"],
        }
    }

    fn parse_voices(self, stdout: &str) -> Vec<LinuxVoice> {
        match self {
            Self::SpdSay => parse_spd_say_voices(stdout),
            Self::EspeakNg | Self::Espeak => parse_espeak_voices(stdout),
        }
    }
}

/// Internal voice record keeping both the normalized [`VoiceInfo`] exposed to
/// callers and the raw language code reported by the engine (needed for
/// `spd-say -l`).
#[derive(Debug, Clone)]
pub(crate) struct LinuxVoice {
    pub(crate) info: VoiceInfo,
    pub(crate) raw_lang: String,
}

/// Output captured from a short-lived probe command.
#[derive(Debug, Clone)]
pub(crate) struct CommandOutput {
    pub(crate) success: bool,
    pub(crate) stdout: String,
}

/// Handle to a spawned non-blocking speech subprocess.
pub(crate) trait RunningProcess: Send {
    /// Non-blocking check for whether the child has already exited (reaping
    /// it if so).
    fn try_reap(&mut self) -> bool;
    /// Terminate the child immediately and wait/reap it.
    fn kill_and_wait(&mut self);
}

#[cfg_attr(not(all(feature = "local-tts", target_os = "linux")), allow(dead_code))]
struct StdChildProcess(Child);

impl RunningProcess for StdChildProcess {
    fn try_reap(&mut self) -> bool {
        matches!(self.0.try_wait(), Ok(Some(_)) | Err(_))
    }

    fn kill_and_wait(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Abstraction over OS process execution for Linux CLI TTS engines so probing,
/// voice parsing, stdin-only delivery, and cancellation are unit-tested on all
/// platforms without invoking real system binaries.
pub(crate) trait CommandRunner: Send + 'static {
    fn run_capture(&self, program: &str, args: &[&str]) -> Result<CommandOutput, String>;
    fn run_null(&self, program: &str, args: &[&str]) -> Result<bool, String>;
    fn spawn_with_stdin(
        &self,
        program: &str,
        args: &[String],
        stdin_payload: &str,
    ) -> Result<Box<dyn RunningProcess>, String>;
}

/// Production [`CommandRunner`] backed by [`std::process::Command`].
#[cfg_attr(not(all(feature = "local-tts", target_os = "linux")), allow(dead_code))]
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run_capture(&self, program: &str, args: &[&str]) -> Result<CommandOutput, String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{program}: {}", e.kind()))?;

        let mut stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| format!("{program}: stdout pipe unavailable"))?;

        let (tx, rx) = mpsc::channel::<std::io::Result<Vec<u8>>>();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let res = stdout_pipe
                .by_ref()
                .take(MAX_PROBE_STDOUT_BYTES)
                .read_to_end(&mut buf)
                .map(|_| buf);
            let _ = tx.send(res);
        });

        let deadline = Instant::now() + PROBE_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("{program}: probe timed out"));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{program}: wait failed: {}", e.kind()));
                }
            }
        };

        let bytes = rx
            .recv_timeout(Duration::from_secs(1))
            .map_err(|_| format!("{program}: stdout read timed out"))?
            .map_err(|e| format!("{program}: stdout read failed: {}", e.kind()))?;
        let stdout = String::from_utf8_lossy(&bytes).into_owned();
        Ok(CommandOutput {
            success: status.success(),
            stdout,
        })
    }

    fn run_null(&self, program: &str, args: &[&str]) -> Result<bool, String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{program}: {}", e.kind()))?;

        let deadline = Instant::now() + STOP_CMD_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Ok(status.success()),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("{program}: command timed out"));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{program}: wait failed: {}", e.kind()));
                }
            }
        }
    }

    fn spawn_with_stdin(
        &self,
        program: &str,
        args: &[String],
        stdin_payload: &str,
    ) -> Result<Box<dyn RunningProcess>, String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{program}: spawn failed: {}", e.kind()))?;

        if let Some(mut stdin) = child.stdin.take()
            && let Err(e) = stdin.write_all(stdin_payload.as_bytes())
        {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{program}: stdin write failed: {}", e.kind()));
        }
        // `stdin` is dropped here so the engine sees EOF and speaks immediately.

        Ok(Box::new(StdChildProcess(child)))
    }
}

/// Validate a voice identifier before passing it as a CLI flag argument (`-v`
/// or `-y`). Rejects empty values, leading `-` (flag injection), NUL, and any
/// control characters while allowing legitimate multi-word voice names such as
/// `English (America)` and path-like `espeak-ng` IDs such as `gmw/en-US`.
pub(crate) fn validate_cli_token(value: &str, label: &str) -> Result<(), String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("Invalid TTS {label}: empty value"));
    }
    if value.len() > 256 {
        return Err(format!("Invalid TTS {label}: exceeds maximum length"));
    }
    if value.starts_with('-') || trimmed.starts_with('-') {
        return Err(format!("Invalid TTS {label}: must not start with '-'"));
    }
    if value.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(format!("Invalid TTS {label}: contains control characters"));
    }
    Ok(())
}

/// Validate a language tag before passing it to `-l`.
pub(crate) fn validate_lang_token(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 64 {
        return Err("Invalid TTS language tag: invalid length".to_string());
    }
    if value.starts_with('-') {
        return Err("Invalid TTS language tag: must not start with '-'".to_string());
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("Invalid TTS language tag: unexpected characters".to_string());
    }
    Ok(())
}

/// Normalize engine-specific language tags so BCP-47 matching in
/// `translation.rs` (`pick_voice_for_language`) matches all 16 supported
/// translation languages — in particular mapping `espeak-ng` / `speech-dispatcher`
/// Mandarin codes (`cmn`, `zh-cmn`, `cmn-*`) into `zh-*`.
///
/// Cantonese (`yue`) is intentionally NOT remapped to `zh` so Mandarin text is
/// never spoken with Cantonese phonology.
pub(crate) fn normalize_linux_language_tag(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("cmn")
        || trimmed.eq_ignore_ascii_case("zh-cmn")
        || trimmed.eq_ignore_ascii_case("zh_cmn")
    {
        return "zh-CN".to_string();
    }
    if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "cmn-")
        .or_else(|| strip_prefix_ignore_ascii_case(trimmed, "cmn_"))
    {
        return format!("zh-{rest}");
    }
    if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "zh-cmn-")
        .or_else(|| strip_prefix_ignore_ascii_case(trimmed, "zh_cmn_"))
    {
        return format!("zh-{rest}");
    }
    trimmed.to_string()
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        s.get(prefix.len()..)
    } else {
        None
    }
}

/// Rank specialized/transliterated variants (`-latn-`, `-x-`) after standard
/// voices so e.g. `cmn` (`zh-CN`) always precedes `cmn-latn-pinyin` and `vi`
/// precedes regional/experimental sub-variants.
fn variant_sort_tier(raw_lang: &str) -> u8 {
    let lower = raw_lang.to_ascii_lowercase();
    if lower.contains("-latn-") || lower.contains("-x-") || lower.contains("_x_") {
        1
    } else {
        0
    }
}

/// Parse `spd-say -L` output (`NAME  LANGUAGE  VARIANT`, space-padded or
/// tab-separated) into [`LinuxVoice`] entries.
pub(crate) fn parse_spd_say_voices(stdout: &str) -> Vec<LinuxVoice> {
    let mut rows: Vec<(u8, usize, LinuxVoice)> = Vec::new();
    let mut seen_ids = HashSet::new();

    for (idx, line) in stdout.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let Some((raw_name, raw_lang)) = split_spd_say_row(trimmed) else {
            continue;
        };

        // Skip the table header (`NAME  LANGUAGE  VARIANT`).
        if raw_name.eq_ignore_ascii_case("NAME") && raw_lang.eq_ignore_ascii_case("LANGUAGE") {
            continue;
        }
        if raw_name.eq_ignore_ascii_case("none") || raw_lang.eq_ignore_ascii_case("none") {
            continue;
        }
        if validate_cli_token(raw_name, "voice").is_err() || validate_lang_token(raw_lang).is_err()
        {
            continue;
        }

        let id = raw_name.to_string();
        if !seen_ids.insert(id.clone()) {
            continue;
        }

        let language = normalize_linux_language_tag(raw_lang);
        let tier = variant_sort_tier(raw_lang);
        rows.push((
            tier,
            idx,
            LinuxVoice {
                info: VoiceInfo {
                    id,
                    name: raw_name.to_string(),
                    language: Some(language),
                    gender: None,
                    preview_url: None,
                },
                raw_lang: raw_lang.to_string(),
            },
        ));
    }

    rows.sort_by_key(|(tier, idx, _)| (*tier, *idx));
    rows.into_iter().map(|(_, _, v)| v).collect()
}

/// Split a single `spd-say -L` line into `(name, language)`, preserving
/// internal spaces in voice names like `English (America)` or
/// `Chinese (Mandarin)`.
fn split_spd_say_row(trimmed: &str) -> Option<(&str, &str)> {
    if trimmed.contains('\t') {
        let parts: Vec<&str> = trimmed
            .split('\t')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if parts.len() >= 2 {
            return Some((parts[0], parts[1]));
        }
        return None;
    }

    // Space-aligned `NAME   LANGUAGE   VARIANT`: peel off `VARIANT` from the
    // right, then `LANGUAGE`, leaving the full (possibly multi-word) `NAME`.
    let last_ws = trimmed.rfind(char::is_whitespace)?;
    let before_variant = trimmed[..last_ws].trim_end();
    let second_last_ws = before_variant.rfind(char::is_whitespace)?;
    let lang = before_variant[second_last_ws..].trim();
    let name = before_variant[..second_last_ws].trim();
    if name.is_empty() || lang.is_empty() {
        return None;
    }
    Some((name, lang))
}

/// Parse `espeak-ng --voices` or `espeak --voices` table output into
/// [`LinuxVoice`] entries, sorted by `(variant_tier, priority, original_order)`
/// so standard voices (e.g. `en-gb`/`en-us` Pty 2, `cmn`) rank ahead of
/// higher-priority-number or transliteration variants (`en-029` Pty 5,
/// `cmn-latn-pinyin`).
pub(crate) fn parse_espeak_voices(stdout: &str) -> Vec<LinuxVoice> {
    let mut rows: Vec<(u8, u32, usize, LinuxVoice)> = Vec::new();

    for (idx, line) in stdout.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Pty") {
            continue;
        }

        let cols: Vec<&str> = trimmed.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        let Ok(pty) = cols[0].parse::<u32>() else {
            continue;
        };

        let raw_lang = cols[1];
        let age_gender = cols[2];
        let voice_name = cols[3];
        let id = cols.get(4).copied().unwrap_or(raw_lang);

        if validate_cli_token(id, "voice").is_err() || validate_lang_token(raw_lang).is_err() {
            continue;
        }

        let gender = parse_espeak_gender(age_gender);
        let language = normalize_linux_language_tag(raw_lang);
        let tier = variant_sort_tier(raw_lang);

        rows.push((
            tier,
            pty,
            idx,
            LinuxVoice {
                info: VoiceInfo {
                    id: id.to_string(),
                    name: voice_name.replace('_', " "),
                    language: Some(language),
                    gender,
                    preview_url: None,
                },
                raw_lang: raw_lang.to_string(),
            },
        ));
    }

    rows.sort_by_key(|(tier, pty, idx, _)| (*tier, *pty, *idx));

    let mut seen_ids = HashSet::new();
    rows.into_iter()
        .map(|(_, _, _, v)| v)
        .filter(|v| seen_ids.insert(v.info.id.clone()))
        .collect()
}

fn parse_espeak_gender(field: &str) -> Option<String> {
    let code = field.rsplit('/').next().unwrap_or(field);
    if code.eq_ignore_ascii_case("M") {
        Some("Male".to_string())
    } else if code.eq_ignore_ascii_case("F") {
        Some("Female".to_string())
    } else {
        None
    }
}

/// Linux CLI speech backend implementing [`TtsBackend`].
///
/// Uses a normalized multiplier scale (`rate`: `0.5..=2.0`, normal `1.0`;
/// `volume`: `0.0..=2.0`, normal `1.0`) and translates those into engine-native
/// CLI flags (`-s`/`-a` for `espeak-ng`/`espeak`, `--rate=`/`--volume=` for
/// `spd-say`).
pub(crate) struct LinuxCliTtsBackend<R: CommandRunner> {
    runner: R,
    engine: LinuxTtsEngine,
    voices: Vec<LinuxVoice>,
    selected_voice: Option<LinuxVoice>,
    rate: f32,
    volume: f32,
    active_children: Vec<Box<dyn RunningProcess>>,
    /// Whether `speak()` has been invoked since the last `stop()`. Used by
    /// `Drop` to cancel any speech still queued in the `speech-dispatcher`
    /// daemon (`spd-say -C`) without redundantly spawning `spd-say -C` when
    /// idle or already stopped.
    spoke_since_stop: bool,
}

#[cfg_attr(not(all(feature = "local-tts", target_os = "linux")), allow(dead_code))]
impl LinuxCliTtsBackend<SystemCommandRunner> {
    /// Probe the host Linux system for a usable local CLI speech engine.
    pub(crate) fn init_on_thread() -> Result<Self, String> {
        Self::probe_with_runner(SystemCommandRunner)
    }
}

impl<R: CommandRunner> LinuxCliTtsBackend<R> {
    /// Probe engines in priority order (`spd-say` → `espeak-ng` → `espeak`)
    /// using the supplied [`CommandRunner`].
    pub(crate) fn probe_with_runner(runner: R) -> Result<Self, String> {
        for engine in LinuxTtsEngine::PROBE_ORDER {
            let program = engine.program();
            match runner.run_capture(program, engine.probe_args()) {
                Ok(output) if output.success => {
                    let voices = engine.parse_voices(&output.stdout);
                    if !voices.is_empty() {
                        info!(
                            engine = program,
                            voice_count = voices.len(),
                            "Linux local TTS engine selected"
                        );
                        return Ok(Self {
                            runner,
                            engine,
                            voices,
                            selected_voice: None,
                            rate: 1.0,
                            volume: 1.0,
                            active_children: Vec::new(),
                            spoke_since_stop: false,
                        });
                    }
                    debug!(
                        engine = program,
                        "Linux TTS probe returned zero usable voices; trying next engine"
                    );
                }
                Ok(_) => {
                    debug!(
                        engine = program,
                        "Linux TTS probe exited non-zero; trying next engine"
                    );
                }
                Err(e) => {
                    debug!(
                        engine = program,
                        reason = %e,
                        "Linux TTS probe unavailable; trying next engine"
                    );
                }
            }
        }

        Err(NO_LINUX_ENGINE_ERROR.to_string())
    }

    #[cfg(test)]
    pub(crate) fn engine(&self) -> LinuxTtsEngine {
        self.engine
    }

    fn refresh_voices(&mut self) -> Result<&[LinuxVoice], String> {
        let program = self.engine.program();
        let output = self.runner.run_capture(program, self.engine.probe_args())?;
        if !output.success {
            return Err(format!("{program} voice listing exited non-zero"));
        }
        self.voices = self.engine.parse_voices(&output.stdout);
        if let Some(selected) = &self.selected_voice
            && !self.voices.iter().any(|v| v.info.id == selected.info.id)
        {
            self.selected_voice = None;
        }
        Ok(&self.voices)
    }

    fn reap_exited_children(&mut self) {
        self.active_children.retain_mut(|child| !child.try_reap());
    }

    fn kill_active_children(&mut self) {
        for mut child in self.active_children.drain(..) {
            child.kill_and_wait();
        }
    }

    fn build_speak_args(&self) -> Result<Vec<String>, String> {
        let mut args = Vec::new();
        match self.engine {
            LinuxTtsEngine::SpdSay => {
                // Pipe mode reads utterance text from stdin (stdout is redirected
                // to /dev/null by the runner so `-e` never echoes PHI).
                args.push("-e".to_string());
                if let Some(voice) = &self.selected_voice {
                    validate_cli_token(&voice.info.id, "voice")?;
                    validate_lang_token(&voice.raw_lang)?;
                    args.push("-l".to_string());
                    args.push(voice.raw_lang.clone());
                    args.push("-y".to_string());
                    args.push(voice.info.id.clone());
                }
                let spd_rate = ((self.rate - 1.0) * 100.0).round().clamp(-100.0, 100.0) as i32;
                if spd_rate != 0 {
                    args.push(format!("--rate={spd_rate}"));
                }
                let spd_vol = ((self.volume - 1.0) * 100.0).round().clamp(-100.0, 100.0) as i32;
                if spd_vol != 0 {
                    args.push(format!("--volume={spd_vol}"));
                }
            }
            LinuxTtsEngine::EspeakNg | LinuxTtsEngine::Espeak => {
                args.push("--stdin".to_string());
                if let Some(voice) = &self.selected_voice {
                    validate_cli_token(&voice.info.id, "voice")?;
                    args.push("-v".to_string());
                    args.push(voice.info.id.clone());
                }
                let wpm = (175.0 * self.rate).round().clamp(80.0, 450.0) as u32;
                args.push("-s".to_string());
                args.push(wpm.to_string());
                let amp = (100.0 * self.volume).round().clamp(0.0, 200.0) as u32;
                args.push("-a".to_string());
                args.push(amp.to_string());
            }
        }
        Ok(args)
    }
}

impl<R: CommandRunner> Drop for LinuxCliTtsBackend<R> {
    fn drop(&mut self) {
        self.kill_active_children();
        if self.engine == LinuxTtsEngine::SpdSay && self.spoke_since_stop {
            self.spoke_since_stop = false;
            let _ = self.runner.run_null("spd-say", &["-C"]);
        }
    }
}

/// Prepare utterance text for `spd-say -e` (pipe mode) stdin.
///
/// `speech-dispatcher`'s `spd-say -e` interprets any stdin line beginning with
/// `"!-!"` as an inline SSIP command (`spd_execute_command`). Prepending a
/// single space to any such line neutralizes SSIP injection while preserving
/// spoken output, and ensuring a trailing newline guarantees the final line
/// flushes immediately.
fn prepare_spd_say_stdin(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    for line in text.split('\n') {
        if line.starts_with("!-!") {
            out.push(' ');
        }
        out.push_str(line);
        out.push('\n');
    }
    if text.ends_with('\n') && out.ends_with("\n\n") {
        out.pop();
    }
    out
}

impl<R: CommandRunner> TtsBackend for LinuxCliTtsBackend<R> {
    fn min_rate(&self) -> f32 {
        0.5
    }

    fn max_rate(&self) -> f32 {
        2.0
    }

    fn normal_rate(&self) -> f32 {
        1.0
    }

    fn set_rate(&mut self, rate: f32) -> Result<(), String> {
        self.rate = rate.clamp(self.min_rate(), self.max_rate());
        Ok(())
    }

    fn min_volume(&self) -> f32 {
        0.0
    }

    fn max_volume(&self) -> f32 {
        2.0
    }

    fn normal_volume(&self) -> f32 {
        1.0
    }

    fn set_volume(&mut self, volume: f32) -> Result<(), String> {
        self.volume = volume.clamp(self.min_volume(), self.max_volume());
        Ok(())
    }

    fn list_voices(&mut self) -> Result<Vec<VoiceInfo>, String> {
        // Re-query the CLI engine so newly installed or removed voice packages
        // are visible immediately without restarting FerriScribe.
        let voices = self.refresh_voices()?;
        Ok(voices.iter().map(|v| v.info.clone()).collect())
    }

    fn select_voice(&mut self, voice_id: &str) -> Result<(), String> {
        validate_cli_token(voice_id, "voice")?;
        if let Some(found) = self.voices.iter().find(|v| v.info.id == voice_id).cloned() {
            self.selected_voice = Some(found);
            return Ok(());
        }
        // Refresh once in case a voice package was installed while running.
        let found = self
            .refresh_voices()?
            .iter()
            .find(|v| v.info.id == voice_id)
            .cloned()
            .ok_or_else(|| format!("Requested TTS voice '{voice_id}' is not available"))?;
        self.selected_voice = Some(found);
        Ok(())
    }

    fn speak(&mut self, text: &str, interrupt: bool) -> Result<(), String> {
        if interrupt {
            let _ = self.stop();
        }
        self.reap_exited_children();

        let args = self.build_speak_args()?;
        // `spd-say -e` reads line-by-line and treats lines starting with `!-!`
        // as inline SSIP commands — sanitize and ensure a trailing newline.
        let payload_buf;
        let stdin_payload = match self.engine {
            LinuxTtsEngine::SpdSay => {
                payload_buf = prepare_spd_say_stdin(text);
                payload_buf.as_str()
            }
            LinuxTtsEngine::EspeakNg | LinuxTtsEngine::Espeak => text,
        };

        if self.engine == LinuxTtsEngine::SpdSay {
            self.spoke_since_stop = true;
        }
        let child = self
            .runner
            .spawn_with_stdin(self.engine.program(), &args, stdin_payload)?;
        self.spoke_since_stop = true;
        self.active_children.push(child);
        Ok(())
    }

    fn stop(&mut self) -> Result<(), String> {
        let had_active_children = !self.active_children.is_empty();
        self.kill_active_children();
        match self.engine {
            LinuxTtsEngine::SpdSay => {
                if !self.spoke_since_stop && !had_active_children {
                    return Ok(());
                }
                match self.runner.run_null("spd-say", &["-C"]) {
                    Ok(true) => {
                        self.spoke_since_stop = false;
                        Ok(())
                    }
                    Ok(false) => {
                        // Keep `spoke_since_stop = true` so `Drop` retries
                        // cancelling any queued `speech-dispatcher` utterance.
                        self.spoke_since_stop = true;
                        Err("spd-say -C exited with non-zero status".to_string())
                    }
                    Err(e) => {
                        self.spoke_since_stop = true;
                        Err(e)
                    }
                }
            }
            LinuxTtsEngine::EspeakNg | LinuxTtsEngine::Espeak => {
                self.spoke_since_stop = false;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    const REALISTIC_ESPEAK_NG_VOICES: &str = "\
Pty Language       Age/Gender VoiceName          File                 Other Languages
 5  af             --/M      Afrikaans          gmw/af
 5  ar             --/M      Arabic             sem/ar
 5  cmn            --/M      Chinese_(Mandarin) asia/cmn             (zh-cmn 5)(zh 5)
 5  cmn-latn-pinyin --/M     Chinese_(Mandarin,_latin_as_Pinyin) asia/cmn-latn-pinyin (zh-cmn 5)(zh 8)
 5  de             --/M      German             gmw/de
 5  el             --/M      Greek              grk/el
 5  en-029         --/M      English_(Caribbean) gmw/en-029          (en 10)
 2  en-gb          --/M      English_(Great_Britain) gmw/en          (en 2)
 5  en-gb-x-gbclan --/M      English_(Lancaster) gmw/en-GB-x-gbclan  (en 5)
 2  en-us          --/M      English_(America)  gmw/en-US            (en 3)
 5  es             --/M      Spanish_(Spain)    roa/es
 5  es-419         --/M      Spanish_(Latin_America) roa/es-419      (es-mx 6)
 5  fr-be          --/M      French_(Belgium)   roa/fr-BE            (fr 8)
 5  fr-fr          --/M      French_(France)    roa/fr               (fr 5)
 5  hi             --/M      Hindi              inc/hi
 5  it             --/M      Italian            roa/it
 5  ja             --/M      Japanese           jpx/ja
 5  ko             --/M      Korean             ko
 5  nl             --/M      Dutch              gmw/nl
 5  pl             --/M      Polish             zlw/pl
 5  pt             --/M      Portuguese_(Portugal) roa/pt            (pt-pt 5)
 5  pt-br          --/M      Portuguese_(Brazil) roa/pt-BR           (pt 6)
 5  ru             --/M      Russian            zle/ru
 5  vi             --/M      Vietnamese_(Northern) aav/vi
 5  vi-vn-x-central --/M     Vietnamese_(Central) aav/vi-VN-x-central
 5  yue            --/M      Chinese_(Cantonese) asia/yue            (zh-yue 5)(zh 8)
";

    const REALISTIC_SPD_SAY_VOICES: &str = "\
                        NAME              LANGUAGE         VARIANT
                      Arabic                    ar            none
Chinese (Mandarin, latin as Pinyin) cmn-latn-pinyin            none
          Chinese (Mandarin)                   cmn            none
                       Dutch                    nl            none
           English (America)                 en-US            none
                      French                    fr            none
                      German                    de            none
                       Greek                    el            none
                       Hindi                    hi            none
                     Italian                    it            none
                    Japanese                    ja            none
                      Korean                    ko            none
                      Polish                    pl            none
                  Portuguese                    pt            none
                     Russian                    ru            none
                     Spanish                    es            none
                  Vietnamese                    vi            none
";

    #[derive(Debug, Clone)]
    struct RecordedSpawn {
        program: String,
        args: Vec<String>,
        stdin_payload: String,
    }

    struct MockProcess {
        exited: Arc<AtomicBool>,
        killed: Arc<AtomicUsize>,
    }

    impl RunningProcess for MockProcess {
        fn try_reap(&mut self) -> bool {
            self.exited.load(Ordering::SeqCst)
        }

        fn kill_and_wait(&mut self) {
            self.killed.fetch_add(1, Ordering::SeqCst);
            self.exited.store(true, Ordering::SeqCst);
        }
    }

    type RecordedCalls = Arc<Mutex<Vec<(String, Vec<String>)>>>;

    #[derive(Clone, Default)]
    struct MockRunner {
        captures: Arc<Mutex<HashMap<String, Result<CommandOutput, String>>>>,
        probe_calls: RecordedCalls,
        null_calls: RecordedCalls,
        null_results: Arc<Mutex<VecDeque<Result<bool, String>>>>,
        spawns: Arc<Mutex<Vec<RecordedSpawn>>>,
        killed_count: Arc<AtomicUsize>,
        children_exit_immediately: Arc<AtomicBool>,
    }

    impl MockRunner {
        fn set_capture(&self, program: &str, res: Result<CommandOutput, String>) {
            self.captures
                .lock()
                .expect("captures lock")
                .insert(program.to_string(), res);
        }

        fn push_null_result(&self, res: Result<bool, String>) {
            self.null_results
                .lock()
                .expect("null_results lock")
                .push_back(res);
        }

        fn ok_output(stdout: &str) -> Result<CommandOutput, String> {
            Ok(CommandOutput {
                success: true,
                stdout: stdout.to_string(),
            })
        }
    }

    impl CommandRunner for MockRunner {
        fn run_capture(&self, program: &str, args: &[&str]) -> Result<CommandOutput, String> {
            self.probe_calls.lock().expect("probe_calls").push((
                program.to_string(),
                args.iter().map(|s| (*s).to_string()).collect(),
            ));
            self.captures
                .lock()
                .expect("captures")
                .get(program)
                .cloned()
                .unwrap_or_else(|| Err(format!("{program}: not found")))
        }

        fn run_null(&self, program: &str, args: &[&str]) -> Result<bool, String> {
            self.null_calls.lock().expect("null_calls").push((
                program.to_string(),
                args.iter().map(|s| (*s).to_string()).collect(),
            ));
            self.null_results
                .lock()
                .expect("null_results")
                .pop_front()
                .unwrap_or(Ok(true))
        }

        fn spawn_with_stdin(
            &self,
            program: &str,
            args: &[String],
            stdin_payload: &str,
        ) -> Result<Box<dyn RunningProcess>, String> {
            self.spawns.lock().expect("spawns").push(RecordedSpawn {
                program: program.to_string(),
                args: args.to_vec(),
                stdin_payload: stdin_payload.to_string(),
            });
            Ok(Box::new(MockProcess {
                exited: Arc::new(AtomicBool::new(
                    self.children_exit_immediately.load(Ordering::SeqCst),
                )),
                killed: Arc::clone(&self.killed_count),
            }))
        }
    }

    fn language_tag_matches(voice_lang: &str, requested: &str) -> bool {
        let voice_lang = voice_lang.trim();
        let requested = requested.trim();
        if voice_lang.is_empty() || requested.is_empty() {
            return false;
        }
        if voice_lang.eq_ignore_ascii_case(requested) {
            return true;
        }
        let req_len = requested.len();
        voice_lang
            .get(..req_len)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(requested))
            && matches!(voice_lang.as_bytes().get(req_len), Some(b'-' | b'_'))
    }

    #[test]
    fn probe_prefers_spd_say_then_espeak_ng_then_espeak() {
        // 1. All three available -> picks spd-say without even probing espeak-ng.
        let runner = MockRunner::default();
        runner.set_capture("spd-say", MockRunner::ok_output(REALISTIC_SPD_SAY_VOICES));
        runner.set_capture(
            "espeak-ng",
            MockRunner::ok_output(REALISTIC_ESPEAK_NG_VOICES),
        );
        let backend = LinuxCliTtsBackend::probe_with_runner(runner.clone()).expect("spd-say");
        assert_eq!(backend.engine(), LinuxTtsEngine::SpdSay);
        assert_eq!(runner.probe_calls.lock().unwrap().len(), 1);

        // 2. spd-say returns empty/header-only (no output module) -> falls through to espeak-ng.
        let runner2 = MockRunner::default();
        runner2.set_capture(
            "spd-say",
            MockRunner::ok_output("   NAME   LANGUAGE   VARIANT\n"),
        );
        runner2.set_capture(
            "espeak-ng",
            MockRunner::ok_output(REALISTIC_ESPEAK_NG_VOICES),
        );
        let backend2 = LinuxCliTtsBackend::probe_with_runner(runner2.clone()).expect("espeak-ng");
        assert_eq!(backend2.engine(), LinuxTtsEngine::EspeakNg);
        assert_eq!(
            runner2
                .probe_calls
                .lock()
                .unwrap()
                .iter()
                .map(|(p, _)| p.as_str())
                .collect::<Vec<_>>(),
            vec!["spd-say", "espeak-ng"]
        );

        // 3. spd-say exits non-zero, espeak-ng missing -> falls through to espeak.
        let runner3 = MockRunner::default();
        runner3.set_capture(
            "spd-say",
            Ok(CommandOutput {
                success: false,
                stdout: String::new(),
            }),
        );
        runner3.set_capture(
            "espeak",
            MockRunner::ok_output(
                "Pty Language Age/Gender VoiceName File Other Languages\n 2 en M english en\n",
            ),
        );
        let backend3 = LinuxCliTtsBackend::probe_with_runner(runner3.clone()).expect("espeak");
        assert_eq!(backend3.engine(), LinuxTtsEngine::Espeak);
        assert_eq!(
            runner3
                .probe_calls
                .lock()
                .unwrap()
                .iter()
                .map(|(p, _)| p.as_str())
                .collect::<Vec<_>>(),
            vec!["spd-say", "espeak-ng", "espeak"]
        );
    }

    #[test]
    fn missing_all_engines_returns_actionable_install_error() {
        let runner = MockRunner::default();
        let err = LinuxCliTtsBackend::probe_with_runner(runner)
            .err()
            .expect("must error when no engine installed");
        assert_eq!(err, NO_LINUX_ENGINE_ERROR);
        assert!(err.contains("sudo apt install espeak-ng"));
        assert!(err.contains("speech-dispatcher"));
    }

    #[test]
    fn parse_espeak_ng_covers_all_16_translation_languages_and_ranks_standard_voices_first() {
        let voices = parse_espeak_voices(REALISTIC_ESPEAK_NG_VOICES);

        let all_16 = [
            "en", "es", "fr", "de", "zh", "ja", "ko", "pt", "ar", "hi", "ru", "it", "el", "nl",
            "pl", "vi",
        ];
        for code in all_16 {
            let matched = voices
                .iter()
                .find(|v| {
                    v.info
                        .language
                        .as_deref()
                        .is_some_and(|l| language_tag_matches(l, code))
                })
                .unwrap_or_else(|| panic!("expected an espeak-ng voice for language '{code}'"));
            assert!(!matched.info.id.is_empty());
        }

        // Priority 2 English (en-gb / en-us) must precede Priority 5 en-029.
        let first_en = voices
            .iter()
            .find(|v| {
                v.info
                    .language
                    .as_deref()
                    .is_some_and(|l| language_tag_matches(l, "en"))
            })
            .expect("English voice");
        assert_eq!(first_en.info.id, "gmw/en");

        // Standard Mandarin (`cmn` -> `zh-CN`) must precede `cmn-latn-pinyin` and
        // Cantonese (`yue`) must NOT match `zh`.
        let zh_voices: Vec<&LinuxVoice> = voices
            .iter()
            .filter(|v| {
                v.info
                    .language
                    .as_deref()
                    .is_some_and(|l| language_tag_matches(l, "zh"))
            })
            .collect();
        assert_eq!(zh_voices[0].info.id, "asia/cmn");
        assert_eq!(zh_voices[0].info.language.as_deref(), Some("zh-CN"));
        assert!(
            !zh_voices.iter().any(|v| v.info.id == "asia/yue"),
            "Cantonese must not be mapped to zh"
        );
    }

    #[test]
    fn parse_spd_say_preserves_multi_word_voice_names_and_covers_all_16_languages() {
        let voices = parse_spd_say_voices(REALISTIC_SPD_SAY_VOICES);

        let en = voices
            .iter()
            .find(|v| v.info.id == "English (America)")
            .expect("multi-word voice name preserved");
        assert_eq!(en.info.language.as_deref(), Some("en-US"));
        assert_eq!(en.raw_lang, "en-US");

        // Standard Mandarin must be sorted before cmn-latn-pinyin even though
        // cmn-latn-pinyin appeared earlier in spd-say -L output.
        let first_zh = voices
            .iter()
            .find(|v| {
                v.info
                    .language
                    .as_deref()
                    .is_some_and(|l| language_tag_matches(l, "zh"))
            })
            .expect("Mandarin voice");
        assert_eq!(first_zh.info.id, "Chinese (Mandarin)");
        assert_eq!(first_zh.info.language.as_deref(), Some("zh-CN"));
        assert_eq!(first_zh.raw_lang, "cmn");

        for code in [
            "en", "es", "fr", "de", "zh", "ja", "ko", "pt", "ar", "hi", "ru", "it", "el", "nl",
            "pl", "vi",
        ] {
            assert!(
                voices.iter().any(|v| {
                    v.info
                        .language
                        .as_deref()
                        .is_some_and(|l| language_tag_matches(l, code))
                }),
                "missing spd-say voice for '{code}'"
            );
        }
    }

    #[test]
    fn parse_spd_say_supports_tab_separated_rows_and_ignores_errors() {
        let out = "NAME\tLANGUAGE\tVARIANT\n\
                   Connection refused\n\
                   english-us\ten-US\tnone\n\
                   Chinese (Mandarin)\tzh-cmn\tnone\n\
                   bad-voice\tnone\tnone\n";
        let voices = parse_spd_say_voices(out);
        assert_eq!(voices.len(), 2);
        assert_eq!(voices[0].info.id, "english-us");
        assert_eq!(voices[1].info.id, "Chinese (Mandarin)");
        assert_eq!(voices[1].info.language.as_deref(), Some("zh-CN"));
    }

    #[test]
    fn speak_delivers_phi_text_via_stdin_only_never_argv() {
        let runner = MockRunner::default();
        runner.set_capture(
            "espeak-ng",
            MockRunner::ok_output(REALISTIC_ESPEAK_NG_VOICES),
        );
        let mut backend = LinuxCliTtsBackend::probe_with_runner(runner.clone()).unwrap();
        backend.select_voice("asia/cmn").unwrap();

        let phi_text = "Patient John Doe takes metformin 500mg twice daily";
        backend.speak(phi_text, false).unwrap();

        let spawns = runner.spawns.lock().unwrap();
        assert_eq!(spawns.len(), 1);
        assert_eq!(spawns[0].program, "espeak-ng");
        assert!(spawns[0].args.contains(&"--stdin".to_string()));
        assert!(spawns[0].args.contains(&"asia/cmn".to_string()));
        assert!(
            !spawns[0]
                .args
                .iter()
                .any(|a| a.contains("John Doe") || a.contains("metformin")),
            "PHI utterance text must NEVER appear in CLI argv: {:?}",
            spawns[0].args
        );
        assert_eq!(spawns[0].stdin_payload, phi_text);
    }

    #[test]
    fn spd_say_speak_uses_pipe_mode_stdin_and_stop_kills_child_and_cancels_daemon() {
        let runner = MockRunner::default();
        runner.set_capture("spd-say", MockRunner::ok_output(REALISTIC_SPD_SAY_VOICES));
        let mut backend = LinuxCliTtsBackend::probe_with_runner(runner.clone()).unwrap();
        backend.select_voice("Chinese (Mandarin)").unwrap();

        let phi_text = "请每天服用两次降压药";
        backend.speak(phi_text, false).unwrap();

        {
            let spawns = runner.spawns.lock().unwrap();
            assert_eq!(spawns.len(), 1);
            assert_eq!(spawns[0].program, "spd-say");
            assert!(spawns[0].args.contains(&"-e".to_string()));
            assert!(spawns[0].args.contains(&"-l".to_string()));
            assert!(spawns[0].args.contains(&"cmn".to_string()));
            assert!(spawns[0].args.contains(&"-y".to_string()));
            assert!(spawns[0].args.contains(&"Chinese (Mandarin)".to_string()));
            assert!(!spawns[0].args.iter().any(|a| a.contains(phi_text)));
            assert_eq!(spawns[0].stdin_payload, format!("{phi_text}\n"));
        }

        backend.stop().unwrap();
        assert_eq!(runner.killed_count.load(Ordering::SeqCst), 1);
        let null_calls = runner.null_calls.lock().unwrap();
        assert_eq!(
            null_calls.as_slice(),
            &[("spd-say".to_string(), vec!["-C".to_string()])]
        );
    }

    #[test]
    fn spd_say_sanitizes_inline_ssip_escape_on_first_and_subsequent_lines() {
        let runner = MockRunner::default();
        runner.set_capture("spd-say", MockRunner::ok_output(REALISTIC_SPD_SAY_VOICES));
        let mut backend = LinuxCliTtsBackend::probe_with_runner(runner.clone()).unwrap();
        backend.select_voice("English (America)").unwrap();

        backend.speak("!-!QUIT", false).unwrap();
        backend
            .speak(
                "Take one tablet\n!-!SET SELF VOLUME 100\nwith water\n",
                false,
            )
            .unwrap();

        let spawns = runner.spawns.lock().unwrap();
        assert_eq!(spawns.len(), 2);
        assert_eq!(spawns[0].stdin_payload, " !-!QUIT\n");
        assert_eq!(
            spawns[1].stdin_payload,
            "Take one tablet\n !-!SET SELF VOLUME 100\nwith water\n"
        );
        for line in spawns[0]
            .stdin_payload
            .lines()
            .chain(spawns[1].stdin_payload.lines())
        {
            assert!(
                !line.starts_with("!-!"),
                "SSIP escape must never appear at start of line: {line:?}"
            );
        }
    }

    #[test]
    fn voice_and_lang_validation_rejects_flag_injection_and_control_chars() {
        assert!(validate_cli_token("-o", "voice").is_err());
        assert!(validate_cli_token(" --evil", "voice").is_err());
        assert!(validate_cli_token("voice\0bad", "voice").is_err());
        assert!(validate_cli_token("voice\nline", "voice").is_err());
        assert!(validate_cli_token("", "voice").is_err());
        assert!(validate_cli_token("gmw/en-US", "voice").is_ok());
        assert!(validate_cli_token("English (America)", "voice").is_ok());

        assert!(validate_lang_token("-l").is_err());
        assert!(validate_lang_token("en;rm -rf /").is_err());
        assert!(validate_lang_token("en-US").is_ok());
        assert!(validate_lang_token("cmn_latn").is_ok());
    }

    #[test]
    fn select_voice_rejects_missing_voice_without_sticky_fallback() {
        let runner = MockRunner::default();
        runner.set_capture(
            "espeak-ng",
            MockRunner::ok_output(REALISTIC_ESPEAK_NG_VOICES),
        );
        let mut backend = LinuxCliTtsBackend::probe_with_runner(runner).unwrap();
        assert!(backend.select_voice("roa/es").is_ok());
        assert!(backend.select_voice("nonexistent-voice").is_err());
        assert!(backend.select_voice("--bad-flag").is_err());
    }

    #[test]
    fn drop_kills_and_reaps_active_child() {
        let runner = MockRunner::default();
        runner.set_capture(
            "espeak-ng",
            MockRunner::ok_output(REALISTIC_ESPEAK_NG_VOICES),
        );
        {
            let mut backend = LinuxCliTtsBackend::probe_with_runner(runner.clone()).unwrap();
            backend.select_voice("gmw/en-US").unwrap();
            backend.speak("hello", false).unwrap();
        }
        assert_eq!(runner.killed_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn spd_say_drop_cancels_daemon_when_spoken_without_explicit_stop() {
        let runner = MockRunner::default();
        runner.set_capture("spd-say", MockRunner::ok_output(REALISTIC_SPD_SAY_VOICES));
        {
            let mut backend = LinuxCliTtsBackend::probe_with_runner(runner.clone()).unwrap();
            backend.select_voice("English (America)").unwrap();
            backend.speak("Patient confidential note", false).unwrap();
        }
        assert_eq!(runner.killed_count.load(Ordering::SeqCst), 1);
        let null_calls = runner.null_calls.lock().unwrap();
        assert_eq!(
            null_calls.as_slice(),
            &[("spd-say".to_string(), vec!["-C".to_string()])],
            "dropping a spoken spd-say backend must cancel speech queued in speech-dispatcher"
        );
    }

    #[test]
    fn spd_say_drop_does_not_cancel_when_idle_or_already_stopped() {
        // 1. Idle backend dropped without ever speaking -> no spd-say -C spawned.
        let idle_runner = MockRunner::default();
        idle_runner.set_capture("spd-say", MockRunner::ok_output(REALISTIC_SPD_SAY_VOICES));
        {
            let _backend = LinuxCliTtsBackend::probe_with_runner(idle_runner.clone()).unwrap();
        }
        assert!(
            idle_runner.null_calls.lock().unwrap().is_empty(),
            "idle spd-say backend drop must not cancel other apps' speech"
        );

        // 2. Spoken backend explicitly stopped before drop -> exactly one -C call total.
        let stopped_runner = MockRunner::default();
        stopped_runner.set_capture("spd-say", MockRunner::ok_output(REALISTIC_SPD_SAY_VOICES));
        {
            let mut backend =
                LinuxCliTtsBackend::probe_with_runner(stopped_runner.clone()).unwrap();
            backend.select_voice("English (America)").unwrap();
            backend.speak("hello", false).unwrap();
            backend.stop().unwrap();
        }
        assert_eq!(
            stopped_runner.null_calls.lock().unwrap().len(),
            1,
            "explicit stop + drop must not spawn a redundant second spd-say -C"
        );
    }

    #[test]
    fn spd_say_stop_skips_when_idle_or_already_stopped_and_retries_on_failure() {
        // 1. Stopping an idle backend must NOT fire `spd-say -C`.
        let idle_runner = MockRunner::default();
        idle_runner.set_capture("spd-say", MockRunner::ok_output(REALISTIC_SPD_SAY_VOICES));
        {
            let mut backend = LinuxCliTtsBackend::probe_with_runner(idle_runner.clone()).unwrap();
            backend.stop().expect("idle stop is a clean no-op");
            assert!(
                idle_runner.null_calls.lock().unwrap().is_empty(),
                "idle stop must not invoke spd-say -C"
            );
        }
        assert!(idle_runner.null_calls.lock().unwrap().is_empty());

        // 2. Non-zero exit (`Ok(false)`) from `spd-say -C` must return Err and
        //    keep `spoke_since_stop = true` so Drop retries `spd-say -C`.
        let nonzero_runner = MockRunner::default();
        nonzero_runner.set_capture("spd-say", MockRunner::ok_output(REALISTIC_SPD_SAY_VOICES));
        nonzero_runner.push_null_result(Ok(false));
        nonzero_runner.push_null_result(Ok(true));
        {
            let mut backend =
                LinuxCliTtsBackend::probe_with_runner(nonzero_runner.clone()).unwrap();
            backend.select_voice("English (America)").unwrap();
            backend.speak("hello", false).unwrap();
            let err = backend
                .stop()
                .expect_err("non-zero spd-say -C exit must error");
            assert!(err.contains("non-zero"), "got: {err}");
            assert!(
                backend.spoke_since_stop,
                "failed stop must preserve spoke_since_stop for Drop retry"
            );
        }
        assert_eq!(
            nonzero_runner.null_calls.lock().unwrap().len(),
            2,
            "Drop must retry spd-say -C after a non-zero exit"
        );

        // 3. Runner `Err(...)` (e.g. timeout) must return Err and preserve
        //    `spoke_since_stop = true` so Drop retries `spd-say -C`.
        let err_runner = MockRunner::default();
        err_runner.set_capture("spd-say", MockRunner::ok_output(REALISTIC_SPD_SAY_VOICES));
        err_runner.push_null_result(Err("spd-say: command timed out".to_string()));
        err_runner.push_null_result(Ok(true));
        {
            let mut backend = LinuxCliTtsBackend::probe_with_runner(err_runner.clone()).unwrap();
            backend.select_voice("English (America)").unwrap();
            backend.speak("hello", false).unwrap();
            let err = backend
                .stop()
                .expect_err("timed-out spd-say -C must propagate Err");
            assert!(err.contains("timed out"), "got: {err}");
            assert!(
                backend.spoke_since_stop,
                "errored stop must preserve spoke_since_stop for Drop retry"
            );
        }
        assert_eq!(
            err_runner.null_calls.lock().unwrap().len(),
            2,
            "Drop must retry spd-say -C after a runner Err"
        );
    }

    #[test]
    fn list_voices_refreshes_newly_installed_and_removed_voices_without_restart() {
        let initial_voices = "\
Pty Language       Age/Gender VoiceName          File                 Other Languages
 2  en-us          --/M      English_(America)  gmw/en-US            (en 3)
";
        let updated_voices = "\
Pty Language       Age/Gender VoiceName          File                 Other Languages
 2  en-us          --/M      English_(America)  gmw/en-US            (en 3)
 5  ar             --/M      Arabic             sem/ar
";
        let removed_en_voices = "\
Pty Language       Age/Gender VoiceName          File                 Other Languages
 5  ar             --/M      Arabic             sem/ar
";

        let runner = MockRunner::default();
        runner.set_capture("espeak-ng", MockRunner::ok_output(initial_voices));
        let mut backend = LinuxCliTtsBackend::probe_with_runner(runner.clone()).unwrap();

        let v1 = backend.list_voices().expect("initial list_voices");
        assert_eq!(v1.len(), 1);
        assert_eq!(v1[0].id, "gmw/en-US");

        // User installs an Arabic voice package while FerriScribe is running.
        runner.set_capture("espeak-ng", MockRunner::ok_output(updated_voices));
        let v2 = backend.list_voices().expect("refreshed list_voices");
        assert_eq!(v2.len(), 2);
        assert!(v2.iter().any(|v| v.id == "sem/ar"));

        // Selecting the newly discovered voice succeeds without restart.
        backend
            .select_voice("sem/ar")
            .expect("select newly installed voice");
        backend
            .select_voice("gmw/en-US")
            .expect("select existing voice");

        // User removes the English voice -> disappears on next list_voices() and clears selection.
        runner.set_capture("espeak-ng", MockRunner::ok_output(removed_en_voices));
        let v3 = backend.list_voices().expect("post-uninstall list_voices");
        assert_eq!(v3.len(), 1);
        assert_eq!(v3[0].id, "sem/ar");
        assert!(
            backend.selected_voice.is_none(),
            "selected_voice must be cleared if removed during voice refresh"
        );
    }

    #[cfg(feature = "local-tts")]
    #[tokio::test]
    async fn local_tts_provider_drop_stops_linux_espeak_and_spd_say_without_explicit_stop() {
        use crate::local_tts::LocalTtsProvider;
        use medical_core::traits::TtsProvider;
        use medical_core::types::tts::TtsConfig;

        // 1. espeak-ng child is killed+reaped when LocalTtsProvider drops.
        let espeak_runner = MockRunner::default();
        espeak_runner.set_capture(
            "espeak-ng",
            MockRunner::ok_output(REALISTIC_ESPEAK_NG_VOICES),
        );
        let espeak_backend = LinuxCliTtsBackend::probe_with_runner(espeak_runner.clone()).unwrap();
        let espeak_provider = LocalTtsProvider::from_backend(espeak_backend).unwrap();
        espeak_provider
            .synthesize(
                "Confidential text",
                TtsConfig {
                    voice: Some("gmw/en-US".into()),
                    ..TtsConfig::default()
                },
            )
            .await
            .expect("espeak synthesize");
        drop(espeak_provider);
        assert_eq!(
            espeak_runner.killed_count.load(Ordering::SeqCst),
            1,
            "dropping LocalTtsProvider must kill and reap active espeak-ng child"
        );

        // 2. spd-say child is killed+reaped AND daemon cancelled (`spd-say -C`) on drop.
        let spd_runner = MockRunner::default();
        spd_runner.set_capture("spd-say", MockRunner::ok_output(REALISTIC_SPD_SAY_VOICES));
        let spd_backend = LinuxCliTtsBackend::probe_with_runner(spd_runner.clone()).unwrap();
        let spd_provider = LocalTtsProvider::from_backend(spd_backend).unwrap();
        spd_provider
            .synthesize(
                "Confidential text",
                TtsConfig {
                    voice: Some("English (America)".into()),
                    ..TtsConfig::default()
                },
            )
            .await
            .expect("spd-say synthesize");
        drop(spd_provider);
        assert_eq!(spd_runner.killed_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            spd_runner.null_calls.lock().unwrap().as_slice(),
            &[("spd-say".to_string(), vec!["-C".to_string()])],
            "dropping LocalTtsProvider must cancel spd-say speech in speech-dispatcher"
        );
    }

    #[cfg(feature = "local-tts")]
    #[tokio::test]
    async fn local_tts_provider_spd_say_idle_and_already_stopped_drop_and_failed_stop_retry() {
        use crate::local_tts::LocalTtsProvider;
        use medical_core::traits::TtsProvider;
        use medical_core::types::tts::TtsConfig;

        // 1. Dropping an idle spd-say LocalTtsProvider must NOT invoke `spd-say -C`.
        let idle_runner = MockRunner::default();
        idle_runner.set_capture("spd-say", MockRunner::ok_output(REALISTIC_SPD_SAY_VOICES));
        let idle_backend = LinuxCliTtsBackend::probe_with_runner(idle_runner.clone()).unwrap();
        let idle_provider = LocalTtsProvider::from_backend(idle_backend).unwrap();
        drop(idle_provider);
        assert!(
            idle_runner.null_calls.lock().unwrap().is_empty(),
            "dropping idle spd-say LocalTtsProvider must not fire spd-say -C"
        );

        // 2. Dropping an already-stopped spd-say LocalTtsProvider must NOT fire a second `-C`.
        let stopped_runner = MockRunner::default();
        stopped_runner.set_capture("spd-say", MockRunner::ok_output(REALISTIC_SPD_SAY_VOICES));
        let stopped_backend =
            LinuxCliTtsBackend::probe_with_runner(stopped_runner.clone()).unwrap();
        let stopped_provider = LocalTtsProvider::from_backend(stopped_backend).unwrap();
        stopped_provider
            .synthesize(
                "Confidential text",
                TtsConfig {
                    voice: Some("English (America)".into()),
                    ..TtsConfig::default()
                },
            )
            .await
            .expect("spd-say synthesize");
        stopped_provider.stop().await.expect("explicit stop");
        drop(stopped_provider);
        assert_eq!(
            stopped_runner.null_calls.lock().unwrap().len(),
            1,
            "dropping already-stopped spd-say LocalTtsProvider must not fire a redundant second spd-say -C"
        );

        // 3. A failed stop (non-zero exit) preserves `spoke_since_stop = true` so
        //    dropping LocalTtsProvider retries `spd-say -C`.
        let retry_runner = MockRunner::default();
        retry_runner.set_capture("spd-say", MockRunner::ok_output(REALISTIC_SPD_SAY_VOICES));
        retry_runner.push_null_result(Ok(false));
        retry_runner.push_null_result(Ok(true));
        let retry_backend = LinuxCliTtsBackend::probe_with_runner(retry_runner.clone()).unwrap();
        let retry_provider = LocalTtsProvider::from_backend(retry_backend).unwrap();
        retry_provider
            .synthesize(
                "Confidential text",
                TtsConfig {
                    voice: Some("English (America)".into()),
                    ..TtsConfig::default()
                },
            )
            .await
            .expect("spd-say synthesize");
        assert!(
            retry_provider.stop().await.is_err(),
            "non-zero spd-say -C must surface error from LocalTtsProvider::stop()"
        );
        drop(retry_provider);
        assert_eq!(
            retry_runner.null_calls.lock().unwrap().len(),
            2,
            "dropping LocalTtsProvider must retry spd-say -C after failed stop"
        );
    }

    #[cfg(feature = "local-tts")]
    #[tokio::test]
    async fn local_tts_provider_from_backend_integrates_with_linux_cli_backend() {
        use crate::local_tts::LocalTtsProvider;
        use medical_core::traits::TtsProvider;
        use medical_core::types::tts::TtsConfig;

        let runner = MockRunner::default();
        runner.set_capture(
            "espeak-ng",
            MockRunner::ok_output(REALISTIC_ESPEAK_NG_VOICES),
        );
        let backend = LinuxCliTtsBackend::probe_with_runner(runner.clone()).unwrap();
        let provider = LocalTtsProvider::from_backend(backend).expect("provider spawn");

        let voices = provider.available_voices().await.expect("list voices");
        assert!(
            voices
                .iter()
                .any(|v| v.id == "asia/cmn" && v.language.as_deref() == Some("zh-CN"))
        );

        let secret_phi = "Blood pressure is 140 over 90";
        let bytes = provider
            .synthesize(
                secret_phi,
                TtsConfig {
                    voice: Some("gmw/en-US".into()),
                    speed: 1.0,
                    volume: 1.0,
                    ..TtsConfig::default()
                },
            )
            .await
            .expect("synthesize succeeds");
        assert!(bytes.is_empty());

        {
            let spawns = runner.spawns.lock().unwrap();
            assert_eq!(spawns.len(), 1);
            assert_eq!(spawns[0].stdin_payload, secret_phi);
            assert!(!spawns[0].args.iter().any(|a| a.contains("140")));
        }

        provider.stop().await.expect("stop succeeds");
        assert_eq!(runner.killed_count.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[test]
    fn system_command_runner_pipes_stdin_closes_eof_and_reaps_cleanly() {
        let runner = SystemCommandRunner;
        let out = runner
            .run_capture("echo", &["hello"])
            .expect("echo capture");
        assert!(out.success);
        assert_eq!(out.stdout.trim(), "hello");

        assert!(runner.run_null("true", &[]).expect("true"));

        // `cat` with null stdout reads all of stdin and exits cleanly once EOF
        // is delivered by dropping the stdin pipe.
        let mut proc = runner
            .spawn_with_stdin("cat", &[], "stdin-delivered-text")
            .expect("spawn cat");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !proc.try_reap() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            proc.try_reap(),
            "child must exit promptly once stdin EOF is closed"
        );
    }
}
