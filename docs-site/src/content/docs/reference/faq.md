---
title: FAQ
description: The short answers.
---

**Why loopback only?** The dashboard and the probe surface are owner-machine local; GitHub is the only transport.

**Can the agent ship without CI?** No. Every run opens a PR; CI is the independent check; the release gate proves full suites on the released tree.

**What stops the loop?** A closed issue stops the run; the cooldown and cap bound frequency; a genuinely external blocker stops the pipeline and says exactly what unblocks it.

**Who owns a page?** The page frontmatter names the owner. The delivery-quality loop flags stale pages.
