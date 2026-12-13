#!/usr/bin/env node
// Internal link check over the built HTML (methodology §3.6): every
// href/src to a relative path must exist in dist/.
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const dist = join(dirname(fileURLToPath(import.meta.url)), "..", "dist");
const failures = [];
const visited = new Set();
const walk = (dir) => {
  for (const f of readdirSync(dir, { withFileTypes: true })) {
    const p = join(dir, f.name);
    if (f.isDirectory()) walk(p);
    else visited.add(p);
  }
};
walk(dist);

const exists = (p) =>
  visited.has(p) ||
  visited.has(resolve(p, "index.html")) ||
  visited.has((p.replace(/\.html$/, "") + ".html"));

const scan = (dir) => {
  for (const f of readdirSync(dir, { withFileTypes: true })) {
    const p = join(dir, f.name);
    if (f.isDirectory()) scan(p);
    else if (f.name.endsWith(".html")) {
      const text = readFileSync(p, "utf8");
      for (const m of text.matchAll(/(?:href|src)="([^"#]+?)"/g)) {
        const href = m[1];
        if (/^(https?:|mailto:|data:|#|\/spiral)/.test(href)) continue;
        const target = resolve(dirname(p), href.split("?")[0]);
        if (!exists(target)) {
          console.error(`LINK FAIL: ${href} referenced from ${p}`);
          failures.push(href);
        }
      }
    }
  }
};
scan(dist);
if (failures.length) process.exit(1);
console.log(`link check: ok (${visited.size} files in dist/)`);
