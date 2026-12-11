/**
 * The remote engine this client's recordings will actually use, as far as
 * the Audio pane knows: the saved choice, else — when transcription runs on
 * the paired office server — that server's own engine. A pending paired choice
 * that resolves to Cohere (explicit Cohere, or "Server default" on a Cohere
 * office server) counts from the moment it is made, and only while
 * transcription still uses the paired server (a move away from Cohere counts
 * only once it has saved). Empty when it is not established (unpaired, a
 * custom server, or discovery has not answered).
 *
 * Written by `SttRemoteSection`; read by the Audio pane so the language
 * picker can apply Cohere's language rule to the engine that will really
 * transcribe, not only to an explicit choice.
 */
export const remoteStt = $state({ effectiveEngine: '' as '' | 'whisper' | 'cohere' });
