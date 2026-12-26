import {
  Archive,
  ArrowDown,
  ArrowLeft,
  CheckCircle2,
  Circle,
  GitFork,
  History,
  ListTree,
  Loader2,
  Moon,
  MoreVertical,
  Pencil,
  Trash2,
  Zap,
} from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { t } from "../i18n";
import { displayChatTitle } from "../protocol/types";
import { useAppStore } from "../state/appStore";
import { Composer } from "./Composer";
import { ConnectionBadge } from "./ConnectionBadge";
import {
  PermissionCard,
  PromptQueueBar,
  QuestionCard,
  UrlElicitationCard,
} from "./InteractionCards";
import { TranscriptRow } from "./TranscriptRow";

export function ChatView({ onBackMobile }: { onBackMobile?: () => void }) {
  const locale = useAppStore((s) => s.locale);
  const selectedChat = useAppStore((s) => s.selectedChat);
  const hosts = useAppStore((s) => s.hosts);
  const hostStates = useAppStore((s) => s.hostStates);
  const hostData = useAppStore((s) => s.hostData);
  const chatRender = useAppStore((s) => s.chatRender);
  const chatLoading = useAppStore((s) => s.chatLoading);
  const chatError = useAppStore((s) => s.chatError);
  const loadOlderChatPage = useAppStore((s) => s.loadOlderChatPage);
  const wakeHibernatedChat = useAppStore((s) => s.wakeHibernatedChat);
  const setConfigOption = useAppStore((s) => s.setConfigOption);
  const chatLifecycleAction = useAppStore((s) => s.chatLifecycleAction);
  const openOutline = useAppStore((s) => s.openOutline);

  const [menuOpen, setMenuOpen] = useState(false);
  const [planExpanded, setPlanExpanded] = useState(false);
  const [pinnedBottom, setPinnedBottom] = useState(true);
  const scrollRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    setMenuOpen(false);
    setPinnedBottom(true);
  }, [selectedChat?.hostId, selectedChat?.chatId]);

  useEffect(() => {
    if (pinnedBottom && scrollRef.current) {
      scrollRef.current.scrollTop = scrollRef.current.scrollHeight;
    }
  }, [chatRender?.revision, chatRender?.rows.length, pinnedBottom]);

  if (!selectedChat) {
    return (
      <div
        className="flex-1 flex flex-col items-center justify-center p-8 text-center"
        style={{ background: "var(--nmd-transcript)", color: "var(--nmd-secondary)" }}
      >
        <p className="text-sm max-w-sm">{t(locale, "selectChatPrompt")}</p>
      </div>
    );
  }

  const host = hosts.find((h) => h.hostId === selectedChat.hostId);
  const hostState = hostStates[selectedChat.hostId];
  const summary = hostData[selectedChat.hostId]?.chats.find(
    (c) => c.chatId === selectedChat.chatId,
  );
  const slots = chatRender?.slots;
  const derived = chatRender?.derived;
  const title = slots?.title || (summary ? displayChatTitle(summary) : selectedChat.chatId);

  const isWorking = derived?.isWorking ?? false;
  const needsAttention = derived?.needsAttention ?? false;
  const showPlan = derived?.hasActivePlan ?? false;
  const defaultRewindScope = derived?.defaultRewindScope;
  const modelOptionId = derived?.modelOptionId;
  const effortOptionId = derived?.effortOptionId;
  const canCancel = derived?.canCancel ?? false;

  return (
    <div
      className="flex flex-col h-full min-h-0 min-w-0 overflow-hidden"
      style={{ background: "var(--nmd-transcript)" }}
    >
      {/* Chat Header */}
      <div
        className="shrink-0 flex items-center justify-between gap-2 px-3 pb-2.5 safe-top-bar panel-top-bar border-b"
        style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
      >
        <div className="flex items-center gap-2 min-w-0 flex-1">
          {onBackMobile && (
            <button
              type="button"
              onClick={onBackMobile}
              className="md:hidden rounded-lg p-1.5 cursor-pointer"
              style={{ background: "var(--nmd-fill)" }}
            >
              <ArrowLeft className="h-4 w-4" />
            </button>
          )}
          <div className="min-w-0 flex-1">
            <div className="flex items-center gap-1.5 min-w-0">
              {needsAttention && (
                <span
                  className="h-2 w-2 rounded-full shrink-0"
                  style={{ background: "var(--nmd-attention)" }}
                />
              )}
              <div className="text-sm font-semibold truncate">{title}</div>
            </div>
            <div className="flex items-center gap-2 mt-0.5">
              <span className="text-[11px] truncate" style={{ color: "var(--nmd-secondary)" }}>
                {host?.hostName ?? selectedChat.hostId}
              </span>
              <ConnectionBadge state={hostState} />
            </div>
          </div>
        </div>

        <div className="flex items-center gap-1.5 shrink-0">
          {slots?.configOptions.map((opt) => {
            const optionRole =
              opt.id === modelOptionId
                ? "model"
                : opt.id === effortOptionId
                  ? "effort"
                  : undefined;

            if (opt.type === "boolean") {
              const enabled = opt.currentValue === "true";

              return (
                <button
                  key={opt.id}
                  type="button"
                  data-option-role={optionRole}
                  onClick={() => void setConfigOption(opt.id, enabled ? "false" : "true")}
                  aria-pressed={enabled}
                  className="hidden sm:inline-flex items-center rounded-lg px-2 py-1 text-xs font-medium border cursor-pointer"
                  style={{
                    background: enabled ? "var(--nmd-accent)" : "var(--nmd-card)",
                    borderColor: enabled ? "var(--nmd-accent)" : "var(--nmd-rule)",
                    color: enabled ? "var(--nmd-on-accent)" : "var(--nmd-ink)",
                  }}
                  title={opt.description || opt.name}
                >
                  {opt.name}
                </button>
              );
            }

            if (opt.options.length === 0) return null;

            return (
              <select
                key={opt.id}
                data-option-role={optionRole}
                value={opt.currentValue}
                onChange={(e) => void setConfigOption(opt.id, e.target.value)}
                className="hidden sm:block max-w-36 rounded-lg px-2 py-1 text-xs border"
                style={{
                  background: "var(--nmd-card)",
                  borderColor: "var(--nmd-rule)",
                  color: "var(--nmd-ink)",
                }}
                title={opt.description || opt.name}
              >
                {opt.options.map((item) => (
                  <option key={item.value} value={item.value}>
                    {item.name}
                  </option>
                ))}
              </select>
            );
          })}

          <button
            type="button"
            onClick={() => void openOutline()}
            className="rounded-lg p-1.5 cursor-pointer hover:opacity-80"
            style={{ background: "var(--nmd-fill)" }}
            title={t(locale, "outline")}
          >
            <ListTree className="h-4 w-4" />
          </button>

          <div className="relative">
            <button
              type="button"
              onClick={() => setMenuOpen((o) => !o)}
              className="rounded-lg p-1.5 cursor-pointer hover:opacity-80"
              style={{ background: "var(--nmd-fill)" }}
              title={t(locale, "chatActions")}
            >
              <MoreVertical className="h-4 w-4" />
            </button>

            {menuOpen && (
              <div
                className="absolute right-0 mt-1.5 w-44 rounded-xl border shadow-lg py-1 z-30 text-xs"
                style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-rule)" }}
              >
                <button
                  type="button"
                  onClick={() => {
                    setMenuOpen(false);
                    const next = window.prompt(t(locale, "rename"), title);
                    if (next?.trim()) {
                      void chatLifecycleAction("chat_rename", { title: next.trim() });
                    }
                  }}
                  className="w-full flex items-center gap-2 px-3 py-2 text-left hover:opacity-80 cursor-pointer"
                >
                  <Pencil className="h-3.5 w-3.5" />
                  {t(locale, "rename")}
                </button>
                <button
                  type="button"
                  onClick={() => {
                    setMenuOpen(false);
                    void chatLifecycleAction("chat_fork");
                  }}
                  className="w-full flex items-center gap-2 px-3 py-2 text-left hover:opacity-80 cursor-pointer"
                >
                  <GitFork className="h-3.5 w-3.5" />
                  {t(locale, "forkChat")}
                </button>
                {defaultRewindScope && (
                  <button
                    type="button"
                    onClick={() => {
                      setMenuOpen(false);
                      const raw = window.prompt(t(locale, "rewindChat"), "1");
                      const turn = Number(raw);
                      if (Number.isInteger(turn) && turn >= 1) {
                        void chatLifecycleAction("chat_rewind", {
                          targetTurn: turn,
                          scope: defaultRewindScope,
                        });
                      }
                    }}
                    className="w-full flex items-center gap-2 px-3 py-2 text-left hover:opacity-80 cursor-pointer"
                  >
                    <History className="h-3.5 w-3.5" />
                    {t(locale, "rewindChat")}
                  </button>
                )}
                <button
                  type="button"
                  onClick={() => {
                    setMenuOpen(false);
                    void chatLifecycleAction("chat_hibernate");
                  }}
                  className="w-full flex items-center gap-2 px-3 py-2 text-left hover:opacity-80 cursor-pointer"
                >
                  <Moon className="h-3.5 w-3.5" />
                  {t(locale, "hibernate")}
                </button>
                <button
                  type="button"
                  onClick={() => {
                    setMenuOpen(false);
                    void chatLifecycleAction("chat_archive");
                  }}
                  className="w-full flex items-center gap-2 px-3 py-2 text-left hover:opacity-80 cursor-pointer"
                >
                  <Archive className="h-3.5 w-3.5" />
                  {t(locale, "archive")}
                </button>
                <button
                  type="button"
                  onClick={() => {
                    setMenuOpen(false);
                    if (window.confirm(`${t(locale, "delete")} "${title}"?`)) {
                      void chatLifecycleAction("chat_delete");
                    }
                  }}
                  className="w-full flex items-center gap-2 px-3 py-2 text-left hover:opacity-80 cursor-pointer"
                  style={{ color: "var(--nmd-danger)" }}
                >
                  <Trash2 className="h-3.5 w-3.5" />
                  {t(locale, "delete")}
                </button>
              </div>
            )}
          </div>
        </div>
      </div>

      {/* Active Plan Banner */}
      {showPlan && slots && (
        <div
          className="border-b px-4 py-2 text-xs"
          style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
        >
          <button
            type="button"
            onClick={() => setPlanExpanded((e) => !e)}
            className="w-full flex items-center justify-between font-medium cursor-pointer"
          >
            <span>
              {t(locale, "plan")} (
              {slots.plan.filter((s) => s.status === "completed").length}/{slots.plan.length})
            </span>
            <span style={{ color: "var(--nmd-secondary)" }}>
              {planExpanded ? "▲" : "▼"}
            </span>
          </button>
          {planExpanded && (
            <div className="mt-2 space-y-1">
              {slots.plan.map((step, idx) => (
                <div key={idx} className="flex items-center gap-2">
                  {step.status === "completed" ? (
                    <CheckCircle2 className="h-3.5 w-3.5 shrink-0" style={{ color: "var(--nmd-online)" }} />
                  ) : step.status === "in_progress" ? (
                    <Loader2 className="h-3.5 w-3.5 shrink-0 animate-spin" style={{ color: "var(--nmd-accent)" }} />
                  ) : (
                    <Circle className="h-3.5 w-3.5 shrink-0" style={{ color: "var(--nmd-tertiary)" }} />
                  )}
                  <span
                    className={step.status === "completed" ? "line-through opacity-65" : ""}
                  >
                    {step.content}
                  </span>
                </div>
              ))}
            </div>
          )}
        </div>
      )}

      {/* Hibernated Wake Banner */}
      {chatRender?.isHibernatedPreview && (
        <div
          className="border-b px-4 py-2 flex items-center justify-between gap-2 text-xs"
          style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-rule)" }}
        >
          <span style={{ color: "var(--nmd-secondary)" }}>{t(locale, "hibernatedPreview")}</span>
          <button
            type="button"
            onClick={() => void wakeHibernatedChat()}
            className="inline-flex items-center gap-1 rounded-lg px-3 py-1 font-semibold cursor-pointer"
            style={{ background: "var(--nmd-accent)", color: "var(--nmd-on-accent)" }}
          >
            <Zap className="h-3.5 w-3.5" />
            {t(locale, "wakeChat")}
          </button>
        </div>
      )}

      {/* Transcript Stream */}
      <div
        ref={scrollRef}
        onScroll={() => {
          const el = scrollRef.current;
          if (!el) return;
          const dist = el.scrollHeight - el.scrollTop - el.clientHeight;
          setPinnedBottom(dist < 64);
        }}
        className="flex-1 min-h-0 scroll-region px-4 py-4 space-y-3 relative"
      >
        {chatRender?.hasOlder && (
          <div className="flex justify-center pb-2">
            <button
              type="button"
              onClick={() => void loadOlderChatPage()}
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

        {chatLoading && !chatRender && (
          <div className="flex items-center justify-center py-12">
            <Loader2 className="h-5 w-5 animate-spin" style={{ color: "var(--nmd-accent)" }} />
          </div>
        )}

        {chatError && (
          <div
            className="rounded-xl border p-3 text-xs"
            style={{
              background: "var(--nmd-card)",
              borderColor: "var(--nmd-danger)",
              color: "var(--nmd-danger)",
            }}
          >
            {chatError}
          </div>
        )}

        {chatRender?.rows.map((row, idx) => (
          <TranscriptRow
            key={
              "id" in row
                ? row.id
                : "item" in row && row.item && "id" in row.item
                  ? String(row.item.id)
                  : idx
            }
            hostId={selectedChat.hostId}
            chatId={selectedChat.chatId}
            row={row}
          />
        ))}

        {/* Interactive Pending Cards */}
        {slots?.pendingPermissions.map((perm) => (
          <PermissionCard
            key={perm.permissionRequestId}
            hostId={selectedChat.hostId}
            chatId={selectedChat.chatId}
            prompt={perm}
          />
        ))}

        {slots?.pendingQuestions?.map((q) => (
          <QuestionCard
            key={q.questionRequestId}
            hostId={selectedChat.hostId}
            chatId={selectedChat.chatId}
            prompt={q}
          />
        ))}

        {slots?.pendingUrlElicitations?.map((u) => (
          <UrlElicitationCard
            key={u.elicitationRequestId}
            hostId={selectedChat.hostId}
            chatId={selectedChat.chatId}
            prompt={u}
          />
        ))}

        {slots?.queuedPrompts && slots.queuedPrompts.length > 0 && (
          <PromptQueueBar
            items={slots.queuedPrompts}
            paused={Boolean(slots.queuePausedReason)}
          />
        )}
      </div>

      {!pinnedBottom && (
        <div className="relative">
          <button
            type="button"
            onClick={() => {
              setPinnedBottom(true);
              if (scrollRef.current) {
                scrollRef.current.scrollTop = scrollRef.current.scrollHeight;
              }
            }}
            className="absolute bottom-3 right-4 z-20 rounded-full p-2 shadow-lg border cursor-pointer"
            style={{
              background: "var(--nmd-card)",
              borderColor: "var(--nmd-rule)",
              color: "var(--nmd-ink)",
            }}
          >
            <ArrowDown className="h-4 w-4" />
          </button>
        </div>
      )}

      <Composer
        hostId={selectedChat.hostId}
        workspaceId={summary?.workspaceId}
        isWorking={isWorking}
        canCancel={canCancel}
        supportsImages={slots?.supportsImages !== false}
      />
    </div>
  );
}
