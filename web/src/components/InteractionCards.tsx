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
import { useEffect, useMemo, useState } from "react";
import { t } from "../i18n";
import {
  OTHER_OPTION_SENTINEL,
  type PermissionPrompt,
  type QuestionField,
  type QuestionFieldError,
  type QuestionFieldInput,
  type QuestionFormState,
  type QuestionFormValidation,
  type QuestionPrompt,
  type QueuedPromptItem,
  type UrlPrompt,
} from "../protocol/types";
import { sanitizeExternalHttpUrl } from "../protocol/urlSafety";
import { useAppStore } from "../state/appStore";
import {
  buildQuestionAnswersJson,
  isClientMcpApprovalOptionId,
  questionFormDefaultsJson,
  validateQuestionAnswersJson,
} from "../wasm/loader";

function initQuestionFormState(questions: QuestionField[]): QuestionFormState {
  return JSON.parse(questionFormDefaultsJson(JSON.stringify(questions))) as QuestionFormState;
}

function parseBooleanOption(optionId: string, index: number): boolean {
  const lower = optionId.trim().toLowerCase();
  if (lower === "true" || lower === "1" || lower === "yes") return true;
  if (lower === "false" || lower === "0" || lower === "no") return false;
  return index === 0;
}

function formatQuestionFieldError(error: QuestionFieldError): string {
  switch (error.code) {
    case "min_length":
      return `Enter at least ${error.min} characters`;
    case "min_items":
      return `Select at least ${error.min} option(s)`;
    case "max_items":
      return `Select at most ${error.max} option(s)`;
    case "invalid_number":
      return "Enter a valid number";
    case "invalid_integer":
      return "Enter a whole number";
  }
}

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
        <div className="min-w-0 flex-1 space-y-0.5">
          <div className="font-semibold text-sm">{prompt.title}</div>
          {prompt.subagentLabel && (
            <div className="text-[11px]" style={{ color: "var(--nmd-secondary)" }}>
              Subagent: {prompt.subagentLabel}
            </div>
          )}
          {prompt.mcpTarget && (
            <div className="text-[11px] font-medium" style={{ color: "var(--nmd-accent)" }}>
              MCP Server: {prompt.mcpTarget.serverName}
              {prompt.mcpTarget.toolName ? ` · ${prompt.mcpTarget.toolName}` : ""}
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
          const isMcpOption = isClientMcpApprovalOptionId(opt.optionId);

          return (
            <div key={opt.optionId} className="space-y-1">
              <button
                type="button"
                disabled={busy}
                onClick={() => void pick(opt.optionId)}
                className="inline-flex items-center gap-1.5 rounded-xl px-3 py-1.5 font-semibold cursor-pointer disabled:opacity-50"
                style={{
                  background: isAllow ? "var(--nmd-accent)" : "var(--nmd-fill)",
                  color: isAllow ? "var(--nmd-on-accent)" : "var(--nmd-ink)",
                }}
              >
                <span>{opt.name}</span>
                {isMcpOption && (
                  <span
                    className="rounded-full px-1.5 py-0.5 text-[10px] font-bold"
                    style={{
                      background: isAllow ? "rgba(255,255,255,0.22)" : "var(--nmd-card)",
                    }}
                  >
                    MCP
                  </span>
                )}
              </button>
              {opt.warning && (
                <div className="text-[10px]" style={{ color: "var(--nmd-attention)" }}>
                  {opt.warning}
                </div>
              )}
            </div>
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
  const [formState, setFormState] = useState<QuestionFormState>(() =>
    initQuestionFormState(prompt.questions),
  );
  const [busy, setBusy] = useState(false);

  const questionsJson = useMemo(() => JSON.stringify(prompt.questions), [prompt.questions]);

  useEffect(() => {
    setFormState(initQuestionFormState(prompt.questions));
  }, [prompt.questionRequestId, prompt.questions]);

  const validation = useMemo<QuestionFormValidation>(() => {
    return JSON.parse(
      validateQuestionAnswersJson(questionsJson, JSON.stringify(formState)),
    ) as QuestionFormValidation;
  }, [questionsJson, formState]);

  function updateField(fieldId: string, updater: (prev: QuestionFieldInput | undefined) => QuestionFieldInput) {
    setFormState((prev) => ({
      fields: {
        ...prev.fields,
        [fieldId]: updater(prev.fields[fieldId]),
      },
    }));
  }

  async function submit() {
    if (!validation.allValid) return;

    setBusy(true);
    try {
      const answers = JSON.parse(
        buildQuestionAnswersJson(questionsJson, JSON.stringify(formState)),
      ) as Record<string, unknown>;
      await respondQuestion(hostId, chatId, prompt.questionRequestId, answers);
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
        const input = formState.fields[field.id];
        const fieldValidation = validation.fields[field.id];

        return (
          <div key={field.id} className="space-y-1.5">
            {field.header && (
              <div className="text-[11px] font-semibold" style={{ color: "var(--nmd-accent)" }}>
                {field.header}
              </div>
            )}
            <div className="font-medium">
              {field.prompt}
              {field.required && (
                <span className="ml-1" style={{ color: "var(--nmd-danger)" }}>
                  *
                </span>
              )}
            </div>

            {field.inputType === "single_select" && (
              <div className="space-y-2">
                <div className="flex flex-wrap gap-1.5">
                  {field.options.map((opt) => {
                    const selected =
                      input?.kind === "single_select" && input.selected === opt.id;

                    return (
                      <button
                        key={opt.id}
                        type="button"
                        onClick={() =>
                          updateField(field.id, (prev) => ({
                            kind: "single_select",
                            selected: opt.id,
                            otherText: prev?.kind === "single_select" ? prev.otherText : "",
                          }))
                        }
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

                  {field.allowOther && (
                    <button
                      type="button"
                      onClick={() =>
                        updateField(field.id, (prev) => ({
                          kind: "single_select",
                          selected: OTHER_OPTION_SENTINEL,
                          otherText: prev?.kind === "single_select" ? prev.otherText : "",
                        }))
                      }
                      className="rounded-xl px-3 py-1.5 border text-left cursor-pointer"
                      style={{
                        background:
                          input?.kind === "single_select" &&
                          input.selected === OTHER_OPTION_SENTINEL
                            ? "var(--nmd-accent)"
                            : "var(--nmd-sheet)",
                        color:
                          input?.kind === "single_select" &&
                          input.selected === OTHER_OPTION_SENTINEL
                            ? "var(--nmd-on-accent)"
                            : "var(--nmd-ink)",
                        borderColor: "var(--nmd-rule)",
                      }}
                    >
                      <div className="font-medium">Other</div>
                    </button>
                  )}
                </div>

                {field.allowOther && (
                  <input
                    type="text"
                    minLength={field.minLength}
                    value={input?.kind === "single_select" ? input.otherText : ""}
                    onChange={(e) => {
                      const nextText = e.target.value;
                      updateField(field.id, (prev) => {
                        const prevSel = prev?.kind === "single_select" ? prev.selected : null;
                        const nextSel =
                          nextText.trim().length > 0
                            ? OTHER_OPTION_SENTINEL
                            : prevSel === OTHER_OPTION_SENTINEL
                              ? null
                              : prevSel;
                        return {
                          kind: "single_select",
                          selected: nextSel,
                          otherText: nextText,
                        };
                      });
                    }}
                    placeholder={field.otherPlaceholder || "Other (specify)…"}
                    className="w-full rounded-xl px-3 py-2 border outline-none"
                    style={{
                      background: "var(--nmd-sheet)",
                      borderColor: "var(--nmd-rule)",
                      color: "var(--nmd-ink)",
                    }}
                  />
                )}
              </div>
            )}

            {field.inputType === "multi_select" && (
              <div className="space-y-2">
                {(field.minItems !== undefined || field.maxItems !== undefined) && (
                  <div className="text-[11px]" style={{ color: "var(--nmd-secondary)" }}>
                    {field.minItems !== undefined ? `Min ${field.minItems}` : ""}
                    {field.minItems !== undefined && field.maxItems !== undefined ? " · " : ""}
                    {field.maxItems !== undefined ? `Max ${field.maxItems}` : ""}
                  </div>
                )}
                <div className="flex flex-wrap gap-1.5">
                  {field.options.map((opt) => {
                    const selected =
                      input?.kind === "multi_select" && input.selected.includes(opt.id);

                    return (
                      <button
                        key={opt.id}
                        type="button"
                        onClick={() =>
                          updateField(field.id, (prev) => {
                            const cur =
                              prev?.kind === "multi_select"
                                ? prev
                                : {
                                    kind: "multi_select" as const,
                                    selected: [],
                                    useOther: false,
                                    otherText: "",
                                  };
                            const nextSelected = cur.selected.includes(opt.id)
                              ? cur.selected.filter((id) => id !== opt.id)
                              : [...cur.selected, opt.id];
                            return { ...cur, selected: nextSelected };
                          })
                        }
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

                  {field.allowOther && (
                    <button
                      type="button"
                      onClick={() =>
                        updateField(field.id, (prev) => {
                          const cur =
                            prev?.kind === "multi_select"
                              ? prev
                              : {
                                  kind: "multi_select" as const,
                                  selected: [],
                                  useOther: false,
                                  otherText: "",
                                };
                          return { ...cur, useOther: !cur.useOther };
                        })
                      }
                      className="rounded-xl px-3 py-1.5 border text-left cursor-pointer"
                      style={{
                        background:
                          input?.kind === "multi_select" && input.useOther
                            ? "var(--nmd-accent)"
                            : "var(--nmd-sheet)",
                        color:
                          input?.kind === "multi_select" && input.useOther
                            ? "var(--nmd-on-accent)"
                            : "var(--nmd-ink)",
                        borderColor: "var(--nmd-rule)",
                      }}
                    >
                      <div className="font-medium">Other</div>
                    </button>
                  )}
                </div>

                {field.allowOther && (
                  <input
                    type="text"
                    value={input?.kind === "multi_select" ? input.otherText : ""}
                    onChange={(e) => {
                      const nextText = e.target.value;
                      updateField(field.id, (prev) => {
                        const cur =
                          prev?.kind === "multi_select"
                            ? prev
                            : {
                                kind: "multi_select" as const,
                                selected: [],
                                useOther: false,
                                otherText: "",
                              };
                        return {
                          ...cur,
                          useOther: nextText.trim().length > 0,
                          otherText: nextText,
                        };
                      });
                    }}
                    placeholder={field.otherPlaceholder || "Other (specify)…"}
                    className="w-full rounded-xl px-3 py-2 border outline-none"
                    style={{
                      background: "var(--nmd-sheet)",
                      borderColor: "var(--nmd-rule)",
                      color: "var(--nmd-ink)",
                    }}
                  />
                )}
              </div>
            )}

            {field.inputType === "boolean" && (
              <div className="flex flex-wrap gap-1.5">
                {(field.options.length > 0
                  ? field.options.map((opt, idx) => ({
                      key: opt.id,
                      label: opt.label,
                      boolValue: parseBooleanOption(opt.id, idx),
                    }))
                  : [
                      { key: "true", label: "Yes", boolValue: true },
                      { key: "false", label: "No", boolValue: false },
                    ]
                ).map((choice) => {
                  const selected =
                    input?.kind === "boolean" && input.value === choice.boolValue;

                  return (
                    <button
                      key={choice.key}
                      type="button"
                      onClick={() =>
                        updateField(field.id, () => ({
                          kind: "boolean",
                          value: choice.boolValue,
                        }))
                      }
                      className="rounded-xl px-3.5 py-1.5 border font-medium cursor-pointer"
                      style={{
                        background: selected ? "var(--nmd-accent)" : "var(--nmd-sheet)",
                        color: selected ? "var(--nmd-on-accent)" : "var(--nmd-ink)",
                        borderColor: "var(--nmd-rule)",
                      }}
                    >
                      {choice.label}
                    </button>
                  );
                })}
              </div>
            )}

            {(field.inputType === "integer" || field.inputType === "number") && (
              <input
                type="text"
                inputMode={field.inputType === "integer" ? "numeric" : "decimal"}
                value={
                  input?.kind === "integer" || input?.kind === "number" ? input.value : ""
                }
                onChange={(e) => {
                  const nextVal = e.target.value;
                  const kind = field.inputType === "integer" ? "integer" : "number";
                  updateField(field.id, () => ({ kind, value: nextVal }));
                }}
                placeholder={
                  field.otherPlaceholder ||
                  (field.inputType === "integer" ? "Enter a whole number…" : "Enter a number…")
                }
                className="w-full rounded-xl px-3 py-2 border outline-none"
                style={{
                  background: "var(--nmd-sheet)",
                  borderColor: "var(--nmd-rule)",
                  color: "var(--nmd-ink)",
                }}
              />
            )}

            {field.inputType === "text" && (
              <textarea
                rows={2}
                minLength={field.minLength}
                value={input?.kind === "text" ? input.value : ""}
                onChange={(e) =>
                  updateField(field.id, () => ({ kind: "text", value: e.target.value }))
                }
                placeholder={field.otherPlaceholder || "Type your answer…"}
                className="w-full rounded-xl px-3 py-2 border outline-none resize-y"
                style={{
                  background: "var(--nmd-sheet)",
                  borderColor: "var(--nmd-rule)",
                  color: "var(--nmd-ink)",
                }}
              />
            )}

            {fieldValidation?.error && (
              <div className="text-[11px]" style={{ color: "var(--nmd-danger)" }}>
                {formatQuestionFieldError(fieldValidation.error)}
              </div>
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
          disabled={busy || !validation.allValid}
          onClick={() => void submit()}
          className="rounded-xl px-3.5 py-1.5 font-semibold cursor-pointer disabled:opacity-45 disabled:cursor-not-allowed"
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
