import type { TransferRecord } from "../types/veloce";

// History may survive both a renderer reload and an engine restart. The
// engine owns the actual ticket. Only the recovery action goes into history.
export function afterEngineReset(item: TransferRecord): TransferRecord {
  const interrupted = item.status === "active" || item.status === "paused";
  const failedReceive = item.direction === "receive" && (item.status === "failed" || interrupted);
  // Older history had no source field. Only code-based downloads used this label.
  const viaCode = item.retryMode != null || /^\d+ files?$/.test(item.label);
  const canRejoin = failedReceive && viaCode && !/^(web|stream)-/.test(item.transferId);
  return {
    ...item,
    status: interrupted ? (canRejoin ? "failed" : "cancelled") : item.status,
    error: interrupted ? "The transfer session ended." : item.error,
    retryMode: canRejoin ? "code" : undefined,
    speedBytesPerSec: 0,
    etaSeconds: 0,
  };
}
