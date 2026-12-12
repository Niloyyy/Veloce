import { Check, Copy, ExternalLink, Link2, Lock, Square } from "lucide-react";
import { useEffect, useState } from "react";
import type { WebDropInfo } from "../types/veloce";
import { formatBytes } from "../utils/format";

interface WebDropCardProps {
  info: WebDropInfo;
  outputDir?: string;
  onStop: () => void;
  onOpenUrl: (url: string) => void;
}

export function WebDropCard({ info, outputDir, onStop, onOpenUrl }: WebDropCardProps) {
  const [qrDataUrl, setQrDataUrl] = useState<string | null>(null);
  const [copiedUrl, setCopiedUrl] = useState<string | null>(null);
  const [showAltUrls, setShowAltUrls] = useState(false);

  useEffect(() => {
    let active = true;
    import("qrcode")
      .then((mod) =>
        mod.toDataURL(info.url, {
          width: 184,
          margin: 1,
          color: {
            dark: "#0f172a",
            light: "#ffffff",
          },
        }),
      )
      .then((url) => {
        if (active) setQrDataUrl(url);
      })
      .catch(() => {
        if (active) setQrDataUrl("");
      });
    return () => {
      active = false;
    };
  }, [info.url]);

  const handleCopy = async (url: string) => {
    try {
      await navigator.clipboard.writeText(url);
      setCopiedUrl(url);
      setTimeout(() => setCopiedUrl((prev) => (prev === url ? null : prev)), 1800);
    } catch {
      // Clipboard API unavailable.
    }
  };

  const isSend = info.mode === "send";
  const summaryLabel = isSend
    ? info.fileCount > 0
      ? `${info.fileCount} ${info.fileCount === 1 ? "file" : "files"} • ${formatBytes(info.totalSize)}`
      : "Text note"
    : outputDir
      ? `Saving to ${outputDir.split(/[\\/]/).filter(Boolean).pop() ?? outputDir}`
      : "Ready for uploads";

  return (
    <div className="ticket-card web-drop-card">
      <div className="ticket-header">
        <div className="ticket-title-row">
          <Link2 size={16} className="accent-icon" />
          <h3>{isSend ? "Browser Link Ready" : "Browser Drop Ready"}</h3>
          {info.pin && (
            <span className="pin-pill" title="PIN required to open this browser drop">
              <Lock size={11} />
              <span>PIN {info.pin}</span>
            </span>
          )}
        </div>
        <div className="ticket-header-actions">
          <span className="muted-xs">{summaryLabel}</span>
          <button
            className="btn-secondary btn-sm"
            type="button"
            title="Stop browser link server"
            onClick={onStop}
          >
            <Square size={12} />
            <span>Stop</span>
          </button>
        </div>
      </div>

      <div className="ticket-body">
        <div className="qr-frame">
          {qrDataUrl ? (
            <img src={qrDataUrl} alt="Browser Link QR Code" width={144} height={144} />
          ) : (
            <div className="qr-placeholder">
              {qrDataUrl === null ? "Generating QR..." : "QR unavailable. Copy the URL to open."}
            </div>
          )}
        </div>

        <div className="ticket-meta">
          <p className="muted-sm">
            {isSend
              ? "Scan with any phone camera or open this link in a browser on the same Wi-Fi to download — no app install required."
              : "Scan with any phone camera or open this link in a browser on the same Wi-Fi to upload files or text directly to this device."}
          </p>

          <div className="ticket-code-box">
            <code className="ticket-code-text" title={info.url}>
              {info.url}
            </code>
            <button
              className="btn-primary btn-sm"
              type="button"
              onClick={() => handleCopy(info.url)}
            >
              {copiedUrl === info.url ? <Check size={14} /> : <Copy size={14} />}
              <span>{copiedUrl === info.url ? "Copied!" : "Copy"}</span>
            </button>
            <button
              className="btn-secondary btn-sm"
              type="button"
              title="Open in local browser"
              onClick={() => onOpenUrl(info.url)}
            >
              <ExternalLink size={13} />
            </button>
          </div>

          {info.alternateUrls.length > 0 && (
            <div className="web-drop-alt-wrap">
              <button
                type="button"
                className="web-drop-alt-toggle"
                onClick={() => setShowAltUrls((v) => !v)}
              >
                {showAltUrls
                  ? "Hide alternate network links"
                  : `Other network interfaces (${info.alternateUrls.length})`}
              </button>
              {showAltUrls && (
                <div className="web-drop-alt-list">
                  {info.alternateUrls.map((alt) => (
                    <div key={alt} className="web-drop-alt-row">
                      <code className="muted-xs truncate" title={alt}>
                        {alt}
                      </code>
                      <button
                        type="button"
                        className="btn-secondary btn-sm"
                        onClick={() => handleCopy(alt)}
                      >
                        {copiedUrl === alt ? <Check size={12} /> : <Copy size={12} />}
                        <span>{copiedUrl === alt ? "Copied" : "Copy"}</span>
                      </button>
                    </div>
                  ))}
                </div>
              )}
            </div>
          )}

          <span className="field-hint">
            Runs locally on your Wi-Fi / Hotspot. Click <strong>Stop</strong> anytime to close the
            link immediately.
          </span>
        </div>
      </div>
    </div>
  );
}
