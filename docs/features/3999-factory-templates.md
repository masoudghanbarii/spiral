---
issue: 3999
pr: 4355
area: factory
status: shipped
date: 2026-12-26
---
# Lines a project can start from

- **Factory templates** in the sidebar opens a gallery: Standard ship, Docs, Release and
  Blank are shared, and each card shows its line in a few words.
- **Use in <project>** puts the template on the project's canvas. Nothing is saved until
  you save, and Undo brings the line back that was there.
- **Save as template** keeps the project's line as `templates/<name>.yaml` in the Spiral
  home, for every project. One that is there already is never written over, and a line
  that cannot run is not kept.

**Kite:** no frame shows a gallery. The cards take their sizes from "Project - Factory
overview" (`f3132956-835b-482b-acf1-7e5035b24215`), which names the four templates.
