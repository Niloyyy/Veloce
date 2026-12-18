import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { createTextClip, readTextClip } from "../dist-electron/textClip.js";

test("ordinary documents and malformed text clips remain untouched", (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "veloce-test-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const id = "0123456789abcdef0123456789abcdef";
  const candidate = `veloce-clip-${id}.txt`;
  for (const [name, data] of [
    ["veloce-clip-message.txt", Buffer.from("important notes")],
    [candidate, Buffer.from("plain text")],
    [candidate, Buffer.from(`Veloce-Clip/1 ${"f".repeat(32)}\ntest`)],
    [candidate, Buffer.concat([Buffer.from(`Veloce-Clip/1 ${id}\n`), Buffer.from([255])])],
  ]) {
    const file = path.join(dir, name);
    fs.writeFileSync(file, data);
    assert.equal(readTextClip(file), null);
    assert.deepEqual(fs.readFileSync(file), data);
  }
});

test("Quick Text preserves UTF-8 and accepts the full payload limit", () => {
  for (const message of ["Hello 🌎\nworld", "x".repeat(256 * 1024)]) {
    const clip = createTextClip(message);
    assert.equal(readTextClip(clip.path), message);
    assert.equal(fs.existsSync(clip.path), false);
  }
});
