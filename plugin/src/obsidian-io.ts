// The Obsidian side of the sync engine's interfaces.

import { type App, type DataAdapter, requestUrl, TFile, TFolder } from "obsidian";

import type { Http } from "./remote.ts";
import type { BaseStore, LocalVault, StateStore, SyncState } from "./sync.ts";

/** HTTP through Obsidian's requestUrl, which works on iOS and skips CORS. */
export const obsidianHttp: Http = async (request) => {
  const params: Parameters<typeof requestUrl>[0] = {
    url: request.url,
    method: request.method,
    headers: request.headers,
    throw: false,
  };
  if (request.body) params.body = request.body;
  const contentType = request.headers["content-type"];
  if (contentType) params.contentType = contentType;
  const response = await requestUrl(params);
  return { status: response.status, headers: response.headers, body: response.arrayBuffer };
};

/** CSS snippets as the protocol names them, whatever this device's config folder is called. */
export const SNIPPETS_DIR = ".obsidian/snippets";

/**
 * Files through Obsidian's vault API, so open editors, links and search see
 * synced changes at once.
 *
 * The vault API never shows the config folder, so CSS snippets go through
 * the adapter instead, mapped from `.obsidian/snippets/` to this device's
 * config folder.
 */
export class ObsidianVault implements LocalVault {
  private readonly app: App;
  private readonly onSnippetChange: () => void;

  constructor(app: App, onSnippetChange: () => void = () => {}) {
    this.app = app;
    this.onSnippetChange = onSnippetChange;
  }

  async list(): Promise<string[]> {
    const notes = this.app.vault.getFiles().map((file) => file.path);
    return [...notes, ...(await this.listSnippets())];
  }

  /** The CSS snippets on this device, as protocol paths. */
  async listSnippets(): Promise<string[]> {
    const adapter = this.app.vault.adapter;
    const dir = this.snippetsDir;
    if ((await adapter.stat(dir))?.type !== "folder") return [];
    const { files } = await adapter.list(dir);
    return files
      .map((file) => `${SNIPPETS_DIR}/${file.slice(file.lastIndexOf("/") + 1)}`)
      .filter((path) => path.toLowerCase().endsWith(".css"));
  }

  async read(path: string): Promise<Uint8Array | null> {
    const snippet = this.snippetFile(path);
    if (snippet !== null) {
      const adapter = this.app.vault.adapter;
      if ((await adapter.stat(snippet))?.type !== "file") return null;
      return new Uint8Array(await adapter.readBinary(snippet));
    }
    const file = this.app.vault.getAbstractFileByPath(path);
    if (!(file instanceof TFile)) return null;
    return new Uint8Array(await this.app.vault.readBinary(file));
  }

  async write(path: string, bytes: Uint8Array): Promise<void> {
    const data = new Uint8Array(bytes).buffer;
    const snippet = this.snippetFile(path);
    if (snippet !== null) {
      const adapter = this.app.vault.adapter;
      if (!(await adapter.exists(this.snippetsDir))) await adapter.mkdir(this.snippetsDir);
      await adapter.writeBinary(snippet, data);
      this.onSnippetChange();
      return;
    }
    const existing = this.app.vault.getAbstractFileByPath(path);
    if (existing instanceof TFile) {
      await this.app.vault.modifyBinary(existing, data);
      return;
    }
    if (existing) throw new Error(`can't write ${path}: a folder has that name`);
    await this.ensureFolder(parentOf(path));
    await this.app.vault.createBinary(path, data);
  }

  async remove(path: string): Promise<void> {
    const snippet = this.snippetFile(path);
    if (snippet !== null) {
      const adapter = this.app.vault.adapter;
      if ((await adapter.stat(snippet))?.type !== "file") return;
      // The "deleted files" setting, which trashFile honors for notes.
      const vault = this.app.vault as { getConfig?(key: string): unknown };
      const option = vault.getConfig?.("trashOption");
      if (option === "none") await adapter.remove(snippet);
      else if (option === "local") await adapter.trashLocal(snippet);
      else if (!(await adapter.trashSystem(snippet))) await adapter.trashLocal(snippet);
      this.onSnippetChange();
      return;
    }
    const file = this.app.vault.getAbstractFileByPath(path);
    if (!(file instanceof TFile)) return;
    let folder = file.parent;
    // Honors the user's "deleted files" setting: system trash, .trash or gone.
    await this.app.fileManager.trashFile(file);
    while (folder && !folder.isRoot() && folder.children.length === 0) {
      const parent = folder.parent;
      await this.app.vault.delete(folder);
      folder = parent;
    }
  }

  private get snippetsDir(): string {
    return `${this.app.vault.configDir}/snippets`;
  }

  /** Where a snippet path lives on this device, or `null` for any other path. */
  private snippetFile(path: string): string | null {
    if (!path.startsWith(`${SNIPPETS_DIR}/`)) return null;
    const name = path.slice(SNIPPETS_DIR.length + 1);
    if (name === "" || name.includes("/")) return null;
    return `${this.snippetsDir}/${name}`;
  }

  private async ensureFolder(path: string): Promise<void> {
    if (path === "") return;
    const existing = this.app.vault.getAbstractFileByPath(path);
    if (existing instanceof TFolder) return;
    if (existing) throw new Error(`can't create folder ${path}: a file has that name`);
    await this.ensureFolder(parentOf(path));
    await this.app.vault.createFolder(path);
  }
}

function parentOf(path: string): string {
  const slash = path.lastIndexOf("/");
  return slash === -1 ? "" : path.slice(0, slash);
}

/**
 * Sync state in Obsidian's per-device local storage, not in the vault: if
 * the vault folder is ever shared by another sync tool, each device must
 * still keep its own view.
 */
export class LocalStorageState implements StateStore {
  private readonly app: App;
  private readonly key: string;

  constructor(app: App, key: string) {
    this.app = app;
    this.key = key;
  }

  async load(): Promise<SyncState | null> {
    const value: unknown = this.app.loadLocalStorage(this.key);
    if (typeof value !== "string") return null;
    return JSON.parse(value) as SyncState;
  }

  async save(state: SyncState): Promise<void> {
    this.app.saveLocalStorage(this.key, JSON.stringify(state));
  }

  clear(): void {
    this.app.saveLocalStorage(this.key, null);
  }
}

const HASH = /^[0-9a-f]{64}$/;

/** Merge bases as files in the plugin folder, named by hash. */
export class AdapterBaseStore implements BaseStore {
  private readonly adapter: DataAdapter;
  private readonly dir: string;

  constructor(adapter: DataAdapter, dir: string) {
    this.adapter = adapter;
    this.dir = dir;
  }

  async get(hash: string): Promise<Uint8Array | null> {
    const file = this.file(hash);
    if (!(await this.adapter.exists(file))) return null;
    return new Uint8Array(await this.adapter.readBinary(file));
  }

  async put(hash: string, bytes: Uint8Array): Promise<void> {
    const file = this.file(hash);
    if (await this.adapter.exists(file)) return;
    if (!(await this.adapter.exists(this.dir))) await this.adapter.mkdir(this.dir);
    await this.adapter.writeBinary(file, new Uint8Array(bytes).buffer);
  }

  async remove(hash: string): Promise<void> {
    const file = this.file(hash);
    if (await this.adapter.exists(file)) await this.adapter.remove(file);
  }

  private file(hash: string): string {
    if (!HASH.test(hash)) throw new Error(`not a content hash: ${hash}`);
    return `${this.dir}/${hash}`;
  }
}
