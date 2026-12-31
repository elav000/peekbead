import { artRequest, coversUrl } from "./art-mode.js";
import { $, element } from "./ui.js";

export function createArtPicker({ frame, show, fetch = globalThis.fetch }) {
  let generation;
  let pending;

  function cancel() {
    pending?.abort();
    pending = null;
  }

  function sync(settings) {
    const next = settings?.available ? settings.generation : null;
    if (next === generation) return false;
    cancel();
    generation = next;
    return true;
  }

  async function request(action, value) {
    cancel();
    if (!generation) return show({ message: "Connect to Jellyfin to use Art Mode." });
    pending = new AbortController();
    const { signal } = pending;
    show({ message: action === "search" ? "Searching Jellyfin…" : "Loading covers…" });
    try {
      if (action === "browse") {
        const ids = await (await artRequest(fetch, coversUrl(generation), signal)).json();
        if (!signal.aborted) show({ ids, message: ids.length ? "" : "No saved covers. Play music or search Jellyfin by album title." });
        return;
      }
      if (action === "search" || action === "pin") {
        const body = action === "search" ? { query: value, generation } : { id: value, generation };
        const result = await (await artRequest(fetch, `/api/art-${action}`, signal, body)).json();
        if (signal.aborted) return;
        if (action === "search") {
          show({ albums: result.albums, message: result.albums.length ? "" : "No matching albums with covers." });
          return;
        }
        value = result.id;
      }
      const message = await frame.enterManual(value, signal);
      if (message && !signal.aborted) show({ message });
    } catch (error) {
      if (!signal.aborted) show({ message: error.message });
    }
  }

  return {
    sync, cancel,
    browse: () => request("browse"),
    thumbnailUrl: id => coversUrl(generation, id, true),
    search: query => request("search", query.trim()),
    pin: id => request("pin", id),
    display: id => request("display", id),
  };
}

function touchKeyboard(input) {
  const keyboard = $("#art-keyboard");
  for (const keys of ["1234567890", "qwertyuiop", "asdfghjkl'", "zxcvbnm.,-", ["Clear", "Space", "&", "!", "?", "Backspace"]]) {
    const row = element("div");
    for (const key of keys) {
      const button = element("button", key);
      button.type = "button";
      button.onclick = () => {
        let start = input.selectionStart;
        const end = input.selectionEnd;
        if (key === "Clear") input.value = "";
        else if (key === "Backspace") {
          if (start === end && start > 0) start -= Array.from(input.value.slice(0, start)).at(-1).length;
          input.setRangeText("", start, end, "end");
        } else if (input.value.length - (end - start) < input.maxLength) {
          input.setRangeText(key === "Space" ? " " : key, start, end, "end");
        }
        input.focus();
        input.dispatchEvent(new Event("input"));
      };
      row.append(button);
    }
    keyboard.append(row);
  }
}

export function artPanels({ frame, openPanel }) {
  const picker = createArtPicker({ frame, show });
  const grid = $("#art-grid");
  const results = $("#art-results");
  const query = $("#art-query");
  const form = $("#art-search-form");
  const pageSize = 15;
  let ids = [];
  let offset = 0;
  let active = null;

  function clearGrid() {
    for (const img of grid.querySelectorAll("img")) {
      img.onerror = null;
      img.removeAttribute("src");
    }
    grid.replaceChildren();
    $("#art-pages").hidden = true;
  }

  function page(start) {
    clearGrid();
    offset = start;
    $("#art-pages").hidden = ids.length <= pageSize;
    $("#art-prev").disabled = offset === 0;
    $("#art-next").disabled = offset + pageSize >= ids.length;
    grid.append(...ids.slice(offset, offset + pageSize).map((id, index) => {
      const button = element("button");
      button.type = "button";
      const img = element("img");
      img.alt = `Saved cover ${offset + index + 1}`;
      img.onerror = () => { button.disabled = true; img.alt = "Cover unavailable"; };
      img.src = picker.thumbnailUrl(id);
      button.append(img);
      button.onclick = () => picker.display(id);
      return button;
    }));
    grid.scrollTop = 0;
  }

  function show({ message, ids: saved, albums }) {
    active.querySelector(".art-status").textContent = message;
    if (saved) {
      ids = saved;
      page(0);
    }
    if (albums) {
      results.replaceChildren(...albums.map(({ id, title, artist }) => {
        const button = element("button");
        button.type = "button";
        button.append(element("strong", title), element("small", artist));
        button.onclick = () => picker.pin(id);
        return button;
      }));
    }
  }

  function close() {
    picker.cancel();
    active = null;
    ids = [];
    clearGrid();
    results.replaceChildren();
    query.value = "";
  }

  function editQuery() {
    picker.cancel();
    results.replaceChildren();
    show({ message: "" });
    form.hidden = false;
    $("#art-new-search").hidden = true;
    query.oninput();
    query.focus();
  }

  touchKeyboard(query);
  query.oninput = () => { $("#art-submit").disabled = !query.value.trim(); };
  form.onsubmit = event => {
    event.preventDefault();
    if (!query.value.trim()) return;
    form.hidden = true;
    $("#art-new-search").hidden = false;
    picker.search(query.value);
  };
  $("#art-new-search").onclick = editQuery;
  $("#art-cancel").onclick = () => openPanel("albums");
  $("#art-prev").onclick = () => page(offset - pageSize);
  $("#art-next").onclick = () => page(offset + pageSize);
  $("#art-start").onclick = () => picker.display();
  $("#art-current").onclick = () => picker.pin("current");

  function panel(title, section, parent, init) {
    return { title, section, parent, close, open() {
      active = $(section);
      show({ message: "" });
      init?.();
    } };
  }

  return {
    panels: {
      art: panel("Art Mode", "#art-panel", "modules"),
      albums: panel("Choose an album", "#albums-panel", "art", () => picker.browse()),
      artSearch: panel("Search Jellyfin", "#art-search-panel", "albums", editQuery),
    },
    sync(settings) {
      if (picker.sync(settings) && active) {
        openPanel("art");
        show({ message: settings?.available ? "Jellyfin connection changed. Choose again." : "Art Mode unavailable. Check your Jellyfin connection." });
      }
    },
  };
}
