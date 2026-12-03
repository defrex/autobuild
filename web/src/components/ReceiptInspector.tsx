import { useEffect, useRef, useState } from "react";
import {
  Check,
  CheckCircle2,
  Copy,
  FileCheck2,
  ShieldAlert,
  X,
  XCircle,
} from "lucide-react";
import { fetchReceiptDetail, isAbortError } from "../api/client";
import type { ReceiptDetailResponse } from "../api/types";
import { formatDuration, shortSha } from "../utils/format";

export interface ReceiptInspectorProps {
  receiptId: string;
  onClose: () => void;
}

function CopySha({ label, value }: { label: string; value: string }) {
  const [copied, setCopied] = useState(false);

  const handleCopy = () => {
    if (typeof navigator !== "undefined" && navigator.clipboard) {
      navigator.clipboard.writeText(value).catch(() => {});
    }
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1400);
  };

  return (
    <div className="sha-box">
      <span className="sha-box__label">{label}</span>
      <code className="sha-box__value mono" title={value}>
        {shortSha(value, 16)}
      </code>
      <button
        type="button"
        className="icon-btn icon-btn--xs"
        onClick={handleCopy}
        aria-label={`Copy ${label}`}
        title={`Copy full ${label}`}
      >
        {copied ? <Check size={12} /> : <Copy size={12} />}
      </button>
    </div>
  );
}

export function ReceiptInspector({
  receiptId,
  onClose,
}: ReceiptInspectorProps) {
  const [detail, setDetail] = useState<ReceiptDetailResponse | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const reqIdRef = useRef(0);

  useEffect(() => {
    const reqId = ++reqIdRef.current;
    const controller = new AbortController();
    setLoading(true);
    setError(null);
    setDetail(null);

    fetchReceiptDetail(receiptId, controller.signal)
      .then((data) => {
        if (reqId !== reqIdRef.current || controller.signal.aborted) {
          return;
        }
        setDetail(data);
        setLoading(false);
      })
      .catch((err) => {
        if (reqId !== reqIdRef.current || isAbortError(err)) {
          return;
        }
        setError(
          err instanceof Error
            ? err.message
            : "Failed to load verify receipt",
        );
        setLoading(false);
      });

    return () => {
      controller.abort();
    };
  }, [receiptId]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose]);

  const receipt = detail?.receipt;

  return (
    <div
      className="drawer-overlay"
      role="dialog"
      aria-modal="true"
      aria-label={`Receipt Inspector ${receiptId}`}
      data-testid="receipt-inspector"
    >
      <div className="drawer-backdrop" onClick={onClose} />
      <div className="drawer drawer--wide">
        <header className="drawer__header">
          <div className="drawer__title-group">
            <div className="drawer__title-row">
              <FileCheck2 size={16} />
              <h2 className="drawer__title">Verify Receipt</h2>
              <span className="mono drawer__id">{receiptId}</span>
              {receipt && (
                <>
                  <span
                    className={`pill ${
                      receipt.passed ? "pill--emerald" : "pill--rose"
                    }`}
                  >
                    {receipt.passed ? (
                      <>
                        <CheckCircle2 size={11} /> Passed
                      </>
                    ) : (
                      <>
                        <XCircle size={11} /> Failed
                      </>
                    )}
                  </span>
                  <span
                    className={`pill ${
                      receipt.clean ? "pill--emerald" : "pill--amber"
                    }`}
                  >
                    {receipt.clean ? (
                      "Clean tree"
                    ) : (
                      <>
                        <ShieldAlert size={11} /> Dirty tree
                      </>
                    )}
                  </span>
                </>
              )}
            </div>
          </div>

          <button
            type="button"
            className="icon-btn"
            onClick={onClose}
            aria-label="Close receipt inspector"
          >
            <X size={16} />
          </button>
        </header>

        <div className="drawer__body receipt-body">
          {loading ? (
            <div className="empty-state">Loading verify receipt...</div>
          ) : error ? (
            <div className="error-banner" role="alert">
              {error}
            </div>
          ) : !detail || !receipt ? null : (
            <>
              <div className="receipt-shas">
                <CopySha label="Commit SHA" value={receipt.commit_sha} />
                <CopySha label="Tree SHA" value={receipt.tree_sha} />
              </div>

              <section className="receipt-section">
                <h3 className="receipt-section__title">Commands</h3>
                <div className="cmd-table-wrap">
                  <table className="cmd-table">
                    <thead>
                      <tr>
                        <th>Command</th>
                        <th>Exit</th>
                        <th>Duration</th>
                      </tr>
                    </thead>
                    <tbody>
                      {receipt.commands.map((cmd, idx) => (
                        <tr key={`${cmd.cmd}-${idx}`}>
                          <td className="mono">{cmd.cmd}</td>
                          <td>
                            <span
                              className={`pill mono ${
                                cmd.exit_code === 0
                                  ? "pill--emerald"
                                  : "pill--rose"
                              }`}
                            >
                              {cmd.exit_code}
                            </span>
                          </td>
                          <td className="mono">
                            {formatDuration(cmd.duration_ms)}
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              </section>

              <section className="receipt-section receipt-section--log">
                <h3 className="receipt-section__title">Verification Log</h3>
                {detail.log_available ? (
                  <pre className="raw-log" data-testid="receipt-log">
                    {detail.log || "(verification log is empty)"}
                  </pre>
                ) : (
                  <div
                    className="empty-state empty-state--compact"
                    data-testid="receipt-log-unavailable"
                  >
                    Verification log artifact is unavailable ({receipt.log_path}
                    ).
                  </div>
                )}
              </section>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
