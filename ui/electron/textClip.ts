import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const MAX_TEXT_CLIP_BYTES = 256 * 1024;

// Keep this envelope in sync with Flutter and Web Drop. A filename alone
// cannot distinguish an ordinary document from a disposable text message.
export function createTextClip(text: string) {
  if (typeof text !== "string" || !text.trim()) throw new Error("Text message cannot be empty");
  const bytes = Buffer.byteLength(text);
  if (bytes > MAX_TEXT_CLIP_BYTES) throw new Error("Quick text clip exceeds 256 KB limit");
  const id = crypto.randomBytes(16).toString("hex");
  const dir = path.join(os.tmpdir(), "veloce-clips");
  fs.mkdirSync(dir, { recursive: true });
  const filePath = path.join(dir, `veloce-clip-${id}.txt`);
  fs.writeFileSync(filePath, `Veloce-Clip/1 ${id}\n${text}`, { flag: "wx", mode: 0o600 });
  return { path: filePath, bytes };
}

export function readTextClip(filePath: string): string | null {
  if (typeof filePath !== "string") return null;
  const id = /^veloce-clip-([0-9a-f]{32})\.txt$/.exec(path.basename(filePath))?.[1];
  if (!id) return null;
  const header = `Veloce-Clip/1 ${id}\n`;
  try {
    const stat = fs.lstatSync(filePath);
    if (!stat.isFile() || stat.size > MAX_TEXT_CLIP_BYTES + header.length) return null;
    const content = new TextDecoder("utf-8", { fatal: true }).decode(fs.readFileSync(filePath));
    if (!content.startsWith(header) || !content.slice(header.length).trim()) return null;
    fs.unlinkSync(filePath);
    return content.slice(header.length);
  } catch {
    return null;
  }
}
