import { defineConfig } from "astro/config";
import starlight from "@astrojs/starlight";

// Navigation is config and a test guards it (methodology principle 5):
// docs-guards.mjs fails when a page file is missing from this sidebar.
export default defineConfig({
  // Served privately on the owner's machine — no canonical site URL, so the
  base: "/spiral",
  integrations: [
    starlight({
      title: "Spiral",
      favicon: "/favicon.png",
      description: "The loop engine's mission control — the software factory's documentation",
      social: {
        github: "https://github.com/masoudghanbarii/spiral",
      },
      sidebar: [
        "features",
        "board",
        "jira",
        {
          label: "Factory",
          items: [
            "factory/overview",
            "factory/crates",
            "factory/modes",
            "factory/traces",
            "factory/targets",
            "factory/delivery-quality",
          ],
        },
        {
          label: "Daemon",
          items: [
            "daemon/intake",
            "daemon/lifecycle",
            "daemon/runner",
          ],
        },
        {
          label: "Guides",
          items: [
            "guides/dashboard",
            "guides/docs-site",
            "guides/cutover",
            "guides/contributing",
          ],
        },
        {
          label: "Reference",
          items: ["reference/glossary", "reference/faq"],
        },
      ],
      customCss: ["./src/styles/custom.css"],
    }),
  ],
});
