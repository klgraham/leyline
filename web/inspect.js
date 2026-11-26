import { action, el, group, link, pagination } from "./ui.js";

const questions = {
  callers: "What calls this?",
  external_callers: "Which callers are outside this module?",
  callees: "What does this call?",
};

export function questionTitle(query) {
  return Object.hasOwn(questions, query) ? questions[query] : "Unknown question";
}

export async function read(url, params) {
  const response = await fetch(url + "?" + new URLSearchParams(params));
  if (!response.ok) throw new Error((await response.text()).trim() || "Request failed (HTTP " + response.status + ")");
  return response.json();
}

export function questionForm(entity, answerHref) {
  const form = el("form", undefined, "question");
  const input = el("input");
  input.type = "text";
  input.placeholder = questions.callers;
  const label = el("label", "Ask about " + (entity.qualname || entity.name));
  label.append(input);
  const submit = el("button", "Ask");
  submit.type = "submit";
  const message = el("p", undefined, "empty");
  message.setAttribute("role", "status");
  const normalize = text => text.toLowerCase().trim().replace(/\?+$/, "").replace(/\(\)/g, "").replace(/\s+/g, " ").trim();
  const supported = new Map(Object.entries(questions).map(([key, text]) => [normalize(text), key]));
  for (const name of [entity.name, entity.qualname].filter(Boolean)) {
    supported.set(normalize("What calls " + name), "callers");
    supported.set(normalize("What does " + name + " call"), "callees");
  }
  form.addEventListener("submit", event => {
    event.preventDefault();
    const query = supported.get(normalize(input.value));
    if (query) location.hash = answerHref(query);
    else message.textContent = "Choose a supported question below, or type it in the box.";
  });
  form.append(label, submit, message, group("Supported questions",
    Object.entries(questions).map(([query, text]) => link(answerHref(query), text, "row"))));
  return form;
}

// Each render owns its container. A response for a discarded pane can only update detached nodes.
function pages(body, fetchPage, draw) {
  let generation = 0;
  async function load(offset) {
    const current = ++generation;
    body.replaceChildren(el("p", "Loading…", "empty"));
    try {
      const page = await fetchPage(offset);
      if (current === generation) body.replaceChildren(...draw(page, load));
    } catch (error) {
      if (current === generation) body.replaceChildren(el("p", error.message, "diagnostic"), action("Retry", () => load(offset)));
    }
  }
  load(0);
}

export function callResults(body, entity, query, revision, row) {
  pages(body, offset => read("/api/browser/calls", { id: entity.id, query, offset }), (page, load) => {
    if (page.revision !== revision) throw new Error("The index changed. Refresh the pane to read this answer.");
    const nodes = page.items.map(({ peer, line, count }) => row(peer, {
      note: peer.file, meta: (query === "callees" ? entity.file : peer.file) + " · L" + line +
        (count > 1 ? " · " + count + " sites" : ""),
    }));
    const title = { callers: "Callers", external_callers: "Callers in other files", callees: "Called definitions" }[query];
    const section = group(title, nodes, "No resolved calls match this question.");
    section.querySelector(".count").textContent = page.total;
    return [section, pagination(page, "calls", load)].filter(Boolean);
  });
}

function snapshotLabel(ref) {
  return ref.side === "base" ? "Base " + ref.commit.slice(0, 8) : "Working tree · revision " + ref.revision;
}

function changeLink(childHref, view, ref, text, note) {
  const anchor = link(childHref(view, JSON.stringify(ref)), undefined, "row");
  const body = el("span", text, "row-main row-name");
  body.append(el("small", note, "row-note"));
  anchor.append(body, el("span", "›", "chevron"));
  return anchor;
}

export function changes(body, childHref) {
  pages(body, offset => read("/api/browser/impact", { offset }), (report, load) => {
    const summary = el("p", "Working tree compared with HEAD " + report.base_commit.slice(0, 8), "location comparison");
    const definitions = report.changed_symbols.flatMap(change =>
      [["worktree", change.after], ["base", change.before]].filter(([, symbol]) => symbol).map(([side, s]) => {
        const ref = { side, id: s.id, file: s.file, line: s.line, name: s.qualname,
          ...(side === "base" ? { commit: report.base_commit } : { revision: report.revision }) };
        return changeLink(childHref, "change", ref, s.qualname, [change.status, snapshotLabel(ref), s.file].join(" · "));
      }));
    const files = report.changed_files.map(f => el("p", (f.before && f.after && f.before !== f.after
      ? f.before + " → " + f.after : f.after || f.before) + " · " + f.status, "row row-name"));
    const sections = [summary, action("Refresh comparison", () => load(0)),
      group("Changed definitions", definitions, "No changed definitions on this page."),
      group("Changed files", files, "No changed files on this page.")];
    for (const item of report.uncertainties) sections.push(el("p", item.message || item.kind, "page-note"));
    const total = Math.max(...["changed_files", "changed_symbols", "uncertainties"].map(key => report.pagination[key].total));
    const { offset, limit: size } = report.pagination.changed_files;
    sections.push(pagination({ offset, page_size: size, total, next_offset: offset + size < total ? offset + size : null }, "changes", load));
    return sections.filter(Boolean);
  });
}

export function changeRef(id) {
  try {
    const r = JSON.parse(id);
    if (r && typeof r.id === "string" && typeof r.name === "string" && typeof r.file === "string" &&
        Number.isSafeInteger(r.line) && r.line > 0 &&
        (r.side === "worktree" && Number.isSafeInteger(r.revision) || r.side === "base" && /^[a-f\d]{40}$|^[a-f\d]{64}$/.test(r.commit))) return r;
  } catch { /* Show the unavailable pane for malformed bookmarks. */ }
}

function snapshotQuery(ref) {
  return ref.side === "base" ? { side: ref.side, id: ref.id, commit: ref.commit }
    : { side: ref.side, id: ref.id, revision: ref.revision };
}

export function changeDetail(body, ref, childHref) {
  pages(body, offset => {
    return read("/api/browser/impact", { ...snapshotQuery(ref), offset });
  }, (page, load) => {
    const source = changeLink(childHref, "evidence", ref, "Definition source", snapshotLabel(ref) + " · " + ref.file + " · L" + ref.line);
    const rows = page.items.map(item => {
      const block = el("section", undefined, "site");
      block.append(el("h4", item.id + " · " + (item.distance === 1 ? "direct" : item.distance + " steps"), "site-line"));
      for (const edge of item.witness) {
        for (const line of edge.lines) {
          const next = { ...ref, id: edge.source, name: edge.source, file: edge.source_file, line };
          block.append(changeLink(childHref, "evidence", next, edge.source + " " + edge.kind + " " + edge.target,
            edge.source_file + " · L" + line));
        }
        if (edge.line_count > edge.lines.length) block.append(el("p", (edge.line_count - edge.lines.length) + " additional sites", "page-note"));
      }
      return block;
    });
    const section = group("Affected definitions", rows, "No resolved dependents.");
    section.querySelector(".count").textContent = page.total;
    return [source, section, page.depth_limited && el("p", "Additional paths extend beyond three steps.", "page-note"),
      pagination(page, "dependents", load)].filter(Boolean);
  });
}

export function evidence(body, ref) {
  pages(body, () => read("/api/browser/impact", { ...snapshotQuery(ref), line: ref.line }), result => {
    const code = el("pre", undefined, "source");
    result.lines.forEach((text, i) => {
      const n = result.first + i;
      const line = el("span", undefined, "source-line" + (n === result.line ? " evidence-line" : ""));
      line.append(el("span", String(n), "lineno"), document.createTextNode(text));
      code.append(line);
    });
    return [el("p", snapshotLabel(ref) + " · " + result.file + " · L" + ref.line, "location comparison"), code];
  });
}
