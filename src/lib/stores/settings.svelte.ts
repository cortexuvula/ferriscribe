import type { AppConfig } from '../types';
import { getSettings, saveSettings } from '../api/settings';

/** One queued write: what it changes, and its place in the queue. */
interface QueuedWrite {
  seq: number;
  /** The keys this write sets, and to what. */
  delta: Partial<AppConfig>;
}

const defaults: AppConfig = {
  theme: 'dark',
  language: 'en-US',
  translation_provider_language: 'en',
  translation_patient_language: '',
  ai_provider: 'lmstudio',
  ai_model: '',
  ocr_model: null,
  translation_model: null,
  whisper_model: 'large-v3-turbo',
  tts_provider: 'local',
  tts_voice: 'default',
  temperature: 0.2,
  input_device: null,
  sample_rate: 44100,
  autosave_enabled: true,
  autosave_interval_secs: 60,
  auto_generate_soap: false,
  soap_notification_sound: true,
  search_top_k: 5,
  mmr_lambda: 0.7,
  storage_path: null,
  lmstudio_host: 'localhost',
  lmstudio_port: 1234,
  lmstudio_disable_thinking: false,
  stt_mode: 'local',
  local_stt_engine: 'whisper',
  cohere_model: 'cohere-transcribe-2.0',
  stt_remote_host: '',
  stt_remote_port: 8080,
  stt_remote_model: 'whisper-1',
  stt_remote_engine: null,
  ollama_host: 'localhost',
  ollama_port: 11434,
  ollama_disable_thinking: false,
  omlx_host: 'localhost',
  omlx_port: 8000,
  omlx_disable_thinking: false,
  vocabulary_enabled: true,
  medical_dict_enabled: true,
  max_speakers: 3,
  diarize: false,
  diarization_streaming: true,
  diarization_llm_refine: false,
  diarization_role_labels: false,
  custom_context_templates: [],
  specialty: null,
  custom_soap_prompt: null,
  custom_referral_prompt: null,
  custom_letter_prompt: null,
  custom_synopsis_prompt: null,
  custom_peer_discussion_prompt: null,
  icd_version: 'icd9',
  rsvp_wpm: 300,
  rsvp_font_size: 48,
  rsvp_chunk_size: 1,
  rsvp_dark_theme: true,
  rsvp_show_context: false,
  rsvp_audio_cue: false,
  rsvp_auto_start: true,
  rsvp_remember_sections: false,
  rsvp_remembered_sections: [],
  capture_for_training: false,
  allow_public_endpoint: false,
  backup_target_url: null,
  backup_append_token: null,
  backup_dest_path: null,
  backup_source_qualification: null,
  onboarding_completed: false,
  tos_accepted_at: null,
  auto_update_check: true,
  custom_conditions: [],
  sync_condition_chips: false,
  sync_user_dictionary: false,
  sync_content: false,
  retention_days: null,
  trash_retention_days: 30,
  screenshot_ocr_hotkey_enabled: true,
  screenshot_ocr_hotkey: null,
};

class SettingsStore {
  state = $state<AppConfig>({ ...defaults });
  /** Reactive load flag. False until the backend returns the real config.
   *  Consumers gate on this to avoid flashing default-derived UI before the
   *  real values arrive (e.g. onboarding wizard before onboarding_completed
   *  is known to be true). */
  loaded = $state(false);
  /** Reactive error flag. Set when load() fails so App.svelte can render a
   *  retryable error UI instead of a permanent blank screen. Cleared on a
   *  successful reload. */
  loadError = $state(false);
  /** Save failures remain visible independently of startup/load errors. */
  saveError = $state<string | null>(null);
  /** Saves still queued or in flight. `state` changes optimistically —
   *  BEFORE anything reaches the backend — so a consumer that asks the
   *  backend about the saved config waits for this to return to 0. */
  pendingSaves = $state(0);
  /** Writes still queued or in flight, oldest first. Plain, not reactive. */
  private queue: QueuedWrite[] = [];
  private writeSeq = 0;

  /** The configuration as last known to be PERSISTED server-side — from a
   *  load, a successful save, or the post-failure reload. Null before any of
   *  those. A consumer that must describe what a backend rebuild would read
   *  (never the optimistic `state`) keys on this. */
  get committedState(): AppConfig | null {
    return this.serverState;
  }
  /** True while a write that sets `key` is still queued or in flight: the
   *  optimistic `state` is then the user's latest action, not yet saved. */
  isPending(key: keyof AppConfig): boolean {
    // The queue changes only when this does; reading it keeps callers
    //  reactive to it.
    void this.pendingSaves;
    return this.queue.some((queued) => key in queued.delta);
  }
  private saveQueue: Promise<void> = Promise.resolve();
  /** The last config known to be persisted server-side (from load(),
   *  successful saves, or the post-failure reload). updateField payloads
   *  are derived from THIS at drain time — never from the optimistic
   *  `state` snapshot — so a rolled-back change can never be resurrected
   *  by a later queued save that captured it. */
  private serverState = $state.raw<AppConfig | null>(null);
  /** Set when a save failed AND the reload that should have shown what is
   *  saved failed too. The public state is then the last known saved
   *  configuration plus the user's newer edits — but nothing has confirmed
   *  it, so the warning outlives the START of a later write and ends only
   *  with its success, or with a load. */
  private unverified = false;
  /** get_settings resolves invalid/missing/null windows on the backend.
   *  Never use an optimistic draft to describe an irreversible purge policy. */
  get trashRetentionDays(): number {
    return this.serverState?.trash_retention_days ?? 30;
  }
  /** Persisted auto-move-to-Trash window (falls back to `state` before load). */
  get retentionDays(): number | null {
    return this.serverState ? this.serverState.retention_days : this.state.retention_days;
  }
  /**
   * Svelte-store-compatible subscribers. We use an explicit Set + manual
   * notification instead of `$effect.root` so `subscribe()` is safe to call
   * from any context (component effects OR plain module code like
   * endpointHealth's startPolling). The previous `$effect.root` shim leaked a
   * root scope per subscriber if the caller didn't invoke the teardown inside
   * a reactive context — this cannot leak, because notification is driven by
   * the explicit `notify()` calls on each state mutation below.
   */
  private subscribers = new Set<(value: AppConfig) => void>();

  /**
   * Svelte-store-compatible subscribe: emit the current value immediately,
   * then on every subsequent state change. Returns an unsubscribe function.
   */
  subscribe(cb: (value: AppConfig) => void): () => void {
    this.subscribers.add(cb);
    cb(this.state); // emit current value immediately (store contract)
    return () => { this.subscribers.delete(cb); };
  }

  /** Notify all subscribers of the current state. Called after every mutation
   *  that replaces `this.state`. */
  private notify(): void {
    for (const cb of this.subscribers) cb(this.state);
  }

  private loadEpoch = 0;

  /** Publish `next` if it differs from what is on show. */
  private show(next: AppConfig): void {
    if (next !== this.state) {
      this.state = next;
      this.notify();
    }
  }

  /** Replace the public state after `failed` rolled the persisted world back
   * to `reloaded`: it becomes exactly that — PLUS the writes still queued
   * behind the failure, which are newer user actions that have not been
   * saved yet and must not vanish with the older one. */
  private rolledBack(reloaded: AppConfig, failed: QueuedWrite): AppConfig {
    let next = { ...reloaded };
    for (const queued of this.queue) {
      if (queued.seq > failed.seq) next = { ...next, ...queued.delta };
    }
    return next;
  }

  /** The public state once `write` has been persisted: its own values are
   *  now what is saved — unless a write still queued owns the same key, in
   *  which case that newer action stays on show. Returns `this.state`
   *  unchanged when every non-superseded key already matches via `Object.is`,
   *  avoiding a redundant object allocation + `notify()` pass on every save. */
  private confirmed(write: QueuedWrite): AppConfig {
    // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient local Set, not reactive state
    const newerKeys = new Set<string>();
    for (const queued of this.queue) {
      if (queued.seq > write.seq) {
        Object.keys(queued.delta).forEach((key) => newerKeys.add(key));
      }
    }
    let changed = false;
    const confirmed: Partial<AppConfig> = {};
    for (const [key, value] of Object.entries(write.delta)) {
      if (newerKeys.has(key)) continue;
      if (!Object.is(this.state[key as keyof AppConfig], value)) {
        changed = true;
      }
      // eslint-disable-next-line @typescript-eslint/no-explicit-any
      (confirmed as any)[key] = value;
    }
    return changed ? { ...this.state, ...confirmed } : this.state;
  }

  private forget(write: QueuedWrite): void {
    this.queue = this.queue.filter((queued) => queued !== write);
  }

  /** Drain the queue in order, running one write's save. */
  private enqueue(run: () => Promise<void>): Promise<void> {
    const prev = this.saveQueue;
    this.saveQueue = (async () => {
      await prev.catch(() => {});
      if (!this.unverified) this.saveError = null;
      await run();
    })();
    return this.saveQueue;
  }
  /** Apply any still-queued write deltas on top of a freshly loaded or
   *  externally committed server config so pending user actions stay on show
   *  while `serverState` reflects what is persisted. */
  private withQueuedDeltas(base: AppConfig): AppConfig {
    if (this.queue.length === 0) return base;
    let next = { ...base };
    for (const queued of this.queue) {
      next = { ...next, ...queued.delta };
    }
    return next;
  }

  /** Apply a backend-committed AppConfig returned directly by a command
   *  (such as `use_paired_ai_provider`) without an extra `get_settings`
   *  round-trip, while invalidating any older in-flight `load()`. */
  applyCommitted(config: AppConfig): void {
    ++this.loadEpoch;
    const wasUnverified = this.unverified;
    this.unverified = false;
    if (wasUnverified) this.saveError = null;
    this.serverState = config;
    this.state = this.withQueuedDeltas(config);
    this.loaded = true;
    this.loadError = false;
    this.notify();
  }

  async load(shouldApply: () => boolean = () => true, onApplied?: () => void): Promise<boolean> {
    const epoch = ++this.loadEpoch;
    try {
      const config = await getSettings();
      if (epoch !== this.loadEpoch || !shouldApply()) return false;
      // What is saved has just been read: any earlier uncertainty about
      // it is over, and its warning goes with it.
      const wasUnverified = this.unverified;
      this.unverified = false;
      if (wasUnverified) this.saveError = null;
      this.serverState = config;
      this.state = this.withQueuedDeltas(config);
      this.loaded = true;
      this.loadError = false;
      onApplied?.();
      this.notify();
      return true;
    } catch (err) {
      if (epoch !== this.loadEpoch || !shouldApply()) return false;
      console.error('Failed to load settings:', err);
      // Only set fatal boot `loadError` before initial load succeeds. On a
      // post-boot reload failure, preserve `this.loaded = true` and the
      // existing `state`/`serverState` so transient IPC/DB errors never tear
      // down the live app shell and active clinical encounter.
      if (!this.loaded) {
        this.loadError = true;
      }
      return false;
    }
  }

  async save(config: AppConfig): Promise<void> {
    if (!this.loaded) {
      console.warn('Settings not loaded yet, refusing to save');
      return;
    }
    ++this.loadEpoch;
    // Snapshot the pre-change state so the queue can diff this call's
    // INTENDED changes at drain time.
    const base = this.state;
    const delta: Partial<AppConfig> = {};
    for (const key of Object.keys(config) as (keyof AppConfig)[]) {
      if (config[key] !== base[key]) {
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        (delta as any)[key] = config[key];
      }
    }
    const write: QueuedWrite = { seq: ++this.writeSeq, delta };
    this.queue.push(write);
    this.pendingSaves += 1;
    this.state = config;
    this.notify();
    return this.enqueue(async () => {
      // Derive the payload at DRAIN time from the last known persisted
      // state + ONLY this call's delta. Sending the call-time snapshot
      // wholesale would resurrect sibling changes whose earlier save failed
      // and was rolled back, or clobber updateField writes that landed while
      // this save sat queued — the same class of bug updateField's
      // drain-time fix addresses. Shallow comparison is sufficient: configs
      // are treated immutably (fresh objects per edit) and all fields are
      // primitives or strings.
      const payload: AppConfig = { ...(this.serverState ?? this.state), ...delta };
      try {
        await saveSettings(payload);
        this.committed(write, payload);
      } catch (err) {
        await this.rollbackFrom(write, err);
      } finally {
        this.forget(write);
        this.pendingSaves -= 1;
      }
    });
  }

  /** A write failed: reload what is persisted, put the public state back in
   * step with it (keeping newer queued edits), and rethrow. */
  async rollbackFrom(write: QueuedWrite, err: unknown): Promise<never> {
    ++this.loadEpoch;
    console.error('Failed to save settings:', err);
    try {
      const latest = await getSettings();
      ++this.loadEpoch;
      this.serverState = latest;
      this.unverified = false;
      this.show(this.rolledBack(latest, write));
      this.saveError = "Could not save settings. Saved values have been reloaded.";
    } catch (_reloadErr) {
      // Nothing now confirms what is saved — but the rejected edit is
      // certainly not one to keep showing as saved. The public state goes
      // back to the last known saved configuration plus the user's newer
      // edits, and the warning says that this is unconfirmed.
      ++this.loadEpoch;
      this.unverified = true;
      if (this.serverState) this.show(this.rolledBack(this.serverState, write));
      this.saveError =
        "Could not save settings and could not reload saved values. Showing the last known saved values, which may be out of date.";
    }
    throw err;
  }

  /** A write landed: what it saved is what is persisted, which settles any
   * earlier uncertainty about that. */
  private committed(write: QueuedWrite, payload: AppConfig): void {
    ++this.loadEpoch;
    this.serverState = payload;
    this.unverified = false;
    this.saveError = null;
    this.show(this.confirmed(write));
  }

  async updateField<K extends keyof AppConfig>(
    key: K,
    value: AppConfig[K],
    confirmedTrashPurgeCount?: number,
  ): Promise<void> {
    if (!this.loaded) {
      console.warn('Settings not loaded yet, refusing to save');
      return;
    }
    ++this.loadEpoch;
    const write: QueuedWrite = { seq: ++this.writeSeq, delta: { [key]: value } as Partial<AppConfig> };
    this.queue.push(write);
    this.pendingSaves += 1;
    const next = { ...this.state, [key]: value };
    this.state = next;
    this.notify();
    return this.enqueue(async () => {
      // Derive the payload at DRAIN time from the last known persisted
      // state + ONLY this call's delta. Sending the call-time optimistic
      // snapshot instead let a queued updateField resurrect a sibling
      // change whose save had just failed and been rolled back by the
      // reload above.
      const payload = { ...(this.serverState ?? this.state), [key]: value };
      try {
        if (key === 'trash_retention_days' && confirmedTrashPurgeCount !== undefined) {
          await saveSettings(payload, confirmedTrashPurgeCount);
        } else {
          await saveSettings(payload);
        }
        this.committed(write, payload);
      } catch (err) {
        await this.rollbackFrom(write, err);
      } finally {
        this.forget(write);
        this.pendingSaves -= 1;
      }
    });
  }
}

export const settings = new SettingsStore();
