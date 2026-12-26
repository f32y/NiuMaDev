import { FileCode, Folder, ImagePlus, Send, Square, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { t } from "../i18n";
import type { BlobRef, FileReference } from "../protocol/types";
import { useAppStore } from "../state/appStore";
import { remoteManager } from "../transport/manager";
import { isInlineSigilBoundary, isWasmReady } from "../wasm/loader";

export interface InlineMentionMatch {
  atIndex: number;
  query: string;
}

export function extractTrailingAtMention(text: string): InlineMentionMatch | null {
  if (!isWasmReady()) return null;

  const atIndex = text.lastIndexOf("@");
  if (atIndex < 0) return null;

  const query = text.slice(atIndex + 1);
  if (query.length === 0 || query.length > 64 || /\s/.test(query)) {
    return null;
  }

  const prefix = text.slice(0, atIndex);
  if (!isInlineSigilBoundary(prefix)) {
    return null;
  }

  return { atIndex, query };
}

export function Composer({
  hostId,
  workspaceId,
  isWorking,
  canCancel = isWorking,
  supportsImages,
}: {
  hostId: string;
  workspaceId?: string;
  isWorking: boolean;
  canCancel?: boolean;
  supportsImages: boolean;
}) {
  const locale = useAppStore((s) => s.locale);
  const sendPrompt = useAppStore((s) => s.sendPrompt);
  const cancelTurn = useAppStore((s) => s.cancelTurn);
  const showToast = useAppStore((s) => s.showToast);

  const [text, setText] = useState("");
  const [intent, setIntent] = useState<"auto" | "queue" | "steer">("auto");
  const [attachments, setAttachments] = useState<BlobRef[]>([]);
  const [references, setReferences] = useState<FileReference[]>([]);
  const [uploading, setUploading] = useState(false);
  const [sending, setSending] = useState(false);
  const [fileResults, setFileResults] = useState<FileReference[]>([]);
  const fileInputRef = useRef<HTMLInputElement | null>(null);

  // @-mention workspace file search
  useEffect(() => {
    const match = extractTrailingAtMention(text);

    if (!match || !workspaceId) {
      setFileResults([]);
      return;
    }

    const { query } = match;
    const timer = setTimeout(() => {
      const client = remoteManager.getClient(hostId);
      if (!client || client.getState().status !== "online") return;

      void client
        .request<FileReference[]>({
          op: "workspace_search_files",
          workspaceId,
          query,
          limit: 8,
        })
        .then((rows) => {
          const valid = (Array.isArray(rows) ? rows : [])
            .filter(
              (r): r is FileReference =>
                Boolean(r) &&
                typeof r.relativePath === "string" &&
                r.relativePath.length > 0 &&
                typeof r.absolutePath === "string" &&
                r.absolutePath.length > 0,
            )
            .map((r) => ({
              relativePath: r.relativePath,
              absolutePath: r.absolutePath,
              referenceType: r.referenceType === "directory" ? ("directory" as const) : ("file" as const),
            }));
          setFileResults(valid);
        })
        .catch(() => setFileResults([]));
    }, 180);

    return () => clearTimeout(timer);
  }, [text, hostId, workspaceId]);

  async function handleFiles(files: FileList | File[]) {
    const client = remoteManager.getClient(hostId);
    if (!client) return;

    setUploading(true);
    try {
      for (const file of Array.from(files)) {
        if (!file.type.startsWith("image/")) continue;
        const buf = new Uint8Array(await file.arrayBuffer());
        const ref = await client.uploadBlob(file.type || "image/png", buf);
        setAttachments((prev) => [...prev, ref]);
      }
    } catch (err) {
      showToast("error", `Upload failed: ${String(err)}`);
    } finally {
      setUploading(false);
    }
  }

  async function handleSend() {
    if ((!text.trim() && attachments.length === 0) || sending || uploading) return;

    setSending(true);
    try {
      await sendPrompt(text.trim(), attachments, references, intent);
      setText("");
      setAttachments([]);
      setReferences([]);
      setFileResults([]);
    } catch (err) {
      showToast("error", String(err));
    } finally {
      setSending(false);
    }
  }

  function pickFileRef(ref: FileReference) {
    setReferences((prev) =>
      prev.some((r) => r.absolutePath === ref.absolutePath || r.relativePath === ref.relativePath)
        ? prev
        : [...prev, ref],
    );
    setText((prev) => {
      const match = extractTrailingAtMention(prev);
      if (!match) return prev;
      return prev.slice(0, match.atIndex);
    });
    setFileResults([]);
  }

  return (
    <div
      className="shrink-0 border-t px-3 pt-2.5 safe-bottom-composer space-y-2"
      style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
      onDragOver={(e) => e.preventDefault()}
      onDrop={(e) => {
        e.preventDefault();
        if (e.dataTransfer.files.length > 0) void handleFiles(e.dataTransfer.files);
      }}
    >
      {fileResults.length > 0 && (
        <div
          className="rounded-xl border p-1.5 max-h-40 overflow-y-auto space-y-0.5 text-xs"
          style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-rule)" }}
        >
          {fileResults.map((item) => (
            <button
              key={item.absolutePath}
              type="button"
              onClick={() => pickFileRef(item)}
              className="w-full flex items-center gap-2 rounded-lg px-2.5 py-1.5 text-left font-mono cursor-pointer hover:opacity-80"
              style={{ background: "var(--nmd-fill)" }}
            >
              {item.referenceType === "directory" ? (
                <Folder className="h-3.5 w-3.5 shrink-0" style={{ color: "var(--nmd-directory)" }} />
              ) : (
                <FileCode className="h-3.5 w-3.5 shrink-0" style={{ color: "var(--nmd-directory)" }} />
              )}
              <span className="truncate">{item.relativePath}</span>
            </button>
          ))}
        </div>
      )}

      {(references.length > 0 || attachments.length > 0) && (
        <div className="flex flex-wrap gap-1.5 text-xs">
          {references.map((ref) => (
            <span
              key={ref.absolutePath}
              className="inline-flex items-center gap-1 rounded-lg px-2 py-1 font-mono"
              style={{ background: "var(--nmd-fill)", color: "var(--nmd-directory)" }}
            >
              @{ref.relativePath}
              <button
                type="button"
                onClick={() =>
                  setReferences((p) => p.filter((r) => r.absolutePath !== ref.absolutePath))
                }
                className="cursor-pointer"
              >
                <X className="h-3 w-3" />
              </button>
            </span>
          ))}

          {attachments.map((att) => (
            <span
              key={att.blobId}
              className="inline-flex items-center gap-1 rounded-lg px-2 py-1 font-mono"
              style={{ background: "var(--nmd-fill)" }}
            >
              img:{att.blobId.slice(0, 8)}
              <button
                type="button"
                onClick={() => setAttachments((p) => p.filter((a) => a.blobId !== att.blobId))}
                className="cursor-pointer"
              >
                <X className="h-3 w-3" />
              </button>
            </span>
          ))}
        </div>
      )}

      <div
        className="rounded-2xl border p-2 flex flex-col gap-2"
        style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-rule)" }}
      >
        <textarea
          rows={2}
          value={text}
          onChange={(e) => setText(e.target.value)}
          onPaste={(e) => {
            const imgs = Array.from(e.clipboardData.files).filter((f) =>
              f.type.startsWith("image/"),
            );
            if (imgs.length > 0) void handleFiles(imgs);
          }}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
              e.preventDefault();
              void handleSend();
            }
          }}
          placeholder={t(locale, "composerPlaceholder")}
          className="w-full bg-transparent text-sm outline-none resize-none px-1.5"
          style={{ color: "var(--nmd-ink)" }}
        />

        <div className="flex items-center justify-between gap-2">
          <div className="flex items-center gap-1.5">
            {supportsImages && (
              <>
                <input
                  ref={fileInputRef}
                  type="file"
                  accept="image/*"
                  multiple
                  className="hidden"
                  onChange={(e) => {
                    if (e.target.files) void handleFiles(e.target.files);
                    e.target.value = "";
                  }}
                />
                <button
                  type="button"
                  disabled={uploading}
                  onClick={() => fileInputRef.current?.click()}
                  className="rounded-lg p-1.5 cursor-pointer hover:opacity-80 disabled:opacity-50"
                  style={{ background: "var(--nmd-fill)" }}
                  title="Attach image"
                >
                  <ImagePlus className="h-4 w-4" />
                </button>
              </>
            )}

            {isWorking && (
              <select
                value={intent}
                onChange={(e) => setIntent(e.target.value as "auto" | "queue" | "steer")}
                className="rounded-lg px-2 py-1 text-xs border"
                style={{
                  background: "var(--nmd-sheet)",
                  borderColor: "var(--nmd-rule)",
                  color: "var(--nmd-ink)",
                }}
              >
                <option value="auto">{t(locale, "sendAuto")}</option>
                <option value="queue">{t(locale, "sendQueue")}</option>
                <option value="steer">{t(locale, "sendSteer")}</option>
              </select>
            )}
          </div>

          <div className="flex items-center gap-1.5">
            {canCancel && (
              <button
                type="button"
                onClick={() => void cancelTurn()}
                className="inline-flex items-center gap-1 rounded-xl px-3 py-1.5 text-xs font-semibold cursor-pointer"
                style={{ background: "var(--nmd-danger)", color: "#ffffff" }}
              >
                <Square className="h-3 w-3 fill-current" />
                {t(locale, "stopTurn")}
              </button>
            )}
            <button
              type="button"
              disabled={sending || uploading || (!text.trim() && attachments.length === 0)}
              onClick={() => void handleSend()}
              className="inline-flex items-center gap-1 rounded-xl px-3.5 py-1.5 text-xs font-semibold cursor-pointer disabled:opacity-45"
              style={{ background: "var(--nmd-accent)", color: "var(--nmd-on-accent)" }}
            >
              <Send className="h-3.5 w-3.5" />
              {t(locale, "send")}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
