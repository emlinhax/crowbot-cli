// The official example server (`mcp-server-everything`), made to refuse every MCP version before
// 2026-07-28, which it would serve too if asked. `node everything.mjs <its program> stdio`, or
// `http`, where it prints the port it listens on.
import { realpathSync } from "node:fs";
import { createServer as listen } from "node:http";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";

const [program, transport] = process.argv.slice(2);
const dist = dirname(realpathSync(program));
// Its own copy of the SDK, as the ES modules it loads itself: the classes of the other build are not
// the same ones.
const { resolve } = createRequire(join(dist, "index.js"));
const sdk = (name) => import(pathToFileURL(resolve(name).replace(/\.cjs$/, ".mjs")));
const { createServer } = await import(pathToFileURL(join(dist, "server", "index.js")));
const build = () => createServer({ era: "modern" }).server;
const strict = { legacy: "reject" };

if (transport === "stdio") {
  const { serveStdio } = await sdk("@modelcontextprotocol/server/stdio");
  serveStdio(build, strict);
} else {
  const { createMcpHandler } = await sdk("@modelcontextprotocol/server");
  const { toNodeHandler } = await sdk("@modelcontextprotocol/node");
  const server = listen(toNodeHandler(createMcpHandler(build, strict)));
  server.listen(0, "127.0.0.1", () => console.log(server.address().port));
}
