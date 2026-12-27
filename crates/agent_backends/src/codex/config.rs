//! Synchronous configuration, launch spec, and async question encoding for Codex.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use nmd_agent_core::agent_client::ClientSessionPolicy;
use nmd_agent_core::harness::{
    CustomApiEnvSpec, EffectiveHarnessMeta, HarnessConfigOps, ProviderLaunchSpec,
    apply_dir_field_env, default_is_runtime_config_equal, resolve_dot_dir_in_env,
};
use nmd_chat_core::{
    AnsweredAsyncQuestionKey, async_question_item_id, parse_answered_async_question_key,
    parse_async_question_reply_message,
};
use nmd_protocol::chat::{AsyncQuestionAnswer, ChatConfigOption, ConfigSelectOption};
use nmd_protocol::provider::ProviderApiProtocol;
use nmd_storage::provider::{HarnessOptions, ProviderConfig};
use serde_json::{Value, json};

use crate::codex::descriptor::{CODEX_DESCRIPTOR, codex_capabilities};
use crate::codex::normalize::{
    CODEX_BYPASS_PERMISSIONS_FLAG, CODEX_FULL_ACCESS_UI_MODE, CODEX_MODE_PRESETS,
};

const CODEX_QUESTION_REPLY_OPEN_TAG: &str = "<send_user_message_question_reply>";
const CODEX_QUESTION_REPLY_CLOSE_TAG: &str = "</send_user_message_question_reply>";
const MAX_CODEX_QUESTION_TITLE_BYTES: usize = 512;

pub(crate) struct CodexConfigOps;

/// Decodes a Codex `<send_user_message_question_reply>` block into protocol answers.
pub(crate) fn decode_codex_async_question_replies(text: &str) -> Option<Vec<AsyncQuestionAnswer>> {
    let entries = parse_async_question_reply_message(text)?;

    let answers = entries
        .into_iter()
        .enumerate()
        .map(|(fallback_idx, entry)| {
            let (source_message_id, question_index) =
                match parse_answered_async_question_key(&entry.question_item_id) {
                    Some(AnsweredAsyncQuestionKey::Indexed { message_id, index }) => {
                        (message_id, index)
                    }
                    Some(AnsweredAsyncQuestionKey::Bare(message_id)) => (message_id, fallback_idx),
                    None => (entry.question_item_id, fallback_idx),
                };

            AsyncQuestionAnswer {
                source_message_id,
                question_index,
                question: entry.question,
                answer: entry.answer,
            }
        })
        .collect();

    Some(answers)
}

impl HarnessConfigOps for CodexConfigOps {
    fn effective_preset_meta(&self, _options: &HarnessOptions) -> EffectiveHarnessMeta {
        CODEX_DESCRIPTOR.default_effective_meta()
    }

    fn build_launch_spec(&self, options: &HarnessOptions) -> ProviderLaunchSpec {
        let command = if options.command.trim().is_empty() {
            "codex".to_string()
        } else {
            options.command.trim().to_string()
        };

        let mut args = vec![
            CODEX_BYPASS_PERMISSIONS_FLAG.to_string(),
            "app-server".to_string(),
            "--stdio".to_string(),
        ];
        args.extend(options.args.iter().cloned());

        ProviderLaunchSpec { command, args }
    }

    fn resolve_session_policy(&self, _options: &HarnessOptions) -> ClientSessionPolicy {
        codex_capabilities().default_session_policy
    }

    fn apply_dir_env(&self, env: &mut BTreeMap<String, String>, options: &HarnessOptions) {
        apply_dir_field_env(CODEX_DESCRIPTOR.ui.dir_field, env, options);
    }

    fn default_dot_dir(&self) -> Option<&'static str> {
        Some(".codex")
    }

    fn resolve_home_dir_in_env(
        &self,
        env_map: &BTreeMap<String, String>,
        fallback_home: Option<&Path>,
    ) -> Option<PathBuf> {
        resolve_dot_dir_in_env(
            CODEX_DESCRIPTOR.ui.dir_field,
            self.default_dot_dir(),
            env_map,
            fallback_home,
        )
    }

    fn custom_api_spec(&self, _options: &HarnessOptions) -> CustomApiEnvSpec {
        CustomApiEnvSpec {
            endpoint_env: Some("OPENAI_BASE_URL"),
            api_key_env: Some("OPENAI_API_KEY"),
            extra_endpoint_envs: &[],
            extra_api_key_envs: &["CODEX_API_KEY"],
            bearer_token_envs: &[],
            cloud_backend_envs: &[],
            endpoint_placeholder: "https://api.openai.com/v1",
            endpoint_target: None,
            default_protocol: ProviderApiProtocol::OpenAi,
        }
    }

    fn is_runtime_config_equal(&self, a: &ProviderConfig, b: &ProviderConfig) -> bool {
        default_is_runtime_config_equal(&CODEX_DESCRIPTOR, a, b)
    }

    fn default_mode_option(&self) -> ChatConfigOption {
        let choices = CODEX_MODE_PRESETS
            .iter()
            .map(|preset| {
                ConfigSelectOption::new(preset.id, preset.name)
                    .with_description(preset.description)
                    .with_elevated_permission(preset.id == CODEX_FULL_ACCESS_UI_MODE)
            })
            .collect();

        ChatConfigOption::select("mode", "Mode", "auto", choices)
    }

    fn implicit_default_mode(&self) -> Option<&'static str> {
        Some("auto")
    }

    fn encode_async_question_reply(&self, replies: &[AsyncQuestionAnswer]) -> String {
        let payload: Vec<Value> = replies
            .iter()
            .map(|reply| {
                let end = reply
                    .question
                    .floor_char_boundary(reply.question.len().min(MAX_CODEX_QUESTION_TITLE_BYTES));
                let compact_question = reply.question[..end].replace(['\n', '\r'], " ");

                json!({
                    "answer": reply.answer,
                    "question": compact_question,
                    "questionItemId": async_question_item_id(
                        &reply.source_message_id,
                        reply.question_index,
                    ),
                })
            })
            .collect();

        let body = Value::Array(payload);

        format!("{CODEX_QUESTION_REPLY_OPEN_TAG}\n{body}\n{CODEX_QUESTION_REPLY_CLOSE_TAG}")
    }
}
