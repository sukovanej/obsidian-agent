// Obsidian plugin entry point: settings, vault events, timers and status.

import {
  type App,
  Notice,
  Platform,
  Plugin,
  PluginSettingTab,
  Setting,
  type TAbstractFile,
  TFolder,
} from "obsidian";

import wasm from "../wasm/obsidian_agent_wasm_bg.wasm";
import { Ignore, initCore } from "./core.ts";
import {
  AdapterBaseStore,
  LocalStorageState,
  ObsidianVault,
  obsidianHttp,
  SNIPPETS_DIR,
} from "./obsidian-io.ts";
import { HttpError, Remote } from "./remote.ts";
import { addStats, emptyStats, isEmpty, SerialQueue, type Stats, Syncer } from "./sync.ts";

interface Settings {
  serverUrl: string;
  apiKey: string;
  /** Seconds between checks for server changes while Obsidian is open. */
  pollSeconds: number;
  onlyFolders: string;
  ignorePatterns: string;
}

const DEFAULTS: Settings = {
  serverUrl: "",
  apiKey: "",
  pollSeconds: 10,
  onlyFolders: "",
  ignorePatterns: "",
};

/** Wait this long after the last edit to a file before pushing it. */
const PUSH_DELAY_MS = 1500;
const DEVICE_KEY = "obsidian-agent-device";
const STATE_KEY = "obsidian-agent-state";
/** Wait this long after the last snippet change before reloading CSS. */
const SNIPPET_RELOAD_DELAY_MS = 300;

/** The undocumented part of Obsidian that manages CSS snippets. */
interface CustomCss {
  readSnippets?(): unknown;
  requestLoadSnippets?(): unknown;
}

export default class ObsidianAgentPlugin extends Plugin {
  override settings: Settings = { ...DEFAULTS };
  syncStatus = "Not configured";
  lastError = "";
  private syncer: Syncer | null = null;
  private vault: ObsidianVault | null = null;
  private ignore: Ignore | null = null;
  private readonly queue = new SerialQueue();
  private readonly pending = new Map<string, number>();
  private pollTimer: number | null = null;
  private statusBar: HTMLElement | null = null;
  private pulling = false;
  private snippetReload: number | null = null;

  override async onload(): Promise<void> {
    initCore(new Uint8Array(wasm));
    this.settings = { ...DEFAULTS, ...((await this.loadData()) as Partial<Settings> | null) };
    this.addSettingTab(new SettingsTab(this.app, this));
    this.statusBar = this.addStatusBarItem();
    this.addRibbonIcon("refresh-cw", "Sync with obsidian-agent", () => this.syncNow());
    this.addCommand({ id: "sync-now", name: "Sync now", callback: () => this.syncNow() });
    this.app.workspace.onLayoutReady(() => {
      this.watchVault();
      void this.restart();
    });
  }

  override onunload(): void {
    this.stopTimers();
    if (this.snippetReload !== null) window.clearTimeout(this.snippetReload);
    this.ignore?.free();
  }

  get device(): string {
    const stored: unknown = this.app.loadLocalStorage(DEVICE_KEY);
    if (typeof stored === "string" && stored.trim()) return stored.trim();
    return Platform.isIosApp ? "iphone" : Platform.isAndroidApp ? "android" : "desktop";
  }

  set device(name: string) {
    this.app.saveLocalStorage(DEVICE_KEY, name.trim() || null);
  }

  get configured(): boolean {
    return this.settings.serverUrl.trim() !== "" && this.settings.apiKey.trim() !== "";
  }

  async saveSettings(): Promise<void> {
    await this.saveData(this.settings);
  }

  /** Rebuild the engine from the current settings and run a full sync. */
  async restart(): Promise<void> {
    this.stopTimers();
    this.syncer = null;
    this.vault = null;
    this.ignore?.free();
    this.ignore = null;
    if (!this.configured) {
      this.setStatus("Not configured");
      return;
    }
    // The core rules skip `.obsidian/` but CSS snippets. A renamed config
    // folder stays local entirely; its snippets sync as `.obsidian/snippets/`.
    const configDir = this.app.vault.configDir;
    const patterns = splitList(this.settings.ignorePatterns);
    if (configDir !== ".obsidian") patterns.push(`${configDir}/**`);
    try {
      this.ignore = new Ignore(false, patterns, splitList(this.settings.onlyFolders));
    } catch (e) {
      this.fail(e);
      return;
    }
    const device = this.device;
    const vault = new ObsidianVault(this.app, () => this.reloadSnippets());
    const syncer = new Syncer({
      device,
      vault,
      remote: new Remote(this.settings.serverUrl, this.settings.apiKey, device, obsidianHttp),
      ignore: this.ignore,
      state: new LocalStorageState(this.app, STATE_KEY),
      bases: new AdapterBaseStore(this.app.vault.adapter, `${this.manifest.dir}/bases`),
      log: {
        info: (message) => console.debug(`obsidian-agent: ${message}`),
        warn: (message) => {
          console.warn(`obsidian-agent: ${message}`);
          new Notice(`obsidian-agent: ${message}`, 10_000);
        },
      },
    });
    await syncer.init();
    this.syncer = syncer;
    this.vault = vault;
    await this.fullSync(false);
    this.startTimers();
  }

  /** Pull, then push everything that changed locally, then pull again. */
  async fullSync(announce: boolean): Promise<void> {
    const syncer = this.syncer;
    if (!syncer) {
      if (announce) new Notice("obsidian-agent: set the server URL and API key first");
      return;
    }
    this.setStatus("Syncing…");
    try {
      const stats = await this.queue.run(async () => {
        const total = emptyStats();
        addStats(total, await syncer.pull());
        addStats(total, await syncer.scan());
        addStats(total, await syncer.pull());
        return total;
      });
      this.succeed(stats);
      if (announce) new Notice(`obsidian-agent: ${describe(stats)}`);
    } catch (e) {
      this.fail(e);
    }
  }

  syncNow(): void {
    void this.fullSync(true);
  }

  /** Forget what this device last agreed with the server. */
  async resetState(): Promise<void> {
    await this.queue.run(async () => new LocalStorageState(this.app, STATE_KEY).clear());
    await this.restart();
  }

  private watchVault(): void {
    const schedule = (file: TAbstractFile) => this.schedule(file);
    this.registerEvent(this.app.vault.on("create", schedule));
    this.registerEvent(this.app.vault.on("modify", schedule));
    this.registerEvent(this.app.vault.on("delete", schedule));
    this.registerEvent(
      this.app.vault.on("rename", (file, oldPath) => {
        this.schedulePath(oldPath);
        this.schedule(file);
      }),
    );
    this.registerDomEvent(document, "visibilitychange", () => {
      if (document.visibilityState === "visible") void this.poll();
    });
  }

  private schedule(file: TAbstractFile): void {
    if (file instanceof TFolder) {
      for (const child of file.children) this.schedule(child);
    }
    this.schedulePath(file.path);
  }

  private schedulePath(path: string): void {
    const syncer = this.syncer;
    if (!syncer) return;
    const waiting = this.pending.get(path);
    if (waiting !== undefined) window.clearTimeout(waiting);
    this.pending.set(
      path,
      window.setTimeout(() => {
        this.pending.delete(path);
        this.queue
          .run(() => syncer.syncLocal(path))
          .then(
            (stats) => this.succeed(stats),
            (e: unknown) => this.fail(e),
          );
      }, PUSH_DELAY_MS),
    );
  }

  private async poll(): Promise<void> {
    const syncer = this.syncer;
    const vault = this.vault;
    if (!syncer || !vault || this.pulling || document.visibilityState !== "visible") return;
    this.pulling = true;
    try {
      const stats = await this.queue.run(async () => {
        const total = await syncer.pull();
        // Obsidian reports no events for the config folder, so look for
        // snippet edits and deletes on every poll.
        addStats(total, await syncer.syncFolder(SNIPPETS_DIR, await vault.listSnippets()));
        return total;
      });
      this.succeed(stats);
    } catch (e) {
      this.fail(e);
    } finally {
      this.pulling = false;
    }
  }

  /** Show synced snippets under Appearance and apply the enabled ones. */
  private reloadSnippets(): void {
    if (this.snippetReload !== null) window.clearTimeout(this.snippetReload);
    this.snippetReload = window.setTimeout(() => {
      this.snippetReload = null;
      const css = (this.app as App & { customCss?: CustomCss }).customCss;
      void (async () => {
        await css?.readSnippets?.();
        await css?.requestLoadSnippets?.();
      })().catch((e: unknown) => console.warn("obsidian-agent: couldn't reload CSS snippets", e));
    }, SNIPPET_RELOAD_DELAY_MS);
  }

  private startTimers(): void {
    const seconds = Math.max(2, this.settings.pollSeconds || DEFAULTS.pollSeconds);
    this.pollTimer = window.setInterval(() => void this.poll(), seconds * 1000);
  }

  private stopTimers(): void {
    if (this.pollTimer !== null) window.clearInterval(this.pollTimer);
    this.pollTimer = null;
    for (const timer of this.pending.values()) window.clearTimeout(timer);
    this.pending.clear();
  }

  private succeed(stats: Stats): void {
    this.lastError = "";
    const time = new Date().toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
    this.setStatus(isEmpty(stats) ? `Synced ${time}` : `Synced ${time}: ${describe(stats)}`);
  }

  private fail(e: unknown): void {
    const message = e instanceof Error ? e.message : String(e);
    const offline =
      !(e instanceof HttpError) && /network|fetch|connect|timed? ?out|offline/i.test(message);
    this.setStatus(offline ? "Offline, will retry" : `Error: ${message}`);
    // Tell the user once per distinct problem, not on every poll.
    if (!offline && message !== this.lastError) {
      new Notice(`obsidian-agent: ${message}`, 10_000);
    }
    this.lastError = message;
    console.error("obsidian-agent:", e);
  }

  private setStatus(status: string): void {
    this.syncStatus = status;
    this.statusBar?.setText(`obsidian-agent: ${status}`);
  }
}

function splitList(value: string): string[] {
  return value
    .split(/[\n,]/)
    .map((item) => item.trim())
    .filter((item) => item !== "");
}

function describe(stats: Stats): string {
  if (isEmpty(stats)) return "up to date";
  const parts: string[] = [];
  if (stats.pulled) parts.push(`${stats.pulled} down`);
  if (stats.pushed) parts.push(`${stats.pushed} up`);
  if (stats.merged) parts.push(`${stats.merged} merged`);
  if (stats.conflicts) parts.push(`${stats.conflicts} conflict copies`);
  return parts.join(", ");
}

class SettingsTab extends PluginSettingTab {
  private readonly plugin: ObsidianAgentPlugin;

  constructor(app: App, plugin: ObsidianAgentPlugin) {
    super(app, plugin);
    this.plugin = plugin;
  }

  override display(): void {
    const { containerEl } = this;
    const plugin = this.plugin;
    containerEl.empty();

    new Setting(containerEl).setName("Status").setDesc(plugin.syncStatus);

    new Setting(containerEl)
      .setName("Server URL")
      .setDesc("For example https://obsidian.example.com")
      .addText((text) =>
        text
          .setPlaceholder("https://")
          .setValue(plugin.settings.serverUrl)
          .onChange(async (value) => {
            plugin.settings.serverUrl = value.trim();
            await plugin.saveSettings();
          }),
      );

    new Setting(containerEl)
      .setName("Sync API key")
      .setDesc(
        "OA_SYNC_API_KEY from the server, not the MCP key. Stored in this plugin's data.json.",
      )
      .addText((text) => {
        text.inputEl.type = "password";
        text.setValue(plugin.settings.apiKey).onChange(async (value) => {
          plugin.settings.apiKey = value.trim();
          await plugin.saveSettings();
        });
      });

    new Setting(containerEl)
      .setName("Device name")
      .setDesc(
        "Shown in the server's change log and in conflict file names. Kept on this device only.",
      )
      .addText((text) =>
        text.setValue(plugin.device).onChange((value) => {
          plugin.device = value;
        }),
      );

    new Setting(containerEl)
      .setName("Check for changes every")
      .setDesc("Seconds, while Obsidian is open.")
      .addText((text) =>
        text.setValue(String(plugin.settings.pollSeconds)).onChange(async (value) => {
          const seconds = Number.parseInt(value, 10);
          if (Number.isFinite(seconds) && seconds >= 2) {
            plugin.settings.pollSeconds = seconds;
            await plugin.saveSettings();
          }
        }),
      );

    new Setting(containerEl)
      .setName("Only sync these folders")
      .setDesc("One per line. Empty syncs the whole vault.")
      .addTextArea((text) =>
        text.setValue(plugin.settings.onlyFolders).onChange(async (value) => {
          plugin.settings.onlyFolders = value;
          await plugin.saveSettings();
        }),
      );

    new Setting(containerEl)
      .setName("Ignore")
      .setDesc("Extra glob patterns, one per line, for example Private/**")
      .addTextArea((text) =>
        text.setValue(plugin.settings.ignorePatterns).onChange(async (value) => {
          plugin.settings.ignorePatterns = value;
          await plugin.saveSettings();
        }),
      );

    new Setting(containerEl)
      .setName("Apply and sync")
      .setDesc("Use after changing the settings above.")
      .addButton((button) =>
        button
          .setButtonText("Apply and sync")
          .setCta()
          .onClick(async () => {
            await plugin.restart();
            this.display();
          }),
      );

    new Setting(containerEl)
      .setName("Reset sync state")
      .setDesc(
        "Forget what this device last agreed with the server, then sync again. Files that differ from the server become conflict copies; nothing is deleted.",
      )
      .addButton((button) =>
        button.setButtonText("Reset").onClick(async () => {
          await plugin.resetState();
          this.display();
        }),
      );
  }
}
