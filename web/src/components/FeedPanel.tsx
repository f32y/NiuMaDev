import {
  AlertTriangle,
  Bot,
  Check,
  Clock,
  FileCheck,
  HelpCircle,
  Link as LinkIcon,
  Plus,
  RefreshCw,
  X,
} from "lucide-react";
import { t } from "../i18n";
import { type RemoteFeedBucket, displayChatTitle } from "../protocol/types";
import { type CrossHostFeedEntry, useAppStore } from "../state/appStore";

const BUCKET_ORDER: RemoteFeedBucket[] = ["needs_you", "working", "unread", "earlier"];

function formatRelativeTime(ms: number): string {
  const diff = Math.max(0, Date.now() - ms);
  const mins = Math.floor(diff / 60_000);
  if (mins < 1) return "now";
  if (mins < 60) return `${mins}m`;
  const hrs = Math.floor(mins / 60);
  if (hrs < 24) return `${hrs}h`;
  return `${Math.floor(hrs / 24)}d`;
}

export function FeedPanel() {
  const locale = useAppStore((s) => s.locale);
  const hosts = useAppStore((s) => s.hosts);
  const hostData = useAppStore((s) => s.hostData);
  const selectedChat = useAppStore((s) => s.selectedChat);
  const selectChat = useAppStore((s) => s.selectChat);
  const openPairingModal = useAppStore((s) => s.openPairingModal);
  const refreshHost = useAppStore((s) => s.refreshHost);
  const respondPermission = useAppStore((s) => s.respondPermission);
  const reviewArtifact = useAppStore((s) => s.reviewArtifact);

  const entries: CrossHostFeedEntry[] = [];

  for (const host of hosts) {
    const cache = hostData[host.hostId];
    if (!cache) continue;

    for (const item of cache.feed) {
      entries.push({ ...item, hostId: host.hostId, hostName: host.hostName });
    }
  }

  entries.sort((a, b) => b.chat.updatedAtMs - a.chat.updatedAtMs);

  const grouped = new Map<RemoteFeedBucket, CrossHostFeedEntry[]>();
  for (const bucket of BUCKET_ORDER) grouped.set(bucket, []);
  for (const entry of entries) {
    grouped.get(entry.bucket)?.push(entry);
  }

  const bucketLabel = (b: RemoteFeedBucket) => {
    switch (b) {
      case "needs_you":
        return t(locale, "needsYou");
      case "working":
        return t(locale, "working");
      case "unread":
        return t(locale, "unread");
      case "earlier":
        return t(locale, "earlier");
    }
  };

  if (hosts.length === 0) {
    return (
      <div className="flex flex-col h-full min-h-0 overflow-hidden">
        <div
          className="shrink-0 flex items-center justify-between px-4 pb-3 safe-top-bar panel-top-bar border-b"
          style={{ borderColor: "var(--nmd-rule)" }}
        >
          <span className="text-sm font-semibold">{t(locale, "feed")}</span>
        </div>
        <div className="flex-1 min-h-0 scroll-region p-6 text-center space-y-3">
        <div
          className="mx-auto flex h-12 w-12 items-center justify-center rounded-2xl"
          style={{ background: "var(--nmd-fill)", color: "var(--nmd-accent)" }}
        >
          <Bot className="h-6 w-6" />
        </div>
        <h3 className="text-sm font-semibold">{t(locale, "noHostsTitle")}</h3>
        <p className="text-xs leading-relaxed" style={{ color: "var(--nmd-secondary)" }}>
          {t(locale, "noHostsDesc")}
        </p>
        <button
          type="button"
          onClick={() => openPairingModal()}
          className="inline-flex items-center gap-1.5 rounded-xl px-4 py-2 text-xs font-semibold cursor-pointer"
          style={{ background: "var(--nmd-accent)", color: "var(--nmd-on-accent)" }}
        >
          <Plus className="h-4 w-4" />
          {t(locale, "pairComputer")}
        </button>
        </div>
      </div>
    );
  }

  return (
    <div className="flex flex-col h-full min-h-0 overflow-hidden">
      <div
        className="shrink-0 flex items-center justify-between px-4 pb-3 safe-top-bar panel-top-bar border-b"
        style={{ borderColor: "var(--nmd-rule)" }}
      >
        <span className="text-sm font-semibold">{t(locale, "feed")}</span>
        <div className="flex items-center gap-1.5">
          <button
            type="button"
            onClick={() => hosts.forEach((h) => void refreshHost(h.hostId))}
            className="rounded-lg p-1.5 hover:opacity-80 cursor-pointer"
            style={{ background: "var(--nmd-fill)" }}
            title={t(locale, "refresh")}
          >
            <RefreshCw className="h-3.5 w-3.5" />
          </button>
          <button
            type="button"
            onClick={() => openPairingModal()}
            className="inline-flex items-center gap-1 rounded-lg px-2.5 py-1.5 text-xs font-medium cursor-pointer"
            style={{ background: "var(--nmd-accent)", color: "var(--nmd-on-accent)" }}
          >
            <Plus className="h-3.5 w-3.5" />
            {t(locale, "pairComputer")}
          </button>
        </div>
      </div>

      <div className="flex-1 min-h-0 scroll-region p-3 space-y-4">
        {entries.length === 0 ? (
          <p className="text-xs text-center py-8 px-4" style={{ color: "var(--nmd-secondary)" }}>
            {t(locale, "feedEmpty")}
          </p>
        ) : (
          BUCKET_ORDER.map((bucket) => {
            const list = grouped.get(bucket) ?? [];
            if (list.length === 0) return null;

            return (
              <div key={bucket} className="space-y-2">
                <div className="flex items-center justify-between px-1">
                  <span
                    className="text-[11px] font-semibold uppercase tracking-wider"
                    style={{
                      color:
                        bucket === "needs_you" ? "var(--nmd-attention)" : "var(--nmd-secondary)",
                    }}
                  >
                    {bucketLabel(bucket)} ({list.length})
                  </span>
                </div>

                {list.map((entry) => {
                  const isSelected =
                    selectedChat?.hostId === entry.hostId &&
                    selectedChat?.chatId === entry.chat.chatId;

                  return (
                    <div
                      key={`${entry.hostId}:${entry.chat.chatId}`}
                      onClick={() =>
                        void selectChat(entry.hostId, entry.chat.chatId, entry.chat.isHibernated)
                      }
                      className="rounded-xl p-3 border cursor-pointer transition-colors"
                      style={{
                        background: isSelected ? "var(--nmd-bubble)" : "var(--nmd-card)",
                        borderColor:
                          bucket === "needs_you" ? "var(--nmd-attention)" : "var(--nmd-rule)",
                      }}
                    >
                      <div className="flex items-start justify-between gap-2">
                        <div className="min-w-0">
                          <div className="text-sm font-medium truncate">
                            {displayChatTitle(entry.chat)}
                          </div>
                          <div
                            className="text-[11px] truncate mt-0.5"
                            style={{ color: "var(--nmd-secondary)" }}
                          >
                            {entry.hostName} · {entry.workspaceName} · {entry.providerName}
                          </div>
                        </div>
                        <span
                          className="text-[11px] shrink-0 flex items-center gap-1"
                          style={{ color: "var(--nmd-tertiary)" }}
                        >
                          <Clock className="h-3 w-3" />
                          {formatRelativeTime(entry.chat.updatedAtMs)}
                        </span>
                      </div>

                      {entry.chat.latestPreview && (
                        <p
                          className="mt-1.5 text-xs line-clamp-2"
                          style={{ color: "var(--nmd-ink2)" }}
                        >
                          {entry.chat.latestPreview}
                        </p>
                      )}

                      {entry.blocker && (
                        <div
                          className="mt-2 rounded-lg p-2 text-xs space-y-2"
                          style={{ background: "var(--nmd-fill)" }}
                          onClick={(e) => e.stopPropagation()}
                        >
                          {entry.blocker.kind === "permission" && (
                            <>
                              <div
                                className="flex items-center gap-1.5 font-medium"
                                style={{ color: "var(--nmd-attention)" }}
                              >
                                <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
                                <span className="truncate">{entry.blocker.title}</span>
                              </div>
                              <div className="flex flex-wrap gap-1.5">
                                {entry.blocker.options.slice(0, 3).map((opt) => (
                                  <button
                                    key={opt.optionId}
                                    type="button"
                                    onClick={() =>
                                      void respondPermission(
                                        entry.hostId,
                                        entry.chat.chatId,
                                        entry.blocker!.kind === "permission"
                                          ? entry.blocker!.requestId
                                          : "",
                                        opt.optionId,
                                      )
                                    }
                                    className="inline-flex items-center gap-1 rounded-lg px-2.5 py-1 text-[11px] font-medium cursor-pointer"
                                    style={{
                                      background: opt.optionType.startsWith("allow")
                                        ? "var(--nmd-accent)"
                                        : "var(--nmd-card)",
                                      color: opt.optionType.startsWith("allow")
                                        ? "var(--nmd-on-accent)"
                                        : "var(--nmd-ink)",
                                    }}
                                  >
                                    {opt.optionType.startsWith("allow") ? (
                                      <Check className="h-3 w-3" />
                                    ) : (
                                      <X className="h-3 w-3" />
                                    )}
                                    {opt.name}
                                  </button>
                                ))}
                              </div>
                            </>
                          )}

                          {entry.blocker.kind === "question" && (
                            <div
                              className="flex items-center gap-1.5 font-medium"
                              style={{ color: "var(--nmd-attention)" }}
                            >
                              <HelpCircle className="h-3.5 w-3.5 shrink-0" />
                              <span className="truncate">{entry.blocker.title}</span>
                            </div>
                          )}

                          {entry.blocker.kind === "url_elicitation" && (
                            <div
                              className="flex items-center gap-1.5 font-medium"
                              style={{ color: "var(--nmd-attention)" }}
                            >
                              <LinkIcon className="h-3.5 w-3.5 shrink-0" />
                              <span className="truncate">
                                {entry.blocker.displayHost}: {entry.blocker.message}
                              </span>
                            </div>
                          )}

                          {entry.blocker.kind === "artifact_review" && (
                            <>
                              <div
                                className="flex items-center gap-1.5 font-medium"
                                style={{ color: "var(--nmd-attention)" }}
                              >
                                <FileCheck className="h-3.5 w-3.5 shrink-0" />
                                <span className="truncate">{entry.blocker.title}</span>
                              </div>
                              <div className="flex gap-1.5">
                                <button
                                  type="button"
                                  onClick={() =>
                                    void reviewArtifact(
                                      entry.hostId,
                                      entry.chat.chatId,
                                      entry.blocker!.kind === "artifact_review"
                                        ? entry.blocker!.artifactId
                                        : "",
                                      "approve",
                                    )
                                  }
                                  className="rounded-lg px-2.5 py-1 text-[11px] font-medium cursor-pointer"
                                  style={{
                                    background: "var(--nmd-accent)",
                                    color: "var(--nmd-on-accent)",
                                  }}
                                >
                                  {t(locale, "approve")}
                                </button>
                                <button
                                  type="button"
                                  onClick={() =>
                                    void reviewArtifact(
                                      entry.hostId,
                                      entry.chat.chatId,
                                      entry.blocker!.kind === "artifact_review"
                                        ? entry.blocker!.artifactId
                                        : "",
                                      "dismiss",
                                    )
                                  }
                                  className="rounded-lg px-2.5 py-1 text-[11px] font-medium cursor-pointer"
                                  style={{
                                    background: "var(--nmd-card)",
                                    color: "var(--nmd-ink)",
                                  }}
                                >
                                  {t(locale, "dismiss")}
                                </button>
                              </div>
                            </>
                          )}
                        </div>
                      )}
                    </div>
                  );
                })}
              </div>
            );
          })
        )}
      </div>
    </div>
  );
}
