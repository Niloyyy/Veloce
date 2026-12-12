import {
  ChevronDown,
  ClipboardPaste,
  FileText,
  FileUp,
  FolderPlus,
  Globe,
  Laptop,
  Link2,
  Lock,
  MessageSquareText,
  QrCode,
  Send,
  Shield,
  ShieldCheck,
  Trash2,
  UploadCloud,
  X,
} from "lucide-react";
import { memo, useEffect, useState } from "react";
import type { PeerDto, StartSessionResult, WebDropInfo } from "../types/veloce";
import { QrCodeCard } from "./QrCodeCard";
import { WebDropCard } from "./WebDropCard";

interface SendViewProps {
  peers: PeerDto[];
  selectedPaths: string[];
  trustedNodeIds: ReadonlySet<string>;
  activeSession: StartSessionResult | null;
  activeWebDrop: WebDropInfo | null;
  hasRelay: boolean;
  busy: boolean;
  incomingTextDraft?: { id: number; text: string } | null;
  onAddPaths: (paths: string[]) => void;
  onRemovePath: (path: string) => void;
  onClearPaths: () => void;
  onStartSession: (paths: string[], targetPeerNodeId?: string) => Promise<void>;
  onSendText: (text: string, targetPeerNodeId?: string) => Promise<void>;
  onStartWebSend: (paths: string[], text?: string, pin?: string) => Promise<void>;
  onStopWebDrop: () => void;
  onOpenUrl: (url: string) => void;
  onToggleTrustPeer: (peer: PeerDto) => void;
  onStopSharing: () => void;
}

function fileBaseName(filePath: string): string {
  const parts = filePath.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? filePath;
}

function parentFolderHint(filePath: string): string {
  const parts = filePath.split(/[\\/]/).filter(Boolean);
  if (parts.length <= 1) return "";
  return parts.slice(-3, -1).join("/");
}

export const SendView = memo(function SendView({
  peers,
  selectedPaths,
  trustedNodeIds,
  activeSession,
  activeWebDrop,
  hasRelay,
  busy,
  incomingTextDraft,
  onAddPaths,
  onRemovePath,
  onClearPaths,
  onStartSession,
  onSendText,
  onStartWebSend,
  onStopWebDrop,
  onOpenUrl,
  onToggleTrustPeer,
  onStopSharing,
}: SendViewProps) {
  const [quickText, setQuickText] = useState("");
  const [textOpen, setTextOpen] = useState(false);
  const [dragging, setDragging] = useState(false);
  const [usePin, setUsePin] = useState(false);
  const [webPin, setWebPin] = useState("");

  useEffect(() => {
    if (incomingTextDraft && incomingTextDraft.text.trim().length > 0) {
      setQuickText(incomingTextDraft.text);
      setTextOpen(true);
    }
  }, [incomingTextDraft]);

  const handleSelectFiles = async () => {
    const picked = (await window.veloce?.pickFiles()) ?? [];
    if (picked.length > 0) {
      onAddPaths(picked);
    }
  };

  const handleSelectFolders = async () => {
    const picked = (await window.veloce?.pickFolders()) ?? [];
    if (picked.length > 0) {
      onAddPaths(picked);
    }
  };

  const handleDrop = (e: React.DragEvent<HTMLDivElement>) => {
    e.preventDefault();
    setDragging(false);
    const files = Array.from(e.dataTransfer.files);
    const paths = files
      .map((f) => window.veloce?.getPathForFile(f) ?? "")
      .filter((p) => p.length > 0);
    if (paths.length > 0) {
      onAddPaths(paths);
    }
  };

  const handleSendToLanPeer = async (peer: PeerDto) => {
    let paths = selectedPaths;
    if (paths.length === 0) {
      paths = (await window.veloce?.pickFiles()) ?? [];
      if (paths.length === 0) return;
      onAddPaths(paths);
    }
    await onStartSession(paths, peer.nodeId);
  };

  const handleCreateGlobalCode = async () => {
    let paths = selectedPaths;
    if (paths.length === 0) {
      paths = (await window.veloce?.pickFiles()) ?? [];
      if (paths.length === 0) return;
      onAddPaths(paths);
    }
    await onStartSession(paths);
  };

  const handleTogglePin = (checked: boolean) => {
    setUsePin(checked);
    if (checked && webPin.trim().length === 0) {
      setWebPin(String(Math.floor(1000 + Math.random() * 9000)));
    }
  };

  const handleStartBrowserLink = async () => {
    let paths = selectedPaths;
    const text = quickText.trim() || undefined;
    if (paths.length === 0 && !text) {
      paths = (await window.veloce?.pickFiles()) ?? [];
      if (paths.length === 0) return;
      onAddPaths(paths);
    }
    const pin = usePin && webPin.trim().length > 0 ? webPin.trim() : undefined;
    await onStartWebSend(paths, text, pin);
  };

  const handlePasteClipboard = async () => {
    try {
      const text = await navigator.clipboard.readText();
      if (text) {
        setQuickText(text);
        setTextOpen(true);
      }
    } catch {
      setTextOpen(true);
    }
  };

  const handleBeamText = async (targetPeerNodeId?: string) => {
    const trimmed = quickText.trim();
    if (!trimmed) return;
    await onSendText(trimmed, targetPeerNodeId);
    if (targetPeerNodeId) {
      setQuickText("");
      setTextOpen(false);
    }
  };

  const hasQuickText = quickText.trim().length > 0;

  return (
    <div className="view-stack">
      <div
        className={`dropzone ${dragging ? "dropzone-active" : ""} ${selectedPaths.length > 0 ? "dropzone-has-files" : ""}`}
        onDragOver={(e) => {
          e.preventDefault();
          setDragging(true);
        }}
        onDragLeave={(event) => {
          if (!event.currentTarget.contains(event.relatedTarget as Node | null)) {
            setDragging(false);
          }
        }}
        onDrop={handleDrop}
      >
        {selectedPaths.length === 0 ? (
          <>
            <div className="dropzone-icon">
              <UploadCloud size={24} />
            </div>
            <h2>Choose files or drop them here</h2>
            <p className="muted-sm">
              Send directly to devices on your Wi-Fi or anywhere with a share code.
            </p>
            <div className="dropzone-buttons">
              <button
                className="btn-primary"
                type="button"
                disabled={busy}
                onClick={handleSelectFiles}
              >
                <FileUp size={16} />
                <span>Select Files</span>
              </button>
              <button
                className="btn-secondary"
                type="button"
                disabled={busy}
                onClick={handleSelectFolders}
              >
                <FolderPlus size={16} />
                <span>Select Folder</span>
              </button>
            </div>
          </>
        ) : (
          <div className="staged-files-box">
            <div className="staged-header">
              <div className="staged-title-group">
                <strong>
                  {selectedPaths.length}{" "}
                  {selectedPaths.length === 1 ? "file selected" : "files selected"}
                </strong>
                <span className="muted-xs">Click × to unselect any file</span>
              </div>
              <div className="staged-header-actions">
                <button
                  className="btn-secondary btn-sm"
                  type="button"
                  disabled={busy}
                  onClick={handleSelectFiles}
                >
                  <FileUp size={13} />
                  <span>+ Files</span>
                </button>
                <button
                  className="btn-secondary btn-sm"
                  type="button"
                  disabled={busy}
                  onClick={handleSelectFolders}
                >
                  <FolderPlus size={13} />
                  <span>+ Folder</span>
                </button>
                <button
                  className="btn-ghost-danger btn-sm"
                  type="button"
                  disabled={busy}
                  onClick={onClearPaths}
                  title="Unselect all files"
                >
                  <Trash2 size={13} />
                  <span>Clear</span>
                </button>
              </div>
            </div>

            <ul className="staged-file-list">
              {selectedPaths.map((p) => {
                const name = fileBaseName(p);
                const folder = parentFolderHint(p);
                return (
                  <li key={p} className="staged-file-item" title={p}>
                    <FileText size={15} className="staged-file-icon" />
                    <div className="staged-file-text">
                      <span className="staged-file-name">{name}</span>
                      {folder && <span className="muted-xs">{folder}</span>}
                    </div>
                    <button
                      type="button"
                      className="file-remove-btn"
                      aria-label={`Remove ${name}`}
                      title={`Unselect ${name}`}
                      onClick={() => onRemovePath(p)}
                    >
                      <X size={14} />
                    </button>
                  </li>
                );
              })}
            </ul>
          </div>
        )}
      </div>

      <section className="panel">
        <div className="panel-header">
          <div className="panel-title-inline">
            <span className="pulse-dot" />
            <h3>Nearby Devices</h3>
          </div>
          <span className="muted-xs">
            {peers.length > 0 ? `${peers.length} on your Wi-Fi` : "Same Wi-Fi / Ethernet"}
          </span>
        </div>

        {peers.length === 0 ? (
          <div className="empty-state">
            <Laptop size={19} />
            <p className="muted-sm">
              Open Veloce on another phone or computer on the same Wi-Fi — it will show up here
              automatically.
            </p>
          </div>
        ) : (
          <div className="peers-grid">
            {peers.map((peer) => {
              const isTrusted = trustedNodeIds.has(peer.nodeId);
              return (
                <div key={peer.nodeId} className="peer-card peer-card-row">
                  <div className="peer-avatar">
                    <Laptop size={17} />
                  </div>
                  <div className="peer-info">
                    <div className="peer-name-row">
                      <strong>{peer.deviceName}</strong>
                      {isTrusted && (
                        <span
                          className="trusted-pill"
                          title="Auto-accepts incoming files from this device"
                        >
                          <ShieldCheck size={11} />
                          Trusted
                        </span>
                      )}
                    </div>
                    <span className="muted-xs">Ready on local network</span>
                  </div>
                  <div className="peer-card-actions">
                    <button
                      type="button"
                      className={`icon-btn ${isTrusted ? "icon-btn-trusted" : ""}`}
                      title={
                        isTrusted
                          ? `Stop auto-accepting from ${peer.deviceName}`
                          : `Always accept files from ${peer.deviceName}`
                      }
                      onClick={() => onToggleTrustPeer(peer)}
                    >
                      {isTrusted ? <ShieldCheck size={15} /> : <Shield size={15} />}
                    </button>
                    {hasQuickText && (
                      <button
                        type="button"
                        className="btn-secondary btn-sm"
                        disabled={busy}
                        onClick={() => handleBeamText(peer.nodeId)}
                        title={`Send text to ${peer.deviceName}`}
                      >
                        <MessageSquareText size={13} />
                        <span>Text</span>
                      </button>
                    )}
                    <button
                      type="button"
                      className="btn-primary btn-sm"
                      disabled={busy}
                      onClick={() => handleSendToLanPeer(peer)}
                    >
                      <Send size={13} />
                      <span>
                        {selectedPaths.length > 0
                          ? `Send (${selectedPaths.length})`
                          : "Send"}
                      </span>
                    </button>
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </section>

      {activeWebDrop?.mode === "send" ? (
        <WebDropCard
          key={activeWebDrop.url}
          info={activeWebDrop}
          onStop={onStopWebDrop}
          onOpenUrl={onOpenUrl}
        />
      ) : (
        <section className="panel web-drop-panel">
          <div className="global-share-row">
            <div className="global-share-copy">
              <h3 className="panel-title-inline">
                <Link2 size={16} className="accent-icon" />
                <span>Browser Link (No App Needed)</span>
              </h3>
              <p className="muted-sm">
                Share with any phone, tablet, or computer on your Wi-Fi — they just scan a QR or
                open a link in their browser.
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
                    aria-label="Browser link PIN"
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
              disabled={busy}
              onClick={handleStartBrowserLink}
            >
              <Link2 size={15} />
              <span>
                {busy
                  ? "Starting..."
                  : selectedPaths.length > 0
                    ? `Browser Link (${selectedPaths.length})`
                    : hasQuickText
                      ? "Share Text via Browser"
                      : "Browser Link"}
              </span>
            </button>
          </div>
        </section>
      )}

      {activeSession ? (
        <QrCodeCard
          key={activeSession.qrUri}
          session={activeSession}
          hasRelay={hasRelay}
          onStopSharing={onStopSharing}
        />
      ) : (
        <section className="panel global-share-panel">
          <div className="global-share-row">
            <div className="global-share-copy">
              <h3 className="panel-title-inline">
                <Globe size={16} className="accent-icon" />
                <span>Send Anywhere (Internet Link / QR)</span>
              </h3>
              <p className="muted-sm">
                Not on the same Wi-Fi? Create a one-time share code — the recipient pastes it in{" "}
                <strong>Receive</strong> (or scans the QR on phone) to download directly.
              </p>
            </div>
            <button
              className="btn-primary"
              type="button"
              disabled={busy}
              onClick={handleCreateGlobalCode}
            >
              <QrCode size={15} />
              <span>
                {busy
                  ? "Creating..."
                  : selectedPaths.length > 0
                    ? `Create Share Code (${selectedPaths.length})`
                    : "Create Share Code"}
              </span>
            </button>
          </div>
        </section>
      )}

      <section className="panel quick-text-panel">
        <div className="quick-text-bar">
          <button
            type="button"
            className="quick-text-toggle"
            onClick={() => setTextOpen((v) => !v)}
            aria-expanded={textOpen}
          >
            <MessageSquareText size={15} className="accent-icon" />
            <span>Send a Text Note or Link</span>
            <ChevronDown
              size={15}
              className={`chevron-icon ${textOpen ? "chevron-open" : ""}`}
            />
          </button>
          <button
            className="btn-secondary btn-sm"
            type="button"
            disabled={busy}
            onClick={handlePasteClipboard}
            title="Paste text or link from clipboard"
          >
            <ClipboardPaste size={13} />
            <span>Paste &amp; Send</span>
          </button>
        </div>

        {textOpen && (
          <div className="quick-text-Expanded">
            <textarea
              className="text-input quick-text-input"
              rows={2}
              value={quickText}
              onChange={(e) => setQuickText(e.target.value)}
              placeholder="Type or paste a link, Wi-Fi password, or note..."
            />
            <div className="quick-text-actions">
              <span className="muted-xs">
                {hasQuickText
                  ? "Click Text on a nearby device above, or share with a QR code."
                  : "Encrypted end-to-end across Wi-Fi or Share Code."}
              </span>
              <div className="panel-header-actions">
                {hasQuickText && (
                  <button
                    className="btn-secondary btn-sm"
                    type="button"
                    disabled={busy}
                    onClick={() => setQuickText("")}
                  >
                    <X size={13} />
                    <span>Clear</span>
                  </button>
                )}
                <button
                  className="btn-primary btn-sm"
                  type="button"
                  disabled={busy || !hasQuickText}
                  onClick={() => handleBeamText()}
                >
                  <QrCode size={13} />
                  <span>Share via Code / QR</span>
                </button>
              </div>
            </div>
          </div>
        )}
      </section>
    </div>
  );
});
