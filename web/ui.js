export function el(tag, text, css) {
  const node = document.createElement(tag);
  if (text !== undefined) node.textContent = text;
  if (css) node.className = css;
  return node;
}

export function action(label, callback) {
  const b = el("button", label);
  b.type = "button";
  b.addEventListener("click", callback);
  return b;
}

export function pagination(page, label, onPage) {
  const { offset, page_size: size, next_offset: next, total } = page;
  if (offset === 0 && next == null) return null;
  const controls = el("nav", undefined, "pagination");
  controls.setAttribute("aria-label", label + " pages");
  const previous = action("Previous", () => onPage(Math.max(0, offset - size)));
  previous.disabled = offset === 0;
  const forward = action("Next", () => onPage(next));
  forward.disabled = next == null;
  previous.setAttribute("aria-label", "Previous " + label);
  forward.setAttribute("aria-label", "Next " + label);
  const first = Math.min(offset + 1, total), last = Math.min(offset + size, total);
  controls.append(previous, el("span", first + "–" + last + " of " + total), forward);
  return controls;
}

export function link(url, text, css) {
  const a = el("a", text, css);
  a.href = url;
  return a;
}

export function group(title, nodes, empty) {
  const section = el("section", undefined, "group");
  const heading = el("h3", title);
  heading.append(el("span", String(nodes.length), "count"));
  section.append(heading);
  if (nodes.length) section.append(...nodes);
  else if (empty) section.append(el("p", empty, "empty"));
  return section;
}
