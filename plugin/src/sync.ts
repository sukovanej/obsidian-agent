// The sync engine, a port of crates/client/src/sync.rs. It reconciles one
// path at a time between the local vault, the last state both sides agreed
// on, and the server. Everything Obsidian-specific sits behind LocalVault,
// StateStore and BaseStore, so the tests run it against a real server.

import {
  conflictPath,
  contentHash,
  type Ignore,
  isText,
  mergeText,
  normalizePath,
} from "./core.ts";
import type { FileEntry, Remote } from "./remote.ts";

/** How many times to retry a push that keeps losing races. */
const MAX_ATTEMPTS = 4;

/** The device's files, addressed by their path in the vault as it is on disk. */
export interface LocalVault {
  list(): Promise<string[]>;
  /** `null` when there is no file at `path`. */
  read(path: string): Promise<Uint8Array | null>;
  write(path: string, bytes: Uint8Array): Promise<void>;
  remove(path: string): Promise<void>;
}

/** The last version both sides agreed on for one path. */
export interface Known {
  hash: string;
  rev: number;
}

export interface SyncState {
  /** Pass to `/api/changes?since=` next time. */
  cursor: number;
  /** Agreed live files, by protocol path. Deleted files have no entry. */
  files: Record<string, Known>;
  /** Fingerprint of the ignore rules at the last pull. */
  rules?: string;
}

export interface StateStore {
  load(): Promise<SyncState | null>;
  save(state: SyncState): Promise<void>;
}

/** Agreed contents of text files, by hash: the base of three-way merges. */
export interface BaseStore {
  get(hash: string): Promise<Uint8Array | null>;
  put(hash: string, bytes: Uint8Array): Promise<void>;
  remove(hash: string): Promise<void>;
}

export interface Logger {
  info(message: string): void;
  /** Something the user may want to know about, like a conflict copy. */
  warn(message: string): void;
}

export interface Stats {
  pushed: number;
  pulled: number;
  merged: number;
  conflicts: number;
}

export function emptyStats(): Stats {
  return { pushed: 0, pulled: 0, merged: 0, conflicts: 0 };
}

export function addStats(into: Stats, other: Stats): void {
  into.pushed += other.pushed;
  into.pulled += other.pulled;
  into.merged += other.merged;
  into.conflicts += other.conflicts;
}

export function isEmpty(stats: Stats): boolean {
  return stats.pushed + stats.pulled + stats.merged + stats.conflicts === 0;
}

export interface SyncerOptions {
  device: string;
  vault: LocalVault;
  remote: Remote;
  ignore: Ignore;
  state: StateStore;
  bases: BaseStore;
  log?: Logger;
  now?: () => Date;
}

const silent: Logger = { info: () => {}, warn: () => {} };
const strictUtf8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
const encoder = new TextEncoder();

export class Syncer {
  private readonly device: string;
  private readonly vault: LocalVault;
  private readonly remote: Remote;
  private readonly ignore: Ignore;
  private readonly store: StateStore;
  private readonly bases: BaseStore;
  private readonly log: Logger;
  private readonly now: () => Date;
  private state: SyncState = { cursor: 0, files: {} };
  /**
   * Protocol path to the path on disk. They differ when the disk holds a
   * file name in another Unicode form, which iOS and macOS can do.
   */
  private readonly onDisk = new Map<string, string>();
  private dirty = false;

  constructor(options: SyncerOptions) {
    this.device = options.device;
    this.vault = options.vault;
    this.remote = options.remote;
    this.ignore = options.ignore;
    this.store = options.state;
    this.bases = options.bases;
    this.log = options.log ?? silent;
    this.now = options.now ?? (() => new Date());
  }

  async init(): Promise<void> {
    this.state = (await this.store.load()) ?? { cursor: 0, files: {} };
  }

  /** Write the state out if it changed. */
  async save(): Promise<void> {
    if (!this.dirty) return;
    this.dirty = false;
    await this.store.save(this.state);
  }

  /**
   * Apply every server change since the stored cursor. After the ignore
   * rules change, start from revision 0 instead, so files the old rules
   * skipped come down too.
   */
  async pull(): Promise<Stats> {
    const stats = emptyStats();
    try {
      const rules = this.ignore.fingerprint;
      const catchUp = this.state.rules !== rules;
      const changes = await this.remote.changes(catchUp ? 0 : this.state.cursor);
      for (const entry of changes.entries) {
        if (protocolPath(entry.path) !== entry.path) {
          this.log.warn(`skipping a server path that isn't a valid vault path: ${entry.path}`);
          continue;
        }
        if (this.ignore.isIgnored(entry.path)) continue;
        // Already agreed on; a catch-up only needs what was skipped.
        if (catchUp && (this.state.files[entry.path]?.hash ?? null) === entry.hash) continue;
        // On failure the cursor stays put and the next pull retries.
        addStats(stats, await this.applyRemote(entry));
      }
      if (changes.cursor !== this.state.cursor) {
        this.state.cursor = changes.cursor;
        this.dirty = true;
      }
      if (catchUp) {
        this.state.rules = rules;
        this.dirty = true;
      }
    } finally {
      await this.save();
    }
    return stats;
  }

  /**
   * Compare the whole vault with the last agreed state and push whatever
   * changed while the plugin wasn't running.
   */
  async scan(): Promise<Stats> {
    const stats = emptyStats();
    try {
      this.onDisk.clear();
      const seen = new Set<string>();
      for (const raw of await this.vault.list()) {
        const path = protocolPath(raw);
        if (path === null) continue;
        this.onDisk.set(path, raw);
        if (!this.ignore.isIgnored(path)) seen.add(path);
      }
      for (const path of seen) addStats(stats, await this.syncPath(path));
      for (const path of Object.keys(this.state.files)) {
        if (!seen.has(path) && !this.ignore.isIgnored(path)) {
          addStats(stats, await this.syncPath(path));
        }
      }
    } finally {
      await this.save();
    }
    return stats;
  }

  /**
   * React to a change Obsidian reported at `raw`, which may be a file, a
   * folder, or something that no longer exists.
   */
  async syncLocal(raw: string): Promise<Stats> {
    const stats = emptyStats();
    const path = protocolPath(raw);
    if (path === null) return stats;
    try {
      this.onDisk.set(path, raw);
      addStats(stats, await this.syncPath(path));
      // A deleted or renamed folder may only report itself, not its files.
      const prefix = `${path}/`;
      for (const child of Object.keys(this.state.files)) {
        if (child.startsWith(prefix) && (await this.read(child)) === null) {
          addStats(stats, await this.syncPath(child));
        }
      }
    } finally {
      await this.save();
    }
    return stats;
  }

  /**
   * Sync the files under `folder`, given every path in it that exists on
   * this device. Known files missing from `present` count as deleted. For
   * folders Obsidian reports no events for, like CSS snippets.
   */
  async syncFolder(folder: string, present: string[]): Promise<Stats> {
    const stats = emptyStats();
    const prefix = `${folder}/`;
    const paths = new Set<string>();
    for (const raw of present) {
      const path = protocolPath(raw);
      if (path === null || !path.startsWith(prefix)) continue;
      this.onDisk.set(path, raw);
      paths.add(path);
    }
    for (const path of Object.keys(this.state.files)) {
      if (path.startsWith(prefix)) paths.add(path);
    }
    try {
      for (const path of paths) addStats(stats, await this.syncPath(path));
    } finally {
      await this.save();
    }
    return stats;
  }

  /** Push local edits to `path`, if it has any, and resolve conflicts. */
  async syncPath(path: string): Promise<Stats> {
    const stats = emptyStats();
    if (this.ignore.isIgnored(path)) return stats;
    for (let attempt = 0; attempt < MAX_ATTEMPTS; attempt++) {
      const local = await this.read(path);
      const localHash = local ? contentHash(local) : null;
      const knownHash = this.state.files[path]?.hash ?? null;
      if (localHash === knownHash) return stats;
      const result = local
        ? await this.remote.put(path, local, knownHash)
        : await this.remote.delete(path, knownHash);
      if (result.accepted) {
        await this.agree(path, result.entry.hash, result.entry.rev, local);
        this.log.info(`${local ? "pushed" : "deleted (pushed)"} ${path}`);
        stats.pushed++;
        return stats;
      }
      if (await this.resolve(path, local, knownHash, result.current, stats)) return stats;
    }
    throw new Error(`${path} kept changing on the server; will retry later`);
  }

  /**
   * Bring a server change down, unless the local copy has its own edits, in
   * which case push those and let conflict handling sort it out.
   */
  private async applyRemote(entry: FileEntry): Promise<Stats> {
    const path = entry.path;
    const local = await this.read(path);
    const localHash = local ? contentHash(local) : null;
    const knownHash = this.state.files[path]?.hash ?? null;

    if (localHash === entry.hash) {
      await this.agree(path, entry.hash, entry.rev, local);
      return emptyStats();
    }
    if (localHash !== knownHash) return this.syncPath(path);

    if (entry.hash === null) {
      await this.remove(path);
      await this.agree(path, null, entry.rev, null);
      this.log.info(`deleted (from server) ${path}`);
    } else {
      const fetched = await this.remote.fetch(path);
      // Deleted again since the change list was built; a later entry in the
      // same pull covers it.
      if (!fetched) return emptyStats();
      await this.write(path, fetched.bytes);
      await this.agree(path, fetched.hash, fetched.rev, fetched.bytes);
      this.log.info(`updated (from server) ${path}`);
    }
    return { ...emptyStats(), pulled: 1 };
  }

  /**
   * Handle a push the server refused. Returns true when `path` is settled,
   * false to retry the push.
   */
  private async resolve(
    path: string,
    ours: Uint8Array | null,
    knownHash: string | null,
    current: FileEntry,
    stats: Stats,
  ): Promise<boolean> {
    if (ours === null) {
      // We deleted, the server changed it. Keep the newer content.
      const theirs = current.hash !== null ? await this.remote.fetch(path) : null;
      if (theirs) {
        await this.write(path, theirs.bytes);
        await this.agree(path, theirs.hash, theirs.rev, theirs.bytes);
        this.log.info(`restored ${path}: changed on the server after a local delete`);
        stats.pulled++;
      } else {
        await this.agree(path, null, current.rev, null);
      }
      return true;
    }

    const theirs = current.hash !== null ? await this.remote.fetch(path) : null;
    if (!theirs) {
      // The server deleted it, we edited it. Push our copy as new.
      await this.agree(path, null, current.rev, null);
      return false;
    }

    // Try a three-way merge against the version both sides last agreed on.
    const base = knownHash !== null && isText(path) ? await this.bases.get(knownHash) : null;
    if (base) {
      const baseText = utf8(base);
      const oursText = utf8(ours);
      const theirsText = utf8(theirs.bytes);
      if (baseText !== null && oursText !== null && theirsText !== null) {
        const merged = mergeText(baseText, oursText, theirsText);
        if (merged !== undefined) {
          // Record the server's version as agreed, then write the merge
          // locally; the retry pushes it on top of theirs.
          await this.agree(path, theirs.hash, theirs.rev, theirs.bytes);
          await this.write(path, encoder.encode(merged));
          this.log.info(`merged local and server edits in ${path}`);
          stats.merged++;
          return false;
        }
      }
    }

    // No clean merge: keep both. The server's copy wins the original path,
    // ours moves to a conflict file, which then syncs as a new note.
    const parked = conflictPath(path, this.device, stamp(this.now()));
    await this.write(parked, ours);
    await this.write(path, theirs.bytes);
    await this.agree(path, theirs.hash, theirs.rev, theirs.bytes);
    this.log.warn(`conflicting edits in ${path}; your version is in ${parked}`);
    stats.conflicts++;
    addStats(stats, await this.syncPath(parked));
    return true;
  }

  private async agree(
    path: string,
    hash: string | null,
    rev: number,
    content: Uint8Array | null,
  ): Promise<void> {
    const old = this.state.files[path];
    if (hash === null) {
      delete this.state.files[path];
    } else {
      this.state.files[path] = { hash, rev };
      if (content && isText(path)) await this.bases.put(hash, content);
    }
    if (old && old.hash !== hash && !this.hashInUse(old.hash)) {
      await this.bases.remove(old.hash);
    }
    this.dirty = true;
  }

  private hashInUse(hash: string): boolean {
    return Object.values(this.state.files).some((known) => known.hash === hash);
  }

  private read(path: string): Promise<Uint8Array | null> {
    return this.vault.read(this.onDisk.get(path) ?? path);
  }

  private async write(path: string, bytes: Uint8Array): Promise<void> {
    const raw = this.onDisk.get(path) ?? path;
    await this.vault.write(raw, bytes);
    this.onDisk.set(path, raw);
  }

  private async remove(path: string): Promise<void> {
    await this.vault.remove(this.onDisk.get(path) ?? path);
    this.onDisk.delete(path);
  }
}

/** The protocol form of a path, or `null` if it can't be one. */
function protocolPath(raw: string): string | null {
  try {
    return normalizePath(raw);
  } catch {
    return null;
  }
}

function utf8(bytes: Uint8Array): string | null {
  try {
    return strictUtf8.decode(bytes);
  } catch {
    return null;
  }
}

/** Local time as `2026-12-18 0930`, for conflict file names. */
function stamp(date: Date): string {
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}${pad(date.getMinutes())}`;
}

/** Runs async jobs one at a time, in order, so sync steps never overlap. */
export class SerialQueue {
  private tail: Promise<unknown> = Promise.resolve();

  run<T>(job: () => Promise<T>): Promise<T> {
    const result = this.tail.then(job, job);
    this.tail = result.catch(() => {});
    return result;
  }
}
