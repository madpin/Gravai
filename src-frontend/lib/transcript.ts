// Pure helpers for aligning transcript/bookmark UI to the session timeline
// (session-time milliseconds), shared by TranscriptView and anything else
// that needs to place an utterance on the same timebase as audio playback.

/** Words already on screen stay. The newest pass may finish the last word and add words after it. */
export function liveTextParts(previous: string, current: string): { confirmed: string; pending: string } {
  const display = holdLiveText(previous, current);
  const words = tokens(display);
  if (words.length <= 1) return { confirmed: "", pending: display };
  return { confirmed: words.slice(0, -1).join(" "), pending: words[words.length - 1] };
}

function holdLiveText(shown: string, incoming: string): string {
  const prev = tokens(shown);
  const curr = tokens(incoming);
  if (prev.length === 0) return curr.join(" ");
  if (curr.length === 0) return prev.join(" ");

  let shared = 0;
  while (shared < prev.length && shared < curr.length && same(prev[shared], curr[shared])) shared++;

  // A new pass often starts again from the first words. Leave the longer line up.
  if (shared === curr.length && curr.length < prev.length) return prev.join(" ");

  const locked = Math.max(prev.length - 1, 0);
  if (shared >= locked && curr.length > locked) {
    const open = curr[locked];
    const previousOpen = prev[locked];
    if (same(previousOpen, open) || grows(previousOpen, open)) {
      const word = grows(previousOpen, open) ? open : previousOpen;
      const next = [...prev.slice(0, locked), word, ...curr.slice(locked + 1)];
      if (next.join(" ").length >= prev.join(" ").length) return next.join(" ");
    }
  }

  const extended = extendFromTail(prev, curr);
  return extended ?? prev.join(" ");
}

/** Append words that follow a match of the line already showing, ignoring a rewritten start. */
function extendFromTail(prev: string[], curr: string[]): string | null {
  let best: { length: number; end: number; grown: string | null } | null = null;
  for (let from = 0; from < prev.length; from++) {
    for (let at = 0; at < curr.length; at++) {
      let length = 0;
      let grown: string | null = null;
      while (from + length < prev.length && at + length < curr.length) {
        const have = prev[from + length];
        const next = curr[at + length];
        const last = from + length === prev.length - 1;
        if (same(have, next)) {
          length++;
          continue;
        }
        if (last && grows(have, next)) {
          grown = next;
          length++;
          continue;
        }
        break;
      }
      const reachesEnd = from + length === prev.length;
      const longEnough = length >= 2 || (length === 1 && prev[prev.length - 1].length >= 5);
      if (reachesEnd && longEnough && (best === null || length > best.length)) {
        best = { length, end: at + length, grown };
      }
    }
  }
  if (!best) return null;
  const base = best.grown ? [...prev.slice(0, -1), best.grown] : prev;
  const extra = curr.slice(best.end);
  if (!best.grown && extra.length === 0) return null;
  return [...base, ...extra].join(" ");
}

function tokens(text: string): string[] {
  return text.trim().split(/\s+/).filter(Boolean);
}

function same(left: string, right: string): boolean {
  return left.toLocaleLowerCase() === right.toLocaleLowerCase();
}

function grows(shorter: string, longer: string): boolean {
  return longer.toLocaleLowerCase().startsWith(shorter.toLocaleLowerCase()) && longer.length > shorter.length;
}

/** An utterance as returned by `get_transcript`/`get_transcript_since`. */
export interface TranscriptUtterance {
  start_ms?: number | null;
  timestamp: string;
  [key: string]: unknown;
}

/**
 * Session-time offset (ms) of an utterance, matching the audio player's
 * timebase (0 = session start).
 *
 * Prefers `start_ms` (set by the transcription pipeline directly in
 * session-time, including the continuation-leg offset for continued
 * recordings). Falls back to the wall-clock timestamp minus the session's
 * start time for older rows that predate `start_ms`.
 */
export function getUtteranceOffsetMs(u: TranscriptUtterance, baseTimeMs: number): number {
  if (u.start_ms != null) return u.start_ms;
  const ts = new Date(u.timestamp).getTime();
  return ts - baseTimeMs;
}
