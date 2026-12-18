// Client for the server's sync API. See crates/core/src/protocol.rs for the
// wire format. HTTP goes through an injected function: Obsidian's requestUrl
// in the app (it works on iOS and skips CORS), fetch in the tests.

import { contentHash } from "./core.ts";

/** The server's view of one path at one revision. */
export interface FileEntry {
  path: string;
  /** `null` means the file is deleted. */
  hash: string | null;
  rev: number;
  size: number;
  device: string;
  modified: number;
}

export interface ChangesResponse {
  entries: FileEntry[];
  cursor: number;
}

export interface HttpRequest {
  url: string;
  method: "GET" | "PUT" | "DELETE";
  headers: Record<string, string>;
  body?: ArrayBuffer;
}

export interface HttpResponse {
  status: number;
  headers: Record<string, string>;
  body: ArrayBuffer;
}

export type Http = (request: HttpRequest) => Promise<HttpResponse>;

export type PushResult =
  | { accepted: true; entry: FileEntry }
  /** The server holds something other than our base. */
  | { accepted: false; current: FileEntry };

export interface Fetched {
  bytes: Uint8Array;
  hash: string;
  rev: number;
}

export class HttpError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = "HttpError";
    this.status = status;
  }
}

const decoder = new TextDecoder();

export class Remote {
  private readonly base: string;
  private readonly apiKey: string;
  private readonly device: string;
  private readonly http: Http;

  constructor(serverUrl: string, apiKey: string, device: string, http: Http) {
    this.base = serverUrl.trim().replace(/\/+$/, "");
    this.apiKey = apiKey.trim();
    this.device = device;
    this.http = http;
  }

  async changes(since: number): Promise<ChangesResponse> {
    const response = await this.send("GET", `${this.base}/api/changes?since=${since}`);
    expectOk(response, "listing changes");
    return JSON.parse(decoder.decode(response.body)) as ChangesResponse;
  }

  /** Download a live file. `null` if the server has no such file. */
  async fetch(path: string): Promise<Fetched | null> {
    const response = await this.send("GET", this.fileUrl(path));
    if (response.status === 404) return null;
    expectOk(response, `downloading ${path}`);
    const bytes = new Uint8Array(response.body);
    const hash = contentHash(bytes);
    const claimed = header(response, "x-oa-hash");
    if (claimed && claimed !== hash) {
      throw new Error(`download of ${path} is corrupt: expected ${claimed}, got ${hash}`);
    }
    return { bytes, hash, rev: Number(header(response, "x-oa-rev") ?? 0) };
  }

  /** Upload `bytes`, if the server still holds `base` (`null`: nothing). */
  async put(path: string, bytes: Uint8Array, base: string | null): Promise<PushResult> {
    const response = await this.send("PUT", this.fileUrl(path), {
      headers: { "x-oa-base": base ?? "absent", "content-type": "application/octet-stream" },
      body: new Uint8Array(bytes).buffer,
    });
    return pushResult(response, path);
  }

  async delete(path: string, base: string | null): Promise<PushResult> {
    const response = await this.send("DELETE", this.fileUrl(path), {
      headers: { "x-oa-base": base ?? "absent" },
    });
    return pushResult(response, path);
  }

  private fileUrl(path: string): string {
    return `${this.base}/api/files/${path.split("/").map(encodeURIComponent).join("/")}`;
  }

  private send(
    method: HttpRequest["method"],
    url: string,
    extra: { headers?: Record<string, string>; body?: ArrayBuffer } = {},
  ): Promise<HttpResponse> {
    const request: HttpRequest = {
      url,
      method,
      headers: {
        authorization: `Bearer ${this.apiKey}`,
        "x-oa-device": this.device,
        ...extra.headers,
      },
    };
    if (extra.body) request.body = extra.body;
    return this.http(request);
  }
}

function header(response: HttpResponse, name: string): string | undefined {
  for (const [key, value] of Object.entries(response.headers)) {
    if (key.toLowerCase() === name) return value;
  }
  return undefined;
}

function expectOk(response: HttpResponse, what: string): void {
  if (response.status >= 200 && response.status < 300) return;
  if (response.status === 401) {
    throw new HttpError(401, "the server rejected the sync API key");
  }
  const detail = decoder.decode(response.body).slice(0, 200);
  throw new HttpError(response.status, `${what} failed: HTTP ${response.status} ${detail}`);
}

function pushResult(response: HttpResponse, path: string): PushResult {
  if (response.status === 409) {
    return { accepted: false, current: JSON.parse(decoder.decode(response.body)) as FileEntry };
  }
  expectOk(response, `uploading ${path}`);
  return { accepted: true, entry: JSON.parse(decoder.decode(response.body)) as FileEntry };
}
