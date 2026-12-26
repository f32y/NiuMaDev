//! Pure interaction planning for links/paths, invalid URLs, artifact approval,
//! prompt-response errors, and stop-generation target resolution.

use nmd_base::id::ChatId;
use nmd_base::path::{
    is_local_absolute_path, is_windows_drive_path, normalize_local_path,
    parse_file_uri_to_local_path, starts_with_ignore_ascii_case,
};

use super::prompt_submission::PromptSurface;
use super::{ToastMessage, ToastSpec, ToastToneSpec};

/// UI surface originating a transcript, prompt-card, or feed interaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InteractionSurface {
    MainComposer,
    SideChat,
    SubagentSheet,
    FeedCard,
}

/// Interactive prompt-card response category.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptResponseKind {
    Permission,
    Question,
    UrlElicitation,
}

impl PromptResponseKind {
    pub fn error_toast_message(self) -> ToastMessage {
        match self {
            Self::Permission => ToastMessage::SubmitApprovalFailed,
            Self::Question => ToastMessage::SubmitQuestionFailed,
            Self::UrlElicitation => ToastMessage::RespondUrlFailed,
        }
    }
}

/// Planned action when the user clicks Proceed on a plan/artifact card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArtifactProceedPlan {
    ApproveAndSubmit {
        chat_id: ChatId,
        artifact_id: String,
        surface: PromptSurface,
        prompt_text: String,
    },
    SelectChatForReview {
        chat_id: ChatId,
    },
}

/// Pure lexical target classification for opening URLs or local paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenTargetPlan {
    ExternalUrl(String),
    LocalPath { path: String, reveal: bool },
}

/// Resolved target conversation for a global Stop Generation command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CancelTurnTarget {
    SideChat(ChatId),
    MainChat(ChatId),
}

/// Produces a consistent warning toast for invalid URL clicks across every prompt-card host.
pub fn plan_invalid_url(_surface: InteractionSurface, title: String, detail: String) -> ToastSpec {
    ToastSpec {
        tone: ToastToneSpec::Warning,
        message: ToastMessage::Custom { title },
        detail: Some(detail),
    }
}

/// Plans artifact approval and follow-up submission for the originating surface.
pub fn plan_artifact_proceed(
    surface: InteractionSurface,
    chat_id: ChatId,
    artifact_id: Option<String>,
    title: Option<&str>,
) -> ArtifactProceedPlan {
    if surface == InteractionSurface::FeedCard {
        return ArtifactProceedPlan::SelectChatForReview { chat_id };
    }

    let prompt_surface = match surface {
        InteractionSurface::SideChat => PromptSurface::SideChat,
        InteractionSurface::MainComposer
        | InteractionSurface::SubagentSheet
        | InteractionSurface::FeedCard => PromptSurface::MainChat,
    };

    let trimmed_title = title.map(str::trim).filter(|value| !value.is_empty());

    let prompt_text = match trimmed_title {
        Some(label) => format!("Proceed with {label}"),
        None => "Proceed".to_string(),
    };

    ArtifactProceedPlan::ApproveAndSubmit {
        chat_id,
        artifact_id: artifact_id.unwrap_or_default(),
        surface: prompt_surface,
        prompt_text,
    }
}

/// Classifies and resolves `raw` purely lexically without filesystem I/O.
///
/// Decodes local `file://` URIs, keeps external URL schemes as `ExternalUrl` unless `reveal` is
/// requested, and joins relative local paths against `chat_cwd` and then `workspace_root`.
pub fn plan_open_target(
    raw: &str,
    reveal: bool,
    chat_cwd: Option<&str>,
    workspace_root: Option<&str>,
) -> Option<OpenTargetPlan> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return None;
    }

    if let Some(decoded) = parse_file_uri_to_local_path(trimmed) {
        return Some(OpenTargetPlan::LocalPath {
            path: decoded,
            reveal,
        });
    }

    if !reveal && is_external_url(trimmed) {
        return Some(OpenTargetPlan::ExternalUrl(trimmed.to_string()));
    }

    let normalized = normalize_local_path(trimmed);

    if normalized.is_empty() {
        return None;
    }

    if is_local_absolute_path(&normalized) {
        return Some(OpenTargetPlan::LocalPath {
            path: normalized,
            reveal,
        });
    }

    let base = chat_cwd
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            workspace_root
                .map(str::trim)
                .filter(|value| !value.is_empty())
        });

    let resolved = match base {
        Some(root) => join_lexical_path(root, &normalized),
        None => normalized,
    };

    Some(OpenTargetPlan::LocalPath {
        path: resolved,
        reveal,
    })
}

/// Resolves whether Stop Generation cancels the active side chat or the active main chat.
pub fn plan_cancel_turn_target(
    right_panel_open: bool,
    right_panel_maximized: bool,
    focus_in_right_panel: bool,
    active_side_chat_id: Option<&ChatId>,
    active_side_chat_working: bool,
    active_main_chat_id: Option<&ChatId>,
    main_can_cancel: bool,
) -> Option<CancelTurnTarget> {
    if right_panel_open
        && (right_panel_maximized || focus_in_right_panel)
        && active_side_chat_working
        && let Some(side_id) = active_side_chat_id
    {
        return Some(CancelTurnTarget::SideChat(side_id.clone()));
    }

    if main_can_cancel && let Some(main_id) = active_main_chat_id {
        return Some(CancelTurnTarget::MainChat(main_id.clone()));
    }

    None
}

fn is_external_url(raw: &str) -> bool {
    starts_with_ignore_ascii_case(raw, "http://")
        || starts_with_ignore_ascii_case(raw, "https://")
        || starts_with_ignore_ascii_case(raw, "mailto:")
        || starts_with_ignore_ascii_case(raw, "tel:")
}

fn join_lexical_path(base: &str, relative: &str) -> String {
    let norm_base = normalize_local_path(base);
    let clean_rel = relative
        .strip_prefix("./")
        .or_else(|| relative.strip_prefix(".\\"))
        .unwrap_or(relative);

    let use_backslash = is_windows_drive_path(&norm_base) && norm_base.contains('\\');
    let sep = if use_backslash { '\\' } else { '/' };
    let trimmed_base = norm_base.trim_end_matches(['/', '\\']);

    if trimmed_base.is_empty() {
        return format!("{sep}{clean_rel}");
    }

    let adjusted_rel = if use_backslash {
        clean_rel.replace('/', "\\")
    } else {
        clean_rel.replace('\\', "/")
    };

    format!("{trimmed_base}{sep}{adjusted_rel}")
}

#[cfg(test)]
mod tests {
    use nmd_base::id::ChatId;

    use super::*;

    #[test]
    fn invalid_url_always_plans_warning_toast() {
        for surface in [
            InteractionSurface::MainComposer,
            InteractionSurface::SideChat,
            InteractionSurface::SubagentSheet,
        ] {
            let toast = plan_invalid_url(
                surface,
                "Unable to open link".to_string(),
                "Blocked scheme".to_string(),
            );

            assert_eq!(toast.tone, ToastToneSpec::Warning);
            assert_eq!(
                toast.message,
                ToastMessage::Custom {
                    title: "Unable to open link".to_string(),
                }
            );
            assert_eq!(toast.detail.as_deref(), Some("Blocked scheme"));
        }
    }

    #[test]
    fn artifact_proceed_routes_side_chat_and_feed_correctly() {
        let side = plan_artifact_proceed(
            InteractionSurface::SideChat,
            ChatId::from("side-1"),
            Some("art-1".to_string()),
            Some("Refactor Plan"),
        );

        assert_eq!(
            side,
            ArtifactProceedPlan::ApproveAndSubmit {
                chat_id: ChatId::from("side-1"),
                artifact_id: "art-1".to_string(),
                surface: PromptSurface::SideChat,
                prompt_text: "Proceed with Refactor Plan".to_string(),
            }
        );

        let feed = plan_artifact_proceed(
            InteractionSurface::FeedCard,
            ChatId::from("main-1"),
            None,
            Some("Plan"),
        );

        assert_eq!(
            feed,
            ArtifactProceedPlan::SelectChatForReview {
                chat_id: ChatId::from("main-1"),
            }
        );
    }

    #[test]
    fn plan_open_target_resolves_file_uris_urls_and_relative_paths_lexically() {
        assert_eq!(
            plan_open_target("https://example.com/docs", false, Some("/repo"), None),
            Some(OpenTargetPlan::ExternalUrl(
                "https://example.com/docs".to_string()
            ))
        );
        assert_eq!(
            plan_open_target("file:///Users/dev/My%20File.md", true, None, None),
            Some(OpenTargetPlan::LocalPath {
                path: "/Users/dev/My File.md".to_string(),
                reveal: true,
            })
        );
        assert_eq!(
            plan_open_target(
                "./src/main.rs",
                false,
                Some("/Users/dev/repo/sub"),
                Some("/Users/dev/repo")
            ),
            Some(OpenTargetPlan::LocalPath {
                path: "/Users/dev/repo/sub/src/main.rs".to_string(),
                reveal: false,
            })
        );
        assert_eq!(
            plan_open_target("docs/plan.md", false, Some("   "), Some("/Users/dev/repo")),
            Some(OpenTargetPlan::LocalPath {
                path: "/Users/dev/repo/docs/plan.md".to_string(),
                reveal: false,
            })
        );
        assert_eq!(
            plan_open_target(
                "src/lib.rs",
                false,
                Some(r"C:\Projects\Demo"),
                Some(r"D:\projects\demo")
            ),
            Some(OpenTargetPlan::LocalPath {
                path: r"C:\Projects\Demo\src\lib.rs".to_string(),
                reveal: false,
            })
        );
        assert_eq!(plan_open_target("   ", false, Some("/repo"), None), None);
    }

    #[test]
    fn cancel_turn_targets_focused_or_maximized_side_chat_first() {
        let side = ChatId::from("side-1");
        let main = ChatId::from("main-1");

        assert_eq!(
            plan_cancel_turn_target(true, false, true, Some(&side), true, Some(&main), true),
            Some(CancelTurnTarget::SideChat(side.clone()))
        );
        assert_eq!(
            plan_cancel_turn_target(true, true, false, Some(&side), true, Some(&main), true),
            Some(CancelTurnTarget::SideChat(side.clone()))
        );
        assert_eq!(
            plan_cancel_turn_target(true, false, false, Some(&side), true, Some(&main), true),
            Some(CancelTurnTarget::MainChat(main.clone()))
        );
        assert_eq!(
            plan_cancel_turn_target(true, true, true, Some(&side), false, Some(&main), true),
            Some(CancelTurnTarget::MainChat(main))
        );
    }
}
