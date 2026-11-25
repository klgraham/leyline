const byId = (id) => document.getElementById(id);
const search = byId("search");
let snapshot;
let nodes = new Map();
let selected;

function fileButton(path, markCurrent = false) {
  const button = document.createElement("button");
  button.type = "button";
  button.className = "file";
  button.textContent = path;
  if (markCurrent && path === selected) button.setAttribute("aria-current", "true");
  button.addEventListener("click", () => {
    selected = path;
    renderFiles();
    renderMap();
    byId("focus-path").tabIndex = -1;
    byId("focus-path").focus();
  });
  return button;
}

function renderFiles() {
  const terms = search.value.trim().toLowerCase().split(/\s+/).filter(Boolean);
  const matches = snapshot.nodes.filter((node) => {
    const searchable = [node.id, node.module, ...node.definitions.map(({ name }) => name)]
      .join(" ").toLowerCase();
    return terms.every((term) => searchable.includes(term));
  });
  byId("counts").textContent = terms.length
    ? `${matches.length} of ${nodes.size} files`
    : `${nodes.size} files · ${snapshot.edges.length} imports`;
  byId("files").replaceChildren(...matches.map(({ id }) => fileButton(id, true)));
}

function renderNeighbors(id, paths) {
  const container = byId(id);
  if (paths.length) {
    container.replaceChildren(...paths.map((path) => fileButton(path)));
  } else {
    const message = document.createElement("p");
    message.className = "muted";
    message.textContent = "None";
    container.replaceChildren(message);
  }
}

function renderMap() {
  const node = nodes.get(selected);
  byId("map").hidden = !node;
  byId("empty").hidden = Boolean(node);
  if (!node) {
    byId("empty").textContent = "No Python files found in this working tree.";
    return;
  }
  byId("focus-path").textContent = node.id;
  byId("focus-module").textContent = node.module || "";
  byId("parse-error").hidden = !node.parse_error;
  byId("parse-error").textContent = node.parse_error || "";
  const definitions = node.definitions.map(({ name, kind, line }) => {
    const item = document.createElement("li");
    item.textContent = `${name} · ${kind} · line ${line}`;
    return item;
  });
  if (!definitions.length) {
    const item = document.createElement("li");
    item.textContent = node.parse_error ? "Definitions unavailable" : "None";
    definitions.push(item);
  }
  byId("definitions").replaceChildren(...definitions);
  const incoming = [];
  const outgoing = [];
  for (const { importer, dependency } of snapshot.edges) {
    if (dependency === selected) incoming.push(importer);
    if (importer === selected) outgoing.push(dependency);
  }
  renderNeighbors("incoming", incoming);
  renderNeighbors("outgoing", outgoing);
}

function renderChanges() {
  byId("changes-section").hidden = snapshot.revision === 1;
  const time = byId("scan-time");
  time.dateTime = snapshot.scanned_at;
  time.textContent = new Date(snapshot.scanned_at).toLocaleTimeString();
  const items = [];
  for (const [action, paths] of Object.entries(snapshot.changes)) {
    for (const path of paths) {
      const item = document.createElement("li");
      const label = `${action[0].toUpperCase()}${action.slice(1)} · `;
      item.append(label, nodes.has(path) ? fileButton(path) : path);
      items.push(item);
    }
  }
  byId("changes").replaceChildren(...items);
}

search.addEventListener("input", () => {
  if (snapshot) renderFiles();
});

async function refresh() {
  const status = byId("status");
  try {
    const response = await fetch("/api/graph");
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    const graph = await response.json();
    const live = !graph.scan_error;
    status.dataset.live = String(live);
    status.textContent = live ? "● Live" : "Scan paused";
    byId("scan-error").textContent = graph.scan_error || "";
    byId("scan-error").hidden = live;
    if (!snapshot || snapshot.revision !== graph.revision || snapshot.scanned_at !== graph.scanned_at) {
      snapshot = graph;
      nodes = new Map(graph.nodes.map((node) => [node.id, node]));
      if (!nodes.has(selected)) {
        const edges = new Map();
        for (const { importer, dependency } of graph.edges) {
          edges.set(importer, (edges.get(importer) || 0) + 1);
          edges.set(dependency, (edges.get(dependency) || 0) + 1);
        }
        selected = graph.nodes.reduce((best, { id }) =>
          best === undefined || (edges.get(id) || 0) > (edges.get(best) || 0) ? id : best,
        undefined);
      }
      byId("repository").textContent = graph.repository;
      renderFiles();
      renderMap();
      renderChanges();
    }
  } catch {
    status.dataset.live = "false";
    status.textContent = "Reconnecting…";
  } finally {
    window.setTimeout(refresh, 1000);
  }
}

refresh();
