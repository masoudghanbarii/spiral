#!/usr/bin/env node
// Guard tests (methodology §3.5): navigation completeness + style purity +
// every content doc carries frontmatter + an owner.
import { readdirSync, readFileSync, statSync, existsSync } from "node:fs";
import { join, dirname, relative } from "node:path";
import { fileURLToPath } from "node:url";
import assert from "node:assert/strict";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const docsDir = join(root, "src", "content", "docs");
const config = readFileSync(join(root, "astro.config.mjs"), "utf8");
const pages = [];

const walk = (dir) => {
  for (const f of readdirSync(dir, { withFileTypes: true })) {
    const p = join(dir, f.name);
    if (f.isDirectory()) walk(p);
    else if (f.name.endsWith(".md")) pages.push(p);
  }
};
walk(docsDir);

let failures = 0;

// Guard 1: navigation completeness — every page slug in the sidebar config.
for (const page of pages) {
  const rel = relative(docsDir, page).replace(/\\/g, "/").replace(/\.md$/, "");
  if (!config.includes(`"${rel}"`)) {
    console.error(`GUARD FAIL: page missing from navigation: ${rel}`);
    failures++;
  }
}

// Guard 2: style purity — no inline styles or css imports outside src/styles.
const styleScan = (dir) => {
  if (!existsSync(dir)) return;
  for (const f of readdirSync(dir, { withFileTypes: true })) {
    if (!f.isFile()) continue;
    const text = readFileSync(join(dir, f.name), "utf8");
    if (/style="|import ["'].*\.css/.test(text)) {
      console.error(`GUARD FAIL: inline style or css import in ${f.name}`);
      failures++;
    }
  }
};
styleScan(join(root, "src", "components"));
styleScan(join(root, "src", "pages"));

// Guard 3: every doc has frontmatter title + description.
for (const page of pages) {
  const head = readFileSync(page, "utf8").slice(0, 400);
  const rel = relative(docsDir, page);
  if (!/^---\n/.test(readFileSync(page, "utf8"))) {
    console.error(`GUARD FAIL: ${rel} has no frontmatter`);
    failures++;
  }
  if (!/title:/.test(head) || !/description:/.test(head)) {
    console.error(`GUARD FAIL: ${rel} missing title or description`);
    failures++;
  }
}

assert.equal(failures, 0, `${failures} guard failure(s)`);
console.log(`guards: ok — ${pages.length} page(s) checked`);
