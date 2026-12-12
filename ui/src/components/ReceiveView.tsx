import {
  CheckCircle2,
  ClipboardPaste,
  Download,
  FolderOpen,
  Globe,
  Link2,
  Lock,
  Wifi,
  X,
} from "lucide-react";
import { memo, useEffect, useState } from "react";
import type { TicketPreview, WebDropInfo } from "../types/veloce";
import { formatBytes } from "../utils/format";
import { WebDropCard } from "./WebDropCard";

interface ReceiveViewProps {
  deviceName?: string;
  outputDir: string;
  activeWebDrop: WebDropInfo | null;
  busy: boolean;
  incomingTicketDraft?: { id: number; ticketCode: string } | null;
  onChangeOutputDir: () => void;
  onJoinSession: (ticketCode: string) => Promise<boolean>;
  onStartWebReceive: (pin?: string) => Promise<void>;
  onStopWebDrop: () => void;
  onOpenUrl: (url: string) => void;
}

export const ReceiveView = memo(function ReceiveView({
  deviceName,
  outputDir,
  activeWebDrop,
  busy,
  incomingTicketDraft,
  onChangeOutputDir,
  onJoinSession,
  onStartWebReceive,
  onStopWebDrop,
  onOpenUrl,
}: ReceiveViewProps) {
  const [ticketInput, setTicketInput] = useState("");
  const [preview, setPreview] = useState<TicketPreview | null>(null);
  const [parseError, setParseError] = useState<string | null>(null);
  const [usePin, setUsePin] = useState(false);
  const [webPin, setWebPin] = useState("");

  useEffect(() => {
    if (incomingTicketDraft && incomingTicketDraft.ticketCode.trim().length > 0) {
      setTicketInput(incomingTicketDraft.ticketCode.trim());
    }
  }, [incomingTicketDraft]);

  useEffect(() => {
    const trimmed = ticketInput.trim();
    if (!trimmed) {
      setPreview(null);
      setParseError(null);
      return;
    }

    let cancelled = false;
    const timer = setTimeout(async () => {
      try {
        const parsed = await window.veloce?.parseTicket(trimmed);
        if (!cancelled && parsed) {
          setPreview(parsed);
          setParseError(null);
        }
      } catch {
        if (!cancelled) {
          setPreview(null);
          setParseError("That share code looks incomplete. Copy the full veloce1… code and try again.");
        }
      }
    }, 150);

    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [ticketInput]);

  const handlePaste = async () => {
    try {
      const text = (await navigator.clipboard.readText())?.trim();
      if (text) {
        setTicketInput(text);
      }
    } catch {
      // Ignore clipboard permission errors.
    }
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!ticketInput.trim() || !preview) return;
    const ok = await onJoinSession(ticketInput.trim());
    if (ok) {
      setTicketInput("");
      setPreview(null);
    }
  };

  const handleTogglePin = (checked: boolean) => {
    setUsePin(checked);
    if (checked && webPin.trim().length === 0) {
      setWebPin(String(Math.floor(1000 + Math.random() * 9000)));
    }
  };

  const handleStartBrowserDrop = async () => {
    const pin = usePin && webPin.trim().length > 0 ? webPin.trim() : undefined;
    await onStartWebReceive(pin);
  };

  return (
    <div className="view-stack">
      <div className="panel lan-listening-banner">
        <span className="pulse-dot" />
        <Wifi size={18} className="accent-icon" />
        <div className="lan-banner-body">
          <strong>
            Visible on Wi-Fi{deviceName ? ` as "${deviceName}"` : ""}
          </strong>
          <p className="muted-xs">
            Devices on the same Wi-Fi can send to you directly — no code needed.
          </p>
        </div>
        <button className="btn-secondary btn-sm" type="button" onClick={onChangeOutputDir}>
          <FolderOpen size={14} />
          <span>Save Folder</span>
        </button>
      </div>

      <form className="panel receive-panel" onSubmit={handleSubmit}>
        <div className="panel-header">
          <h3 className="panel-title-inline">
            <Globe size={16} className="accent-icon" />
            <span>Receive with a Share Code</span>
          </h3>
          <div className="panel-header-actions">
            {ticketInput.trim().length > 0 && (
              <button
                className="btn-secondary btn-sm"
                type="button"
                onClick={() => setTicketInput("")}
              >
                <X size={13} />
                <span>Clear</span>
              </button>
            )}
            <button
              className="btn-secondary btn-sm"
              type="button"
              onClick={handlePaste}
              title="Paste share code from clipboard"
            >
              <ClipboardPaste size={13} />
              <span>Paste Code</span>
            </button>
          </div>
        </div>

        <p className="muted-sm receive-subtitle">
          Receiving from someone on another network? Ask them to click{" "}
          <strong>Create Share Code</strong> in Send, then paste their <code>veloce1…</code> code
          here. Interrupted downloads automatically resume where they left off.
        </p>

        <textarea
          id="ticket-input"
          className="ticket-textarea"
          rows={2}
          aria-label="Share code"
          placeholder="Paste veloce1… share code here"
          value={ticketInput}
          onChange={(e) => setTicketInput(e.target.value)}
        />

        {parseError && <p className="inline-error">{parseError}</p>}

        {preview && (
          <div className="ticket-preview">
            <div className="preview-row">
              <span className="merkle-pill">
                <CheckCircle2 size={13} />
                Ready to Download
              </span>
              <strong>
                {preview.fileCount} {preview.fileCount === 1 ? "file" : "files"} •{" "}
                {formatBytes(preview.totalSize)}
              </strong>
            </div>
          </div>
        )}

        <div className="dir-picker-row">
          <span className="muted-xs truncate" title={outputDir}>
            Saving to: {outputDir || "Not selected"}
          </span>
          <button className="btn-secondary btn-sm" type="button" onClick={onChangeOutputDir}>
            <FolderOpen size={14} />
            <span>Change</span>
          </button>
        </div>

        <button
          className="btn-primary btn-full"
          type="submit"
          disabled={busy || !preview || !outputDir}
        >
          <Download size={16} />
          <span>{busy ? "Connecting..." : "Download Files"}</span>
        </button>
      </form>

      {activeWebDrop?.mode === "receive" ? (
        <WebDropCard
          key={activeWebDrop.url}
          info={activeWebDrop}
          outputDir={outputDir}
          onStop={onStopWebDrop}
          onOpenUrl={onOpenUrl}
        />
      ) : (
        <section className="panel web-drop-panel">
          <div className="global-share-row">
            <div className="global-share-copy">
              <h3 className="panel-title-inline">
                <Link2 size={16} className="accent-icon" />
                <span>Receive from Any Browser (No App Needed)</span>
              </h3>
              <p className="muted-sm">
                Open a temporary upload page on your Wi-Fi so any phone or laptop can drop files
                or text straight into your save folder.
              </p>
              <div className="pin-inline-row">
                <label className="pin-checkbox">
                  <input
                    type="checkbox"
                    checked={usePin}
                    onChange={(e) => handleTogglePin(e.target.checked)}
                  />
                  <Lock size={12} />
                  <span>Protect with PIN</span>
                </label>
                {usePin && (
                  <input
                    className="pin-input"
                    type="text"
                    inputMode="numeric"
                    maxLength={8}
                    aria-label="Browser drop PIN"
                    placeholder="4-digit PIN"
                    value={webPin}
                    onChange={(e) => setWebPin(e.target.value)}
                  />
                )}
              </div>
            </div>
            <button
              className="btn-secondary"
              type="button"
              disabled={busy || !outputDir}
              onClick={handleStartBrowserDrop}
            >
              <Link2 size={15} />
              <span>{busy ? "Starting..." : "Open Browser Drop"}</span>
            </button>
          </div>
        </section>
      )}
    </div>
  );
});
