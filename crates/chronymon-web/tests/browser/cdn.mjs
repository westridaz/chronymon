// What the pages ask jsdelivr for, from node_modules at the versions
// they ask for, so the browser needs no network: uPlot, and for the
// globes globe.gl and three-globe's night Earth and countries.  Anything else off this
// host fails.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

// A package's directory: globe.gl's exports keep require.resolve from
// its package.json.
const packageDir = (name) => join(dirname(fileURLToPath(import.meta.url)), "node_modules", name);

// Each file served: the address the pages ask for, and where it is.
const CDN = [
  [/^https:\/\/cdn\.jsdelivr\.net\/npm\/uplot@1\.6\.32\/dist\/(.+)$/, (file) => join(packageDir("uplot"), "dist", file)],
  [/^https:\/\/cdn\.jsdelivr\.net\/npm\/globe\.gl@2\.46\.2\/dist\/(.+)$/, (file) => join(packageDir("globe.gl"), "dist", file)],
  [
    /^https:\/\/cdn\.jsdelivr\.net\/npm\/three-globe@2\.45\.7\/example\/(.+)$/,
    (file) => join(packageDir("three-globe"), "example", file),
  ],
];

const CONTENT_TYPES = {
  css: "text/css",
  js: "application/javascript",
  jpg: "image/jpeg",
  png: "image/png",
  geojson: "application/geo+json",
};

// Routed on the page's context, not the page: a globe's picture can
// still be loading when a test ends and its page's routes go, and once
// a context is routed, again is a no-op.
const routed = new WeakSet();

export async function routeCdn(page) {
  const context = page.context();
  if (routed.has(context)) return;
  routed.add(context);
  await context.route(/^https?:\/\/(?!127\.0\.0\.1)/, async (route) => {
    const url = route.request().url();
    for (const [pattern, path] of CDN) {
      const match = pattern.exec(url);
      if (!match) continue;
      const contentType = CONTENT_TYPES[match[1].split(".").pop()] ?? "application/octet-stream";
      // Answered after its page closed, which a test may have done.
      return route
        .fulfill({ body: readFileSync(path(match[1])), contentType, headers: { "access-control-allow-origin": "*" } })
        .catch(() => {});
    }
    return route.abort().catch(() => {});
  });
}
