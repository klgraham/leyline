// Lay out each module as a card. Its rows are also link endpoints at symbol scale.
export function repositoryDrawing(files, children, entities, imports, references, expanded, available, zoom, hrefFor) {
  const ns = "http://www.w3.org/2000/svg";
  function svg(tag, attributes = {}, value) {
    const element = document.createElementNS(ns, tag);
    for (const [key, val] of Object.entries(attributes)) element.setAttribute(key, val);
    if (value !== undefined) element.textContent = value;
    return element;
  }
  const width = 204, gap = 60, margin = 34, row = 27, header = 38;
  const columns = Math.max(1, Math.min(files.length, Math.floor((available + gap - margin * 2) / (width + gap))));
  const heights = Array(columns).fill(30);
  const endpoints = new Map();
  const cards = svg("g");
  const links = [];
  const colors = { class: "#ac7044", method: "#9273a9", function: "#6984ad" };
  function link(entity, label) {
    const anchor = svg("a", { href: hrefFor(entity.id), "data-entity": entity.id, "aria-label": label });
    anchor.append(svg("title", {}, label));
    links.push([anchor, entity.id]);
    return anchor;
  }
  // Place connected modules next to each other before laying out isolated files.
  const neighbors = new Map(files.map(file => [file.id, []]));
  for (const { importer, dependency } of imports) {
    neighbors.get(importer).push(dependency);
    neighbors.get(dependency).push(importer);
  }
  const ordered = [], visited = new Set();
  for (const file of [...files].sort((a, b) => neighbors.get(b.id).length - neighbors.get(a.id).length)) {
    if (visited.has(file.id)) continue;
    const queue = [file.id];
    visited.add(file.id);
    for (let i = 0; i < queue.length; i++) {
      ordered.push(entities.get(queue[i]));
      for (const neighbor of neighbors.get(queue[i])) {
        if (visited.has(neighbor)) continue;
        visited.add(neighbor);
        queue.push(neighbor);
      }
    }
  }
  for (const file of ordered) {
    const col = heights.indexOf(Math.min(...heights));
    const x = margin + col * (width + gap), y = heights[col];
    const direct = children.get(file.id) || [];
    const entries = [];
    function collect(members, level) {
      for (const member of members) {
        entries.push([member, level]);
        if (expanded) collect(children.get(member.id) || [], level + 1);
      }
    }
    collect(expanded ? direct : direct.slice(0, 3), 0);
    const footer = !expanded && direct.length > entries.length;
    const height = header + entries.length * row + (footer || !entries.length ? 24 : 8);
    heights[col] += height + 42;
    cards.append(svg("rect", { x, y, width, height, rx: 6, class: "card" }));
    const title = link(file, file.id);
    title.append(svg("rect", { x: x + 1, y: y + 1, width: width - 2, height: header - 2, rx: 5, class: "strip" }));
    const short = (label, length) => label.length <= length ? label : label.slice(0, length - 1) + "…";
    title.append(svg("text", { x: x + 12, y: y + 24, class: "graph-title" }, short(file.module || file.id, 23)));
    cards.append(title);
    endpoints.set(file.id, { x, y: y + header / 2 });
    entries.forEach(([entity, level], i) => {
      const center = y + header + row * (i + 0.5), indent = Math.min(level, 3) * 10;
      const anchor = link(entity, file.id + " · " + entity.qualname);
      anchor.append(svg("rect", { x: x + 1, y: center - row / 2, width: width - 2, height: row, fill: "transparent" }));
      anchor.append(svg("circle", { cx: x + 15 + indent, cy: center, r: 3, fill: colors[entity.kind] }));
      anchor.append(svg("text", { x: x + 25 + indent, y: center + 4, class: "graph-row" }, short(entity.name, 24 - Math.min(level, 3) * 2)));
      cards.append(anchor);
      endpoints.set(entity.id, { x, y: center });
    });
    if (footer || !entries.length) {
      const label = file.parse_error ? "Parse error" : footer ? "+" + (direct.length - entries.length) + " more definitions" : "No definitions";
      const anchor = link(file, file.id);
      anchor.append(svg("text", { x: x + 12, y: y + height - 9, class: "graph-meta" }, label));
      cards.append(anchor);
    }
  }
  const w = columns * (width + gap) - gap + 2 * margin;
  const h = Math.max(190, ...heights);
  const root = svg("svg", { viewBox: "0 0 " + w + " " + h, width: w * zoom, height: h * zoom, "aria-label": "Interactive repository graph" });
  const marker = svg("marker", { id: "arrow", viewBox: "0 0 8 8", refX: 7, refY: 4, markerWidth: 6, markerHeight: 6, orient: "auto" });
  marker.append(svg("path", { d: "M0 0 L8 4 L0 8 z", fill: "#668474" }));
  const defs = svg("defs");
  defs.append(marker);
  root.append(defs);
  const wires = [];
  for (const edge of expanded ? references : imports) {
    const source = edge.source || edge.importer, target = edge.target || edge.dependency;
    const a = endpoints.get(source), b = endpoints.get(target);
    if (!a || !b) continue;
    const forward = a.x <= b.x, same = a.x === b.x;
    const x1 = a.x + (forward ? width : 0), x2 = b.x + (forward && !same ? 0 : width);
    const bend = same ? 24 : Math.min(80, Math.abs(x1 - x2) / 2);
    const c1 = x1 + (forward ? bend : -bend), c2 = x2 + (same || !forward ? bend : -bend);
    const loop = source === target ? 12 : 0;
    let d;
    if (Math.abs(a.x - b.x) > width + gap) {
      // Route around the intervening cards using the margins between columns.
      const lane = 9 + wires.length % 4 * 4;
      const exit = x1 + (forward ? 14 : -14), enter = x2 + (forward ? -14 : 14);
      d = `M ${x1} ${a.y} H ${exit} V ${lane} H ${enter} V ${b.y} H ${x2}`;
    } else {
      d = `M ${x1} ${a.y - loop / 2} C ${c1} ${a.y - loop} ${c2} ${b.y + loop} ${x2} ${b.y + loop / 2}`;
    }
    const path = svg("path", { d, class: "wire", "marker-end": "url(#arrow)" });
    path.append(svg("title", {}, (entities.get(source).qualname || source) + " → " + (edge.kind || "imports") + " → " + (entities.get(target).qualname || target)));
    root.append(path);
    wires.push({ path, source, target });
  }
  function highlight(id) {
    for (const { path, source, target } of wires) {
      const adjacent = id === source || id === target;
      path.classList.toggle("quiet", Boolean(id) && !adjacent);
      path.classList.toggle("lit", adjacent);
    }
  }
  for (const [anchor, entityId] of links) {
    const id = expanded ? entityId : entities.get(entityId).file;
    anchor.addEventListener("focus", () => highlight(id));
    anchor.addEventListener("blur", () => highlight(null));
    anchor.addEventListener("mouseenter", () => highlight(id));
    anchor.addEventListener("mouseleave", () => highlight(null));
  }
  root.append(cards);
  return root;
}
