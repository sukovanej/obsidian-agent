// End-to-end tests of the plugin's sync engine against a real server, and
// against the Rust desktop client.

import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, test } from "node:test";
import { promisify } from "node:util";

import { Ignore } from "../src/core.ts";
import { Remote } from "../src/remote.ts";
import { BIN, device, fetchHttp, SYNC_KEY, startServer, type TestServer } from "./harness.ts";

const run = promisify(execFile);

describe("plugin sync", () => {
  let server: TestServer;

  // Each test gets its own server and data folder.
  beforeEach(async () => {
    server = await startServer();
  });

  afterEach(async () => {
    await server.stop();
  });

  test("a new note reaches another device", async () => {
    const phone = await device(server, "iphone");
    const mac = await device(server, "macbook");
    phone.vault.set("Daily/2026-12-18.md", "# Today\n");
    assert.equal((await phone.sync()).pushed, 1);
    assert.equal((await mac.sync()).pulled, 1);
    assert.equal(mac.vault.text("Daily/2026-12-18.md"), "# Today\n");
  });

  test("edits and deletes propagate both ways", async () => {
    const phone = await device(server, "iphone");
    const mac = await device(server, "macbook");
    phone.vault.set("a.md", "one\n");
    await phone.sync();
    await mac.sync();

    mac.vault.set("a.md", "one\ntwo\n");
    await mac.syncer.syncLocal("a.md");
    await phone.syncer.pull();
    assert.equal(phone.vault.text("a.md"), "one\ntwo\n");

    phone.vault.files.delete("a.md");
    await phone.syncer.syncLocal("a.md");
    await mac.syncer.pull();
    assert.deepEqual(mac.vault.paths(), []);
  });

  test("edits to different lines merge", async () => {
    const phone = await device(server, "iphone");
    const mac = await device(server, "macbook");
    phone.vault.set("list.md", "a\nb\nc\n");
    await phone.sync();
    await mac.sync();

    mac.vault.set("list.md", "A\nb\nc\n");
    await mac.syncer.syncLocal("list.md");
    phone.vault.set("list.md", "a\nb\nC\n");
    const stats = await phone.syncer.syncLocal("list.md");

    assert.equal(stats.merged, 1);
    assert.equal(phone.vault.text("list.md"), "A\nb\nC\n");
    await mac.syncer.pull();
    assert.equal(mac.vault.text("list.md"), "A\nb\nC\n");
  });

  test("edits to the same line keep both copies", async () => {
    const phone = await device(server, "iphone");
    const mac = await device(server, "macbook");
    phone.vault.set("Notes/idea.md", "plan: x\n");
    await phone.sync();
    await mac.sync();

    mac.vault.set("Notes/idea.md", "plan: mac\n");
    await mac.syncer.syncLocal("Notes/idea.md");
    phone.vault.set("Notes/idea.md", "plan: phone\n");
    const stats = await phone.syncer.syncLocal("Notes/idea.md");

    const parked = "Notes/idea (conflict iphone 2026-12-18 0930).md";
    assert.equal(stats.conflicts, 1);
    assert.equal(phone.vault.text("Notes/idea.md"), "plan: mac\n");
    assert.equal(phone.vault.text(parked), "plan: phone\n");
    assert.match(phone.warnings[0] ?? "", /conflicting edits/);
    await mac.syncer.pull();
    assert.equal(mac.vault.text(parked), "plan: phone\n");
  });

  test("an edit beats a delete", async () => {
    const phone = await device(server, "iphone");
    const mac = await device(server, "macbook");
    phone.vault.set("keep.md", "v1\n");
    await phone.sync();
    await mac.sync();

    mac.vault.set("keep.md", "v2\n");
    await mac.syncer.syncLocal("keep.md");
    phone.vault.files.delete("keep.md");
    await phone.syncer.syncLocal("keep.md");

    assert.equal(phone.vault.text("keep.md"), "v2\n");
  });

  test("binary files round-trip unchanged", async () => {
    const phone = await device(server, "iphone");
    const mac = await device(server, "macbook");
    const image = new Uint8Array(256).map((_, i) => i);
    await phone.vault.write("img/pixel.png", image);
    await phone.sync();
    await mac.sync();
    assert.deepEqual(await mac.vault.read("img/pixel.png"), image);
  });

  test("a decomposed file name syncs under its composed form, without duplicates", async () => {
    const phone = await device(server, "iphone");
    const mac = await device(server, "macbook");
    const nfd = "Pozn\u0061\u0301mky/c\u030Caj.md";
    const nfc = "Pozn\u00E1mky/\u010Daj.md";
    phone.vault.set(nfd, "zelený\n");
    await phone.sync();
    await mac.sync();
    assert.deepEqual(mac.vault.paths(), [nfc]);

    mac.vault.set(nfc, "černý\n");
    await mac.syncer.syncLocal(nfc);
    await phone.syncer.pull();
    assert.deepEqual(phone.vault.paths(), [nfd]);
    assert.equal(phone.vault.text(nfd), "černý\n");
  });

  test("ignored paths stay local", async () => {
    const phone = await device(server, "iphone");
    const mac = await device(server, "macbook");
    phone.vault.set(".obsidian/app.json", "{}");
    phone.vault.set(".trash/old.md", "gone");
    phone.vault.set("note.md", "kept");
    await phone.sync();
    await mac.sync();
    assert.deepEqual(mac.vault.paths(), ["note.md"]);
  });

  test("CSS snippets sync, the rest of the config folder doesn't", async () => {
    const phone = await device(server, "iphone");
    const mac = await device(server, "macbook");
    phone.vault.set(".obsidian/snippets/tags.css", ".tag { color: red; }\n");
    phone.vault.set(".obsidian/snippets/readme.md", "not a snippet");
    phone.vault.set(".obsidian/appearance.json", "{}");
    await phone.sync();
    await mac.sync();
    assert.deepEqual(mac.vault.paths(), [".obsidian/snippets/tags.css"]);

    mac.vault.set(".obsidian/snippets/tags.css", ".tag { color: blue; }\n");
    await mac.syncer.syncFolder(".obsidian/snippets", [".obsidian/snippets/tags.css"]);
    await phone.syncer.pull();
    assert.equal(phone.vault.text(".obsidian/snippets/tags.css"), ".tag { color: blue; }\n");

    mac.vault.files.delete(".obsidian/snippets/tags.css");
    await mac.syncer.syncFolder(".obsidian/snippets", []);
    await phone.syncer.pull();
    assert.equal(phone.vault.text(".obsidian/snippets/tags.css"), undefined);
  });

  test("files the old rules skipped come down when the rules change", async () => {
    const mac = await device(server, "macbook");
    const old = new Ignore(false, [".obsidian/snippets/**"], []);
    const phone = await device(server, "iphone", { ignore: old });
    mac.vault.set("note.md", "hi\n");
    mac.vault.set(".obsidian/snippets/tags.css", ".tag {}\n");
    await mac.sync();
    await phone.sync();
    assert.deepEqual(phone.vault.paths(), ["note.md"]);

    // Same vault and state, default rules: the snippet is behind the cursor.
    const again = await device(server, "iphone", {
      vault: phone.vault,
      state: phone.state,
      bases: phone.bases,
    });
    assert.equal((await again.sync()).pulled, 1);
    assert.deepEqual(again.vault.paths(), [".obsidian/snippets/tags.css", "note.md"]);
    assert.deepEqual(await again.sync(), { pushed: 0, pulled: 0, merged: 0, conflicts: 0 });
  });

  test("state survives a restart", async () => {
    const phone = await device(server, "iphone");
    phone.vault.set("a.md", "a");
    phone.vault.set("b.md", "b");
    await phone.sync();

    const again = await device(server, "iphone", {
      vault: phone.vault,
      state: phone.state,
      bases: phone.bases,
    });
    const stats = await again.sync();
    assert.deepEqual(stats, { pushed: 0, pulled: 0, merged: 0, conflicts: 0 });
  });

  test("a wrong API key is reported, not treated as offline", async () => {
    const remote = new Remote(server.url, "wrong-key", "iphone", fetchHttp);
    await assert.rejects(remote.changes(0), { name: "HttpError", status: 401 });
  });

  test("the plugin and the Rust client see each other's changes", async () => {
    const dir = await mkdtemp(join(tmpdir(), "oa-plugin-rust-"));
    const vault = join(dir, "vault");
    await mkdir(join(vault, "Inbox"), { recursive: true });
    const rustSync = () =>
      run(
        BIN,
        [
          "client",
          "--once",
          "--vault",
          vault,
          "--server",
          server.url,
          "--device",
          "macbook",
          "--state-dir",
          join(dir, "state"),
        ],
        { env: { ...process.env, OA_SYNC_API_KEY: SYNC_KEY, RUST_LOG: "warn" } },
      );
    try {
      await writeFile(join(vault, "Inbox", "from mac.md"), "written on the mac\n");
      await rustSync();

      const phone = await device(server, "iphone");
      await phone.sync();
      assert.equal(phone.vault.text("Inbox/from mac.md"), "written on the mac\n");

      phone.vault.set("Inbox/from mac.md", "written on the mac\nedited on the phone\n");
      phone.vault.set("from phone.md", "hello\n");
      await phone.sync();
      await rustSync();
      assert.equal(
        await readFile(join(vault, "Inbox", "from mac.md"), "utf8"),
        "written on the mac\nedited on the phone\n",
      );
      assert.equal(await readFile(join(vault, "from phone.md"), "utf8"), "hello\n");
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });
});
