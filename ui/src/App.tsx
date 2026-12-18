import {
  ArrowDownLeft,
  ArrowUpRight,
  Palette,
  Pencil,
  SlidersHorizontal,
  Trash2,
  X,
} from "lucide-react";
import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { IncomingOfferModal } from "./components/IncomingOfferModal";
import { ReceiveView } from "./components/ReceiveView";
import { SendView } from "./components/SendView";
import { TransferCard } from "./components/TransferCard";
import { VeloceLogo } from "./components/VeloceLogo";
import type {
  DesktopSettings,
  EngineEvent,
  EngineStatus,
  IncomingOfferEvent,
  PeerDto,
  SharedDesktopPayload,
  StartSessionResult,
  ThemeId,
  TransferRecord,
  TrustedPeer,
  WebDropInfo,
} from "./types/veloce";
import { formatTextClipLabel, isTextClipPath } from "./utils/textClip";
import { afterEngineReset } from "./utils/transferRecovery";
import { nextThemeId, themeLabel } from "./utils/themes";

type ActiveTab = "send" | "receive";

const HISTORY_STORAGE_KEY = "veloce.desktopTransferHistory";
const HISTORY_LIMIT = 100;
const SettingsModal = lazy(() =>
  import("./components/SettingsModal").then((mod) => ({ default: mod.SettingsModal })),
);

function isFinished(record: TransferRecord): boolean {
  return record.status === "completed" || record.status === "failed" || record.status === "cancelled";
}

function isTransientNetworkError(raw: string): boolean {
  const lower = raw.toLowerCase();
  if (
    lower.includes("cancel") ||
    lower.includes("reject") ||
    lower.includes("declin") ||
    lower.includes("checksum") ||
    lower.includes("merkle") ||
    lower.includes("mismatch") ||
    lower.includes("exceeded")
  ) {
    return false;
  }
  return (
    lower.includes("disconnect") ||
    lower.includes("connection") ||
    lower.includes("timeout") ||
    lower.includes("timed out") ||
    lower.includes("reset") ||
    lower.includes("unreachable") ||
    lower.includes("broken pipe") ||
    lower.includes("network") ||
    lower.includes("eof") ||
    lower.includes("incomplete chunk") ||
    lower.includes("nat traversal") ||
    lower.includes("could not reach peer")
  );
}

function humanizeError(raw: unknown): string {
  const msg = raw instanceof Error ? raw.message : String(raw);
  if (msg.includes("could not reach peer directly or via any configured relay")) {
    return (
      "Could not connect to sender. Make sure the sender still has Veloce open, " +
      "or add a Relay Server under Settings → Advanced for strict mobile networks."
    );
  }
  return msg;
}

function loadSavedHistory(): Record<string, TransferRecord> {
  try {
    const raw = localStorage.getItem(HISTORY_STORAGE_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as TransferRecord[];
    if (!Array.isArray(parsed)) return {};
    const out: Record<string, TransferRecord> = {};
    for (const item of parsed.slice(-HISTORY_LIMIT)) {
      if (item && typeof item.transferId === "string" && item.transferId.length > 0) {
        out[item.transferId] = afterEngineReset(item);
      }
    }
    return out;
  } catch {
    return {};
  }
}

function persistHistory(records: TransferRecord[]): void {
  try {
    localStorage.setItem(HISTORY_STORAGE_KEY, JSON.stringify(records));
  } catch {
    // Ignore storage quota errors.
  }
}

export function App() {
  const [tab, setTab] = useState<ActiveTab>("send");
  const [theme, setTheme] = useState<ThemeId>("dark");
  const [status, setStatus] = useState<EngineStatus | null>(null);
  const [settings, setSettings] = useState<DesktopSettings>({
    deviceName: "",
    downloadDir: "",
    relayAddrs: [],
    parallelStreams: 8,
    theme: "dark",
    runInBackground: true,
    trustedPeers: [],
  });
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [savingSettings, setSavingSettings] = useState(false);
  const [peers, setPeers] = useState<PeerDto[]>([]);
  const [selectedPaths, setSelectedPaths] = useState<string[]>([]);
  const [outputDir, setOutputDir] = useState<string>("");
  const [activeSession, setActiveSession] = useState<StartSessionResult | null>(null);
  const [activeWebDrop, setActiveWebDrop] = useState<WebDropInfo | null>(null);
  const [transfers, setTransfers] = useState<Record<string, TransferRecord>>(() =>
    loadSavedHistory(),
  );
  const [pendingOffers, setPendingOffers] = useState<IncomingOfferEvent[]>([]);
  const pendingOffer = pendingOffers[0];
  const [busy, setBusy] = useState(false);
  const [bannerError, setBannerError] = useState<string | null>(null);
  const [incomingTextDraft, setIncomingTextDraft] = useState<{ id: number; text: string } | null>(
    null,
  );
  const [incomingTicketDraft, setIncomingTicketDraft] = useState<{
    id: number;
    ticketCode: string;
  } | null>(null);

  const trustedPeersRef = useRef<TrustedPeer[]>(settings.trustedPeers);
  const outputDirRef = useRef<string>(outputDir);
  const pendingProgressRef = useRef<
    Map<string, Extract<EngineEvent, { type: "TransferProgress" }>>
  >(new Map());
  const progressRafRef = useRef<number | null>(null);
  const pendingOffersRef = useRef<IncomingOfferEvent[]>([]);
  const persistedHistoryRef = useRef<TransferRecord[]>([]);
  const interruptedReceivesRef = useRef<Set<string>>(new Set());
  const activeLanSendsRef = useRef<
    Map<string, { paths: string[]; peerNodeId: string; attempts: number }>
  >(new Map());
  const interruptedLanSendsRef = useRef<
    Map<string, { paths: string[]; peerNodeId: string; attempts: number }>
  >(new Map());
  const tryAutoResumeRef = useRef<(rediscoveredPeerNodeId?: string) => void>(() => {});

  useEffect(() => {
    pendingOffersRef.current = pendingOffers;
  }, [pendingOffers]);

  useEffect(() => {
    trustedPeersRef.current = settings.trustedPeers;
  }, [settings.trustedPeers]);

  useEffect(() => {
    outputDirRef.current = outputDir;
  }, [outputDir]);

  useEffect(() => {
    return () => {
      if (progressRafRef.current !== null) {
        cancelAnimationFrame(progressRafRef.current);
        progressRafRef.current = null;
      }
      pendingProgressRef.current.clear();
    };
  }, []);

  useEffect(() => {
    document.documentElement.dataset.theme = theme;
    void window.veloce?.previewTheme?.(theme);
  }, [theme]);

  useEffect(() => {
    const finished = Object.values(transfers).filter(isFinished).slice(-HISTORY_LIMIT);
    const previous = persistedHistoryRef.current;
    if (finished.length === previous.length && finished.every((record, i) => record === previous[i])) {
      return;
    }
    persistHistory(finished);
    persistedHistoryRef.current = finished;
  }, [transfers]);

  const acceptIncomingOffer = useCallback(async (offer: IncomingOfferEvent, destination: string) => {
    const isTextClip =
      offer.fileCount === 1 &&
      offer.files.length === 1 &&
      isTextClipPath(offer.files[0].relativePath);
    setTransfers((prev) => ({
      ...prev,
      [offer.transferId]: {
        transferId: offer.transferId,
        label: isTextClip
          ? `Text from ${offer.senderName}`
          : `From ${offer.senderName} (${offer.fileCount} ${offer.fileCount === 1 ? "file" : "files"})`,
        direction: "receive",
        status: "active",
        bytesTransferred: 0,
        totalBytes: offer.totalSize,
        chunksVerified: 0,
        totalChunks: 0,
        speedBytesPerSec: 0,
        speedHistory: [],
        etaSeconds: 0,
        connectionType: offer.connectionType,
      },
    }));
    try {
      await window.veloce!.acceptIncoming({ transferId: offer.transferId, outputDir: destination });
    } catch (err) {
      const error = humanizeError(err);
      setBannerError(error);
      setTransfers((prev) => {
        const existing = prev[offer.transferId];
        if (!existing || existing.status !== "active") return prev;
        return { ...prev, [offer.transferId]: { ...existing, status: "failed", error } };
      });
    }
  }, []);

  const handleEngineEvent = useCallback((evt: EngineEvent) => {
    switch (evt.type) {
      case "PeerDiscovered":
        setPeers((prev) => {
          const rest = prev.filter((p) => p.nodeId !== evt.peer.nodeId);
          return [...rest, evt.peer];
        });
        if (
          interruptedReceivesRef.current.size > 0 ||
          interruptedLanSendsRef.current.size > 0
        ) {
          tryAutoResumeRef.current(evt.peer.nodeId);
        }
        break;
      case "PeerLost":
        setPeers((prev) => prev.filter((p) => p.nodeId !== evt.nodeId));
        break;
      case "IncomingOffer": {
        const isTrusted = trustedPeersRef.current.some(
          (p) => p.nodeId === evt.senderNodeId,
        );
        const destDir = outputDirRef.current;

        if (isTrusted && destDir) {
          void acceptIncomingOffer(evt, destDir);
        } else {
          if (!pendingOffersRef.current.some((offer) => offer.transferId === evt.transferId)) {
            pendingOffersRef.current = [...pendingOffersRef.current, evt];
          }
          setPendingOffers((prev) =>
            prev.some((offer) => offer.transferId === evt.transferId) ? prev : [...prev, evt],
          );
        }
        break;
      }
      case "ConnectionTypeChanged":
        setTransfers((prev) => {
          const existing = prev[evt.transferId];
          if (!existing) return prev;
          return {
            ...prev,
            [evt.transferId]: { ...existing, connectionType: evt.connectionType },
          };
        });
        break;
      case "TransferProgress":
        pendingProgressRef.current.set(evt.transferId, evt);
        if (progressRafRef.current === null) {
          progressRafRef.current = requestAnimationFrame(() => {
            progressRafRef.current = null;
            const batch = Array.from(pendingProgressRef.current.values());
            pendingProgressRef.current.clear();
            if (batch.length === 0) return;
            setTransfers((prev) => {
              const next = { ...prev };
              for (const p of batch) {
                const existing = next[p.transferId];
                if (
                  existing &&
                  (existing.status === "paused" ||
                    existing.status === "cancelled" ||
                    (/^(stream|web)-/.test(p.transferId) && existing.status !== "active"))
                ) {
                  continue;
                }
                const initialSkipped =
                  existing?.initialChunksVerified ??
                  (p.speedBytesPerSec === 0 && p.chunksVerified > 0
                    ? p.chunksVerified
                    : 0);
                const history =
                  p.speedBytesPerSec > 0
                    ? [...(existing?.speedHistory ?? []), p.speedBytesPerSec].slice(-24)
                    : (existing?.speedHistory ?? []);
                next[p.transferId] = {
                  transferId: p.transferId,
                  label:
                    existing?.label ??
                    (p.transferId.startsWith("web-")
                      ? p.direction === "send"
                        ? "Browser download"
                        : "Browser upload"
                      : p.direction === "send"
                        ? "Sending files"
                        : "Receiving files"),
                  direction: p.direction,
                  retryMode: existing?.retryMode,
                  status: "active",
                  bytesTransferred: p.bytesTransferred,
                  totalBytes: p.totalBytes,
                  chunksVerified: p.chunksVerified,
                  totalChunks: p.totalChunks,
                  initialChunksVerified:
                    initialSkipped > 0 ? initialSkipped : existing?.initialChunksVerified,
                  speedBytesPerSec: p.speedBytesPerSec,
                  speedHistory: history,
                  etaSeconds: p.etaSeconds,
                  elapsedMs: p.elapsedMs > 0 ? p.elapsedMs : existing?.elapsedMs,
                  connectionType: p.connectionType,
                  textContent: existing?.textContent,
                };
              }
              return next;
            });
          });
        }
        break;
      case "TransferPaused":
        pendingProgressRef.current.delete(evt.transferId);
        setTransfers((prev) => {
          const existing = prev[evt.transferId];
          if (!existing) return prev;
          return {
            ...prev,
            [evt.transferId]: {
              ...existing,
              status: "paused",
              speedBytesPerSec: 0,
              etaSeconds: 0,
            },
          };
        });
        break;
      case "TransferResumed":
        setTransfers((prev) => {
          const existing = prev[evt.transferId];
          if (!existing) return prev;
          return {
            ...prev,
            [evt.transferId]: {
              ...existing,
              status: "active",
              error: undefined,
            },
          };
        });
        break;
      case "TransferCompleted": {
        pendingProgressRef.current.delete(evt.transferId);
        interruptedReceivesRef.current.delete(evt.transferId);
        activeLanSendsRef.current.delete(evt.transferId);
        interruptedLanSendsRef.current.delete(evt.transferId);
        const isReceivedTextClip =
          evt.direction === "receive" &&
          evt.outputPaths.length === 1 &&
          !evt.transferId.startsWith("web-recv-") &&
          isTextClipPath(evt.outputPaths[0]);

        setTransfers((prev) => {
          const existing = prev[evt.transferId];
          const webSavedName =
            evt.transferId.startsWith("web-") &&
            evt.direction === "receive" &&
            !isReceivedTextClip &&
            evt.outputPaths.length === 1
              ? evt.outputPaths[0].split(/[\\/]/).filter(Boolean).pop()
              : undefined;
          return {
            ...prev,
            [evt.transferId]: {
              transferId: evt.transferId,
              label:
                webSavedName
                  ? `Browser upload • ${webSavedName}`
                  : existing?.label ??
                    (evt.transferId.startsWith("web-")
                      ? evt.direction === "send"
                        ? "Browser download"
                        : "Browser upload"
                      : evt.direction === "send"
                        ? "Sent files"
                        : "Received files"),
              direction: evt.direction,
              status: "completed",
              bytesTransferred: evt.totalBytes,
              totalBytes: evt.totalBytes,
              chunksVerified: evt.totalChunks,
              totalChunks: evt.totalChunks,
              initialChunksVerified: existing?.initialChunksVerified,
              speedBytesPerSec: evt.averageSpeedBytesPerSec,
              speedHistory: [
                ...(existing?.speedHistory ?? []),
                evt.averageSpeedBytesPerSec,
              ].slice(-24),
              etaSeconds: 0,
              elapsedMs: evt.elapsedMs > 0 ? evt.elapsedMs : existing?.elapsedMs,
              connectionType: existing?.connectionType ?? "LAN",
              outputPaths: isReceivedTextClip ? [] : evt.outputPaths,
              textContent: existing?.textContent,
            },
          };
        });

        if (isReceivedTextClip) {
          const clipPath = evt.outputPaths[0];
          const tid = evt.transferId;
          const fallbackPaths = evt.outputPaths;
          void window.veloce?.readTextClip(clipPath).then((content) => {
            setTransfers((prev) => {
              const existing = prev[tid];
              if (!existing) return prev;
              if (content == null) {
                return {
                  ...prev,
                  [tid]: {
                    ...existing,
                    outputPaths: fallbackPaths,
                  },
                };
              }
              return {
                ...prev,
                [tid]: {
                  ...existing,
                  label: formatTextClipLabel(content, "Received"),
                  textContent: content,
                  outputPaths: [],
                },
              };
            });
          }).catch((err: unknown) => {
            setBannerError(humanizeError(err));
            setTransfers((prev) => {
              const existing = prev[tid];
              if (!existing) return prev;
              return {
                ...prev,
                [tid]: {
                  ...existing,
                  outputPaths: fallbackPaths,
                },
              };
            });
          });
        }
        break;
      }
      case "TransferFailed": {
        pendingProgressRef.current.delete(evt.transferId);
        const wasPendingOffer = pendingOffersRef.current.some(
          (offer) => offer.transferId === evt.transferId,
        );
        if (wasPendingOffer) {
          pendingOffersRef.current = pendingOffersRef.current.filter(
            (offer) => offer.transferId !== evt.transferId,
          );
          setPendingOffers((prev) => prev.filter((offer) => offer.transferId !== evt.transferId));
        }
        setTransfers((prev) => {
          const existing = prev[evt.transferId];
          if (wasPendingOffer && !existing) {
            return prev;
          }
          const isCancel = evt.error.toLowerCase().includes("cancel");
          const lanSend = activeLanSendsRef.current.get(evt.transferId);
          activeLanSendsRef.current.delete(evt.transferId);
          if (!isCancel && !evt.transferId.startsWith("web-") && isTransientNetworkError(evt.error)) {
            if (evt.direction === "receive" && existing?.retryMode === "resume") {
              interruptedReceivesRef.current.add(evt.transferId);
            } else if (evt.direction === "send" && lanSend && lanSend.attempts < 2) {
              interruptedLanSendsRef.current.set(evt.transferId, {
                paths: lanSend.paths,
                peerNodeId: lanSend.peerNodeId,
                attempts: lanSend.attempts + 1,
              });
            }
          }
          const friendly = humanizeError(evt.error);
          return {
            ...prev,
            [evt.transferId]: {
              transferId: evt.transferId,
              label: existing?.label ?? "Transfer",
              direction: evt.direction,
              status: isCancel ? "cancelled" : "failed",
              retryMode: isCancel ? undefined : existing?.retryMode,
              bytesTransferred: existing?.bytesTransferred ?? 0,
              totalBytes: existing?.totalBytes ?? 0,
              chunksVerified: existing?.chunksVerified ?? 0,
              totalChunks: existing?.totalChunks ?? 0,
              initialChunksVerified: existing?.initialChunksVerified,
              speedBytesPerSec: 0,
              speedHistory: existing?.speedHistory ?? [],
              etaSeconds: 0,
              connectionType: existing?.connectionType ?? "LAN",
              error: friendly,
            },
          };
        });
        break;
      }
    }
  }, [acceptIncomingOffer]);

  useEffect(() => {
    const bridge = window.veloce;
    if (!bridge) {
      setStatus({
        ready: false,
        error: "Electron preload bridge unavailable (running outside Electron).",
        nodeInfo: null,
      });
      return;
    }

    let disposed = false;
    let buffered: EngineEvent[] | null = [];
    const unsubscribe = bridge.onEvent((event) => {
      if (buffered) buffered.push(event);
      else handleEngineEvent(event);
    });

    void (async () => {
      try {
        const [initialStatus, initialPeers] = await Promise.all([
          bridge.getStatus(),
          bridge.listLocalPeers(),
        ]);
        if (disposed) return;
        setStatus(initialStatus);
        setPeers(initialPeers);
        const initialOutput = initialStatus.settings?.downloadDir ?? initialStatus.defaultOutputDir;
        if (initialOutput) {
          outputDirRef.current = initialOutput;
          setOutputDir(initialOutput);
        }
        if (initialStatus.settings) {
          trustedPeersRef.current = initialStatus.settings.trustedPeers;
          setSettings(initialStatus.settings);
          setTheme(initialStatus.settings.theme);
        }
      } catch (err) {
        if (!disposed) {
          setStatus({ ready: false, error: humanizeError(err), nodeInfo: null });
        }
      } finally {
        if (!disposed) {
          const initialEvents = buffered ?? [];
          buffered = null;
          initialEvents.forEach(handleEngineEvent);
        }
      }
    })();

    return () => {
      disposed = true;
      unsubscribe();
    };
  }, [handleEngineEvent]);

  const handleStopSharing = useCallback(async () => {
    if (!activeSession) return;
    setActiveSession(null);
    try {
      await window.veloce?.cancelTransfer(activeSession.transferId);
    } catch (err) {
      setBannerError(humanizeError(err));
    }
  }, [activeSession]);

  const handleStopWebDrop = useCallback(async () => {
    if (!activeWebDrop) return;
    setActiveWebDrop(null);
    try {
      await window.veloce?.stopWebDrop();
    } catch (err) {
      setBannerError(humanizeError(err));
    }
  }, [activeWebDrop]);

  const handleStartWebSend = useCallback(
    async (paths: string[], text?: string, pin?: string) => {
      if (!window.veloce) return;
      if (paths.length === 0 && !text?.trim()) return;
      setBusy(true);
      setBannerError(null);
      try {
        const info = await window.veloce.startWebSend({
          paths,
          text: text?.trim() || undefined,
          pin: pin?.trim() || undefined,
        });
        setActiveWebDrop(info);
      } catch (err) {
        setBannerError(humanizeError(err));
      } finally {
        setBusy(false);
      }
    },
    [],
  );

  const handleStartWebReceive = useCallback(
    async (pin?: string) => {
      if (!window.veloce || !outputDir) return;
      setBusy(true);
      setBannerError(null);
      try {
        const info = await window.veloce.startWebReceive({
          outputDir,
          pin: pin?.trim() || undefined,
        });
        setActiveWebDrop(info);
      } catch (err) {
        setBannerError(humanizeError(err));
      } finally {
        setBusy(false);
      }
    },
    [outputDir],
  );

  const handleAddSelectedPaths = useCallback(
    (incoming: string[]) => {
      const merged = new Set(selectedPaths);
      for (const filePath of incoming) {
        if (filePath) merged.add(filePath);
      }
      if (merged.size !== selectedPaths.length) {
        setSelectedPaths([...merged]);
        void handleStopSharing();
        if (activeWebDrop?.mode === "send") {
          void handleStopWebDrop();
        }
      }
    },
    [activeWebDrop, handleStopSharing, handleStopWebDrop, selectedPaths],
  );

  const handleRemoveSelectedPath = useCallback(
    (targetPath: string) => {
      const next = selectedPaths.filter((p) => p !== targetPath);
      if (next.length !== selectedPaths.length) {
        setSelectedPaths(next);
        void handleStopSharing();
        if (activeWebDrop?.mode === "send") {
          void handleStopWebDrop();
        }
      }
    },
    [activeWebDrop, handleStopSharing, handleStopWebDrop, selectedPaths],
  );

  const handleClearSelectedPaths = useCallback(() => {
    setSelectedPaths([]);
    void handleStopSharing();
    if (activeWebDrop?.mode === "send") {
      void handleStopWebDrop();
    }
  }, [activeWebDrop, handleStopSharing, handleStopWebDrop]);

  const relayAddrs = settings.relayAddrs;
  const handleStartSession = useCallback(
    async (paths: string[], targetPeerNodeId?: string, autoRetryAttempts = 0) => {
      if (paths.length === 0) return;
      setBusy(true);
      setBannerError(null);
      try {
        if (!targetPeerNodeId) await handleStopSharing();
        const res = await window.veloce!.startSession({
          paths,
          targetPeerNodeId,
          relayHints: relayAddrs.length > 0 ? relayAddrs : undefined,
        });
        if (!targetPeerNodeId) {
          setActiveSession(res);
        } else {
          activeLanSendsRef.current.set(res.transferId, {
            paths: [...paths],
            peerNodeId: targetPeerNodeId,
            attempts: autoRetryAttempts,
          });
          const label =
            res.fileCount === 1
              ? res.files[0]?.relativePath ?? "File"
              : `${res.fileCount} files`;
          setTransfers((prev) => ({
            ...prev,
            [res.transferId]: {
              transferId: res.transferId,
              label,
              direction: "send",
              status: "active",
              bytesTransferred: 0,
              totalBytes: res.totalSize,
              chunksVerified: 0,
              totalChunks: res.totalChunks,
              speedBytesPerSec: 0,
              speedHistory: [],
              etaSeconds: 0,
              connectionType: "LAN",
            },
          }));
        }
      } catch (err) {
        setBannerError(humanizeError(err));
      } finally {
        setBusy(false);
      }
    },
    [handleStopSharing, relayAddrs],
  );

  const handleSendText = useCallback(async (text: string, targetPeerNodeId?: string) => {
    const trimmed = text.trim();
    if (!trimmed || !window.veloce) return;
    setBusy(true);
    setBannerError(null);
    try {
      if (!targetPeerNodeId) await handleStopSharing();
      const clip = await window.veloce.createTextClip(trimmed);
      const res = await window.veloce.startSession({
        paths: [clip.path],
        targetPeerNodeId,
        relayHints: relayAddrs.length > 0 ? relayAddrs : undefined,
      });
      if (!targetPeerNodeId) {
        setActiveSession(res);
      } else {
        setTransfers((prev) => ({
          ...prev,
          [res.transferId]: {
            transferId: res.transferId,
            label: formatTextClipLabel(trimmed),
            direction: "send",
            status: "active",
            bytesTransferred: 0,
            totalBytes: res.totalSize,
            chunksVerified: 0,
            totalChunks: res.totalChunks,
            speedBytesPerSec: 0,
            speedHistory: [],
            etaSeconds: 0,
            connectionType: "LAN",
            textContent: trimmed,
          },
        }));
      }
    } catch (err) {
      setBannerError(humanizeError(err));
    } finally {
      setBusy(false);
    }
  }, [handleStopSharing, relayAddrs]);

  const handleToggleTrustPeer = useCallback(async (peer: {
    nodeId: string;
    shortId: string;
    deviceName: string;
  }) => {
    const exists = settings.trustedPeers.some((p) => p.nodeId === peer.nodeId);
    const nextTrusted: TrustedPeer[] = exists
      ? settings.trustedPeers.filter((p) => p.nodeId !== peer.nodeId)
      : [
          ...settings.trustedPeers,
          {
            nodeId: peer.nodeId,
            shortId: peer.shortId,
            deviceName: peer.deviceName,
            addedAt: Date.now(),
          },
        ];
    setSettings((prev) => ({ ...prev, trustedPeers: nextTrusted }));
    try {
      const res = await window.veloce?.updateSettings({ trustedPeers: nextTrusted });
      if (res?.settings) {
        setSettings(res.settings);
      }
    } catch (err) {
      setBannerError(humanizeError(err));
    }
  }, [settings.trustedPeers]);

  const handleOpenFile = useCallback(async (filePath: string) => {
    const err = await window.veloce?.openPath(filePath);
    if (err) {
      setBannerError(`Could not open file: ${err}`);
    }
  }, []);

  const handleShowInFolder = useCallback(async (filePath: string) => {
    const ok = await window.veloce?.showInFolder(filePath);
    if (ok === false) {
      setBannerError("File no longer exists at its saved location.");
    }
  }, []);

  const handleOpenUrl = useCallback(async (url: string) => {
    await window.veloce?.openExternalUrl(url);
  }, []);

  const handleJoinSession = useCallback(async (ticketCode: string): Promise<boolean> => {
    setBusy(true);
    setBannerError(null);
    try {
      const res = await window.veloce!.joinSession({
        ticketCode,
        outputDir,
        parallelStreams: settings.parallelStreams,
      });
      setTransfers((prev) => ({
        ...prev,
        [res.transferId]: {
          transferId: res.transferId,
          label: `${res.fileCount} ${res.fileCount === 1 ? "file" : "files"}`,
          retryMode: "resume",
          direction: "receive",
          status: "active",
          bytesTransferred: 0,
          totalBytes: res.totalSize,
          chunksVerified: 0,
          totalChunks: 0,
          speedBytesPerSec: 0,
          speedHistory: [],
          etaSeconds: 0,
          connectionType: "Direct-P2P",
        },
      }));
      return true;
    } catch (err) {
      setBannerError(humanizeError(err));
      return false;
    } finally {
      setBusy(false);
    }
  }, [outputDir, settings.parallelStreams]);

  const handleChooseOutputDir = useCallback(async () => {
    try {
      const dir = await window.veloce?.pickOutputDir();
      if (dir) setOutputDir(dir);
    } catch (err) {
      setBannerError(humanizeError(err));
    }
  }, []);

  const handleToggleTheme = () => {
    const nextTheme: ThemeId = nextThemeId(theme);
    setTheme(nextTheme);
    setSettings((prev) => ({ ...prev, theme: nextTheme }));
    void window.veloce?.updateSettings({ theme: nextTheme }).catch((err: unknown) => {
      setBannerError(humanizeError(err));
    });
  };

  const handleSaveSettings = async (next: DesktopSettings) => {
    if (!window.veloce) return;
    setSavingSettings(true);
    setBannerError(null);
    try {
      const engineChanged =
        next.deviceName !== settings.deviceName ||
        next.parallelStreams !== settings.parallelStreams ||
        JSON.stringify(next.relayAddrs) !== JSON.stringify(settings.relayAddrs);
      const result = await window.veloce.updateSettings(next);
      setSettings(result.settings);
      setTheme(result.settings.theme);
      setStatus(result.status);
      setOutputDir(result.settings.downloadDir);
      if (engineChanged) {
        interruptedReceivesRef.current.clear();
        pendingProgressRef.current.clear();
        setTransfers((prev) => Object.fromEntries(
          Object.entries(prev).map(([id, item]) => [id, afterEngineReset(item)]),
        ));
        setActiveSession(null);
        setActiveWebDrop(null);
      }
      const refreshedPeers = await window.veloce.listLocalPeers();
      setPeers(refreshedPeers);
    } finally {
      setSavingSettings(false);
    }
  };

  const handleAcceptOffer = async (trustSender = false) => {
    if (!pendingOffer || !outputDir) return;
    const offer = pendingOffer;
    pendingOffersRef.current = pendingOffersRef.current.filter(
      (item) => item.transferId !== offer.transferId,
    );
    setPendingOffers((prev) => prev.filter((item) => item.transferId !== offer.transferId));
    if (
      trustSender &&
      !settings.trustedPeers.some((p) => p.nodeId === offer.senderNodeId)
    ) {
      void handleToggleTrustPeer({
        nodeId: offer.senderNodeId,
        shortId: offer.senderShortId,
        deviceName: offer.senderName,
      });
    }
    await acceptIncomingOffer(offer, outputDir);
  };

  const handleRejectOffer = async () => {
    if (!pendingOffer) return;
    const offer = pendingOffer;
    pendingOffersRef.current = pendingOffersRef.current.filter(
      (item) => item.transferId !== offer.transferId,
    );
    setPendingOffers((prev) => prev.filter((item) => item.transferId !== offer.transferId));
    try {
      await window.veloce?.rejectIncoming({ transferId: offer.transferId });
    } catch (err) {
      setBannerError(humanizeError(err));
    }
  };

  const handlePauseTransfer = useCallback(async (transferId: string) => {
    interruptedReceivesRef.current.delete(transferId);
    interruptedLanSendsRef.current.delete(transferId);
    await window.veloce?.pauseTransfer(transferId);
  }, []);

  const handleEnterCode = useCallback(() => {
    setIncomingTicketDraft(null);
    setTab("receive");
    setBannerError("Enter the share code again and use the same save folder to resume.");
    requestAnimationFrame(() => document.getElementById("ticket-input")?.focus());
  }, []);

  const handleResumeTransfer = useCallback(async (transferId: string, automatic = false) => {
    interruptedReceivesRef.current.delete(transferId);
    setBannerError(null);
    try {
      const ok = await window.veloce?.resumeTransfer(transferId);
      // TransferResumed drives the active state. A false result can also
      // mean the engine has already resumed on peer rediscovery.
      if (!ok && !automatic) {
        setTransfers((prev) => {
          const item = prev[transferId];
          if (!item || (item.status !== "failed" && item.status !== "paused")) return prev;
          return { ...prev, [transferId]: afterEngineReset(item) };
        });
        setBannerError("This session is unavailable. Enter the share code again or ask the sender to resend.");
      }
    } catch (err) {
      setBannerError(humanizeError(err));
    }
  }, []);

  const handleCancelTransfer = useCallback(async (transferId: string) => {
    interruptedReceivesRef.current.delete(transferId);
    activeLanSendsRef.current.delete(transferId);
    interruptedLanSendsRef.current.delete(transferId);
    try {
      if (!(await window.veloce?.cancelTransfer(transferId))) return;
    } catch (err) {
      setBannerError(humanizeError(err));
      return;
    }
    setActiveSession((prev) => (prev?.transferId === transferId ? null : prev));
    setTransfers((prev) => {
      const existing = prev[transferId];
      if (!existing) return prev;
      return {
        ...prev,
        [transferId]: {
          ...existing,
          status: "cancelled",
          speedBytesPerSec: 0,
          etaSeconds: 0,
        },
      };
    });
  }, []);

  const handleRemoveTransfer = useCallback(async (transferId: string) => {
    interruptedReceivesRef.current.delete(transferId);
    activeLanSendsRef.current.delete(transferId);
    interruptedLanSendsRef.current.delete(transferId);
    setTransfers((prev) => {
      if (!prev[transferId] || !isFinished(prev[transferId])) return prev;
      const next = { ...prev };
      delete next[transferId];
      return next;
    });
    setActiveSession((prev) => (prev?.transferId === transferId ? null : prev));
  }, []);

  const handleClearHistory = () => {
    interruptedReceivesRef.current.clear();
    interruptedLanSendsRef.current.clear();
    setTransfers((prev) => {
      const next: Record<string, TransferRecord> = {};
      for (const [id, tr] of Object.entries(prev)) {
        if (tr.status === "active" || tr.status === "paused") {
          next[id] = tr;
        }
      }
      return next;
    });
  };

  useEffect(() => {
    tryAutoResumeRef.current = (rediscoveredPeerNodeId?: string) => {
      const receiveIds = Array.from(interruptedReceivesRef.current);
      for (const tid of receiveIds) {
        interruptedReceivesRef.current.delete(tid);
        void handleResumeTransfer(tid, true);
      }
      if (rediscoveredPeerNodeId) {
        for (const [tid, entry] of Array.from(interruptedLanSendsRef.current.entries())) {
          if (entry.peerNodeId === rediscoveredPeerNodeId) {
            interruptedLanSendsRef.current.delete(tid);
            void handleStartSession(entry.paths, entry.peerNodeId, entry.attempts);
          }
        }
      }
    };
  }, [handleResumeTransfer, handleStartSession]);

  useEffect(() => {
    const onOnline = () => {
      if (interruptedReceivesRef.current.size > 0) {
        tryAutoResumeRef.current();
      }
    };
    window.addEventListener("online", onOnline);
    return () => window.removeEventListener("online", onOnline);
  }, []);

  const applySharedPayload = useCallback(
    (payload: SharedDesktopPayload | null) => {
      if (!payload) return;
      if (payload.paths.length > 0) {
        setTab("send");
        setSelectedPaths((prev) => {
          const merged = new Set(prev);
          for (const p of payload.paths) {
            if (p) merged.add(p);
          }
          return [...merged];
        });
        void handleStopSharing();
      }
      if (payload.text && payload.text.trim().length > 0) {
        setTab("send");
        setIncomingTextDraft({ id: Date.now(), text: payload.text.trim() });
      }
      if (payload.ticketCode && payload.ticketCode.trim().length > 0) {
        setTab("receive");
        setIncomingTicketDraft({ id: Date.now(), ticketCode: payload.ticketCode.trim() });
      }
    },
    [handleStopSharing],
  );

  useEffect(() => {
    const bridge = window.veloce;
    if (!bridge) return;
    const unsubscribe = bridge.onSharedContent?.(applySharedPayload);
    void bridge.consumePendingShare?.().then((pending) => {
      if (pending) applySharedPayload(pending);
    });
    return () => {
      unsubscribe?.();
    };
  }, [applySharedPayload]);

  const transferList = Object.values(transfers).reverse();
  const activeCount = transferList.filter((tr) => tr.status === "active").length;
  const hasFinishedTransfers = transferList.some(isFinished);
  const trustedNodeIds = useMemo(
    () => new Set(settings.trustedPeers.map((p) => p.nodeId)),
    [settings.trustedPeers],
  );

  return (
    <div className="app-shell">
      <header className="topbar">
        <div className="brand">
          <div className="brand-mark">
            <VeloceLogo size={32} />
          </div>
          <h1>Veloce</h1>
        </div>

        <nav className="tab-bar" role="tablist" aria-label="Transfer mode">
          <button
            role="tab"
            aria-selected={tab === "send"}
            type="button"
            className={`tab-btn ${tab === "send" ? "tab-active" : ""}`}
            onClick={() => setTab("send")}
          >
            <ArrowUpRight size={15} />
            <span>Send</span>
          </button>
          <button
            role="tab"
            aria-selected={tab === "receive"}
            type="button"
            className={`tab-btn ${tab === "receive" ? "tab-active" : ""}`}
            onClick={() => setTab("receive")}
          >
            <ArrowDownLeft size={15} />
            <span>Receive</span>
          </button>
        </nav>

        <div className="topbar-right">
          {status?.nodeInfo && (
            <button
              type="button"
              className="node-chip node-chip-btn"
              title={`Visible on Wi-Fi as "${status.nodeInfo.deviceName}" (click to rename)`}
              onClick={() => setSettingsOpen(true)}
            >
              <span className="online-dot" />
              <span>{status.nodeInfo.deviceName}</span>
              <Pencil size={11} className="node-chip-edit" />
            </button>
          )}
          <button
            className="icon-btn"
            type="button"
            aria-label={`Switch theme (current: ${themeLabel(theme)})`}
            title={`Theme: ${themeLabel(theme)}`}
            onClick={handleToggleTheme}
          >
            <Palette size={16} />
          </button>
          <button
            className="icon-btn"
            type="button"
            aria-label="Open settings"
            title="Settings"
            onClick={() => setSettingsOpen(true)}
          >
            <SlidersHorizontal size={16} />
          </button>
        </div>
      </header>

      {status && !status.ready && status.error && (
        <div className="alert-banner">{status.error}</div>
      )}
      {bannerError && (
        <div className="alert-banner alert-banner-dismissible">
          <span>{bannerError}</span>
          <button
            className="icon-btn"
            type="button"
            aria-label="Dismiss error"
            onClick={() => setBannerError(null)}
          >
            <X size={14} />
          </button>
        </div>
      )}

      <main className="main-grid">
        <section className="primary-column">
          {tab === "send" ? (
            <SendView
              peers={peers}
              selectedPaths={selectedPaths}
              trustedNodeIds={trustedNodeIds}
              activeSession={activeSession}
              activeWebDrop={activeWebDrop}
              hasRelay={settings.relayAddrs.length > 0}
              busy={busy}
              incomingTextDraft={incomingTextDraft}
              onAddPaths={handleAddSelectedPaths}
              onRemovePath={handleRemoveSelectedPath}
              onClearPaths={handleClearSelectedPaths}
              onStartSession={handleStartSession}
              onSendText={handleSendText}
              onStartWebSend={handleStartWebSend}
              onStopWebDrop={handleStopWebDrop}
              onOpenUrl={handleOpenUrl}
              onToggleTrustPeer={handleToggleTrustPeer}
              onStopSharing={handleStopSharing}
            />
          ) : (
            <ReceiveView
              deviceName={status?.nodeInfo?.deviceName}
              outputDir={outputDir}
              activeWebDrop={activeWebDrop}
              busy={busy}
              incomingTicketDraft={incomingTicketDraft}
              onChangeOutputDir={handleChooseOutputDir}
              onJoinSession={handleJoinSession}
              onStartWebReceive={handleStartWebReceive}
              onStopWebDrop={handleStopWebDrop}
              onOpenUrl={handleOpenUrl}
            />
          )}
        </section>

        <aside className="telemetry-column">
          <div className="panel telemetry-panel">
            <div className="panel-header">
              <div className="panel-title-inline">
                <h3>Activity</h3>
                {activeCount > 0 && (
                  <span className="count-badge">{activeCount} active</span>
                )}
              </div>
              <div className="panel-header-actions">
                {hasFinishedTransfers && (
                  <button
                    className="btn-secondary btn-sm"
                    type="button"
                    title="Clear completed, failed, and cancelled transfers"
                    onClick={handleClearHistory}
                  >
                    <Trash2 size={13} />
                    <span>Clear</span>
                  </button>
                )}
              </div>
            </div>

            {transferList.length === 0 ? (
              <div className="empty-telemetry-box">
                <p className="muted-sm">No recent transfers</p>
                <span className="muted-xs">
                  Files and links you send or receive will appear here with live speed and one-click
                  open.
                </span>
              </div>
            ) : (
              <div className="transfer-list">
                {transferList.map((tr) => (
                  <TransferCard
                    key={tr.transferId}
                    transfer={tr}
                    onPause={handlePauseTransfer}
                    onResume={handleResumeTransfer}
                    onEnterCode={handleEnterCode}
                    onCancel={handleCancelTransfer}
                    onRemove={handleRemoveTransfer}
                    onOpenFile={handleOpenFile}
                    onShowInFolder={handleShowInFolder}
                    onOpenUrl={handleOpenUrl}
                  />
                ))}
              </div>
            )}
          </div>
        </aside>
      </main>

      {pendingOffer && (
        <IncomingOfferModal
          key={pendingOffer.transferId}
          offer={pendingOffer}
          outputDir={outputDir}
          onChangeOutputDir={handleChooseOutputDir}
          onAccept={handleAcceptOffer}
          onReject={handleRejectOffer}
        />
      )}

      {settingsOpen && (
        <Suspense fallback={null}>
          <SettingsModal
            settings={settings}
            nodeId={status?.nodeInfo?.nodeId}
            detectedDeviceName={status?.detectedDeviceName}
            saving={savingSettings}
            onPreviewTheme={setTheme}
            onBrowseDownloadDir={async () => (await window.veloce?.pickOutputDir()) ?? null}
            onSave={handleSaveSettings}
            onClose={() => setSettingsOpen(false)}
          />
        </Suspense>
      )}
    </div>
  );
}
