// Bundles the plugin into dist/main.js, with the WebAssembly core inlined,
// and copies manifest.json next to it. Run through `mise run plugin:build`.
import { copyFile, mkdir } from "node:fs/promises";

import { build } from "esbuild";

await mkdir("dist", { recursive: true });
await build({
  entryPoints: ["src/main.ts"],
  outfile: "dist/main.js",
  bundle: true,
  format: "cjs",
  platform: "browser",
  target: "es2022",
  minify: true,
  external: ["obsidian", "electron", "@codemirror/*", "@lezer/*"],
  loader: { ".wasm": "binary" },
  // wasm-bindgen's async loader mentions import.meta.url; the plugin uses
  // initSync with the inlined bytes and never calls it.
  logOverride: { "empty-import-meta": "silent" },
  logLevel: "info",
});
await copyFile("manifest.json", "dist/manifest.json");
