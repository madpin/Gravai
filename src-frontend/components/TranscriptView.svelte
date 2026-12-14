<script lang="ts">
  import { tick } from "svelte";
  import { invoke, sourceIconName } from "../lib/tauri";
  import { getUtteranceOffsetMs } from "../lib/transcript";
  import Icon from "./Icon.svelte";

  let { utterances = [], drafts = [], autoScroll = true, reviewMode = false, followPlayhead = false, showEmotions = true, sessionId = null, bookmarks = [], sessionStartedAt = "", currentTimeMs = -1, onUtteranceClick, onBookmarkClick, onSpeakersRenamed }: { utterances: any[]; drafts?: { source: string; confirmed: string; pending: string }[]; autoScroll?: boolean; reviewMode?: boolean; followPlayhead?: boolean; showEmotions?: boolean; sessionId?: string | null; bookmarks?: any[]; sessionStartedAt?: string; currentTimeMs?: number; onUtteranceClick?: (startMs: number) => void; onBookmarkClick?: (offsetMs: number) => void; onSpeakersRenamed?: (labels: string[], to: string) => void } = $props();

  // Base time = session start (for aligning bookmark offsets with utterance timestamps)
  let baseTimeMs = $derived(
    sessionStartedAt ? new Date(sessionStartedAt).getTime()
    : utterances.length > 0 ? new Date(utterances[0].timestamp).getTime()
    : 0
  );

  // Playhead: compute the active utterance based on audio current time.
  // Uses start_ms if available, otherwise falls back to timestamp offset.
  let activeUtteranceId = $derived.by(() => {
    if (currentTimeMs < 0) return -1;
    // Latest containing start wins for overlaps; stable id breaks equal starts.
    const candidates = utterances.filter(u => {
      const start = getUtteranceOffsetMs(u, baseTimeMs);
      return start <= currentTimeMs && (u.end_ms == null || currentTimeMs < u.end_ms);
    });
    candidates.sort((a, b) => getUtteranceOffsetMs(b, baseTimeMs) - getUtteranceOffsetMs(a, baseTimeMs) || b.id - a.id);
    return candidates[0]?.id ?? -1;
  });

  // Auto-scroll to active utterance during playback (unless user is manually scrolling)
  let userScrolled = $state(false);
  let scrollTimeout: number | null = null;

  function handleScroll() {
    userScrolled = true;
    if (scrollTimeout) clearTimeout(scrollTimeout);
    scrollTimeout = window.setTimeout(() => { userScrolled = false; }, 3000);
  }

  $effect(() => {
    if (followPlayhead && activeUtteranceId > 0 && !userScrolled && el) {
      const activeEl = el.querySelector(`[data-utterance-id="${activeUtteranceId}"]`);
      if (activeEl) {
        activeEl.scrollIntoView({ behavior: "smooth", block: "nearest" });
      }
    }
  });

  function fmtOffsetMs(ms: number): string {
    const secs = Math.floor(ms / 1000);
    const m = String(Math.floor(secs / 60)).padStart(2, "0");
    const s = String(secs % 60).padStart(2, "0");
    return `${m}:${s}`;
  }

  // Assign each bookmark to the utterance it should appear before.
  // Each bookmark is assigned to exactly one slot (no duplicates).
  let bookmarkSlots = $derived.by(() => {
    if (bookmarks.length === 0 || utterances.length === 0) return { before: new Map<number, any[]>(), trailing: bookmarks };
    const before = new Map<number, any[]>();
    const placed = new Set<number>();

    for (let i = 0; i < utterances.length; i++) {
      const uOffset = getUtteranceOffsetMs(utterances[i], baseTimeMs);
      const matching = bookmarks.filter(b => !placed.has(b.id) && b.offset_ms <= uOffset);
      if (matching.length > 0) {
        before.set(i, matching);
        for (const b of matching) placed.add(b.id);
      }
    }

    const trailing = bookmarks.filter(b => !placed.has(b.id));
    return { before, trailing };
  });

  // Cap the number of utterances rendered in the DOM to prevent unbounded growth.
  // The full array is preserved in the store for search/summary; only the tail is shown.
  const MAX_RENDERED = 300;
  let hiddenCount = $derived((reviewMode || onUtteranceClick) ? 0 : Math.max(0, utterances.length - MAX_RENDERED));
  let visibleUtterances = $derived(
    hiddenCount > 0 ? utterances.slice(hiddenCount) : utterances
  );

  const speakerColors = ["#7c6cff", "#34d399", "#fbbf24", "#f87171", "#60a5fa", "#a78bfa", "#fb923c", "#2dd4bf"];
  let speakerColorMap: Record<string, string> = {};
  let colorIdx = 0;

  function getSpeakerColor(speaker: string): string {
    if (!speakerColorMap[speaker]) {
      speakerColorMap[speaker] = speakerColors[colorIdx % speakerColors.length];
      colorIdx++;
    }
    return speakerColorMap[speaker];
  }

  function fmtTime(ts: string): string {
    try { return new Date(ts).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" }); }
    catch { return ""; }
  }

  const EMOTION_COLORS: Record<string, string> = {
    joy: "var(--success, #34d399)",
    love: "var(--success, #34d399)",
    gratitude: "var(--success, #34d399)",
    optimism: "var(--success, #34d399)",
    excitement: "var(--success, #34d399)",
    anger: "var(--danger, #f87171)",
    disgust: "var(--danger, #f87171)",
    disapproval: "var(--danger, #f87171)",
    sadness: "var(--info, #60a5fa)",
    grief: "var(--info, #60a5fa)",
    disappointment: "var(--info, #60a5fa)",
    fear: "#f59e0b",
    nervousness: "#f59e0b",
    neutral: "var(--text-tertiary)",
  };

  function emotionColor(label: string): string {
    return EMOTION_COLORS[label] ?? "var(--text-tertiary)";
  }

  let el: HTMLElement;
  function draftSpeaker(source: string): string {
    return source === "microphone" || source === "mic" ? "You" : "Remote";
  }

  $effect(() => {
    void utterances.length;
    void drafts.map((draft) => `${draft.confirmed} ${draft.pending}`).join("\n");
    if (autoScroll && el) {
      tick().then(() => { el.scrollTop = el.scrollHeight; });
    }
  });

  // Track which utterances are showing original (pre-correction) text
  let showingOriginal = $state(new Set<number>());

  function toggleOriginal(id: number) {
    const next = new Set(showingOriginal);
    if (next.has(id)) { next.delete(id); } else { next.add(id); }
    showingOriginal = next;
  }

  // ── Speaker rename ─────────────────────────────────────────────────────────

  // Optimistic local overrides: old speaker label → new display name.
  // Cleared when the parent pushes fresh utterances with the updated speaker value.
  let speakerOverrides = $state<Record<string, string>>({});

  let editingUtteranceId = $state<number | null>(null);
  let editingSpeakerOriginal = $state("");
  let editValue = $state("");
  let suggestions = $state<string[]>([]);
  let selectedSuggestionIdx = $state(-1);
  let renameError = $state<string | null>(null);

  let filteredSuggestions = $derived(
    editValue.trim() === ""
      ? suggestions
      : suggestions.filter(s => s.toLowerCase().includes(editValue.toLowerCase()))
  );

  function getDisplaySpeaker(speaker: string): string {
    return speakerOverrides[speaker] ?? speaker;
  }

  async function startEdit(utteranceId: number, speaker: string) {
    if (!sessionId) return;
    editingUtteranceId = utteranceId;
    editingSpeakerOriginal = speaker;
    editValue = speaker;
    selectedSuggestionIdx = -1;
    renameError = null;
    try {
      const all: string[] = await invoke("get_speaker_suggestions");
      suggestions = all.filter(s => s !== speaker);
    } catch (_) {
      suggestions = [];
    }
  }

  function cancelEdit() {
    editingUtteranceId = null;
    editingSpeakerOriginal = "";
    editValue = "";
    suggestions = [];
    selectedSuggestionIdx = -1;
    renameError = null;
  }

  async function confirmRename(newName?: string) {
    const name = (newName ?? editValue).trim();
    if (!name || !sessionId || !editingSpeakerOriginal) { cancelEdit(); return; }
    if (name === editingSpeakerOriginal) { cancelEdit(); return; }
    const display = editingSpeakerOriginal;
    // The tag shows a display name. The database may hold the labels behind it
    // (never renamed) or the display name itself (renamed earlier in this view),
    // so try both; a row renamed by one is not matched again by the next.
    const candidates = [...new Set([...storedLabelsFor(display), display])];
    const labels = storedLabelsFor(display);
    let updated = 0;
    let canRemember = false;
    let profileExists = false;
    let failure: unknown = null;
    for (const oldSpeaker of candidates) {
      try {
        const outcome: RenameOutcome = await invoke("rename_speaker_in_session", { sessionId, oldSpeaker, newSpeaker: name });
        updated += outcome?.updated ?? 0;
        canRemember ||= !!outcome?.can_remember;
        profileExists ||= !!outcome?.profile_exists;
      } catch (e) {
        failure = e;
        break;
      }
    }
    // Show whatever was renamed, even if a later call failed.
    if (updated > 0) applyRename(display, labels, name);
    if (failure) {
      renameError = String(failure);
      return;
    }
    if (updated === 0) {
      renameError = `No lines from "${display}" were found in this recording`;
      return;
    }
    cancelEdit();
    rememberOffer = canRemember ? { speaker: name, exists: profileExists } : null;
    loadVoiceSuggestions();
  }

  /** Labels of the loaded lines currently shown under `display`. */
  function storedLabelsFor(display: string): string[] {
    const labels = new Set<string>();
    for (const u of utterances) {
      if (u.speaker && getDisplaySpeaker(u.speaker) === display) labels.add(u.speaker);
    }
    return [...labels];
  }

  function applyRename(display: string, labels: string[], to: string) {
    // Transfer color so the tag keeps its colour after rename
    if (speakerColorMap[display] && !speakerColorMap[to]) {
      speakerColorMap[to] = speakerColorMap[display];
    }
    for (const label of labels) speakerOverrides[label] = to;
    // The overrides die with this view. Let the owner of the lines persist the new name.
    onSpeakersRenamed?.(labels, to);
  }

  // ── Saved voices ───────────────────────────────────────────────────────────
  // A saved voice only suggests a name. Nothing is renamed or learned until
  // the user confirms.

  interface VoiceSuggestion { speaker: string; profile_id: number; name: string; score: number }
  interface RenameOutcome { updated: number; withdrawn: number; can_remember: boolean; profile_exists: boolean }

  let voiceSuggestions = $state<VoiceSuggestion[]>([]);
  let rememberOffer = $state<{ speaker: string; exists: boolean } | null>(null);
  let voiceNote = $state("");
  let voiceBusy = $state(false);
  let voiceNoteTimer: number | null = null;
  let voiceLoadTimer: number | null = null;
  let voiceLoadSeq = 0;

  // A suggestion for a label the user already renamed here is stale.
  let visibleSuggestions = $derived(voiceSuggestions.filter(s => !(s.speaker in speakerOverrides)));

  async function loadVoiceSuggestions() {
    const sid = sessionId;
    const seq = ++voiceLoadSeq;
    if (!sid) { voiceSuggestions = []; return; }
    try {
      const found: VoiceSuggestion[] = await invoke("get_voice_suggestions", { sessionId: sid });
      if (seq === voiceLoadSeq && sid === sessionId) voiceSuggestions = Array.isArray(found) ? found : [];
    } catch (_) {
      if (seq === voiceLoadSeq) voiceSuggestions = [];
    }
  }

  // Re-check when lines arrive or labels change, at most every 1.5 s.
  let voiceKey = $derived(`${sessionId ?? ""}|${utterances.length}|${[...new Set(utterances.map(u => u.speaker))].join("\u0001")}`);
  $effect(() => {
    void voiceKey;
    if (voiceLoadTimer) clearTimeout(voiceLoadTimer);
    voiceLoadTimer = window.setTimeout(loadVoiceSuggestions, 1500);
    return () => { if (voiceLoadTimer) clearTimeout(voiceLoadTimer); };
  });

  // A different recording starts with no pending prompt and no renames:
  // its "Remote 1" is not the last recording's "Remote 1".
  $effect(() => {
    void sessionId;
    rememberOffer = null;
    voiceNote = "";
    speakerOverrides = {};
  });

  function flashVoiceNote(text: string) {
    voiceNote = text;
    if (voiceNoteTimer) clearTimeout(voiceNoteTimer);
    voiceNoteTimer = window.setTimeout(() => { voiceNote = ""; }, 4000);
  }

  async function confirmVoice(s: VoiceSuggestion) {
    if (!sessionId || voiceBusy) return;
    voiceBusy = true;
    try {
      const res: { name: string } = await invoke("confirm_voice_suggestion", { sessionId, speaker: s.speaker, profileId: s.profile_id });
      applyRename(s.speaker, [s.speaker], res?.name ?? s.name);
      flashVoiceNote(`Named ${res?.name ?? s.name}. Their saved voice learned from this meeting.`);
    } catch (e) {
      flashVoiceNote(String(e));
    } finally {
      voiceBusy = false;
      loadVoiceSuggestions();
    }
  }

  async function dismissVoice(s: VoiceSuggestion) {
    if (!sessionId) return;
    voiceSuggestions = voiceSuggestions.filter(x => x !== s);
    try { await invoke("dismiss_voice_suggestion", { sessionId, speaker: s.speaker, profileId: s.profile_id }); } catch (_) {}
    loadVoiceSuggestions();
  }

  async function rememberVoice() {
    if (!sessionId || !rememberOffer || voiceBusy) return;
    const { speaker, exists } = rememberOffer;
    voiceBusy = true;
    try {
      await invoke("remember_voice", { sessionId, speaker });
      rememberOffer = null;
      flashVoiceNote(exists ? `Updated ${speaker}'s saved voice.` : `Saved. Gravai will suggest ${speaker} in later meetings.`);
    } catch (e) {
      flashVoiceNote(String(e));
    } finally {
      voiceBusy = false;
    }
  }

  function handleEditKeydown(e: KeyboardEvent) {
    if (e.key === "Enter") {
      e.preventDefault();
      const suggestion = filteredSuggestions[selectedSuggestionIdx];
      confirmRename(suggestion ?? undefined);
    } else if (e.key === "Escape") {
      e.preventDefault();
      cancelEdit();
    } else if (e.key === "ArrowDown") {
      e.preventDefault();
      selectedSuggestionIdx = Math.min(selectedSuggestionIdx + 1, filteredSuggestions.length - 1);
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      selectedSuggestionIdx = Math.max(selectedSuggestionIdx - 1, -1);
    }
  }

  function autoFocus(node: HTMLElement) {
    tick().then(() => { node.focus(); (node as HTMLInputElement).select?.(); });
    return {};
  }
</script>

{#snippet bookmarkMarker(bm: any)}
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div
    class="transcript-bookmark-marker"
    class:clickable={!!onBookmarkClick}
    role="button"
    tabindex={onBookmarkClick ? 0 : -1}
    onclick={onBookmarkClick ? () => onBookmarkClick!(bm.offset_ms) : undefined}
    onkeydown={onBookmarkClick ? (e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); onBookmarkClick!(bm.offset_ms); } } : undefined}
  >
    <Icon name="bookmark" size={11}/> <span class="bookmark-marker-time">[{fmtOffsetMs(bm.offset_ms)}]</span>
    {#if bm.note}<span class="bookmark-marker-note">{bm.note}</span>{/if}
  </div>
{/snippet}

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="transcript-panel" bind:this={el} onscroll={currentTimeMs >= 0 ? handleScroll : undefined}>
  {#if utterances.length === 0 && drafts.length === 0}
    <div class="empty-state">No transcript yet.</div>
  {:else}
    {#if sessionId && (visibleSuggestions.length > 0 || rememberOffer || voiceNote)}
      <div class="voice-prompts" role="status" title="Saved voices stay on this Mac. Gravai only suggests a name; you decide.">
        {#each visibleSuggestions as s (s.speaker)}
          <div class="voice-prompt">
            <span class="speaker-tag" style="color: {getSpeakerColor(s.speaker)}">{s.speaker}</span>
            <span class="voice-text">sounds like <strong>{s.name}</strong></span>
            <span class="voice-actions">
              <button class="btn btn-xs btn-accent" disabled={voiceBusy} onclick={() => confirmVoice(s)}>It's {s.name}</button>
              <button class="btn btn-xs btn-ghost" disabled={voiceBusy} onclick={() => dismissVoice(s)}>Not them</button>
            </span>
          </div>
        {/each}
        {#if rememberOffer}
          <div class="voice-prompt">
            <span class="voice-text">
              {#if rememberOffer.exists}Add this voice to <strong>{rememberOffer.speaker}</strong>'s saved voice?{:else}Remember <strong>{rememberOffer.speaker}</strong>'s voice for later meetings?{/if}
            </span>
            <span class="voice-actions">
              <button class="btn btn-xs btn-accent" disabled={voiceBusy} onclick={rememberVoice}>Remember</button>
              <button class="btn btn-xs btn-ghost" disabled={voiceBusy} onclick={() => (rememberOffer = null)}>Not now</button>
            </span>
          </div>
        {/if}
        {#if voiceNote}<div class="voice-prompt voice-note">{voiceNote}</div>{/if}
      </div>
    {/if}
    {#if hiddenCount > 0}
      <div class="hidden-count-notice">{hiddenCount} earlier utterance{hiddenCount === 1 ? "" : "s"} not shown — view full transcript in Archive.</div>
    {/if}
    {#each visibleUtterances as u, i}
      {#each bookmarkSlots.before.get(i + hiddenCount) ?? [] as bm (bm.id)}
        {@render bookmarkMarker(bm)}
      {/each}
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <div
        class="transcript-line"
        class:active-utterance={u.id === activeUtteranceId}
        class:clickable={!!onUtteranceClick}
        aria-current={u.id === activeUtteranceId ? "true" : undefined}
        data-utterance-id={u.id}
        role="button"
        tabindex={onUtteranceClick ? 0 : -1}
        onclick={onUtteranceClick ? () => onUtteranceClick!(getUtteranceOffsetMs(u, baseTimeMs)) : undefined}
        onkeydown={onUtteranceClick ? (e) => { if (e.target === e.currentTarget && (e.key === "Enter" || e.key === " ")) { e.preventDefault(); onUtteranceClick!(getUtteranceOffsetMs(u, baseTimeMs)); } } : undefined}
      >
        <span class="transcript-meta">
          <Icon name={sourceIconName(u.source)} size={12}/> {fmtTime(u.timestamp)}
          {#if u.speaker}
            {@const display = getDisplaySpeaker(u.speaker)}
            {#if editingUtteranceId === u.id}
              <!-- svelte-ignore a11y_click_events_have_key_events a11y_no_static_element_interactions -->
              <span class="speaker-rename-wrapper" onclick={(e) => e.stopPropagation()}>
                <!-- svelte-ignore a11y_autofocus -->
                <input
                  type="text"
                  class="speaker-rename-input"
                  style="color: {getSpeakerColor(display)}"
                  bind:value={editValue}
                  onkeydown={handleEditKeydown}
                  onblur={cancelEdit}
                  use:autoFocus
                  maxlength={80}
                />
                {#if filteredSuggestions.length > 0}
                  <ul class="speaker-suggestions">
                    {#each filteredSuggestions as s, i}
                      <li
                        role="option"
                        aria-selected={i === selectedSuggestionIdx}
                        class:selected={i === selectedSuggestionIdx}
                        onmousedown={(e) => { e.preventDefault(); confirmRename(s); }}
                      >{s}</li>
                    {/each}
                  </ul>
                {/if}
                {#if renameError}
                  <span class="rename-error">{renameError}</span>
                {/if}
              </span>
            {:else}
              <span
                class="speaker-tag"
                class:renameable={!!sessionId}
                style="color: {getSpeakerColor(display)}"
                ondblclick={sessionId ? () => startEdit(u.id, display) : undefined}
                title={sessionId ? "Double-click to rename speaker" : undefined}
              >{display}</span>
            {/if}
          {/if}
        </span>
        <span
          class="transcript-text"
          class:low-confidence={u.confidence != null && u.confidence < 0.5}
        >{#if u.corrected_text && showingOriginal.has(u.id)}<span class="original-text">{u.text}</span>{:else}{u.corrected_text || u.text}{/if}{#if u.corrected_text}<button
            class="correction-mark"
            class:showing-original={showingOriginal.has(u.id)}
            data-tooltip={showingOriginal.has(u.id) ? "Showing original — click to restore correction" : `Original: ${u.text}`}
            onclick={(e) => { e.stopPropagation(); toggleOriginal(u.id); }}
            title=""
          ><Icon name={showingOriginal.has(u.id) ? "corner-up-left" : "pencil"} size={13}/></button>{/if}</span>
        {#if showEmotions && u.sentiment_label}
          <span
            class="emotion-badge"
            style="color: {emotionColor(u.sentiment_label)}"
            title={u.sentiment_score != null ? `${u.sentiment_label} (${(u.sentiment_score * 100).toFixed(0)}%)` : u.sentiment_label}
          >{u.sentiment_label}</span>
        {/if}
      </div>
    {/each}
    {#each bookmarkSlots.trailing as bm (bm.id)}
      {@render bookmarkMarker(bm)}
    {/each}
    {#each drafts as draft (draft.source)}
      <div class="transcript-line draft">
        <span class="transcript-meta">
          <Icon name={sourceIconName(draft.source)} size={12}/>
          <span class="speaker-tag" style="color: {getSpeakerColor(draftSpeaker(draft.source))}">{draftSpeaker(draft.source)}</span>
        </span>
        <span class="transcript-text"><span class="confirmed">{draft.confirmed}</span><span class="pending">{draft.confirmed && draft.pending ? " " : ""}{draft.pending}</span><span class="caret" aria-hidden="true"></span></span>
      </div>
    {/each}
  {/if}
</div>

<style>
  .transcript-bookmark-marker.clickable {
    cursor: pointer;
  }
  .transcript-bookmark-marker.clickable:hover {
    background: rgba(124, 108, 255, 0.08);
  }
  .voice-prompts {
    position: sticky; top: 0; z-index: 5;
    display: flex; flex-direction: column;
    background: var(--bg-secondary);
    border-bottom: 1px solid var(--border-subtle);
  }
  .voice-prompt {
    display: flex; align-items: center; gap: 8px; flex-wrap: wrap;
    padding: 6px 14px; font-size: 12px; color: var(--text-secondary);
  }
  .voice-prompt + .voice-prompt { border-top: 1px solid var(--border-subtle); }
  .voice-text strong { color: var(--text-primary); font-weight: 600; }
  .voice-actions { margin-left: auto; display: flex; gap: 6px; }
  .voice-note { color: var(--text-tertiary); font-size: 11px; }
  .hidden-count-notice {
    padding: 6px 14px;
    font-size: 11px;
    color: var(--text-tertiary);
    background: var(--bg-secondary);
    border-bottom: 1px solid var(--border-subtle);
    text-align: center;
  }
</style>
