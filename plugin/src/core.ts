// The Rust core (crates/core), compiled to WebAssembly by crates/wasm. The
// plugin hashes, normalizes paths, ignores files and merges text with the
// same code as the server and the desktop client.

import { initSync } from "../wasm/obsidian_agent_wasm.js";

export {
  conflictPath,
  contentHash,
  Ignore,
  isText,
  mergeText,
  normalizePath,
} from "../wasm/obsidian_agent_wasm.js";

let ready = false;

/** Instantiate the WebAssembly module. Safe to call more than once. */
export function initCore(module: BufferSource): void {
  if (ready) return;
  initSync({ module });
  ready = true;
}
