# spiral-docs-site

The Spiral project's documentation site (docs-as-code, Astro + Starlight). Content is real, data-driven (YAML), schema-checked, guard-tested (navigation completeness + style purity) and validated per the methodology (`../docs-as-code-methodology.md`).

```bash
npm install
npm run validate  # data schemas + TODO warnings
npm test          # docs guards
npm run build     # static output in dist/
npm run preview   # serve the built site
```
