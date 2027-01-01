import { $ } from "./ui.js";

const presets = [10, 25, 50, 100];
const sliders = ["normal", "art", "night"];
const states = { idle: "Idle", syncing: "Syncing", partial: "Partial sync", full: "Storage full", error: "Sync error" };

export function touchSettings(send, find = $) {
  let library;
  let generation;
  let switches;
  let switchTimeout;
  let busy = false;
  let saved;
  let draft;
  let saving = false;
  let pending;

  function toggle(id, label, enabled) {
    const button = find(id);
    button.textContent = `${label}: ${enabled ? "On" : "Off"}`;
    button.ariaPressed = String(enabled);
  }

  function confirmClear(confirm) {
    find("#library-confirmation").hidden = !confirm;
    find("#library-actions").hidden = confirm;
  }

  function renderLibrary() {
    find("#library-unavailable").hidden = Boolean(generation);
    find("#library-controls").hidden = !generation;
    if (!generation) return;
    const { count, bytes, limitBytes, lastSync, processed, total, failed, state } = library;
    find("#library-storage").textContent = `${count} covers · ${(bytes / 1e6).toFixed(2)} MB / ${limitBytes / 1e9} GB`;
    find("#library-progress").textContent = `${states[state]} · ${processed} / ${total} albums · ${failed} skipped or failed`;
    find("#library-last").textContent = `Last completed sync: ${lastSync === null ? "Never" : new Date(lastSync * 1000).toLocaleString()}`;
    toggle("#library-auto", "Automatic sync", switches.automatic);
    toggle("#library-playing", "Now Playing", switches.collectPlaying);
    find("#library-sync").disabled = busy || state === "syncing";
    for (const id of ["auto", "playing", "clear", "confirm"]) find(`#library-${id}`).disabled = busy;
  }

  function matchesLibrary(values) {
    return values.automatic === library.automatic && values.collectPlaying === library.collectPlaying;
  }

  function acceptSwitches() {
    clearTimeout(switchTimeout);
    switchTimeout = null;
    switches = library;
  }

  async function changeLibrary(action, changes) {
    if (!generation || busy) return;
    busy = true;
    confirmClear(false);
    renderLibrary();
    const scope = generation;
    const ok = await send("art-library", { action, generation, ...changes });
    if (ok && changes && scope === generation) {
      // Both switches are replaced by each POST. Use the saved pair for the next tap,
      // even if the socket is still delivering an earlier configuration.
      const acknowledged = matchesLibrary(changes);
      library = { ...library, ...changes };
      acceptSwitches();
      if (!acknowledged) {
        // A concurrent write can coalesce away our acknowledgement.
        switchTimeout = setTimeout(() => {
          acceptSwitches();
          renderLibrary();
        }, 4000);
      }
    }
    busy = false;
    renderLibrary();
  }

  find("#library-auto").onclick = () => changeLibrary("configure", { automatic: !switches.automatic, collectPlaying: switches.collectPlaying });
  find("#library-playing").onclick = () => changeLibrary("configure", { automatic: switches.automatic, collectPlaying: !switches.collectPlaying });
  find("#library-sync").onclick = () => changeLibrary("sync");
  find("#library-clear").onclick = () => confirmClear(true);
  find("#library-cancel").onclick = () => confirmClear(false);
  find("#library-confirm").onclick = () => !find("#library-confirmation").hidden && changeLibrary("clear");

  function renderDraft() {
    for (const id of sliders) {
      find(`#${id}`).value = draft[id];
      find(`#${id}-value`).textContent = `${draft[id]}%`;
    }
    for (const value of presets) find(`#preset-${value}`).ariaPressed = String(draft.normal === value);
    toggle("#art-enabled", "Art Mode", draft.artEnabled);
    toggle("#night-enabled", "Night cap", draft.nightEnabled);
    for (const id of ["start", "end"]) {
      const [hour, minute] = draft[id].split(":");
      find(`#${id}-hour`).textContent = hour;
      find(`#${id}-minute`).textContent = minute;
    }
    find("#schedule-error").hidden = draft.start !== draft.end;
  }

  // Serialize writes, coalescing a drag into the most recent valid draft.
  async function edit(key, value) {
    draft = { ...draft, [key]: value };
    renderDraft();
    if (draft.start === draft.end) return;
    pending = draft;
    if (saving) return;
    saving = true;
    while (pending) {
      const next = pending;
      pending = null;
      const ok = await send("brightness", next);
      if (!ok && draft === next && saved) resetDraft();
    }
    saving = false;
  }

  function resetDraft() {
    const { normal, artEnabled, art, nightEnabled, night, start, end } = saved;
    draft = { normal, artEnabled, art, nightEnabled, night, start, end };
    renderDraft();
  }

  for (const level of sliders) {
    const input = find(`#${level}`);
    input.oninput = () => edit(level, Number(input.value));
  }
  for (const value of presets) find(`#preset-${value}`).onclick = () => edit("normal", value);
  find("#art-enabled").onclick = () => edit("artEnabled", !draft.artEnabled);
  find("#night-enabled").onclick = () => edit("nightEnabled", !draft.nightEnabled);
  for (const key of ["start", "end"]) {
    for (const [part, index, limit] of [["hour", 0, 24], ["minute", 1, 60]]) {
      for (const [suffix, delta] of [["minus", -1], ["plus", 1]]) {
        find(`#${key}-${part}-${suffix}`).onclick = () => {
          const time = draft[key].split(":");
          time[index] = String((Number(time[index]) + delta + limit) % limit).padStart(2, "0");
          return edit(key, time.join(":"));
        };
      }
    }
  }

  return {
    panels: {
      library: { title: "Artwork Library", section: "#library-panel", parent: "settings", close: () => confirmClear(false) },
      display: { title: "Display", section: "#brightness-panel", parent: "settings", close() {
        if (saved && draft.start === draft.end) resetDraft();
      } },
    },
    sync(snapshot) {
      library = snapshot?.artLibrary;
      const scope = library && snapshot.artMode?.available ? snapshot.artMode.generation : null;
      if (generation !== scope) confirmClear(false);
      if (generation !== scope || !switchTimeout || matchesLibrary(switches)) acceptSwitches();
      generation = scope;
      renderLibrary();
      saved = snapshot?.brightness;
      find("#display-settings-button").hidden = !saved;
      find("#brightness-unavailable").hidden = Boolean(saved);
      find("#brightness-controls").hidden = !saved;
      if (!saved) {
        draft = pending = null;
        return;
      }
      find("#brightness-status").textContent = saved.error || `Current brightness: ${saved.effective}% · Changes save automatically`;
      if (!draft || (!saving && draft.start !== draft.end)) resetDraft();
    },
  };
}
