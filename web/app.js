import { action, el, group, link, pagination } from "./ui.js";
import * as inspect from "./inspect.js";
import { repositoryDrawing } from "./graph.js";

const byId = id => document.getElementById(id);
const desk = byId("desk");
const kinds = {
  repository: { mark: "⌘" },
  module: { mark: "M", group: "Modules", container: true },
  class: { mark: "C", group: "Classes", container: true },
  struct: { mark: "S", group: "Structs", container: true },
  enum: { mark: "E", group: "Enums", container: true },
  trait: { mark: "T", group: "Traits", container: true },
  union: { mark: "U", group: "Unions", container: true },
  interface: { mark: "I", group: "Interfaces", container: true },
  type: { mark: "t", group: "Types" },
  method: { mark: "m", group: "Methods" },
  function: { mark: "ƒ", group: "Functions" },
};
let customViews = [], viewsInstance;
let graph, entities, files, children, incoming, outgoing, lastETag;
let expanded = false, zoom = 1, trail = [], revealedDepth = 0;
let browserInstance, browserOffset = 0, lastOffset = 0, graphRequest = 0, renderRequest = 0;
const sourceCache = new Map();
const focusCache = new Map(), detailOffsets = new Map();

function modulePagination() {
  if (!graph.browser) return null;
  return pagination({ ...graph.browser, total: graph.browser.modules }, "modules", offset => {
    browserOffset = offset;
    loadGraph();
  });
}

function focusData(id) {
  return focusCache.get(id)?.data;
}

function entityFor(id) {
  return focusData(id)?.entity || entities.get(id);
}

function detailPagination(entity, section, label) {
  const page = focusData(entity.id)?.[section];
  if (!page) return null;
  return pagination(page, label, offset => {
    detailOffsets.set(entity.id, { ...detailOffsets.get(entity.id), [section + "_offset"]: offset });
    renderPage(true);
  });
}

function appendToIndex(index, key, item) {
  if (!index.has(key)) index.set(key, []);
  index.get(key).push(item);
}

function index(data, instance) {
  if (browserInstance !== instance) detailOffsets.clear();
  if (browserInstance !== instance || graph?.revision !== data.revision || !data.browser) focusCache.clear();
  browserInstance = instance;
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
  const icon = el("span", kinds[kind]?.mark || kind.charAt(0).toUpperCase(), "badge " + kind);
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
  const pages = modulePagination();
  if (pages) panel.append(pages);
  if (graph.browser) {
    const notes = ["The graph shows connections between visible symbols. Open a definition to see its connections across the repository."];
    if (graph.browser.symbols_omitted) notes.push("Some files have more definitions.");
    if (graph.browser.edges_omitted) notes.push("Some connections on this page are hidden.");
    panel.append(el("p", notes.join(" "), "page-note"));
  }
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

function hasMembers(entity) {
  return kinds[entity.kind]?.container || (focusData(entity.id)?.members.total || 0) > 0 || children?.has(entity.id);
}

function isCallable(entity) {
  return entity.kind === "function" || entity.kind === "method";
}

function defaultView(entity) {
  if (!entity) return "overview";
  return hasMembers(entity) && !isCallable(entity) ? "members" : "behavior";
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
  return [rootPane(), { id, view: defaultView(entityFor(id)) }];
}

function href(panes) {
  if (panes.length === 1 && panes[0].view === "graph") return "#";
  return "#?" + new URLSearchParams(panes.map(({ id, view }) => [view, id]));
}

function nextHref(depth, id, entity = entityFor(id)) {
  const parents = trail.length ? trail.slice(0, depth + 1) : [rootPane()];
  return href([...parents, { id, view: defaultView(entity) }]);
}

function entityRow(entity, depth, { label, note, meta } = {}) {
  const a = link(nextHref(depth, entity.id, entity), undefined, "row");
  a.dataset.entity = entity.id;
  const body = el("span", undefined, "row-main");
  body.append(el("span", label || entity.qualname || entity.name, "row-name"));
  if (note) body.append(el("small", note, "row-note"));
  a.append(badge(entity.kind), body);
  if (meta) a.append(el("span", meta, "row-meta"));
  a.append(el("span", "›", "chevron"));
  return a;
}

const inverse = {
  calls: "called by", constructs: "constructed by", inherits: "subclass",
  imports: "imported by", annotates: "type used by", references: "referenced by",
  "decorated by": "decorates",
};

function relationships(entity, depth, backwards) {
  const focus = focusData(entity.id);
  if (focus) return focus[backwards ? "incoming" : "outgoing"].items.map(({ peer, origin, kind, lines, line_count }) => {
    const relation = backwards ? inverse[kind] || kind + " (incoming)" : kind;
    const extra = line_count > lines.length ? " +" + (line_count - lines.length) + " more" : "";
    const location = lines.length ? " · L" + lines.join(", ") + extra : "";
    return entityRow(peer, depth, { note: peer.file, meta: (origin ? origin + " · " : "") + relation + location });
  });

  const rows = [];
  const index = backwards ? incoming : outgoing;
  function collect(member) {
    for (const edge of index.get(member.id) || []) {
      const peer = entities.get(backwards ? edge.source : edge.target);
      const origin = member === entity ? "" : member.qualname + " · ";
      const relation = backwards ? inverse[edge.kind] || edge.kind + " (incoming)" : edge.kind;
      const location = edge.lines.length ? " · L" + edge.lines.join(", ") : "";
      rows.push(entityRow(peer, depth, {
        note: peer.file, meta: origin + relation + location,
      }));
    }
    if (!isCallable(entity)) {
      for (const child of children.get(member.id) || []) collect(child);
    }
  }
  collect(entity);
  if (entity.kind === "module" && entity.id === entity.file) {
    for (const edge of graph.edges) {
      if ((backwards ? edge.dependency : edge.importer) === entity.id) {
        const peer = entities.get(backwards ? edge.importer : edge.dependency);
        rows.push(entityRow(peer, depth, { meta: backwards ? "imported by" : "imports" }));
      }
    }
  }
  return rows;
}

function matchingViews(entity) {
  return customViews.filter(view => (view.file == null || view.file === entity.file) &&
    (view.symbol == null || view.symbol === entity.qualname) && (view.kind == null || view.kind === entity.kind));
}

function views(entity) {
  if (!entity) return [["graph", "Graph"], ["modules", "Modules"], ["changes", "Changes"], ["impact", "Git changes"]];
  const tabs = [];
  if (hasMembers(entity)) {
    tabs.push(["members", entity.kind === "module" && entity.id === entity.file ? "Structure" : "Members"]);
  }
  if (!hasMembers(entity) || isCallable(entity)) tabs.push(["behavior", "Behavior"]);
  if (entity.kind === "class" && [...(incoming.get(entity.id) || []), ...(outgoing.get(entity.id) || [])]
      .some(edge => edge.kind === "inherits")) tabs.push(["hierarchy", "Hierarchy"]);
  return [...tabs, ["connections", "Connections"], ["source", "Source"], ["ask", "Ask"],
    ...matchingViews(entity).map(view => ["custom:" + view.title, view.title])];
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
  const digest = (focusData(entity.id)?.file || entities.get(entity.file)).sha256;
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
  const edges = focusData(entity.id)?.local_outgoing.items || outgoing.get(entity.id) || [];
  for (const edge of edges) {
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
    const pages = detailPagination(entity, "local_outgoing", "references");
    if (pages) section.append(pages);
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
    for (const edge of edges) {
      const extra = edge.line_count > edge.lines.length ? " · +" + (edge.line_count - edge.lines.length) + " more sites" : "";
      site.append(entityRow(edge.peer || entities.get(edge.target), depth, { meta: edge.kind + extra }));
    }
    section.append(site);
    excerpts.push([line, excerpt]);
  }
  const pages = detailPagination(entity, "local_outgoing", "references");
  if (pages) section.append(pages);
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
  const parseError = entity?.parse_error || (entity && entity.id === entity.file && focusData(entity.id)?.file?.parse_error);
  if (parseError) body.append(el("p", parseError, "diagnostic"));
  const childHref = (view, id) => href([...trail.slice(0, depth + 1), { view, id }]);
  const row = (peer, options) => entityRow(peer, depth, options);
  if (view.startsWith("custom:")) {
    const config = matchingViews(entity).find(v => v.title === view.slice(7));
    return inspect.callResults(body, entity, config.query, graph.revision, row);
  }
  switch (view) {
    case "ask":
      body.append(inspect.questionForm(entity, query => childHref("answer:" + query, entity.id)));
      break;
    case "impact": inspect.changes(body, childHref); break;
    case "graph":
      if (files.length) body.append(graphPanel(pane));
      else body.append(el("p", "No supported source files found in this working tree.", "empty"));
      break;
    case "modules": {
      body.append(group("Modules", files.map(file => entityRow(file, depth, {
        meta: !graph.browser ? (children.get(file.id) || []).length + " definitions" : undefined,
      })), "No modules."));
      const pages = modulePagination();
      if (pages) body.append(pages);
      break;
    }
    case "changes": {
      const rows = [];
      if (graph.revision > 1) {
        for (const [verb, paths] of Object.entries(graph.changes)) {
          for (const path of paths) rows.push(verb === "removed"
            ? el("p", path + " · removed", "empty")
            : entityRow(entityFor(path) || { id: path, name: path, kind: "module" }, depth, { meta: verb }));
        }
      }
      body.append(group("Latest changes", rows, "No changes since the first scan."));
      if (graph.revision > 1 && graph.browser?.changes_omitted) {
        body.append(el("p", graph.browser.changes_omitted + " additional paths in Graph JSON.", "page-note"));
      }
      break;
    }
    case "members": {
      const groups = new Map();
      const members = focusData(entity.id)?.members.items || children.get(entity.id) || [];
      for (const member of members) {
        appendToIndex(groups, kinds[member.kind]?.group || "Other definitions",
          entityRow(member, depth, { label: member.name, meta: "L" + member.line }));
      }
      for (const label of [...Object.values(kinds).map(kind => kind.group), "Other definitions"]) {
        if (groups.has(label)) body.append(group(label, groups.get(label)));
      }
      if (!groups.size) body.append(el("p", "No indexed members.", "empty"));
      const pages = detailPagination(entity, "members", "members");
      if (pages) body.append(pages);
      if (entity.signature || entity.summary) {
        const detail = el("details", undefined, "declaration");
        detail.append(el("summary", "Declaration and description"), description(entity));
        body.append(detail);
      }
      break;
    }
    case "connections": {
      const usedBy = group("Used by", relationships(entity, depth, true), "No resolved local users.");
      const uses = group("Uses", relationships(entity, depth, false), "No resolved local dependencies.");
      const incomingPages = detailPagination(entity, "incoming", "incoming connections");
      const outgoingPages = detailPagination(entity, "outgoing", "outgoing connections");
      if (incomingPages) usedBy.append(incomingPages);
      if (outgoingPages) uses.append(outgoingPages);
      body.append(usedBy, uses);
      break;
    }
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

function isChange(view) {
  return view === "change" || view === "evidence";
}

function paneName({ id, view }) {
  if (view.startsWith("answer:")) return inspect.questionTitle(view.slice(7));
  if (isChange(view)) return inspect.changeRef(id)?.name || "Unavailable change";
  const entity = entityFor(id);
  return id ? entity?.qualname || entity?.name || id : graph.repository;
}

function makePane(entry, depth) {
  const { id } = entry, entity = entityFor(id);
  const change = isChange(entry.view);
  const answer = entry.view.startsWith("answer:");
  const name = paneName(entry);
  const pane = el("article", undefined, "pane");
  pane.dataset.id = id;
  pane.dataset.view = entry.view;
  pane.setAttribute("aria-label", name + " inspector");
  const head = el("header", undefined, "pane-head");
  const type = el("div", change ? (entry.view === "change" ? "Changed definition" : "Source evidence") : answer ? "Question" : entity?.kind || (id ? "Unavailable" : "Repository"), "caption");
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
  if (change) {
    const ref = inspect.changeRef(id);
    if (!ref) body.append(el("p", "Invalid change reference.", "empty"));
    else if (entry.view === "evidence") inspect.evidence(body, ref);
    else inspect.changeDetail(body, ref, (view, id) => href([...trail.slice(0, depth + 1), { view, id }]));
    pane.append(body);
    return pane;
  }
  if (id && !entity) {
    body.append(el("p", "This definition has moved or is unavailable in the current scan.", "empty"));
    pane.append(body);
    return pane;
  }
  const info = entity ? entity.file + (entity.parent ? " · L" + entity.line + "–" + entity.end_line : "")
    : (graph.browser?.modules ?? files.length) + " modules · "
      + (graph.browser?.definitions ?? graph.symbols.filter(s => s.parent).length) + " definitions";
  pane.append(el("div", info, "location"));
  if (answer) {
    inspect.callResults(body, entity, entry.view.slice(7), graph.revision,
      (peer, options) => entityRow(peer, depth, options));
    pane.append(body);
    return pane;
  }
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
  trail.forEach((entry, depth) => {
    if (depth) bar.append(el("span", "›", "divider"));
    const crumb = action(paneName(entry), () => reveal(depth, true));
    crumb.className = "crumb";
    bar.append(crumb);
  });
  document.title = paneName(trail.at(-1)) + " · Leyline";
  if (!previous.length) reveal(trail.length - 1);
  else if (!revision) reveal(Math.min(firstChange, trail.length - 1), true);
  if (!revision || !previous.length) bar.scrollLeft = bar.scrollWidth;
  if (byId("spotter").open) searchResults();
}

async function renderPage(revision = false) {
  const request = ++renderRequest;
  if (graph?.browser) {
    const ids = new Set(readTrail().filter(entry => !isChange(entry.view)).map(entry => entry.id).filter(Boolean));
    for (const id of focusCache.keys()) if (!ids.has(id)) focusCache.delete(id);
    for (const id of detailOffsets.keys()) if (!ids.has(id)) detailOffsets.delete(id);
    const currentRevision = graph.revision;
    const currentInstance = browserInstance;
    const pending = await Promise.all([...ids].map(async id => {
      const params = new URLSearchParams({ id, ...detailOffsets.get(id) });
      const key = params.toString();
      if (focusCache.get(id)?.key === key) return null;
      try {
        const response = await fetch("/api/browser/focus?" + key);
        if (response.headers.get("X-Leyline-Instance") !== currentInstance) return null;
        const data = response.ok ? await response.json() : null;
        return { id, key, data };
      } catch { return null; }
    }));
    if (request !== renderRequest || graph.revision !== currentRevision || browserInstance !== currentInstance) return;
    for (const entry of pending) {
      if (entry && (!entry.data || entry.data.revision === currentRevision)) focusCache.set(entry.id, entry);
    }
  }
  render(revision);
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
let symbolRevision = null;
let searchRequest = 0, searchTimer, searchFetch;
async function searchResults(offset = 0) {
  clearTimeout(searchTimer);
  searchFetch?.abort();
  const request = ++searchRequest;
  const terms = search.value.toLowerCase().trim().split(/\s+/).filter(Boolean);
  if ((graph?.browser || symbolRevision !== null) && terms.length) {
    const currentRevision = graph?.revision ?? symbolRevision;
    const currentInstance = browserInstance;
    const params = new URLSearchParams({ query: terms.join(" "), offset });
    const results = byId("results");
    const controller = new AbortController();
    searchFetch = controller;
    try {
      const response = await fetch("/api/browser/search?" + params, { signal: controller.signal });
      if (response.headers.get("X-Leyline-Instance") !== currentInstance) return;
      if (!response.ok) throw new Error("Search unavailable (HTTP " + response.status + ").");
      const page = await response.json();
      if (request !== searchRequest || page.revision !== currentRevision || browserInstance !== currentInstance || !byId("spotter").open) return;
      byId("matches").textContent = page.total === 1 ? "1 match" : page.total + " matches";
      results.replaceChildren(...page.items.map(entity => entityRow(entity, 0, { note: entity.file })));
      const pages = pagination(page, "search results", searchResults);
      if (pages) results.append(pages);
    } catch (error) {
      if (request === searchRequest && error.name !== "AbortError") results.replaceChildren(el("p", error.message, "empty"));
    } finally {
      if (searchFetch === controller) searchFetch = null;
    }
    return;
  }
  const matches = [];
  let count = 0;
  for (const entity of terms.length ? entities.values() : files || []) {
    const label = [entity.name, entity.qualname, entity.file, entity.kind].join(" ").toLowerCase();
    if (!terms.every(term => label.includes(term))) continue;
    count++;
    if (matches.length < 100) matches.push(entity);
  }
  byId("matches").textContent = terms.length ? count + (count === 1 ? " match" : " matches") : symbolRevision !== null ? "Enter a symbol name" : graph.browser ? "Modules on this page" : "Modules";
  byId("results").replaceChildren(...matches.map(entity =>
    entityRow(entity, 0, { note: entity.qualname ? entity.file : "" })));
  if (count > 100) byId("results").append(el("p", "Showing the first 100. Refine your search to see more.", "empty"));
}

function openSearch() {
  if ((!graph && symbolRevision === null) || byId("spotter").open) return;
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
search.addEventListener("input", () => {
  if (!graph?.browser && symbolRevision === null) {
    searchResults();
    return;
  }
  searchRequest++;
  clearTimeout(searchTimer);
  searchFetch?.abort();
  byId("matches").textContent = "Searching…";
  byId("results").replaceChildren();
  searchTimer = setTimeout(searchResults, 125);
});
byId("spotter").addEventListener("close", () => {
  clearTimeout(searchTimer);
  searchFetch?.abort();
});
search.addEventListener("keydown", event => {
  const first = byId("results").querySelector("a");
  if (first && event.key === "Enter") { event.preventDefault(); first.click(); }
  if (first && event.key === "ArrowDown") { event.preventDefault(); first.focus(); }
});
document.addEventListener("keydown", event => {
  if (event.key === "/" && !event.target.closest("input, textarea") && !event.metaKey && !event.ctrlKey) {
    event.preventDefault();
    openSearch();
  }
});
window.addEventListener("hashchange", () => renderPage());
window.addEventListener("resize", () => reveal(revealedDepth));

async function loadGraph() {
  const request = ++graphRequest;
  const status = byId("status");
  const offset = browserOffset;
  try {
    const response = await fetch("/api/browser?startup=1&offset=" + offset, {
      headers: lastETag && offset === lastOffset ? { "If-None-Match": lastETag } : {},
    });
    if (request !== graphRequest) return;
    if (response.status === 304) {
      status.dataset.live = String(!graph.scan_error);
      status.textContent = graph.scan_error ? "Scan paused" : "Live";
      return;
    }
    if (response.status === 202) {
      const data = await response.json();
      if (request !== graphRequest) return;
      browserInstance = response.headers.get("X-Leyline-Instance");
      symbolRevision = data.indexing === "searchable" ? data.revision : null;
      byId("find").disabled = symbolRevision === null;
      status.textContent = symbolRevision === null ? "Indexing symbols…" : "Building references…";
      desk.textContent = symbolRevision === null ? "Reading the working tree…" :
        "Symbols are searchable. References will appear when indexing finishes.";
      return;
    }
    if (response.status === 503) {
      symbolRevision = null;
      byId("find").disabled = !graph;
      byId("scan-error").textContent = await response.text();
      byId("scan-error").hidden = false;
      status.textContent = "Scan paused";
      return;
    }
    if (!response.ok) throw new Error("HTTP " + response.status);
    const data = await response.json();
    if (request !== graphRequest) return;
    status.dataset.live = String(!data.scan_error);
    status.textContent = data.scan_error ? "Scan paused" : "Live";
    byId("scan-error").textContent = data.scan_error || "";
    byId("scan-error").hidden = !data.scan_error;
    symbolRevision = null;
    byId("find").disabled = false;
    const instance = response.headers.get("X-Leyline-Instance");
    if (viewsInstance !== instance) {
      const viewsError = byId("views-error");
      try {
        customViews = await inspect.read("/api/browser/views", {});
        viewsError.hidden = true;
      } catch (error) {
        customViews = [];
        viewsError.textContent = "Custom views unavailable · " + error.message;
        viewsError.hidden = false;
      }
      if (request !== graphRequest) return;
      viewsInstance = instance;
    }
    index(data, instance);
    browserOffset = data.browser?.offset || 0;
    lastOffset = browserOffset;
    lastETag = response.headers.get("ETag");
    await renderPage(true);
  } catch {
    if (request !== graphRequest) return;
    status.dataset.live = "false";
    status.textContent = "Reconnecting…";
  }
}

async function refresh() {
  await loadGraph();
  window.setTimeout(refresh, 1000);
}

refresh();
