#!/usr/bin/env node
// Validate the site (methodology §3.4/§1.9): structural data checks per
// collection, frontmatter checks per page, TODO markers as warnings.
import { readdirSync, readFileSync, existsSync } from "node:fs";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { parse } from "yaml";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const failures = [];
let todos = 0;

// 1. Structured data collections. Shape: "map" = one object per file;
//    "array" = a YAML array of objects.
const collections = [
  ["crates", ["name", "purpose"], "map"],
  ["targets", ["repo", "pipeline"], "map"],
  ["stages", ["stage", "description"], "array"],
];
for (const [dir, keys, shape] of collections) {
  const dirPath = join(root, "src", "data", dir);
  if (!existsSync(dirPath)) continue;
  for (const file of readdirSync(dirPath).filter(
    (f) => f.endsWith(".yaml") || f.endsWith(".yml"),
  )) {
    const path = join(dirPath, file);
    const doc = parse(readFileSync(path, "utf8"));
    if (shape === "map") {
      if (typeof doc !== "object" || doc === null || Array.isArray(doc)) {
        failures.push(`${dir}/${file}: expected a mapping`);
        continue;
      }
      const shape_ok = keys.every(
        (key) => typeof doc[key] === "string" && doc[key].length > 0,
      );
      if (!shape_ok)
        failures.push(`${dir}/${file}: missing or empty "${keys.join("/")}"`);
    } else if (Array.isArray(doc)) {
      for (const item of doc) {
        for (const key of keys) {
          if (
            typeof item !== "object" ||
            item === null ||
            typeof item[key] !== "string" ||
            !item[key].length
          )
            failures.push(`${dir}/${file}: missing or empty "${key}"`);
        }
      }
    } else {
      failures.push(`${dir}/${file}: expected a ${shape}`);
    }
  }
}

// 2. Content pages: frontmatter with title + description; TODO markers
//    surface as warnings (methodology §1.9), never failures.
const docsDir = join(root, "src", "content", "docs");
const walkPages = (dir) => {
  let pages = [];
  for (const f of readdirSync(dir, { withFileTypes: true })) {
    const p = join(dir, f.name);
    if (f.isDirectory()) pages = pages.concat(walkPages(p));
    else if (f.name.endsWith(".md") || f.name.endsWith(".mdx")) pages.push(p);
  }
  return pages;
};
for (const page of walkPages(docsDir)) {
  const text = readFileSync(page, "utf8");
  const rel = page.replace(docsDir, "");
  if (!text.startsWith("---")) failures.push(`${rel}: no frontmatter`);
  if (!/title:/m.test(text.slice(0, 400))) failures.push(`${rel}: no title`);
  todos += (text.match(/\bTODO\b/g) || []).length;
}

if (failures.length) {
  console.error(`validate: ${failures.length} failure(s)`);
  for (const f of failures) console.error(`  - ${f}`);
  process.exit(1);
}
console.log(`validate: ok — ${todos} TODO(s) flagged as warnings`);
