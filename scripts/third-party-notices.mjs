import { execFileSync } from "node:child_process";
import { readFileSync, readdirSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const [target, destination] = process.argv.slice(2);
if (!target || !destination) {
  throw new Error("Usage: node scripts/third-party-notices.mjs <rust-target> <output-file>");
}

const manifest = fileURLToPath(new URL("../Cargo.toml", import.meta.url));
const cargo = JSON.parse(execFileSync("cargo", [
  "metadata", "--locked", "--format-version", "1", "--manifest-path", manifest,
  "--filter-platform", target,
], { encoding: "utf8", maxBuffer: 16 * 1024 * 1024 }));

const resolveNodes = new Map(cargo.resolve.nodes.map(node => [node.id, node]));
const included = new Set();
const pending = [cargo.resolve.root];
while (pending.length) {
  const id = pending.pop();
  if (included.has(id)) continue;
  included.add(id);
  for (const dependency of resolveNodes.get(id).deps) {
    if (dependency.dep_kinds.some(kind => kind.kind === null)) {
      pending.push(dependency.pkg);
    }
  }
}
included.delete(cargo.resolve.root);

const dependencies = cargo.packages.filter(pkg => included.has(pkg.id));
function compare(left, right) {
  return left < right ? -1 : left > right ? 1 : 0;
}
dependencies.sort((left, right) =>
  compare(left.name, right.name) || compare(left.version, right.version));

const sections = [
  "Third-party notices for Leyline",
  `Rust target: ${target}`,
  "License texts come from the locked Cargo dependency packages or their upstream sources.",
];
for (const pkg of dependencies) {
  const directory = dirname(pkg.manifest_path);
  const noticeNames = /^(?:licen[cs]es?|copying|copyright|notice)(?:[._-]|$)/i;
  const filenames = new Set();
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    if (entry.isFile() && noticeNames.test(entry.name)) {
      filenames.add(join(directory, entry.name));
    } else if (entry.isDirectory() && entry.name === "LICENSES") {
      const subdirectory = join(directory, entry.name);
      for (const notice of readdirSync(subdirectory, { withFileTypes: true })) {
        if (notice.isFile()) filenames.add(join(subdirectory, notice.name));
      }
    }
  }
  if (pkg.license_file) {
    const filename = resolve(directory, pkg.license_file);
    if (statSync(filename, { throwIfNoEntry: false })?.isFile()) filenames.add(filename);
  }

  sections.push(`\n## ${pkg.name} ${pkg.version}`);
  if (pkg.license) sections.push(`Cargo license: ${pkg.license}`);
  // tree-sitter-zig 1.1.2 omits LICENSE from its crate. The copy in licenses/
  // comes from its published VCS revision b670c8df85a1568f498aa5c8cae42f51a90473c0.
  const fallback = new URL(`./licenses/${pkg.name}-${pkg.version}.txt`, import.meta.url);
  if (filenames.size === 0 && statSync(fallback, { throwIfNoEntry: false })?.isFile()) {
    sections.push("\n--- Upstream LICENSE ---", readFileSync(fallback, "utf8").trimEnd());
    continue;
  }
  if (filenames.size === 0) {
    sections.push("No license or notice file found in the packaged dependency.");
    console.error(`No packaged license or notice file for ${pkg.name} ${pkg.version}`);
  }
  for (const filename of [...filenames].sort(compare)) {
    sections.push(`\n--- ${relative(directory, filename)} ---`);
    sections.push(readFileSync(filename, "utf8").trimEnd());
  }
}
writeFileSync(destination, sections.join("\n") + "\n");
