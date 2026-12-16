<script lang="ts">
  import { onMount, onDestroy } from "svelte";
  import { get } from "svelte/store";
  import { invoke, listen } from "../lib/tauri";
  import Icon from "./Icon.svelte";
  import {
    isRecording, isPaused, activityLogs, healthStatus, currentPage,
    currentSessionId, sessionStartTime, lastSessionId as lastSessionIdStore,
    liveUtterances, liveSummary, llmStatus, addAlert, dismissAlert, alerts, sourceWarnings, navigate, externalStopResult,
  } from "../lib/store";

  let snap = $state<any>(null);
  let interval: number | null = null;
  const unlisteners: (() => void)[] = [];

  async function refresh() {
    try { snap = await invoke("get_perf_snapshot"); } catch (_) {}
  }

  async function autoStart() {
    if ($isRecording) return;
    try {
      const result: any = await invoke("start_session");
      isRecording.set(true);
      isPaused.set(false);
      currentSessionId.set(result.id);
      sessionStartTime.set(Date.now());
      lastSessionIdStore.set(result.id);
      liveUtterances.set([]);
      liveSummary.set(null);
      currentPage.set("recording");
    } catch (e) {
      activityLogs.update(l => [...l.slice(-99), `[Auto] Start failed: ${e}`]);
    }
  }

  // ── Audio source warnings ──────────────────────────────────────────────
  // The backend checks each enabled source shortly after a recording starts
  // (`gravai:source-warning`) and says when sound arrives later
  // (`gravai:source-warning-cleared`). Alert ids are kept per source so the
  // alert goes away by itself.
  const sourceAlertIds = new Map<string, string[]>();

  function dismissSourceAlerts(source?: string) {
    for (const [key, ids] of [...sourceAlertIds]) {
      if (source && key !== source) continue;
      ids.forEach(dismissAlert);
      sourceAlertIds.delete(key);
    }
    sourceWarnings.update(w => {
      if (!source) return {};
      const { [source]: _gone, ...rest } = w;
      return rest;
    });
  }

  function showSourceWarning(d: { source: string; kind: string; message: string }) {
    const id = addAlert({
      level: "warning",
      message: d.message,
      actions: [{ label: "Capture settings", handler: () => navigate("settings:capture") }],
      dismissable: true,
    });
    // The app-not-running notice stays when sound arrives; silence alerts do not.
    const key = d.kind === "app_not_running" ? `${d.source}:app` : d.source;
    sourceAlertIds.set(key, [...(sourceAlertIds.get(key) ?? []), id]);
    // The app-not-running notice is informational; the Record page hint is for silence.
    if (d.kind !== "app_not_running") {
      sourceWarnings.update(w => ({ ...w, [d.source]: { kind: d.kind, message: d.message } }));
    }
  }

  // ── Auto-stop countdown ────────────────────────────────────────────────
  // A single cancellable countdown that, if it elapses, stops the session.
  // Lives here (always-mounted) rather than in Recording.svelte so it fires
  // regardless of the active tab. Two trigger sources with different cancel
  // rules:
  //   • silence  (`gravai:silence-countdown` active:true) — 60s, also cancelled
  //     when audio resumes (backend emits active:false).
  //   • auto-stop (`gravai:auto-stop-countdown`, e.g. Zoom meeting ended) —
  //     10s, cancellable only by the user.
  // The visible banner renders via the global `alerts` store (AlertBar).
  const SILENCE_AUTO_STOP_SECS = 60;
  const MEETING_END_AUTO_STOP_SECS = 10;
  let countdownInterval: number | null = null;
  let countdownAlertId: string | null = null;
  let countdownLabel = "";
  let countdownCancelOnAudio = false;

  function countdownMessage(remaining: number): string {
    return `${countdownLabel} — recording will stop in ${remaining}s.`;
  }

  function clearAutoStopCountdown() {
    if (countdownInterval) { clearInterval(countdownInterval); countdownInterval = null; }
    if (countdownAlertId) { dismissAlert(countdownAlertId); countdownAlertId = null; }
    countdownLabel = "";
    countdownCancelOnAudio = false;
  }

  function startAutoStopCountdown(label: string, cancelOnAudio: boolean, seconds: number) {
    if (!get(isRecording)) return; // nothing to stop
    if (countdownAlertId) {
      // A countdown is already running. A firm (user-only) countdown outranks a
      // silence one: never downgrade firm → silence, and don't restart same kind.
      if (!countdownCancelOnAudio) return;     // firm countdown already running
      if (cancelOnAudio) return;               // silence already running
      clearAutoStopCountdown();                // upgrade silence → firm
    }
    countdownLabel = label;
    countdownCancelOnAudio = cancelOnAudio;
    let remaining = seconds;
    countdownAlertId = addAlert({
      level: "warning",
      message: countdownMessage(remaining),
      actions: [{ label: "Keep recording", handler: () => clearAutoStopCountdown() }],
      dismissable: false, // use the explicit "Keep recording" button
    });
    countdownInterval = window.setInterval(() => {
      remaining -= 1;
      if (remaining <= 0) {
        const why = countdownLabel || "silence";
        clearAutoStopCountdown();
        activityLogs.update(l => [...l.slice(-99), `[Auto] Stopping recording (${why})`]);
        stop();
        return;
      }
      // Mutate the live alert text in place (addAlert dedups by message).
      const id = countdownAlertId;
      alerts.update(a => a.map(x => x.id === id ? { ...x, message: countdownMessage(remaining) } : x));
    }, 1000);
  }

  onMount(async () => {
    refresh();
    interval = window.setInterval(refresh, 5000);
    unlisteners.push(await listen("gravai:stop-session", () => stop()));
    unlisteners.push(await listen("gravai:automation-start", () => autoStart()));
    unlisteners.push(await listen("gravai:shortcut", (e: any) => runShortcut(String(e.payload))));
    await loadLocalBindings();
    window.addEventListener("keydown", onKeydown);
    window.addEventListener("gravai-shortcuts-changed", loadLocalBindings);
    unlisteners.push(() => {
      window.removeEventListener("keydown", onKeydown);
      window.removeEventListener("gravai-shortcuts-changed", loadLocalBindings);
    });
    // Silence countdown: arm on active:true; on active:false (audio resumed)
    // cancel only if the running countdown is the silence one.
    unlisteners.push(await listen("gravai:silence-countdown", (e: any) => {
      if (e.payload?.active) startAutoStopCountdown("No audio on mic or system", true, SILENCE_AUTO_STOP_SECS);
      else if (countdownCancelOnAudio) clearAutoStopCountdown();
    }));
    // Automation-driven auto-stop (e.g. Zoom meeting ended): user-cancel only.
    unlisteners.push(await listen("gravai:auto-stop-countdown", (e: any) => {
      const secs = Number(e.payload?.seconds);
      startAutoStopCountdown(
        e.payload?.reason || "Automation triggered",
        false,
        Number.isFinite(secs) && secs > 0 ? secs : MEETING_END_AUTO_STOP_SECS,
      );
    }));
    unlisteners.push(await listen("gravai:source-warning", (e: any) => {
      if (e.payload?.source && e.payload?.message) showSourceWarning(e.payload);
    }));
    unlisteners.push(await listen("gravai:source-warning-cleared", (e: any) => {
      if (e.payload?.source) dismissSourceAlerts(e.payload.source);
    }));
    unlisteners.push(await listen("gravai:session", (e: any) => {
      if (e.payload?.state === "stopped") dismissSourceAlerts();
    }));
    // Catch a meeting that was already open when the window started listening.
    try { await invoke("sync_meeting_automations"); } catch (_) {}
  });

  // Tear down the countdown if the session ends by any route or the user pauses
  // (pausing is a deliberate "I'm here" signal — never auto-stop a paused
  // session, and never strand a frozen "stops in Ns" banner).
  $effect(() => {
    if (($isPaused || !$isRecording) && countdownAlertId) clearAutoStopCountdown();
  });
  onDestroy(() => {
    if (interval) clearInterval(interval);
    clearAutoStopCountdown();
    for (const u of unlisteners) u();
  });

  let lastLog = $derived($activityLogs[$activityLogs.length - 1] || "");
  let warn = $derived(snap && (snap.cpu_pct > 60 || snap.memory_pct > 80));

  // Local LLM status indicator — show only while loading, summarizing, or on error.
  let llmBusy = $derived(
    $llmStatus.state === "loading"
    || $llmStatus.state === "first_run"
    || $llmStatus.state === "progress"
    || $llmStatus.state === "summarizing"
    || $llmStatus.state === "error",
  );
  let llmPct = $derived(
    typeof $llmStatus.progress === "number"
      ? `${Math.round($llmStatus.progress * 100)}%`
      : "",
  );

  function fmtUptime(secs: number): string {
    const m = Math.floor(secs / 60);
    if (m < 60) return `${m}m`;
    return `${Math.floor(m / 60)}h ${m % 60}m`;
  }

  async function togglePause() {
    try {
      if ($isPaused) { await invoke("resume_session"); isPaused.set(false); }
      else { await invoke("pause_session"); isPaused.set(true); }
    } catch (_) {}
  }

  // ── Keyboard shortcuts ─────────────────────────────────────────────────
  // Global keys arrive from Rust as `gravai:shortcut`. Window-only keys are
  // matched here against the same bindings.
  let localBindings: Array<{ action: string; key: string }> = [];

  async function loadLocalBindings() {
    try {
      const store: any = await invoke("get_shortcuts");
      localBindings = Object.values(store.bindings ?? {})
        .filter((b: any) => !b.is_global && b.key_sequence)
        .map((b: any) => ({ action: b.action_id, key: b.key_sequence }));
    } catch (_) {}
  }

  function keyOf(e: KeyboardEvent): string {
    const parts: string[] = [];
    if (e.metaKey || e.ctrlKey) parts.push("CmdOrCtrl");
    if (e.altKey) parts.push("Alt");
    if (e.shiftKey) parts.push("Shift");
    const key = e.code.startsWith("Key") ? e.code.slice(3) : e.code.startsWith("Digit") ? e.code.slice(5) : e.key.toUpperCase();
    parts.push(key);
    return parts.join("+");
  }

  function sameKey(a: string, b: string): boolean {
    const norm = (k: string) => k.split("+").map(p => p.toUpperCase()).sort().join("+");
    return norm(a) === norm(b);
  }

  function onKeydown(e: KeyboardEvent) {
    if (!(e.metaKey || e.ctrlKey || e.altKey)) return;
    const pressed = keyOf(e);
    const hit = localBindings.find(b => sameKey(b.key, pressed));
    if (hit) { e.preventDefault(); runShortcut(hit.action); }
  }

  async function runShortcut(action: string) {
    if (action === "captions.toggle") await invoke("toggle_caption_overlay");
    else if (action === "recording.start") autoStart();
    else if (action === "recording.stop") { if ($isRecording) stop(); }
    else if (action === "recording.pause") { if ($isRecording) togglePause(); }
    else if (action === "recording.bookmark" && $isRecording) {
      try { await invoke("add_bookmark", { note: null }); } catch (_) {}
    }
  }

  async function stop() {
    clearAutoStopCountdown();
    try {
      const result: any = await invoke("stop_session");
      lastSessionIdStore.set(result.id);
      isRecording.set(false);
      isPaused.set(false);
      currentSessionId.set(null);
      sessionStartTime.set(null);
      // Hand the wrap-up (finished view, final transcript, auto-summary) to Record.
      externalStopResult.set({ id: result.id, duration_seconds: result.duration_seconds });
    } catch (_) {}
  }
</script>

<footer class="status-bar">
  <!-- Transport + recording state -->
  <div class="sb-section sb-left">
    {#if $isRecording}
      <span class="rec-pulse"></span>
      <span class="sb-state">{$isPaused ? "Paused" : "Recording"}</span>
      <button class="sb-btn" onclick={togglePause} title={$isPaused ? "Resume" : "Pause"}>
        <Icon name={$isPaused ? "play" : "pause"} size={11}/>
      </button>
      <button class="sb-btn" onclick={stop} title="Stop recording"><Icon name="stop" size={11}/></button>
    {:else}
      <span class="sb-idle-dot"></span>
      <button
        class="sb-btn sb-btn-muted"
        onclick={() => currentPage.set("recording")}
        title="Go to Recording tab"
      ><Icon name="record" size={11}/></button>
      <span class="sb-state muted">Idle</span>
    {/if}
  </div>

  <!-- Last activity log + LLM status -->
  <div class="sb-section sb-center">
    {#if llmBusy}
      <span
        class="sb-llm"
        class:first-run={$llmStatus.state === "first_run"}
        class:err={$llmStatus.state === "error"}
        title={$llmStatus.phase ?? $llmStatus.message ?? "Loading local LLM…"}
      >
        <Icon name={$llmStatus.state === "error" ? "alert-triangle" : "spinner"} size={11}/>
        {#if $llmStatus.state === "first_run"}
          Preparing {$llmStatus.model_id ?? "model"}
        {:else if $llmStatus.state === "summarizing"}
          Summarizing {$llmStatus.model_id ?? ""}
        {:else if $llmStatus.state === "error"}
          LLM error
        {:else}
          Loading {$llmStatus.model_id ?? "model"}
        {/if}
        {#if llmPct}<span class="sb-llm-pct">· {llmPct}</span>{/if}
      </span>
    {:else if lastLog}
      <span class="sb-log" title={lastLog}>{lastLog}</span>
    {/if}
  </div>

  <!-- Resources + health -->
  <div class="sb-section sb-right">
    {#if snap}
      <span class="sb-metric" class:warn title="Gravai CPU usage">{snap.cpu_pct.toFixed(1)}% CPU</span>
      <span class="sb-sep">·</span>
      <span class="sb-metric" class:warn title="Gravai memory">{snap.rss_mb.toFixed(0)} MB</span>
      <span class="sb-sep">·</span>
      <span class="sb-metric" title="Uptime">{fmtUptime(snap.uptime_seconds)}</span>
      <span class="sb-sep">·</span>
    {/if}
    <div class="sb-health-dot" class:green={$healthStatus === "ok"} class:yellow={$healthStatus === "warn"} class:red={$healthStatus === "error"} title="System health: {$healthStatus}"></div>
    <span class="sb-version">v..1</span>
  </div>
</footer>

<style>
  .status-bar {
    height: 28px;
    background: var(--bg-primary);
    border-top: 1px solid var(--border-subtle);
    display: flex;
    align-items: center;
    padding: 0 12px;
    gap: 0;
    flex-shrink: 0;
    user-select: none;
    -webkit-user-select: none;
  }
  .sb-section {
    display: flex;
    align-items: center;
    gap: 6px;
    font-size: 11px;
    color: var(--text-tertiary);
    white-space: nowrap;
    overflow: hidden;
  }
  .sb-left  { flex: 0 0 auto; min-width: 130px; }
  .sb-center { flex: 1; min-width: 0; padding: 0 16px; }
  .sb-right  { flex: 0 0 auto; margin-left: auto; }

  /* Recording state */
  .rec-pulse {
    width: 7px; height: 7px; border-radius: 50%; flex-shrink: 0;
    background: var(--danger);
    animation: pulse 1.2s ease-in-out infinite;
  }
  @keyframes pulse {
    0%, 100% { opacity: 1; }
    50%       { opacity: 0.3; }
  }
  .sb-idle-dot {
    width: 7px; height: 7px; border-radius: 50%; flex-shrink: 0;
    background: var(--text-tertiary); opacity: 0.4;
  }
  .sb-state { font-size: 11px; font-weight: 600; color: var(--text-secondary); }
  .sb-state.muted { color: var(--text-tertiary); font-weight: 400; }

  /* Buttons */
  .sb-btn {
    background: none; border: none; padding: 1px 5px; cursor: pointer;
    font-size: 11px; color: var(--text-secondary); border-radius: 3px;
    line-height: 1; transition: background 0.1s, color 0.1s;
  }
  .sb-btn:hover { background: var(--bg-elevated); color: var(--text-primary); }
  .sb-btn-muted { color: var(--text-tertiary); }

  /* Last log */
  .sb-log {
    font-size: 11px; color: var(--text-tertiary);
    overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
    max-width: 100%;
  }

  /* LLM status pill (replaces .sb-log while busy) */
  .sb-llm {
    display: inline-flex; align-items: center; gap: 5px;
    font-size: 11px; font-weight: 500;
    padding: 1px 8px; border-radius: 10px;
    background: color-mix(in srgb, var(--accent) 12%, transparent);
    color: var(--accent);
    overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
  }
  .sb-llm.first-run {
    background: color-mix(in srgb, var(--warning, #f59e0b) 14%, transparent);
    color: var(--warning, #f59e0b);
  }
  .sb-llm.err {
    background: color-mix(in srgb, var(--danger) 14%, transparent);
    color: var(--danger);
  }
  .sb-llm-pct {
    font-variant-numeric: tabular-nums;
    opacity: 0.85;
  }

  /* Resources */
  .sb-metric { font-size: 11px; }
  .sb-metric.warn { color: var(--warning, #f59e0b); }
  .sb-sep { opacity: 0.35; }

  /* Health */
  .sb-health-dot {
    width: 7px; height: 7px; border-radius: 50%; flex-shrink: 0;
    transition: background 0.3s;
  }
  .sb-health-dot.green { background: var(--success); box-shadow: 0 0 5px var(--success); }
  .sb-health-dot.yellow { background: var(--warning); box-shadow: 0 0 5px var(--warning); }
  .sb-health-dot.red { background: var(--danger); box-shadow: 0 0 5px var(--danger); }

  .sb-version { font-size: 10px; color: var(--text-tertiary); opacity: 0.6; }
</style>
