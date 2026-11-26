const byId = (id) => document.getElementById(id);
const page = byId("page");
const search = byId("search");
const marks = { module: "M", class: "C", function: "ƒ", method: "m" };
let graph, entities, files, children, incoming, outgoing;
let expanded = false, zoom = 1;
let drawingObserver, lastETag;

function el(tag, text, css) {
  const node = document.createElement(tag);
  if (text !== undefined) node.textContent = text;
  if (css) node.className = css;
  return node;
}

function destination(id) {
  const a = el("a");
  a.href = id ? "#" + encodeURIComponent(id) : "#";
  return a;
}

function selectedId() {
  try { return decodeURIComponent(location.hash.slice(1)); }
  catch { return location.hash.slice(1); }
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

function renderSidebar() {
  const terms = search.value.toLowerCase().trim().split(/\s+/).filter(Boolean);
  const matches = terms.length ? [...entities.values()].filter(item => {
    const key = [item.file, item.qualname, item.module].join(" ").toLowerCase();
    return terms.every(term => key.includes(term));
  }) : files;
  byId("nav-title").textContent = (terms.length ? "Matches" : "Modules") + " · " + matches.length;
  const id = selectedId();
  if (!id) byId("home").setAttribute("aria-current", "page");
  else byId("home").removeAttribute("aria-current");
  const items = matches.map(item => {
    const a = destination(item.id);
    a.append(badge(item.kind), item.qualname || item.id);
    a.title = item.id;
    if (terms.length && item.qualname) a.append(el("small", item.file, "result-path"));
    if (id === item.id) a.setAttribute("aria-current", "page");
    return a;
  });
  byId("files").replaceChildren(...(items.length ? items : [el("p", "No matches", "empty")]));
}

function row(item, title, note, meta) {
  const a = destination(item.id);
  a.className = "row";
  const body = el("span", undefined, "row-main");
  body.append(el("span", title, "row-name"));
  if (note) body.append(el("span", note, "row-note"));
  a.append(badge(item.kind), body, el("span", meta || "→", "row-meta"));
  return a;
}

function section(title, rows, empty) {
  const node = el("section", undefined, "section");
  node.append(el("h2", title));
  const list = el("div", undefined, "rows");
  list.append(...(rows.length ? rows : [el("p", empty, "empty")]));
  node.append(list);
  return node;
}

function action(label, callback) {
  const b = el("button", label);
  b.type = "button";
  b.addEventListener("click", callback);
  return b;
}

function graphPanel() {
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
      expanded, viewport.clientWidth, zoom);
    viewport.replaceChildren(diagram);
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
  drawingObserver = new ResizeObserver(() => {
    if (viewport.clientWidth !== lastWidth) {
      lastWidth = viewport.clientWidth;
      refresh();
    }
  });
  drawingObserver.observe(viewport);
  return panel;
}

function changes() {
  if (graph.revision === 1) return;
  const rows = [];
  for (const [verb, paths] of Object.entries(graph.changes)) {
    for (const path of paths) {
      rows.push(entities.has(path) ? row(entities.get(path), path, "", verb) : el("p", path + " · " + verb, "empty"));
    }
  }
  page.append(section("Latest changes", rows, "No changes recorded."));
}

function overview() {
  page.append(el("h1", "Repository graph"));
  const stats = el("p", undefined, "stats");
  const total = graph.symbols.filter(node => node.parent).length;
  for (const [index, [count, label]] of [[files.length, "modules"], [total, "definitions"], [graph.symbol_edges.length, "symbol connections"]].entries()) {
    if (index) stats.append("   ·   ");
    stats.append(el("strong", String(count)), " " + (count === 1 ? label.slice(0, -1) : label));
  }
  page.append(stats);
  if (files.length) page.append(graphPanel());
  page.append(section("Module index", files.map(file => {
    const count = (children.get(file.id) || []).length;
    return row(file, file.id, file.docstring?.split("\n")[0] || file.parse_error || "",
      count + (count === 1 ? " definition →" : " definitions →"));
  }), "No Python files found in this working tree."));
  changes();
}

const reverse = {
  calls: "called by", constructs: "constructed by", inherits: "subclass",
  imports: "imported by", annotates: "type used by", references: "referenced by",
  "decorated by": "decorates",
};

function connectionRows(entity, backwards) {
  const index = backwards ? incoming : outgoing;
  const rows = [];
  function collect(member) {
    for (const edge of index.get(member.id) || []) {
      const item = entities.get(backwards ? edge.source : edge.target);
      const origin = member.id === entity.id ? "" : member.qualname + " · ";
      rows.push(row(item, item.qualname || item.name, item.file,
        origin + (backwards ? reverse[edge.kind] : edge.kind) + " · L" + edge.lines.join(", ")));
    }
    if (entity.kind === "module" || entity.kind === "class") {
      for (const child of children.get(member.id) || []) collect(child);
    }
  }
  collect(entity);
  if (entity.kind === "module") {
    for (const edge of graph.edges) {
      if (entity.id !== (backwards ? edge.dependency : edge.importer)) continue;
      const item = entities.get(backwards ? edge.importer : edge.dependency);
      rows.push(row(item, item.id, "", backwards ? "imported by" : "imports"));
    }
  }
  return rows;
}

function inspect(entity) {
  page.append(el("div", entity.kind, "kicker"), el("h1", entity.qualname || entity.id, "symbol"));
  if (entity.parent) page.append(el("p", entity.file + " · lines " + entity.line + "–" + entity.end_line, "location"));
  if (entity.parse_error) page.append(el("p", entity.parse_error, "diagnostic"));
  if (entity.signature) page.append(el("code", entity.signature, "signature"));
  if (entity.docstring || entity.summary) {
    const docs = el("div", undefined, "section");
    docs.append(el("div", entity.docstring ? "Docstring" : "Summary from source", "kicker"),
      el("p", entity.docstring || entity.summary, "docs"));
    page.append(docs);
  }
  const members = children.get(entity.id) || [];
  if (members.length || entity.kind === "module" || entity.kind === "class") {
    page.append(section(entity.kind === "class" ? "Members" : "Definitions",
      members.map(member => row(member, member.signature, member.summary.split("\n")[0], "L" + member.line + " →")),
      entity.parse_error ? "Definitions unavailable while this file has a parse error." : "No definitions."));
  }
  const columns = el("div", undefined, "columns");
  columns.append(section("Uses", connectionRows(entity, false), "No resolved local dependencies."),
    section("Used by", connectionRows(entity, true), "No resolved local references."));
  page.append(columns);
}

function render() {
  if (!graph) return;
  drawingObserver?.disconnect();
  renderSidebar();
  const id = selectedId(), entity = entities.get(id);
  const root = destination("");
  root.textContent = graph.repository;
  const crumbs = byId("crumbs");
  crumbs.replaceChildren(root);
  const parents = [];
  for (let item = entity; item; item = entities.get(item.parent)) parents.unshift(item);
  for (const item of parents) {
    const a = destination(item.id);
    a.textContent = item.name;
    crumbs.append(" / ", a);
  }
  if (!parents.length) crumbs.append(" / ", id ? "Missing definition" : "Overview");
  page.replaceChildren();
  if (!id) overview();
  else if (entity) inspect(entity);
  else page.append(el("h1", "Definition unavailable"), el("p", id, "location"),
    el("p", "This definition may have moved or been removed.", "empty"));
  document.title = (entity?.qualname || entity?.id || graph.repository) + " · Codebase Map";
}

search.addEventListener("input", () => { if (graph) renderSidebar(); });
document.addEventListener("keydown", event => {
  if (event.key === "/" && event.target !== search && !event.metaKey && !event.ctrlKey) {
    event.preventDefault();
    search.focus();
  }
});
window.addEventListener("hashchange", () => {
  render();
  const heading = page.querySelector("h1");
  if (heading) {
    heading.tabIndex = -1;
    heading.focus({ preventScroll: true });
    heading.scrollIntoView({ block: "nearest" });
  }
});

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
    render();
    lastETag = response.headers.get("ETag");
  } catch {
    status.dataset.live = "false";
    status.textContent = "Reconnecting…";
  } finally {
    window.setTimeout(refresh, 1000);
  }
}

refresh();
