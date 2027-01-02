import {
  AlertCircle,
  Bot,
  Brain,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Code2,
  FileCode,
  FileDiff,
  Folder,
  Globe,
  Loader2,
  Terminal,
  Wrench,
  XCircle,
} from "lucide-react";
import { useState } from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { t } from "../i18n";
import {
  type ToolCallItem,
  type WebGroupedRow,
  type WorkGroupRow,
  isBackgroundTaskActive,
  resolveToolCallLabel,
} from "../protocol/types";
import { sanitizeExternalHttpUrl } from "../protocol/urlSafety";
import { useAppStore } from "../state/appStore";
import { BlobImage } from "./BlobImage";

function SubagentStatusIcon({ status }: { status: string }) {
  if (status === "pending" || status === "running") {
    return <Loader2 className="h-3.5 w-3.5 shrink-0 animate-spin" style={{ color: "var(--nmd-accent)" }} />;
  }
  if (status === "completed") {
    return <CheckCircle2 className="h-3.5 w-3.5 shrink-0" style={{ color: "var(--nmd-online)" }} />;
  }
  if (status === "failed") {
    return <XCircle className="h-3.5 w-3.5 shrink-0" style={{ color: "var(--nmd-danger)" }} />;
  }
  return <Bot className="h-3.5 w-3.5 shrink-0" style={{ color: "var(--nmd-secondary)" }} />;
}

function ToolStatusIcon({ status }: { status: string }) {
  if (status === "completed") {
    return <CheckCircle2 className="h-3.5 w-3.5 shrink-0" style={{ color: "var(--nmd-online)" }} />;
  }
  if (status === "failed" || status === "cancelled") {
    return <XCircle className="h-3.5 w-3.5 shrink-0" style={{ color: "var(--nmd-danger)" }} />;
  }
  return <Loader2 className="h-3.5 w-3.5 shrink-0 animate-spin" style={{ color: "var(--nmd-accent)" }} />;
}

function ToolCallCard({
  hostId,
  chatId,
  subagentId,
  item,
}: {
  hostId: string;
  chatId: string;
  subagentId?: string;
  item: ToolCallItem;
}) {
  const [expanded, setExpanded] = useState(false);
  const [loadingDetails, setLoadingDetails] = useState(false);
  const openDiffModal = useAppStore((s) => s.openDiffModal);
  const openHtmlPreview = useAppStore((s) => s.openHtmlPreview);
  const loadItemDetails = useAppStore((s) => s.loadItemDetails);
  const needsDetailLoad = Boolean(item.outputOmitted || item.inputOmitted);
  const hasDetails = Boolean(
    item.outputText ||
      item.outputOmitted ||
      item.inputOmitted ||
      item.diffs?.length ||
      item.images?.length ||
      item.htmlRender,
  );

  const toggleExpand = () => {
    if (!hasDetails) return;
    const next = !expanded;
    setExpanded(next);
    if (next && needsDetailLoad && !loadingDetails) {
      setLoadingDetails(true);
      void loadItemDetails(hostId, chatId, [item.id], ["output", "input"], subagentId).finally(
        () => setLoadingDetails(false),
      );
    }
  };

  return (
    <div
      className="rounded-xl border text-xs overflow-hidden"
      style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-rule)" }}
    >
      <div
        onClick={toggleExpand}
        className={`flex items-center justify-between gap-2 px-3 py-2 ${hasDetails ? "cursor-pointer" : ""}`}
      >
        <div className="flex items-center gap-2 min-w-0">
          <ToolStatusIcon status={item.status} />
          <Wrench className="h-3.5 w-3.5 shrink-0" style={{ color: "var(--nmd-secondary)" }} />
          <span className="font-medium truncate">{resolveToolCallLabel(item)}</span>
        </div>

        <div className="flex items-center gap-1.5 shrink-0">
          {item.diffs && item.diffs.length > 0 && (
            <button
              type="button"
              onClick={(e) => {
                e.stopPropagation();
                openDiffModal(item.diffs![0].path, item.diffs![0], {
                  hostId,
                  chatId,
                  itemId: item.id,
                });
              }}
              className="inline-flex items-center gap-1 rounded-md px-2 py-0.5 text-[11px] cursor-pointer"
              style={{ background: "var(--nmd-fill)", color: "var(--nmd-accent)" }}
            >
              <FileDiff className="h-3 w-3" />
              Diff
            </button>
          )}
          {item.htmlRender && (
            <button
              type="button"
              onClick={(e) => {
                e.stopPropagation();
                void openHtmlPreview(hostId, item.htmlRender!.renderId, item.htmlRender!.title);
              }}
              className="inline-flex items-center gap-1 rounded-md px-2 py-0.5 text-[11px] cursor-pointer"
              style={{ background: "var(--nmd-fill)", color: "var(--nmd-accent)" }}
            >
              <Globe className="h-3 w-3" />
              HTML
            </button>
          )}
          {hasDetails &&
            (expanded ? <ChevronDown className="h-3.5 w-3.5" /> : <ChevronRight className="h-3.5 w-3.5" />)}
        </div>
      </div>

      {expanded && (
        <div
          className="border-t px-3 py-2 space-y-2"
          style={{ borderColor: "var(--nmd-rule)", background: "var(--nmd-sheet)" }}
        >
          {item.locations.length > 0 && (
            <div className="flex flex-wrap gap-1.5">
              {item.locations.map((loc, idx) => (
                <span
                  key={idx}
                  className="font-mono text-[11px] rounded px-1.5 py-0.5"
                  style={{ background: "var(--nmd-fill)", color: "var(--nmd-secondary)" }}
                >
                  {loc.path}
                  {loc.line ? `:${loc.line}` : ""}
                </span>
              ))}
            </div>
          )}

          {loadingDetails && (
            <div className="flex items-center gap-1.5 text-[11px]" style={{ color: "var(--nmd-secondary)" }}>
              <Loader2 className="h-3 w-3 animate-spin" />
              Loading full output…
            </div>
          )}

          {item.outputText && (
            <pre
              className="max-h-60 overflow-auto rounded-lg p-2.5 text-[11px] font-mono whitespace-pre-wrap break-words"
              style={{ background: "var(--nmd-code-bg)", color: "var(--nmd-code-text)" }}
            >
              {item.outputText}
            </pre>
          )}

          {item.images && item.images.length > 0 && (
            <div className="flex flex-wrap gap-2">
              {item.images.map((img) => (
                <BlobImage key={img.blobId} hostId={hostId} blobId={img.blobId} />
              ))}
            </div>
          )}
        </div>
      )}
    </div>
  );
}

export function formatWorkGroupTitle(row: WorkGroupRow): string {
  if (row.isStreaming) {
    const preview = row.activePreview?.trim();
    if (preview) return preview;

    const summary = row.semanticSummary?.trim();
    if (summary) return summary;

    return "Working...";
  }

  const summary = row.semanticSummary?.trim();
  if (summary) {
    return row.failedCount > 0 ? `${summary} (${row.failedCount} failed)` : summary;
  }

  return `${row.steps.length} steps (${row.completedCount} done${row.failedCount > 0 ? `, ${row.failedCount} failed` : ""})`;
}

export function TranscriptRow({
  hostId,
  chatId,
  subagentId,
  row,
}: {
  hostId: string;
  chatId: string;
  subagentId?: string;
  row: WebGroupedRow;
}) {
  const locale = useAppStore((s) => s.locale);
  const openDiffModal = useAppStore((s) => s.openDiffModal);
  const loadItemDetails = useAppStore((s) => s.loadItemDetails);
  const openSubagent = useAppStore((s) => s.openSubagent);
  const openBgTask = useAppStore((s) => s.openBgTask);
  const reviewArtifact = useAppStore((s) => s.reviewArtifact);
  const [groupOpen, setGroupOpen] = useState(false);
  const [loadingFullText, setLoadingFullText] = useState(false);

  const renderLoadFullTextButton = (itemId: string, textBytes?: number) => {
    const sizeLabel =
      textBytes && textBytes >= 1024 ? `${(textBytes / 1024).toFixed(1)} KB` : textBytes ? `${textBytes} B` : "";
    return (
      <button
        type="button"
        disabled={loadingFullText}
        onClick={() => {
          if (loadingFullText) return;
          setLoadingFullText(true);
          void loadItemDetails(hostId, chatId, [itemId], ["text"], subagentId).finally(() =>
            setLoadingFullText(false),
          );
        }}
        className="inline-flex items-center gap-1.5 rounded-lg px-2.5 py-1 text-[11px] font-medium cursor-pointer disabled:opacity-60"
        style={{ background: "var(--nmd-fill)", color: "var(--nmd-accent)" }}
      >
        {loadingFullText && <Loader2 className="h-3 w-3 animate-spin" />}
        {loadingFullText
          ? "Loading full message…"
          : sizeLabel
            ? `Load full message (${sizeLabel})`
            : "Load full message"}
      </button>
    );
  };

  switch (row.kind) {
    case "user":
      return (
        <div className="flex justify-end">
          <div
            className="max-w-[85%] rounded-2xl px-4 py-2.5 text-sm space-y-2"
            style={{ background: "var(--nmd-bubble)", color: "var(--nmd-ink)" }}
          >
            {row.item.references && row.item.references.length > 0 && (
              <div className="flex flex-wrap gap-1.5">
                {row.item.references.map((ref, idx) => (
                  <span
                    key={ref.absolutePath || idx}
                    className="inline-flex items-center gap-1 rounded-md px-2 py-0.5 text-[11px] font-mono"
                    style={{ background: "var(--nmd-card)", color: "var(--nmd-directory)" }}
                  >
                    {ref.referenceType === "directory" ? (
                      <Folder className="h-3 w-3" />
                    ) : (
                      <FileCode className="h-3 w-3" />
                    )}
                    @{ref.relativePath}
                  </span>
                ))}
              </div>
            )}

            {row.item.text && <div className="whitespace-pre-wrap break-words">{row.item.text}</div>}

            {row.item.textOmitted && renderLoadFullTextButton(row.item.id, row.item.textBytes)}

            {row.item.attachments.length > 0 && (
              <div className="flex flex-wrap gap-2">
                {row.item.attachments.map((att) => (
                  <BlobImage key={att.blobId} hostId={hostId} blobId={att.blobId} />
                ))}
              </div>
            )}
          </div>
        </div>
      );

    case "assistant":
      return (
        <div className="space-y-2 max-w-[95%]">
          <div className="nmd-markdown">
            <ReactMarkdown
              remarkPlugins={[remarkGfm]}
              components={{
                a: ({ href, children }) => {
                  const safeHref = href ? sanitizeExternalHttpUrl(href) : null;
                  if (!safeHref) {
                    return <span title="Blocked non-HTTP(S) link">{children}</span>;
                  }

                  return (
                    <a href={safeHref} target="_blank" rel="noopener noreferrer">
                      {children}
                    </a>
                  );
                },
              }}
            >
              {row.item.text}
            </ReactMarkdown>
          </div>

          {row.item.textOmitted && renderLoadFullTextButton(row.item.id, row.item.textBytes)}

          {row.item.images && row.item.images.length > 0 && (
            <div className="flex flex-wrap gap-2">
              {row.item.images.map((img) => (
                <BlobImage key={img.blobId} hostId={hostId} blobId={img.blobId} />
              ))}
            </div>
          )}
        </div>
      );

    case "work_group":
      return (
        <div
          className="rounded-xl border overflow-hidden"
          style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
        >
          <button
            type="button"
            onClick={() => {
              const next = !groupOpen;
              setGroupOpen(next);
              if (next) {
                const omittedThoughtIds = row.steps
                  .filter((step) => step.kind === "thought" && step.item.textOmitted)
                  .map((step) => step.item.id);
                if (omittedThoughtIds.length > 0) {
                  void loadItemDetails(hostId, chatId, omittedThoughtIds, ["thought"], subagentId);
                }
              }
            }}
            className="w-full flex items-center justify-between gap-2 px-3 py-2 text-xs cursor-pointer"
          >
            <div className="flex items-center gap-2 min-w-0">
              {row.isStreaming ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin shrink-0" style={{ color: "var(--nmd-accent)" }} />
              ) : (
                <Brain className="h-3.5 w-3.5 shrink-0" style={{ color: "var(--nmd-secondary)" }} />
              )}
              <span className="font-medium truncate">{formatWorkGroupTitle(row)}</span>
            </div>
            {groupOpen ? <ChevronDown className="h-3.5 w-3.5 shrink-0" /> : <ChevronRight className="h-3.5 w-3.5 shrink-0" />}
          </button>

          {groupOpen && (
            <div
              className="border-t p-2.5 space-y-2"
              style={{ borderColor: "var(--nmd-rule)" }}
            >
              {row.steps.map((step, idx) =>
                step.kind === "thought" ? (
                  <div
                    key={idx}
                    className="rounded-lg p-2.5 text-xs whitespace-pre-wrap"
                    style={{ background: "var(--nmd-fill)", color: "var(--nmd-secondary)" }}
                  >
                    {step.item.text}
                  </div>
                ) : (
                  <ToolCallCard
                    key={idx}
                    hostId={hostId}
                    chatId={chatId}
                    subagentId={subagentId}
                    item={step.item}
                  />
                ),
              )}
            </div>
          )}
        </div>
      );

    case "single_thought":
      return (
        <details
          onToggle={(e) => {
            if ((e.currentTarget as HTMLDetailsElement).open && row.item.textOmitted) {
              void loadItemDetails(hostId, chatId, [row.item.id], ["thought"], subagentId);
            }
          }}
          className="rounded-xl border px-3 py-2 text-xs"
          style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
        >
          <summary className="cursor-pointer font-medium" style={{ color: "var(--nmd-secondary)" }}>
            Thought
          </summary>
          <div className="mt-2 whitespace-pre-wrap" style={{ color: "var(--nmd-ink2)" }}>
            {row.item.text}
          </div>
        </details>
      );

    case "single_tool_call":
      return <ToolCallCard hostId={hostId} chatId={chatId} subagentId={subagentId} item={row.item} />;

    case "turn_diff_rollup":
      return (
        <div
          className="rounded-xl border p-3 space-y-2 text-xs"
          style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-rule)" }}
        >
          <div className="flex items-center justify-between">
            <span className="inline-flex items-center gap-1.5 font-semibold">
              <FileDiff className="h-3.5 w-3.5" style={{ color: "var(--nmd-accent)" }} />
              {t(locale, "changedFiles")} ({row.files.length})
            </span>
            <span className="font-mono text-[11px] flex items-center gap-2">
              <span style={{ color: "var(--nmd-diff-added-text)" }}>+{row.totalAdded}</span>
              <span style={{ color: "var(--nmd-diff-deleted-text)" }}>-{row.totalDeleted}</span>
            </span>
          </div>

          <div className="space-y-1">
            {row.files.map((file, idx) => (
              <button
                key={idx}
                type="button"
                onClick={() =>
                  openDiffModal(file.path, file.diff, {
                    hostId,
                    chatId,
                    itemId: file.itemId,
                  })
                }
                className="w-full flex items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-left cursor-pointer hover:opacity-85"
                style={{ background: "var(--nmd-fill)" }}
              >
                <span className="font-mono truncate">{file.path}</span>
                <span className="font-mono text-[11px] shrink-0 flex items-center gap-1.5">
                  <span style={{ color: "var(--nmd-diff-added-text)" }}>+{file.added}</span>
                  <span style={{ color: "var(--nmd-diff-deleted-text)" }}>-{file.deleted}</span>
                </span>
              </button>
            ))}
          </div>
        </div>
      );

    case "subagent_group": {
      if (row.items.length === 1) {
        const sub = row.items[0];
        return (
          <button
            type="button"
            onClick={() => void openSubagent(hostId, chatId, sub.subagentId)}
            className="w-full flex items-center justify-between gap-2 rounded-xl border px-3 py-2 text-xs cursor-pointer hover:opacity-90"
            style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-rule)" }}
          >
            <span className="inline-flex items-center gap-2 min-w-0">
              <SubagentStatusIcon status={sub.status} />
              <span className="font-medium truncate">{sub.label}</span>
            </span>
            <span
              className="rounded-full px-2 py-0.5 text-[11px] shrink-0"
              style={{ background: "var(--nmd-fill)", color: "var(--nmd-secondary)" }}
            >
              {sub.status}
            </span>
          </button>
        );
      }

      const runningCount = row.items.filter(
        (sub) => sub.status === "pending" || sub.status === "running",
      ).length;
      const failedCount = row.items.filter((sub) => sub.status === "failed").length;
      const groupStatus =
        runningCount > 0
          ? "running"
          : failedCount > 0
            ? "failed"
            : row.items.some((sub) => sub.status === "completed")
              ? "completed"
              : "idle";
      const label = (
        runningCount > 0 ? t(locale, "subagentsStarting") : t(locale, "subagentsStarted")
      ).replace("{count}", String(row.items.length));

      return (
        <div className="space-y-1">
          <button
            type="button"
            onClick={() => setGroupOpen((o) => !o)}
            className="w-full flex items-center justify-between gap-2 rounded-lg px-2 py-1.5 text-xs cursor-pointer hover:opacity-90"
            style={{ color: "var(--nmd-secondary)" }}
          >
            <span className="inline-flex items-center gap-1.5 min-w-0">
              <SubagentStatusIcon status={groupStatus} />
              <span className="truncate">{label}</span>
              {groupOpen ? (
                <ChevronDown className="h-3.5 w-3.5 shrink-0" />
              ) : (
                <ChevronRight className="h-3.5 w-3.5 shrink-0" />
              )}
              {failedCount > 0 && (
                <span
                  className="rounded-full px-1.5 py-0.5 text-[10px] shrink-0"
                  style={{ background: "var(--nmd-fill)", color: "var(--nmd-danger)" }}
                >
                  {t(locale, "subagentsFailedCount").replace("{count}", String(failedCount))}
                </span>
              )}
            </span>
          </button>

          {groupOpen && (
            <div className="pl-3 space-y-1 max-h-[300px] overflow-y-auto">
              {row.items.map((sub) => (
                <button
                  key={sub.subagentId}
                  type="button"
                  onClick={() => void openSubagent(hostId, chatId, sub.subagentId)}
                  className="w-full flex items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-xs cursor-pointer hover:opacity-90"
                  style={{ background: "var(--nmd-fill)", color: "var(--nmd-ink)" }}
                >
                  <span className="inline-flex items-center gap-2 min-w-0">
                    <SubagentStatusIcon status={sub.status} />
                    <span className="font-medium truncate">{sub.label}</span>
                  </span>
                  <span
                    className="text-[11px] shrink-0"
                    style={{ color: "var(--nmd-secondary)" }}
                  >
                    {sub.status}
                  </span>
                </button>
              ))}
            </div>
          )}
        </div>
      );
    }

    case "background_task_group":
      return (
        <div className="space-y-1.5">
          {row.items.map((task) => (
            <button
              key={task.taskId}
              type="button"
              onClick={() => void openBgTask(hostId, chatId, task.taskId)}
              className="w-full flex items-center justify-between gap-2 rounded-xl border px-3 py-2 text-xs cursor-pointer hover:opacity-90"
              style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-rule)" }}
            >
              <span className="inline-flex items-center gap-2 min-w-0">
                {isBackgroundTaskActive(task.status) ? (
                  <Loader2
                    className="h-3.5 w-3.5 shrink-0 animate-spin"
                    style={{ color: "var(--nmd-accent)" }}
                  />
                ) : (
                  <Terminal className="h-3.5 w-3.5 shrink-0" style={{ color: "var(--nmd-accent)" }} />
                )}
                <span className="font-medium truncate">{task.label || task.command}</span>
              </span>
              <span
                className="rounded-full px-2 py-0.5 text-[11px] shrink-0"
                style={{ background: "var(--nmd-fill)", color: "var(--nmd-secondary)" }}
              >
                {task.status}
              </span>
            </button>
          ))}
        </div>
      );

    case "artifact":
      return (
        <div
          className="rounded-xl border p-3 text-xs space-y-2"
          style={{
            background: "var(--nmd-card)",
            borderColor:
              row.item.status === "awaiting_review" ? "var(--nmd-attention)" : "var(--nmd-rule)",
          }}
        >
          <div className="flex items-center justify-between gap-2">
            <span className="inline-flex items-center gap-1.5 font-semibold">
              <Code2 className="h-3.5 w-3.5" style={{ color: "var(--nmd-accent)" }} />
              {row.item.title}
            </span>
            <span
              className="rounded-full px-2 py-0.5 text-[11px]"
              style={{ background: "var(--nmd-fill)", color: "var(--nmd-secondary)" }}
            >
              {row.item.status}
            </span>
          </div>
          {row.item.summary && (
            <p className="whitespace-pre-wrap" style={{ color: "var(--nmd-ink2)" }}>
              {row.item.summary}
            </p>
          )}
          {row.item.status === "awaiting_review" && (
            <div className="flex gap-2 pt-1">
              <button
                type="button"
                onClick={() =>
                  void reviewArtifact(hostId, chatId, row.item.artifactId, "approve")
                }
                className="rounded-lg px-3 py-1.5 font-semibold cursor-pointer"
                style={{ background: "var(--nmd-accent)", color: "var(--nmd-on-accent)" }}
              >
                {t(locale, "approve")}
              </button>
              <button
                type="button"
                onClick={() =>
                  void reviewArtifact(hostId, chatId, row.item.artifactId, "dismiss")
                }
                className="rounded-lg px-3 py-1.5 font-medium cursor-pointer"
                style={{ background: "var(--nmd-fill)", color: "var(--nmd-ink)" }}
              >
                {t(locale, "dismiss")}
              </button>
            </div>
          )}
        </div>
      );

    case "notice":
      return (
        <div
          className="flex items-start gap-2 rounded-xl px-3 py-2 text-xs border"
          style={{
            background: "var(--nmd-sheet)",
            borderColor: row.item.level === "error" ? "var(--nmd-danger)" : "var(--nmd-rule)",
            color: row.item.level === "error" ? "var(--nmd-danger)" : "var(--nmd-secondary)",
          }}
        >
          <AlertCircle className="h-3.5 w-3.5 shrink-0 mt-0.5" />
          <span className="whitespace-pre-wrap break-words">{row.item.message}</span>
        </div>
      );

    case "turn_status":
      return (
        <div
          className="text-[11px] flex items-center gap-2 py-1"
          style={{ color: "var(--nmd-tertiary)" }}
        >
          <span>Turn {row.item.turn}</span>
          <span>·</span>
          <span>{row.item.status}</span>
          <span>·</span>
          <span>{(row.item.durationMs / 1000).toFixed(1)}s</span>
        </div>
      );

    case "question_answer":
      return (
        <div
          className="rounded-xl border p-3 text-xs space-y-1"
          style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
        >
          <div className="font-semibold">{String(row.item.title ?? "Answered")}</div>
          <div style={{ color: "var(--nmd-secondary)" }}>{String(row.item.outcome ?? "")}</div>
        </div>
      );

    case "turn_divider":
      return <hr className="my-2 border-0 border-t" style={{ borderColor: "var(--nmd-rule)" }} />;
  }
}
