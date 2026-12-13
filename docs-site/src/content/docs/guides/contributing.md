---
title: Contributing
description: Edit a page, add a page, add structured data, preview locally.
---

## Edit a page

Pages live in `docs-site/src/content/docs/<area>/`. Frontmatter carries `title` and `description`; the first line must not repeat a `#` heading.

## Add a page

1. Pick the area folder — the path becomes the URL
2. Frontmatter (`title`, `description`, `owner`)
3. Register the page in the sidebar (astro.config.mjs)
4. Add redirects for old addresses
5. `npm run validate && npm test && npm run build`

## Add structured data

Reusable facts go in `src/data/<collection>/<id>.yaml` against a zod schema in `src/lib/schemas.ts`. `npm run validate` passes or fails the PR.

## Preview

`npm run dev` for live reload, `npm run preview` for the built site.

## Agent rules

Read [`AGENTS.md`](https://github.com/masoudghanbarii/spiral/blob/master/docs-site/AGENTS.md) first — the same rules apply to AI agents and humans.
