// Run from any directory. The checkout is read-only and may contain local edits.
import { spawn } from "node:child_process";
import { once } from "node:events";
import { resolve } from "node:path";
import { createInterface } from "node:readline";
import { performance } from "node:perf_hooks";

const [binary, repo, symbolId, base = "HEAD", searchText = symbolId] = process.argv.slice(2);
if (!binary || !repo || !symbolId) {
  throw new Error("Usage: node scripts/benchmark-mcp.mjs <executable> <checkout> <symbol-id> [base] [search-text]");
}

const server = spawn(resolve(binary), [resolve(repo), "--mcp"], {
  stdio: ["pipe", "pipe", "inherit"],
});
const finished = once(server, "close");
const responses = createInterface({ input: server.stdout })[Symbol.asyncIterator]();
const results = [];
let requestId = 0;

function send(message) {
  server.stdin.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
}

async function request(method, params) {
  const id = ++requestId;
  send({ id, method, params });
  while (true) {
    const { value, done } = await responses.next();
    if (done) throw new Error("MCP server closed before " + method);
    const message = JSON.parse(value);
    if (message.id !== id) continue;
    if (message.error) throw new Error(JSON.stringify(message.error));
    return message.result;
  }
}

async function measure(label, name, args) {
  const start = performance.now();
  const reply = await request("tools/call", { name, arguments: args });
  if (reply.isError) throw new Error(JSON.stringify(reply.content));
  const seconds = (performance.now() - start) / 1000;
  results.push({ operation: label, seconds: Number(seconds.toFixed(3)) });
  return reply.structuredContent;
}

try {
  const init = await request("initialize", {
    protocolVersion: "2025-11-25",
    clientInfo: { name: "leyline-benchmark", version: "1" },
    capabilities: {},
  });
  send({ method: "notifications/initialized" });
  const query = { query: searchText };
  const first = await measure("initial symbol search", "search_symbols", query);
  if (!first.symbols.some(symbol => symbol.id === symbolId)) throw new Error("Unknown symbol ID: " + symbolId);
  await measure("warm symbol search", "search_symbols", query);
  const refs = await measure("incoming references", "references", {
    symbol_id: symbolId, direction: "incoming", limit: 2,
  });
  const options = { base, depth: 2, limit: 10 };
  const report = await measure("first impact", "blast_radius", options);
  await measure("warm impact", "blast_radius", options);
  console.log(JSON.stringify({
    server: init.serverInfo, base_commit: report.base_commit, symbol: symbolId,
    incoming_edges: refs.total, changed_files_in_page: report.changed_files.length,
    timings: results,
  }, null, 2));
} finally {
  server.stdin.end();
  const [code, signal] = await finished;
  if (code !== 0) throw new Error("MCP server exited with " + (signal || code));
}
