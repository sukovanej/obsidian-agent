// Loads dist/main.js the way Obsidian does, a CommonJS module that requires
// "obsidian", against a stub of that API. Catches bundling mistakes, like a
// WebAssembly module that doesn't load from the inlined bytes.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

class Stub {}

class Plugin {
  readonly app: unknown;
  readonly manifest = { dir: ".obsidian/plugins/obsidian-agent" };
  readonly calls: string[] = [];

  constructor(app: unknown) {
    this.app = app;
  }

  async loadData(): Promise<unknown> {
    return null;
  }

  addSettingTab(): void {
    this.calls.push("settings");
  }

  addStatusBarItem(): { setText(text: string): void } {
    return { setText: () => {} };
  }

  addRibbonIcon(): void {
    this.calls.push("ribbon");
  }

  addCommand(command: { id: string }): void {
    this.calls.push(`command:${command.id}`);
  }
}

const obsidian = {
  Notice: Stub,
  Platform: { isIosApp: true, isAndroidApp: false },
  Plugin,
  PluginSettingTab: Stub,
  Setting: Stub,
  TFolder: Stub,
  TFile: Stub,
  requestUrl: () => {
    throw new Error("no network in this test");
  },
};

test("the bundle loads, instantiates its WebAssembly and registers its UI", async () => {
  const code = readFileSync(join(import.meta.dirname, "..", "dist", "main.js"), "utf8");
  const module = { exports: {} as Record<string, unknown> };
  const require = (name: string) => {
    if (name === "obsidian") return obsidian;
    throw new Error(`the bundle requires ${name}, which Obsidian doesn't provide`);
  };
  runInNewContext(code, {
    module,
    exports: module.exports,
    require,
    TextDecoder,
    TextEncoder,
    WebAssembly,
    console,
  });

  const PluginClass = module.exports.default as new (
    app: unknown,
  ) => Plugin & {
    onload(): Promise<void>;
    device: string;
  };
  let layoutReady = false;
  const app = {
    loadLocalStorage: () => null,
    saveLocalStorage: () => {},
    workspace: {
      onLayoutReady: () => {
        layoutReady = true;
      },
    },
  };
  const plugin = new PluginClass(app);
  await plugin.onload();

  assert.deepEqual(plugin.calls, ["settings", "ribbon", "command:sync-now"]);
  assert.equal(plugin.device, "iphone");
  assert.ok(layoutReady);
});
