// Test helpers: a real obsidian-agent server, in-memory vaults and devices.

import { type ChildProcess, spawn } from "node:child_process";
import { readFileSync } from "node:fs";
import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { Ignore, initCore } from "../src/core.ts";
import { type Http, Remote } from "../src/remote.ts";
import {
  addStats,
  type BaseStore,
  emptyStats,
  type LocalVault,
  type StateStore,
  type Stats,
  Syncer,
  type SyncState,
} from "../src/sync.ts";

const root = join(import.meta.dirname, "..", "..");
export const BIN = join(root, "target", "debug", "obsidian-agent");
export const SYNC_KEY = "plugin-test-sync-key-0123456789abcdef0123456789";
const MCP_KEY = "plugin-test-mcp-key-0123456789abcdef01234567890";

initCore(readFileSync(join(root, "plugin", "wasm", "obsidian_agent_wasm_bg.wasm")));

export interface TestServer {
  url: string;
  dataDir: string;
  stop(): Promise<void>;
}

export async function startServer(): Promise<TestServer> {
  const port = await freePort();
  const dataDir = await mkdtemp(join(tmpdir(), "oa-plugin-server-"));
  const child: ChildProcess = spawn(
    BIN,
    ["server", "--data-dir", dataDir, "--listen", `127.0.0.1:${port}`],
    {
      env: { ...process.env, OA_SYNC_API_KEY: SYNC_KEY, OA_MCP_API_KEY: MCP_KEY, RUST_LOG: "warn" },
      stdio: ["ignore", "ignore", "inherit"],
    },
  );
  const url = `http://127.0.0.1:${port}`;
  const deadline = Date.now() + 10_000;
  for (;;) {
    try {
      if ((await fetch(`${url}/health`)).ok) break;
    } catch {
      // not listening yet
    }
    if (Date.now() > deadline) {
      child.kill();
      throw new Error(
        `server at ${url} did not start; build it with cargo build -p obsidian-agent`,
      );
    }
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  return {
    url,
    dataDir,
    async stop() {
      const exited = new Promise((resolve) => child.once("exit", resolve));
      child.kill();
      await exited;
      await rm(dataDir, { recursive: true, force: true });
    },
  };
}

function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = createServer();
    server.unref();
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => {
        if (address && typeof address === "object") resolve(address.port);
        else reject(new Error("no port"));
      });
    });
  });
}

/** HTTP through fetch, standing in for Obsidian's requestUrl. */
export const fetchHttp: Http = async (request) => {
  const init: RequestInit = { method: request.method, headers: request.headers };
  if (request.body) init.body = request.body;
  const response = await fetch(request.url, init);
  const headers: Record<string, string> = {};
  response.headers.forEach((value, key) => {
    headers[key] = value;
  });
  return { status: response.status, headers, body: await response.arrayBuffer() };
};

const encoder = new TextEncoder();
const decoder = new TextDecoder();

export class MemoryVault implements LocalVault {
  readonly files = new Map<string, Uint8Array>();

  async list(): Promise<string[]> {
    return [...this.files.keys()];
  }

  async read(path: string): Promise<Uint8Array | null> {
    return this.files.get(path) ?? null;
  }

  async write(path: string, bytes: Uint8Array): Promise<void> {
    this.files.set(path, new Uint8Array(bytes));
  }

  async remove(path: string): Promise<void> {
    this.files.delete(path);
  }

  set(path: string, text: string): void {
    this.files.set(path, encoder.encode(text));
  }

  text(path: string): string | undefined {
    const bytes = this.files.get(path);
    return bytes && decoder.decode(bytes);
  }

  paths(): string[] {
    return [...this.files.keys()].sort();
  }
}

export class MemoryState implements StateStore {
  saved: SyncState | null = null;

  async load(): Promise<SyncState | null> {
    return this.saved && structuredClone(this.saved);
  }

  async save(state: SyncState): Promise<void> {
    this.saved = structuredClone(state);
  }
}

export class MemoryBases implements BaseStore {
  readonly bases = new Map<string, Uint8Array>();

  async get(hash: string): Promise<Uint8Array | null> {
    return this.bases.get(hash) ?? null;
  }

  async put(hash: string, bytes: Uint8Array): Promise<void> {
    this.bases.set(hash, new Uint8Array(bytes));
  }

  async remove(hash: string): Promise<void> {
    this.bases.delete(hash);
  }
}

export interface Device {
  name: string;
  vault: MemoryVault;
  state: MemoryState;
  bases: MemoryBases;
  syncer: Syncer;
  warnings: string[];
  /** What the plugin does on start and on "Sync now". */
  sync(): Promise<Stats>;
}

export async function device(
  server: TestServer,
  name: string,
  options: { vault?: MemoryVault; state?: MemoryState; bases?: MemoryBases; ignore?: Ignore } = {},
): Promise<Device> {
  const vault = options.vault ?? new MemoryVault();
  const state = options.state ?? new MemoryState();
  const bases = options.bases ?? new MemoryBases();
  const warnings: string[] = [];
  const syncer = new Syncer({
    device: name,
    vault,
    remote: new Remote(server.url, SYNC_KEY, name, fetchHttp),
    ignore: options.ignore ?? new Ignore(false, [], []),
    state,
    bases,
    log: { info: () => {}, warn: (message) => warnings.push(message) },
    now: () => new Date(2026, 11, 18, 9, 30),
  });
  await syncer.init();
  return {
    name,
    vault,
    state,
    bases,
    syncer,
    warnings,
    async sync() {
      const stats = emptyStats();
      addStats(stats, await syncer.pull());
      addStats(stats, await syncer.scan());
      addStats(stats, await syncer.pull());
      return stats;
    },
  };
}
