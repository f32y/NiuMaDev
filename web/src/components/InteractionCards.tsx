import {
  AlertTriangle,
  ArrowUp,
  HelpCircle,
  Link2,
  Pause,
  Play,
  Send,
  Trash2,
  X,
} from "lucide-react";
import { useState } from "react";
import { t } from "../i18n";
import {
  type PermissionPrompt,
  type QuestionPrompt,
  type QueuedPromptItem,
  type UrlPrompt,
  mergeQuestionAnswers,
} from "../protocol/types";
import { sanitizeExternalHttpUrl } from "../protocol/urlSafety";
import { useAppStore } from "../state/appStore";

export function PermissionCard({
  hostId,
  chatId,
  prompt,
}: {
  hostId: string;
  chatId: string;
  prompt: PermissionPrompt;
}) {
  const respondPermission = useAppStore((s) => s.respondPermission);
  const [busy, setBusy] = useState(false);

  async function pick(optionId: string | null) {
    setBusy(true);
    try {
      await respondPermission(hostId, chatId, prompt.permissionRequestId, optionId);
    } finally {
      setBusy(false);
    }
  }

  return (
    <div
      className="rounded-2xl border p-3.5 space-y-2.5 text-xs"
      style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-attention)" }}
    >
      <div className="flex items-start gap-2">
        <AlertTriangle className="h-4 w-4 shrink-0 mt-0.5" style={{ color: "var(--nmd-attention)" }} />
        <div className="min-w-0 flex-1">
          <div className="font-semibold text-sm">{prompt.title}</div>
          {prompt.subagentLabel && (
            <div className="text-[11px]" style={{ color: "var(--nmd-secondary)" }}>
              Subagent: {prompt.subagentLabel}
            </div>
          )}
        </div>
      </div>

      {prompt.rawInputPreview && (
        <pre
          className="max-h-36 overflow-auto rounded-lg p-2.5 text-[11px] font-mono whitespace-pre-wrap break-words"
          style={{ background: "var(--nmd-code-bg)", color: "var(--nmd-code-text)" }}
        >
          {prompt.rawInputPreview}
        </pre>
      )}

      <div className="flex flex-wrap gap-2">
        {prompt.options.map((opt) => {
          const isAllow = opt.optionType.startsWith("allow");

          return (
            <button
              key={opt.optionId}
              type="button"
              disabled={busy}
              onClick={() => void pick(opt.optionId)}
              className="rounded-xl px-3 py-1.5 font-semibold cursor-pointer disabled:opacity-50"
              style={{
                background: isAllow ? "var(--nmd-accent)" : "var(--nmd-fill)",
                color: isAllow ? "var(--nmd-on-accent)" : "var(--nmd-ink)",
              }}
            >
              {opt.name}
            </button>
          );
        })}
      </div>
    </div>
  );
}

export function QuestionCard({
  hostId,
  chatId,
  prompt,
}: {
  hostId: string;
  chatId: string;
  prompt: QuestionPrompt;
}) {
  const locale = useAppStore((s) => s.locale);
  const respondQuestion = useAppStore((s) => s.respondQuestion);
  const [answers, setAnswers] = useState<Record<string, unknown>>({});
  const [otherText, setOtherText] = useState<Record<string, string>>({});
  const [busy, setBusy] = useState(false);

  async function submit() {
    setBusy(true);
    try {
      const merged = mergeQuestionAnswers(prompt.questions, answers, otherText);
      await respondQuestion(hostId, chatId, prompt.questionRequestId, merged);
    } finally {
      setBusy(false);
    }
  }

  return (
    <div
      className="rounded-2xl border p-3.5 space-y-3 text-xs"
      style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-attention)" }}
    >
      <div className="flex items-center gap-2 font-semibold text-sm">
        <HelpCircle className="h-4 w-4 shrink-0" style={{ color: "var(--nmd-attention)" }} />
        <span>{prompt.message || "Question"}</span>
      </div>

      {prompt.questions.map((field) => {
        const current = answers[field.id];

        return (
          <div key={field.id} className="space-y-1.5">
            <div className="font-medium">{field.prompt}</div>

            {field.options.length > 0 && (
              <div className="flex flex-wrap gap-1.5">
                {field.options.map((opt) => {
                  const selected =
                    field.inputType === "multi_select"
                      ? Array.isArray(current) && current.includes(opt.id)
                      : current === opt.id;

                  return (
                    <button
                      key={opt.id}
                      type="button"
                      onClick={() => {
                        setAnswers((prev) => {
                          if (field.inputType === "multi_select") {
                            const arr = Array.isArray(prev[field.id])
                              ? [...(prev[field.id] as string[])]
                              : [];
                            const idx = arr.indexOf(opt.id);
                            if (idx >= 0) {
                              arr.splice(idx, 1);
                            } else if (field.maxItems === undefined || arr.length < field.maxItems) {
                              arr.push(opt.id);
                            }
                            return { ...prev, [field.id]: arr };
                          }
                          return { ...prev, [field.id]: opt.id };
                        });
                      }}
                      className="rounded-xl px-3 py-1.5 border text-left cursor-pointer"
                      style={{
                        background: selected ? "var(--nmd-accent)" : "var(--nmd-sheet)",
                        color: selected ? "var(--nmd-on-accent)" : "var(--nmd-ink)",
                        borderColor: "var(--nmd-rule)",
                      }}
                    >
                      <div className="font-medium">{opt.label}</div>
                      {opt.description && (
                        <div className="text-[10px] opacity-80">{opt.description}</div>
                      )}
                    </button>
                  );
                })}
              </div>
            )}

            {(field.allowOther || field.options.length === 0) && (
              <input
                type="text"
                minLength={field.minLength}
                value={otherText[field.id] ?? ""}
                onChange={(e) => setOtherText((p) => ({ ...p, [field.id]: e.target.value }))}
                placeholder={field.otherPlaceholder || "Type your answer…"}
                className="w-full rounded-xl px-3 py-2 border outline-none"
                style={{
                  background: "var(--nmd-sheet)",
                  borderColor: "var(--nmd-rule)",
                  color: "var(--nmd-ink)",
                }}
              />
            )}
          </div>
        );
      })}

      <div className="flex justify-end gap-2">
        <button
          type="button"
          disabled={busy}
          onClick={() => void respondQuestion(hostId, chatId, prompt.questionRequestId, null)}
          className="rounded-xl px-3 py-1.5 cursor-pointer"
          style={{ background: "var(--nmd-fill)" }}
        >
          {t(locale, "cancel")}
        </button>
        <button
          type="button"
          disabled={busy}
          onClick={() => void submit()}
          className="rounded-xl px-3.5 py-1.5 font-semibold cursor-pointer"
          style={{ background: "var(--nmd-accent)", color: "var(--nmd-on-accent)" }}
        >
          {t(locale, "submitAnswers")}
        </button>
      </div>
    </div>
  );
}

export function UrlElicitationCard({
  hostId,
  chatId,
  prompt,
}: {
  hostId: string;
  chatId: string;
  prompt: UrlPrompt;
}) {
  const locale = useAppStore((s) => s.locale);
  const respondUrlElicitation = useAppStore((s) => s.respondUrlElicitation);
  const safeHref = sanitizeExternalHttpUrl(prompt.url);

  return (
    <div
      className="rounded-2xl border p-3.5 space-y-2 text-xs"
      style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-attention)" }}
    >
      <div className="flex items-center gap-2 font-semibold">
        <Link2 className="h-4 w-4 shrink-0" style={{ color: "var(--nmd-attention)" }} />
        <span>{prompt.displayHost}</span>
      </div>
      <p style={{ color: "var(--nmd-ink2)" }}>{prompt.message}</p>
      {safeHref ? (
        <a
          href={safeHref}
          target="_blank"
          rel="noopener noreferrer"
          className="block font-mono text-[11px] truncate underline"
          style={{ color: "var(--nmd-accent)" }}
        >
          {prompt.url}
        </a>
      ) : (
        <span
          className="block font-mono text-[11px] truncate"
          style={{ color: "var(--nmd-danger)" }}
          title="Blocked non-HTTP(S) URL scheme"
        >
          {prompt.url}
        </span>
      )}
      <div className="flex gap-2 pt-1">
        <button
          type="button"
          onClick={() =>
            void respondUrlElicitation(hostId, chatId, prompt.elicitationRequestId, "accept")
          }
          className="rounded-xl px-3 py-1.5 font-semibold cursor-pointer"
          style={{ background: "var(--nmd-accent)", color: "var(--nmd-on-accent)" }}
        >
          {t(locale, "accept")}
        </button>
        <button
          type="button"
          onClick={() =>
            void respondUrlElicitation(hostId, chatId, prompt.elicitationRequestId, "decline")
          }
          className="rounded-xl px-3 py-1.5 cursor-pointer"
          style={{ background: "var(--nmd-fill)" }}
        >
          {t(locale, "decline")}
        </button>
        <button
          type="button"
          onClick={() =>
            void respondUrlElicitation(hostId, chatId, prompt.elicitationRequestId, "cancel")
          }
          className="rounded-xl px-3 py-1.5 cursor-pointer"
          style={{ background: "var(--nmd-fill)" }}
        >
          {t(locale, "cancel")}
        </button>
      </div>
    </div>
  );
}

export function PromptQueueBar({
  items,
  paused,
}: {
  items: QueuedPromptItem[];
  paused: boolean;
}) {
  const locale = useAppStore((s) => s.locale);
  const queueAction = useAppStore((s) => s.queueAction);

  if (items.length === 0) return null;

  return (
    <div
      className="rounded-xl border p-2.5 text-xs space-y-2"
      style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
    >
      <div className="flex items-center justify-between">
        <span className="font-semibold" style={{ color: "var(--nmd-secondary)" }}>
          {t(locale, "queuedPrompts")} ({items.length})
        </span>
        <div className="flex items-center gap-1.5">
          <button
            type="button"
            onClick={() => void queueAction(paused ? "queue_resume" : "queue_pause")}
            className="inline-flex items-center gap-1 rounded-lg px-2 py-1 cursor-pointer"
            style={{ background: "var(--nmd-fill)" }}
          >
            {paused ? <Play className="h-3 w-3" /> : <Pause className="h-3 w-3" />}
            {paused ? t(locale, "resumeQueue") : t(locale, "pauseQueue")}
          </button>
          <button
            type="button"
            onClick={() => void queueAction("queue_clear")}
            className="inline-flex items-center gap-1 rounded-lg px-2 py-1 cursor-pointer"
            style={{ background: "var(--nmd-fill)", color: "var(--nmd-danger)" }}
          >
            <Trash2 className="h-3 w-3" />
            {t(locale, "clearQueue")}
          </button>
        </div>
      </div>

      <div className="space-y-1">
        {items.map((item, idx) => (
          <div
            key={item.id}
            className="flex items-center justify-between gap-2 rounded-lg px-2.5 py-1.5"
            style={{ background: "var(--nmd-card)" }}
          >
            <span className="truncate flex-1">{item.text}</span>
            <div className="flex items-center gap-1 shrink-0">
              {idx > 0 && (
                <button
                  type="button"
                  onClick={() =>
                    void queueAction("queue_reorder", { itemId: item.id, targetIndex: idx - 1 })
                  }
                  className="rounded p-1 cursor-pointer"
                  style={{ background: "var(--nmd-fill)" }}
                  title="Move up"
                >
                  <ArrowUp className="h-3 w-3" />
                </button>
              )}
              <button
                type="button"
                onClick={() => void queueAction("queue_steer", { itemId: item.id })}
                className="rounded p-1 cursor-pointer"
                style={{ background: "var(--nmd-fill)", color: "var(--nmd-accent)" }}
                title={t(locale, "steer")}
              >
                <Send className="h-3 w-3" />
              </button>
              <button
                type="button"
                onClick={() => void queueAction("queue_remove", { itemId: item.id })}
                className="rounded p-1 cursor-pointer"
                style={{ background: "var(--nmd-fill)" }}
              >
                <X className="h-3 w-3" />
              </button>
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}
