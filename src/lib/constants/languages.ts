export interface TranscriptionLanguageOption {
  /** BCP-47 code persisted in AppConfig.language (empty string = auto-detect). */
  code: string;
  label: string;
  /** Base BCP-47 language code for translation_provider_language sync (null for auto-detect). */
  baseCode: string | null;
}

/** Shared transcription language catalog used by both Onboarding (StepLanguage)
 *  and Settings (TranscriptionLanguage). Order keeps common languages near the
 *  top and places Auto-detect last. */
export const TRANSCRIPTION_LANGUAGES: readonly TranscriptionLanguageOption[] = [
  { code: 'en-US', label: 'English', baseCode: 'en' },
  { code: 'es-ES', label: 'Spanish (Español)', baseCode: 'es' },
  { code: 'fr-FR', label: 'French (Français)', baseCode: 'fr' },
  { code: 'de-DE', label: 'German (Deutsch)', baseCode: 'de' },
  { code: 'zh-CN', label: 'Chinese (中文)', baseCode: 'zh' },
  { code: 'pt-BR', label: 'Portuguese (Português)', baseCode: 'pt' },
  { code: 'ar-SA', label: 'Arabic (العربية)', baseCode: 'ar' },
  { code: 'ja-JP', label: 'Japanese (日本語)', baseCode: 'ja' },
  { code: 'el-GR', label: 'Greek (Ελληνικά)', baseCode: 'el' },
  { code: 'it-IT', label: 'Italian (Italiano)', baseCode: 'it' },
  { code: 'ko-KR', label: 'Korean (한국어)', baseCode: 'ko' },
  { code: 'nl-NL', label: 'Dutch (Nederlands)', baseCode: 'nl' },
  { code: 'pl-PL', label: 'Polish (Polski)', baseCode: 'pl' },
  { code: 'vi-VN', label: 'Vietnamese (Tiếng Việt)', baseCode: 'vi' },
  { code: 'hi-IN', label: 'Hindi (हिन्दी)', baseCode: 'hi' },
  { code: '', label: 'Auto-detect (less reliable)', baseCode: null },
] as const;

/** Extract the lowercase base BCP-47 language code (e.g. "es-ES" -> "es"), or
 *  null for empty/auto-detect. */
export function languageBaseCode(code: string): string | null {
  const trimmed = code.trim();
  if (!trimmed) return null;
  return trimmed.toLowerCase().split(/[-_]/)[0] || null;
}
