import assert from "node:assert/strict";
import { after, test } from "node:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { createServer } from "vite";

const vite = await createServer({
  configFile: false,
  server: { middlewareMode: true, ws: false, hmr: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  esbuild: { jsx: "automatic" },
});
after(() => vite.close());
const { TransferCard } = await vite.ssrLoadModule("/src/components/TransferCard.tsx");
const { afterEngineReset } = await vite.ssrLoadModule("/src/utils/transferRecovery.ts");
const render = (transfer) => renderToStaticMarkup(createElement(TransferCard, { transfer }));
const failed = {
  transferId: "abc123",
  direction: "receive",
  label: "1 file",
  status: "failed",
  connectionType: "LAN",
  bytesTransferred: 128,
  totalBytes: 256,
  speedHistory: [],
  chunksVerified: 1,
  totalChunks: 2,
};

test("live downloads offer Retry and restored downloads offer code entry", () => {
  const live = { ...failed, retryMode: "resume" };
  assert.match(render(live), /Retry transfer/);
  for (const record of [live, failed, { ...live, status: "paused" }]) {
    const restored = afterEngineReset(record);
    assert.equal(restored.bytesTransferred, 128);
    assert.doesNotMatch(render(restored), /Retry transfer/);
    assert.match(render(restored), /Enter share code again/);
  }
});

test("browser transfers and direct offers never offer code recovery", () => {
  for (const transferId of ["web-recv-1", "stream-1", "abc123"]) {
    const offer = { ...failed, transferId, label: "From laptop (1 file)" };
    assert.doesNotMatch(render(afterEngineReset(offer)), /Retry transfer|Enter share code again/);
    assert.equal(afterEngineReset({ ...offer, status: "active" }).status, "cancelled");
  }
});
