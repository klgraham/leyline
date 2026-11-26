import { repositoryDrawing } from "./graph.js";

const byId = id => document.getElementById(id);
const desk = byId("desk");
const marks = { repository: "⌘", module: "M", class: "C", function: "ƒ", method: "m" };
let graph, entities, files, children, incoming, outgoing, lastETag;
let expanded = false, zoom = 1, trail = [], revealedDepth = 0;
const sourceCache = new Map();

function el(tag, text, css) {
  const node = document.createElement(tag);
  if (text !== undefined) node.textContent = text;
  if (css) node.className = css;
  return node;
}

function action(label, callback) {
  const b = el("button", label);
  b.type = "button";
  b.addEventListener("click", callback);
  return b;
}

function appendToIndex(index, key, item) {
  if (!index.has(key)) index.set(key, []);
  index.get(key).push(item);
}

function index(data) {
  graph = data;
  entities = new Map(data.symbols.map(symbol => [symbol.id, symbol]));
  files = data.nodes.map(node => {
    const file = { kind: "module", name: node.id, file: node.id, ...entities.get(node.id), ...node };
    entities.set(file.id, file);
    return file;
  });
  const digests = new Set(files.map(file => file.sha256));
  for (const digest of sourceCache.keys()) {
    if (!digests.has(digest)) sourceCache.delete(digest);
  }
  children = new Map();
  incoming = new Map();
  outgoing = new Map();
  for (const entity of data.symbols) {
    if (entity.parent) appendToIndex(children, entity.parent, entity);
  }
  for (const edge of data.symbol_edges) {
    appendToIndex(outgoing, edge.source, edge);
    appendToIndex(incoming, edge.target, edge);
  }
}

function badge(kind) {
  const icon = el("span", marks[kind], "badge " + kind);
  icon.title = kind;
  icon.setAttribute("aria-label", kind);
  return icon;
}

function graphPanel(pane) {
  const panel = el("section", undefined, "panel");
  const head = el("div", undefined, "panel-head");
  const modes = el("div", undefined, "switch");
  const title = el("h2");
  const viewport = el("div", undefined, "graph");
  const foot = el("div", undefined, "panel-foot");
  const legend = el("span");
  const controls = el("div", undefined, "zoom");
  const scale = el("span");
  const refresh = () => {
    if (!viewport.clientWidth) return;
    const diagram = repositoryDrawing(files, children, entities, graph.edges, graph.symbol_edges,
      expanded, viewport.clientWidth, zoom, id => nextHref(0, id));
    viewport.replaceChildren(diagram);
    selectNeighbor(pane, trail[1]?.id);
    scale.textContent = Math.round(zoom * 100) + "%";
    title.textContent = expanded ? "Symbol relationships" : "Module imports";
    legend.textContent = expanded ? "Arrow → referenced definition" : "Arrow → imported module";
    for (const [i, button] of [...modes.children].entries()) {
      button.setAttribute("aria-pressed", String(expanded === Boolean(i)));
    }
  };
  for (const [label, value] of [["Modules", false], ["Symbols", true]]) {
    modes.append(action(label, () => { expanded = value; refresh(); }));
  }
  for (const [label, delta] of [["−", -0.25], ["+", 0.25]]) {
    const button = action(label, () => {
      zoom = Math.min(2, Math.max(0.5, zoom + delta));
      refresh();
    });
    button.setAttribute("aria-label", delta < 0 ? "Zoom out" : "Zoom in");
    if (delta > 0) controls.append(scale);
    controls.append(button);
  }
  head.append(title, modes);
  foot.append(legend, controls);
  panel.append(head, viewport, foot);
  let lastWidth;
  pane.observer = new ResizeObserver(() => {
    if (viewport.clientWidth !== lastWidth) {
      lastWidth = viewport.clientWidth;
      refresh();
    }
  });
  pane.observer.observe(viewport);
  return panel;
}

const rootPane = () => ({ id: "", view: "graph" });

function defaultView(entity) {
  if (!entity) return "overview";
  return ["module", "class"].includes(entity.kind) ? "members" : "behavior";
}

function readTrail() {
  const hash = location.hash.slice(1);
  if (!hash) return [rootPane()];
  if (hash.startsWith("?")) {
    const panes = [...new URLSearchParams(hash.slice(1))].map(([view, id]) => ({ view, id }));
    if (panes[0]?.id === "" && panes.slice(1).every(pane => pane.id)) return panes;
    return [rootPane()];
  }
  // Links created by the original single-symbol browser still open an inspector.
  let id;
  try { id = decodeURIComponent(hash); } catch { id = hash; }
  return [rootPane(), { id, view: defaultView(entities.get(id)) }];
}

function href(panes) {
  if (panes.length === 1 && panes[0].view === "graph") return "#";
  return "#?" + new URLSearchParams(panes.map(({ id, view }) => [view, id]));
}

function nextHref(depth, id) {
  return href([...trail.slice(0, depth + 1), { id, view: defaultView(entities.get(id)) }]);
}

function link(url, text, css) {
  const a = el("a", text, css);
  a.href = url;
  return a;
}

function entityRow(entity, depth, { label, note, meta } = {}) {
  const a = link(nextHref(depth, entity.id), undefined, "row");
  a.dataset.entity = entity.id;
  const body = el("span", undefined, "row-main");
  body.append(el("span", label || entity.qualname || entity.name, "row-name"));
  if (note) body.append(el("small", note, "row-note"));
  a.append(badge(entity.kind), body);
  if (meta) a.append(el("span", meta, "row-meta"));
  a.append(el("span", "›", "chevron"));
  return a;
}

function group(title, nodes, empty) {
  const section = el("section", undefined, "group");
  const heading = el("h3", title);
  heading.append(el("span", String(nodes.length), "count"));
  section.append(heading);
  if (nodes.length) section.append(...nodes);
  else if (empty) section.append(el("p", empty, "empty"));
  return section;
}

const inverse = {
  calls: "called by", constructs: "constructed by", inherits: "subclass",
  imports: "imported by", annotates: "type used by", references: "referenced by",
  "decorated by": "decorates",
};

function relationships(entity, depth, backwards) {
  const rows = [];
  const index = backwards ? incoming : outgoing;
  function collect(member) {
    for (const edge of index.get(member.id) || []) {
      const peer = entities.get(backwards ? edge.source : edge.target);
      const origin = member === entity ? "" : member.qualname + " · ";
      rows.push(entityRow(peer, depth, {
        note: peer.file, meta: origin + (backwards ? inverse[edge.kind] : edge.kind) + " · L" + edge.lines.join(", "),
      }));
    }
    if (entity.kind === "class" || entity.kind === "module") {
      for (const child of children.get(member.id) || []) collect(child);
    }
  }
  collect(entity);
  if (entity.kind === "module") {
    for (const edge of graph.edges) {
      if ((backwards ? edge.dependency : edge.importer) === entity.id) {
        const peer = entities.get(backwards ? edge.importer : edge.dependency);
        rows.push(entityRow(peer, depth, { meta: backwards ? "imported by" : "imports" }));
      }
    }
  }
  return rows;
}

function views(entity) {
  if (!entity) return [["graph", "Graph"], ["modules", "Modules"], ["changes", "Changes"]];
  const members = children.get(entity.id) || [];
  const tabs = [];
  if (entity.kind === "module" || entity.kind === "class" || members.length) {
    tabs.push(["members", entity.kind === "module" ? "Structure" : "Members"]);
  }
  if (["function", "method"].includes(entity.kind)) tabs.push(["behavior", "Behavior"]);
  if (entity.kind === "class" && [...(incoming.get(entity.id) || []), ...(outgoing.get(entity.id) || [])]
      .some(edge => edge.kind === "inherits")) tabs.push(["hierarchy", "Hierarchy"]);
  return [...tabs, ["connections", "Connections"], ["source", "Source"]];
}

function description(entity) {
  const node = el("div", undefined, "description");
  if (entity.signature) node.append(el("code", entity.signature, "signature"));
  if (!entity.docstring && !entity.summary) return node;
  node.append(el("div", entity.docstring ? "Docstring" : "Summary from source", "caption"),
    el("p", entity.docstring || entity.summary, "docs"));
  return node;
}

function sourceLines(entity) {
  const digest = entities.get(entity.file).sha256;
  if (!sourceCache.has(digest)) {
    const request = fetch("/api/source/" + digest).then(async response => {
      if (!response.ok) throw new Error("Source unavailable for this revision (HTTP " + response.status + ").");
      return (await response.text()).split(/\r\n|\r|\n/);
    }).catch(error => { sourceCache.delete(digest); throw error; });
    sourceCache.set(digest, request);
  }
  return sourceCache.get(digest);
}

function siteIndex(entity) {
  const sites = new Map();
  for (const edge of outgoing.get(entity.id) || []) {
    for (const line of edge.lines) appendToIndex(sites, line, edge);
  }
  return sites;
}

async function behavior(body, entity, depth) {
  body.append(description(entity));
  const sites = siteIndex(entity);
  const section = group("Local reference sites", []);
  body.append(section);
  if (!sites.size) {
    section.append(el("p", "No resolved local references in this definition.", "empty"));
    return;
  }
  section.querySelector(".count").textContent = sites.size;
  // Links work immediately, including while the source excerpt is loading.
  const excerpts = [];
  for (const [line, edges] of [...sites].sort(([a], [b]) => a - b)) {
    const site = el("div", undefined, "site");
    const excerpt = el("code");
    const label = el("div", undefined, "site-line");
    label.append(el("span", "L" + line), excerpt);
    site.append(label);
    for (const edge of edges) site.append(entityRow(entities.get(edge.target), depth, { meta: edge.kind }));
    section.append(site);
    excerpts.push([line, excerpt]);
  }
  try {
    const lines = await sourceLines(entity);
    for (const [line, excerpt] of excerpts) excerpt.textContent = lines[line - 1]?.trim();
  } catch (error) { section.append(el("p", error.message, "empty")); }
}

async function source(body, entity) {
  const loading = el("p", "Reading source…", "empty");
  body.append(loading);
  try {
    const lines = await sourceLines(entity);
    const first = entity.line || 1;
    const last = entity.end_line || lines.length - (lines.at(-1) === "" ? 1 : 0);
    const code = el("pre", undefined, "source");
    for (let n = first; n <= last; n++) {
      const line = el("span", undefined, "source-line");
      line.append(el("span", String(n), "lineno"), document.createTextNode(lines[n - 1] || ""));
      code.append(line);
    }
    loading.replaceWith(code);
  } catch (error) { loading.textContent = error.message; }
}

function paneContent(pane, body, entity, view, depth) {
  if (entity?.parse_error) body.append(el("p", entity.parse_error, "diagnostic"));
  switch (view) {
    case "graph":
      if (files.length) body.append(graphPanel(pane));
      else body.append(el("p", "No supported source files found in this working tree.", "empty"));
      break;
    case "modules":
      body.append(group("Modules", files.map(file => entityRow(file, depth, {
        meta: (children.get(file.id) || []).length + " definitions",
      })), "No modules."));
      break;
    case "changes": {
      const rows = [];
      if (graph.revision > 1) {
        for (const [verb, paths] of Object.entries(graph.changes)) {
          for (const path of paths) rows.push(entities.has(path)
            ? entityRow(entities.get(path), depth, { meta: verb }) : el("p", path + " · removed", "empty"));
        }
      }
      body.append(group("Latest changes", rows, "No changes since the first scan."));
      break;
    }
    case "members": {
      const members = children.get(entity.id) || [];
      for (const kind of ["class", "method", "function"]) {
        const rows = members.filter(member => member.kind === kind).map(member =>
          entityRow(member, depth, { label: member.name, meta: "L" + member.line }));
        if (rows.length) body.append(group({ class: "Classes", method: "Methods", function: "Functions" }[kind], rows));
      }
      if (!members.length) body.append(el("p", "No indexed members.", "empty"));
      if (entity.signature || entity.summary) {
        const detail = el("details", undefined, "declaration");
        detail.append(el("summary", "Declaration and description"), description(entity));
        body.append(detail);
      }
      break;
    }
    case "connections":
      body.append(group("Used by", relationships(entity, depth, true), "No resolved local users."),
        group("Uses", relationships(entity, depth, false), "No resolved local dependencies."));
      break;
    case "hierarchy": {
      for (const [label, edges, key] of [["Base classes", outgoing, "target"], ["Subclasses", incoming, "source"]]) {
        const rows = (edges.get(entity.id) || []).filter(edge => edge.kind === "inherits").map(edge =>
          entityRow(entities.get(edge[key]), depth, { note: entities.get(edge[key]).file }));
        body.append(group(label, rows, "None resolved in this repository."));
      }
      break;
    }
    case "behavior": behavior(body, entity, depth); break;
    case "source": source(body, entity); break;
  }
}

function paneName(id) {
  const entity = entities.get(id);
  return id ? entity?.qualname || entity?.name || id : graph.repository;
}

function makePane(entry, depth) {
  const { id } = entry, entity = entities.get(id);
  const name = paneName(id);
  const pane = el("article", undefined, "pane");
  pane.dataset.id = id;
  pane.dataset.view = entry.view;
  pane.setAttribute("aria-label", name + " inspector");
  const head = el("header", undefined, "pane-head");
  const type = el("div", entity?.kind || (id ? "Unavailable" : "Repository"), "caption");
  const heading = el("h2", name);
  heading.tabIndex = -1;
  const labels = el("div", undefined, "pane-labels");
  labels.append(type, heading);
  head.append(badge(entity?.kind || "repository"), labels);
  if (depth) {
    const close = link(href(trail.slice(0, depth)), "×", "close");
    close.setAttribute("aria-label", "Close " + name + " and following panes");
    head.append(close);
  }
  const body = el("div", undefined, "pane-body");
  pane.append(head);
  if (id && !entity) {
    body.append(el("p", "This definition has moved or is unavailable in the current scan.", "empty"));
    pane.append(body);
    return pane;
  }
  const info = entity ? entity.file + (entity.parent ? " · L" + entity.line + "–" + entity.end_line : "")
    : files.length + " modules · " + graph.symbols.filter(s => s.parent).length + " definitions";
  pane.append(el("div", info, "location"));
  const tabs = el("nav", undefined, "views");
  tabs.setAttribute("aria-label", name + " views");
  const options = views(entity);
  const active = options.some(([key]) => key === entry.view) ? entry.view : options[0][0];
  for (const [view, title] of options) {
    const next = trail.map((state, i) => i === depth ? { id, view } : state);
    const tab = link(href(next), title);
    tab.dataset.view = view;
    if (view === active) tab.setAttribute("aria-current", "page");
    tabs.append(tab);
  }
  pane.append(tabs, body);
  paneContent(pane, body, entity, active, depth);
  return pane;
}

function selectNeighbor(pane, id) {
  for (const a of pane.querySelectorAll("[data-entity]")) {
    a.classList.toggle("selected", a.dataset.entity === id);
  }
}

function reveal(depth, focus = false) {
  const pane = desk.children[depth];
  if (!pane) return;
  revealedDepth = depth;
  if (focus) pane.querySelector("h2").focus({ preventScroll: true });
  const left = pane.getBoundingClientRect().left - desk.getBoundingClientRect().left;
  const right = left + pane.offsetWidth;
  if (left < 0 || right > desk.clientWidth) {
    desk.scrollLeft += left < 0 ? left - 12 : right - desk.clientWidth + 12;
  }
}

function render(revision = false) {
  if (!graph) return;
  const previous = trail;
  trail = readTrail();
  const oldPanes = [...desk.querySelectorAll(".pane")];
  if (!oldPanes.length) desk.replaceChildren();
  let firstChange = trail.findIndex((entry, i) =>
    entry.id !== previous[i]?.id || entry.view !== previous[i]?.view);
  if (firstChange < 0) firstChange = trail.length;
  desk.classList.toggle("single", trail.length === 1);
  for (const [depth, entry] of trail.entries()) {
    let pane = oldPanes[depth];
    if (revision || depth >= firstChange || !pane) {
      const scroll = pane?.dataset.id === entry.id && pane.dataset.view === entry.view
        ? pane.querySelector(".pane-body").scrollTop : 0;
      pane?.observer?.disconnect();
      const fresh = makePane(entry, depth);
      if (pane) pane.replaceWith(fresh);
      else desk.append(fresh);
      pane = fresh;
      pane.querySelector(".pane-body").scrollTop = scroll;
    }
    // Earlier panes can switch views without discarding the current exploration.
    for (const tab of pane.querySelectorAll(".views a")) {
      tab.href = href(trail.map((state, i) => i === depth ? { id: entry.id, view: tab.dataset.view } : state));
    }
    selectNeighbor(pane, trail[depth + 1]?.id);
  }
  for (const pane of oldPanes.slice(trail.length)) {
    pane.observer?.disconnect();
    pane.remove();
  }
  const bar = byId("trail");
  bar.replaceChildren(el("span", "Inspection trail", "trail-label"));
  trail.forEach(({ id }, depth) => {
    if (depth) bar.append(el("span", "›", "divider"));
    const crumb = action(paneName(id), () => reveal(depth, true));
    crumb.className = "crumb";
    bar.append(crumb);
  });
  document.title = paneName(trail.at(-1).id) + " · Leyline";
  if (!previous.length) reveal(trail.length - 1);
  else if (!revision) reveal(Math.min(firstChange, trail.length - 1), true);
  if (!revision || !previous.length) bar.scrollLeft = bar.scrollWidth;
  if (byId("spotter").open) searchResults();
}

// Reopening the selected neighbor has the same URL, so no hashchange fires.
desk.addEventListener("click", event => {
  const anchor = event.target.closest("a[data-entity]");
  if (!anchor || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
  if (anchor.getAttribute("href") === location.hash) {
    event.preventDefault();
    reveal([...desk.children].indexOf(anchor.closest(".pane")) + 1, true);
  }
});

const search = byId("search");
function searchResults() {
  const terms = search.value.toLowerCase().trim().split(/\s+/).filter(Boolean);
  const matches = terms.length ? [...entities.values()].filter(entity =>
    terms.every(term => (entity.file + " " + (entity.qualname || "")).toLowerCase().includes(term))) : files;
  byId("matches").textContent = terms.length ? matches.length + " matches" : "Modules";
  byId("results").replaceChildren(...matches.slice(0, 100).map(entity =>
    entityRow(entity, 0, { note: entity.qualname ? entity.file : "" })));
  if (matches.length > 100) byId("results").append(el("p", "Showing the first 100. Refine your search to see more.", "empty"));
}

function openSearch() {
  if (!graph || byId("spotter").open) return;
  search.value = "";
  searchResults();
  byId("spotter").showModal();
  search.focus();
}
byId("find").addEventListener("click", openSearch);
byId("dismiss").addEventListener("click", () => byId("spotter").close());
byId("results").addEventListener("click", event => {
  if (event.target.closest("a")) byId("spotter").close();
});
search.addEventListener("input", searchResults);
search.addEventListener("keydown", event => {
  const first = byId("results").querySelector("a");
  if (first && event.key === "Enter") { event.preventDefault(); first.click(); }
  if (first && event.key === "ArrowDown") { event.preventDefault(); first.focus(); }
});
document.addEventListener("keydown", event => {
  if (event.key === "/" && event.target !== search && !event.metaKey && !event.ctrlKey) {
    event.preventDefault();
    openSearch();
  }
});
window.addEventListener("hashchange", () => render());
window.addEventListener("resize", () => reveal(revealedDepth));

async function refresh() {
  const status = byId("status");
  try {
    const response = await fetch("/api/graph", {
      headers: lastETag ? { "If-None-Match": lastETag } : {},
    });
    if (response.status === 304) {
      status.dataset.live = String(!graph.scan_error);
      status.textContent = graph.scan_error ? "Scan paused" : "Live";
      return;
    }
    if (!response.ok) throw new Error("HTTP " + response.status);
    const data = await response.json();
    status.dataset.live = String(!data.scan_error);
    status.textContent = data.scan_error ? "Scan paused" : "Live";
    byId("scan-error").textContent = data.scan_error || "";
    byId("scan-error").hidden = !data.scan_error;
    index(data);
    render(true);
    lastETag = response.headers.get("ETag");
  } catch {
    status.dataset.live = "false";
    status.textContent = "Reconnecting…";
  } finally {
    window.setTimeout(refresh, 1000);
  }
}

refresh();
