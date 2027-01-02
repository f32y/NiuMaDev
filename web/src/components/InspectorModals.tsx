import { Copy, Loader2, Square, X } from "lucide-react";
import { useMemo } from "react";
import { t } from "../i18n";
import { HTML_RENDER_DOCUMENT_CSP } from "../protocol/generated";
import type { DiffResultPayload, WebGroupedRow } from "../protocol/types";
import { useAppStore } from "../state/appStore";
import { computeToolDiffJson, isWasmReady, wrapHtmlRenderDocument } from "../wasm/loader";
import { TranscriptRow } from "./TranscriptRow";

export function InspectorModals() {
  const locale = useAppStore((s) => s.locale);
  const diffModal = useAppStore((s) => s.diffModal);
  const closeDiffModal = useAppStore((s) => s.closeDiffModal);
  const htmlPreview = useAppStore((s) => s.htmlPreview);
  const closeHtmlPreview = useAppStore((s) => s.closeHtmlPreview);
  const subagentDrawer = useAppStore((s) => s.subagentDrawer);
  const loadOlderSubagentPage = useAppStore((s) => s.loadOlderSubagentPage);
  const stopSubagent = useAppStore((s) => s.stopSubagent);
  const closeSubagent = useAppStore((s) => s.closeSubagent);
  const bgTaskDrawer = useAppStore((s) => s.bgTaskDrawer);
  const loadEarlierBgTaskOutput = useAppStore((s) => s.loadEarlierBgTaskOutput);
  const stopBgTask = useAppStore((s) => s.stopBgTask);
  const closeBgTask = useAppStore((s) => s.closeBgTask);
  const outlineDrawer = useAppStore((s) => s.outlineDrawer);
  const closeOutline = useAppStore((s) => s.closeOutline);
  const showToast = useAppStore((s) => s.showToast);

  const computedDiff = useMemo<DiffResultPayload | null>(() => {
    if (!diffModal) return null;
    try {
      return JSON.parse(computeToolDiffJson(JSON.stringify(diffModal.diff))) as DiffResultPayload;
    } catch {
      return null;
    }
  }, [diffModal]);

  const subagentRows = useMemo<WebGroupedRow[]>(() => {
    if (!subagentDrawer?.rowsJson) return [];
    try {
      const parsed = JSON.parse(subagentDrawer.rowsJson) as { rows?: WebGroupedRow[] };
      return parsed.rows ?? [];
    } catch {
      return [];
    }
  }, [subagentDrawer?.rowsJson]);

  const wrappedHtmlPreview = useMemo<string>(() => {
    if (!htmlPreview?.html) return "";
    if (isWasmReady()) {
      return wrapHtmlRenderDocument(htmlPreview.html);
    }
    const metaCsp = HTML_RENDER_DOCUMENT_CSP.replace(/^sandbox\s+[^;]+;\s*/i, "");
    return `<meta http-equiv="Content-Security-Policy" content="${metaCsp}">${htmlPreview.html}`;
  }, [htmlPreview?.html]);

  return (
    <>
      {/* WASM imara-diff Viewer Modal */}
      {diffModal && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center p-4"
          style={{ background: "rgba(0,0,0,0.52)" }}
          onClick={(e) => {
            if (e.target === e.currentTarget) closeDiffModal();
          }}
        >
          <div
            className="w-full max-w-4xl max-h-[85vh] flex flex-col rounded-2xl border shadow-2xl overflow-hidden"
            style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
          >
            <div
              className="flex items-center justify-between gap-2 px-4 py-3 border-b"
              style={{ borderColor: "var(--nmd-rule)" }}
            >
              <span className="text-sm font-mono font-semibold truncate">{diffModal.title}</span>
              <div className="flex items-center gap-2 shrink-0">
                {computedDiff?.unifiedPatch && (
                  <button
                    type="button"
                    onClick={() => {
                      void navigator.clipboard.writeText(computedDiff.unifiedPatch);
                      showToast("success", t(locale, "copied"));
                    }}
                    className="inline-flex items-center gap-1 rounded-lg px-2.5 py-1 text-xs cursor-pointer"
                    style={{ background: "var(--nmd-fill)" }}
                  >
                    <Copy className="h-3.5 w-3.5" />
                    {t(locale, "copyPatch")}
                  </button>
                )}
                <button
                  type="button"
                  onClick={closeDiffModal}
                  className="rounded-lg p-1.5 cursor-pointer"
                  style={{ background: "var(--nmd-fill)" }}
                >
                  <X className="h-4 w-4" />
                </button>
              </div>
            </div>

            <div className="flex-1 overflow-auto font-mono text-xs">
              {diffModal.isLoading ? (
                <div className="flex items-center justify-center py-12">
                  <Loader2 className="h-5 w-5 animate-spin" style={{ color: "var(--nmd-accent)" }} />
                </div>
              ) : diffModal.error ? (
                <div className="p-4 text-xs" style={{ color: "var(--nmd-danger)" }}>
                  {diffModal.error}
                </div>
              ) : (
                computedDiff?.lines.map((line, idx) => {
                  const bg =
                    line.lineType === "added"
                      ? "var(--nmd-diff-added-bg)"
                      : line.lineType === "deleted"
                        ? "var(--nmd-diff-deleted-bg)"
                        : line.lineType === "gap"
                          ? "var(--nmd-fill)"
                          : "transparent";

                  const fg =
                    line.lineType === "added"
                      ? "var(--nmd-diff-added-text)"
                      : line.lineType === "deleted"
                        ? "var(--nmd-diff-deleted-text)"
                        : "var(--nmd-ink)";

                  return (
                    <div
                      key={idx}
                      className="flex px-3 py-0.5 whitespace-pre"
                      style={{ background: bg, color: fg }}
                    >
                      <span className="w-10 shrink-0 text-right pr-2 opacity-50 select-none">
                        {line.oldLine ?? ""}
                      </span>
                      <span className="w-10 shrink-0 text-right pr-3 opacity-50 select-none">
                        {line.newLine ?? ""}
                      </span>
                      <span className="w-4 shrink-0 select-none">
                        {line.lineType === "added"
                          ? "+"
                          : line.lineType === "deleted"
                            ? "-"
                            : line.lineType === "gap"
                              ? "…"
                              : " "}
                      </span>
                      <span className="flex-1">{line.text}</span>
                    </div>
                  );
                })
              )}
            </div>
          </div>
        </div>
      )}

      {/* Sandboxed HTML Render Modal (strictly NO allow-same-origin) */}
      {htmlPreview && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center p-4"
          style={{ background: "rgba(0,0,0,0.52)" }}
          onClick={(e) => {
            if (e.target === e.currentTarget) closeHtmlPreview();
          }}
        >
          <div
            className="w-full max-w-4xl h-[82vh] flex flex-col rounded-2xl border shadow-2xl overflow-hidden"
            style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
          >
            <div
              className="flex items-center justify-between gap-2 px-4 py-3 border-b"
              style={{ borderColor: "var(--nmd-rule)" }}
            >
              <span className="text-sm font-semibold truncate">
                {htmlPreview.title || t(locale, "htmlPreview")}
              </span>
              <button
                type="button"
                onClick={closeHtmlPreview}
                className="rounded-lg p-1.5 cursor-pointer"
                style={{ background: "var(--nmd-fill)" }}
              >
                <X className="h-4 w-4" />
              </button>
            </div>

            {htmlPreview.isLoading ? (
              <div className="flex-1 flex items-center justify-center">
                <Loader2 className="h-5 w-5 animate-spin" style={{ color: "var(--nmd-accent)" }} />
              </div>
            ) : htmlPreview.error ? (
              <div className="p-4 text-xs" style={{ color: "var(--nmd-danger)" }}>
                {htmlPreview.error}
              </div>
            ) : (
              <iframe
                title={htmlPreview.title}
                sandbox="allow-scripts"
                referrerPolicy="no-referrer"
                srcDoc={wrappedHtmlPreview}
                className="flex-1 w-full bg-white border-0"
              />
            )}
          </div>
        </div>
      )}

      {/* Live Subagent Drawer */}
      {subagentDrawer && (
        <div
          className="fixed inset-0 z-50 flex justify-end"
          style={{ background: "rgba(0,0,0,0.42)" }}
          onClick={(e) => {
            if (e.target === e.currentTarget) closeSubagent();
          }}
        >
          <div
            className="w-full max-w-2xl h-full flex flex-col border-l shadow-2xl"
            style={{ background: "var(--nmd-transcript)", borderColor: "var(--nmd-rule)" }}
          >
            <div
              className="flex items-center justify-between gap-2 px-4 py-3 border-b safe-top"
              style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
            >
              <div className="min-w-0">
                <div className="text-sm font-semibold truncate">
                  {subagentDrawer.summary?.label || t(locale, "subagent")}
                </div>
                <div className="text-[11px]" style={{ color: "var(--nmd-secondary)" }}>
                  {subagentDrawer.summary?.status ?? "loading"}
                </div>
              </div>
              <div className="flex items-center gap-2 shrink-0">
                {subagentDrawer.summary?.canStop && (
                  <button
                    type="button"
                    onClick={() => void stopSubagent()}
                    className="inline-flex items-center gap-1 rounded-lg px-2.5 py-1 text-xs font-medium cursor-pointer"
                    style={{ background: "var(--nmd-danger)", color: "#ffffff" }}
                  >
                    <Square className="h-3 w-3 fill-current" />
                    {t(locale, "stopTask")}
                  </button>
                )}
                <button
                  type="button"
                  onClick={closeSubagent}
                  className="rounded-lg p-1.5 cursor-pointer"
                  style={{ background: "var(--nmd-fill)" }}
                >
                  <X className="h-4 w-4" />
                </button>
              </div>
            </div>

            <div className="flex-1 overflow-y-auto p-4 space-y-3">
              {subagentDrawer.hasOlder && !subagentDrawer.isLoading && !subagentDrawer.error && (
                <div className="flex justify-center pb-2">
                  <button
                    type="button"
                    onClick={() => void loadOlderSubagentPage()}
                    className="rounded-full px-4 py-1.5 text-xs font-medium border cursor-pointer"
                    style={{
                      background: "var(--nmd-card)",
                      borderColor: "var(--nmd-rule)",
                      color: "var(--nmd-secondary)",
                    }}
                  >
                    {t(locale, "loadOlder")}
                  </button>
                </div>
              )}
              {subagentDrawer.isLoading ? (
                <div className="flex justify-center py-8">
                  <Loader2 className="h-5 w-5 animate-spin" style={{ color: "var(--nmd-accent)" }} />
                </div>
              ) : subagentDrawer.error ? (
                <div className="text-xs" style={{ color: "var(--nmd-danger)" }}>
                  {subagentDrawer.error}
                </div>
              ) : (
                subagentRows.map((row, idx) => (
                  <TranscriptRow
                    key={idx}
                    hostId={subagentDrawer.hostId}
                    chatId={subagentDrawer.chatId}
                    subagentId={subagentDrawer.subagentId}
                    row={row}
                  />
                ))
              )}
            </div>
          </div>
        </div>
      )}

      {/* Live Background Task Output Drawer */}
      {bgTaskDrawer && (
        <div
          className="fixed inset-0 z-50 flex justify-end"
          style={{ background: "rgba(0,0,0,0.42)" }}
          onClick={(e) => {
            if (e.target === e.currentTarget) closeBgTask();
          }}
        >
          <div
            className="w-full max-w-2xl h-full flex flex-col border-l shadow-2xl"
            style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
          >
            <div
              className="flex items-center justify-between gap-2 px-4 py-3 border-b safe-top"
              style={{ borderColor: "var(--nmd-rule)" }}
            >
              <div className="min-w-0">
                <div className="text-sm font-semibold truncate">
                  {bgTaskDrawer.snapshot?.summary.label || t(locale, "backgroundTask")}
                </div>
                <div className="text-[11px] font-mono truncate" style={{ color: "var(--nmd-secondary)" }}>
                  {bgTaskDrawer.snapshot?.summary.command || bgTaskDrawer.taskId}
                </div>
              </div>
              <div className="flex items-center gap-2 shrink-0">
                {bgTaskDrawer.snapshot?.summary.canStop && (
                  <button
                    type="button"
                    onClick={() => void stopBgTask()}
                    className="inline-flex items-center gap-1 rounded-lg px-2.5 py-1 text-xs font-medium cursor-pointer"
                    style={{ background: "var(--nmd-danger)", color: "#ffffff" }}
                  >
                    <Square className="h-3 w-3 fill-current" />
                    {t(locale, "stopTask")}
                  </button>
                )}
                <button
                  type="button"
                  onClick={closeBgTask}
                  className="rounded-lg p-1.5 cursor-pointer"
                  style={{ background: "var(--nmd-fill)" }}
                >
                  <X className="h-4 w-4" />
                </button>
              </div>
            </div>

            <div className="flex-1 overflow-auto p-3">
              {bgTaskDrawer.isLoading ? (
                <div className="flex justify-center py-8">
                  <Loader2 className="h-5 w-5 animate-spin" style={{ color: "var(--nmd-accent)" }} />
                </div>
              ) : bgTaskDrawer.error ? (
                <div className="text-xs" style={{ color: "var(--nmd-danger)" }}>
                  {bgTaskDrawer.error}
                </div>
              ) : (
                <div className="space-y-2 min-h-full flex flex-col">
                  {bgTaskDrawer.snapshot?.hasEarlier && (
                    <button
                      type="button"
                      onClick={() => void loadEarlierBgTaskOutput()}
                      className="self-start rounded-lg px-2.5 py-1 text-[11px] font-medium cursor-pointer"
                      style={{ background: "var(--nmd-fill)", color: "var(--nmd-accent)" }}
                    >
                      Load earlier output
                    </button>
                  )}
                  <pre
                    className="flex-1 rounded-xl p-3 text-xs font-mono whitespace-pre-wrap break-words"
                    style={{ background: "var(--nmd-code-bg)", color: "var(--nmd-code-text)" }}
                  >
                    {bgTaskDrawer.snapshot?.chunks.map((c) => c.text).join("") || "(no output yet)"}
                  </pre>
                </div>
              )}
            </div>
          </div>
        </div>
      )}

      {/* Conversation Outline Drawer */}
      {outlineDrawer && (
        <div
          className="fixed inset-0 z-50 flex justify-end"
          style={{ background: "rgba(0,0,0,0.42)" }}
          onClick={(e) => {
            if (e.target === e.currentTarget) closeOutline();
          }}
        >
          <div
            className="w-full max-w-md h-full flex flex-col border-l shadow-2xl"
            style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
          >
            <div
              className="flex items-center justify-between px-4 py-3 border-b safe-top"
              style={{ borderColor: "var(--nmd-rule)" }}
            >
              <span className="text-sm font-semibold">
                {t(locale, "outline")} ({outlineDrawer.entries.length})
              </span>
              <button
                type="button"
                onClick={closeOutline}
                className="rounded-lg p-1.5 cursor-pointer"
                style={{ background: "var(--nmd-fill)" }}
              >
                <X className="h-4 w-4" />
              </button>
            </div>
            <div className="flex-1 overflow-y-auto p-3 space-y-2 text-xs">
              {outlineDrawer.entries.map((entry) => (
                <div
                  key={entry.itemId}
                  className="rounded-xl border p-3 space-y-1"
                  style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-rule)" }}
                >
                  <div className="font-semibold">Turn {entry.turn}</div>
                  <div className="line-clamp-2">{entry.userPreview}</div>
                  {entry.assistantPreview && (
                    <div className="line-clamp-2" style={{ color: "var(--nmd-secondary)" }}>
                      {entry.assistantPreview}
                    </div>
                  )}
                </div>
              ))}
            </div>
          </div>
        </div>
      )}
    </>
  );
}
