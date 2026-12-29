//! Framework-agnostic chat presentation core: histogram line diffing, transcript/outline
//! preview formatting, question-form folding, and progress/thought extraction shared across
//! desktop, mobile, and web clients.

pub use self::draft::ComposerDraftState;
pub use self::grouper::{
    ToolDisplayPresentation, TurnDiffAccumulator, TurnDiffFileEntry, TurnDiffRollupSummary,
    WorkGroupStepKind, WorkGroupStepMeta, build_turn_diff_file_entry, clean_path_target,
    compact_tool_label, effective_tool_type, extract_tool_input_summary, is_generic_tool_title,
    normalize_diff_path_key, summarize_tool_input_text, summarize_work_group,
    tool_display_presentation, tool_preview_label, tool_verb_label,
};
pub use self::history::{
    InitialTranscriptWindow, PagePrependRequest, PatchApplyResult, PersistencePlan,
    PersistenceTracker, PrependOutcome, PrependRejectReason, SlotKind, TranscriptStreamKey,
    TranscriptWindow, TruncateResult, WindowItemEdit, WindowPatchDelta,
};
pub use self::interactions::{
    ASYNC_QUESTION_REQUEST_ID_PREFIX, ASYNC_QUESTION_TOOL_NAME, AnsweredAsyncQuestionIndex,
    AnsweredAsyncQuestionKey, AsyncQuestionReplyEntry, async_question_answers_to_reply_entries,
    async_question_item_id, async_question_replies_to_receipt_entries, async_question_request_id,
    build_async_question_prompt, extract_async_question_message_id, fold_optional_freeform_fields,
    format_async_question_reply_display, is_async_question_message_answered,
    normalize_question_receipt_entries, parse_answered_async_question_key,
    parse_user_message_async_question_replies, record_answered_async_question_id,
    record_answered_async_question_replies,
};
pub use self::legacy_compat::{
    ASYNC_QUESTION_REPLY_CLOSE_TAG, ASYNC_QUESTION_REPLY_OPEN_TAG, is_legacy_focus_tool_name,
    is_legacy_subagent_spawn_tool_name, is_suppressed_legacy_subagent_tool,
    parse_async_question_reply_message,
};
pub use self::preview::{
    OUTLINE_PREVIEW_MAX_CHARS, build_conversation_outline_entries, format_assistant_reply_preview,
    format_user_message_preview, format_user_message_preview_with_replies,
};
pub use self::question_form::{
    OTHER_OPTION_SENTINEL, QuestionFieldError, QuestionFieldInput, QuestionFieldValidationResult,
    QuestionFormState, QuestionFormValidation, build_question_answers, default_field_input,
    parse_boolean_option_id, parse_boolean_string, validate_question_field,
};
pub use self::transcript::{
    extract_focus_label, extract_focus_label_from_value, extract_thought_headline,
    is_empty_settled_assistant_message, is_inline_sigil_boundary, is_internal_progress_tool,
    is_invisible_work_item, is_subagent_bridge_item, normalize_focus_label_text,
    normalize_update_focus_tool, push_prompt_history_dedup, push_prompt_history_dedup_with_replies,
    push_prompt_history_entry,
};

pub mod diff;
pub mod draft;
pub mod grouper;
pub mod history;
pub mod interactions;
pub mod legacy_compat;
pub mod preview;
pub mod question_form;
pub mod transcript;
