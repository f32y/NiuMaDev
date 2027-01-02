mod schema;
mod swift;
mod ts;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::{env, fs};

use nmd_html_render::HTML_RENDER_DOCUMENT_CSP;
use nmd_protocol::chat::{
    BackgroundTaskOutputDelta, BackgroundTaskOutputSnapshot, ConversationOutline,
    MCP_ALLOW_ALWAYS_OPTION_ID, MCP_ALLOW_SESSION_OPTION_ID, ViewSlots,
};
use nmd_protocol::quota::ProviderQuotaSnapshot;
use nmd_remote_core::grouper::GroupedRow;
use nmd_remote_core::protocol::{
    REMOTE_PROTOCOL_MAJOR, RemoteAttachResult, RemoteBackgroundTaskOutputPage,
    RemoteBinaryTransferMeta, RemoteBlobPutResult, RemoteBotDetailPayload, RemoteBotFilePayload,
    RemoteBotFilesMetaPayload, RemoteBotItemDetailPayload, RemoteBotItemsPage,
    RemoteBotMemoryHistoryPage, RemoteBotRunsPage, RemoteCatalogCursor, RemoteClientHello,
    RemoteCommand, RemoteComposerMetaPayload, RemoteConnectionPath, RemoteControlMessage,
    RemoteEvent, RemoteFeedBlocker, RemoteFeedEntry, RemoteHostDelta, RemoteHostHello,
    RemoteHostInfo, RemoteInitialChatAttach, RemoteProviderModelsPayload, RemotePushPayload,
    RemotePushRegistration, RemoteResumeCursor, RemoteTranscriptItemDetail,
};
use nmd_remote_core::push_coordinator::{
    HostPushRegistrationState, PushRegistrationPlan, PushRegistrationPlanInput,
};
use nmd_remote_core::render_payload::{
    ChatRenderPayload, DerivedChatSlots, DiffResultPayload, SubagentRenderPayload,
};
use nmd_remote_core::sync::{
    BackgroundTaskSyncEffect, CachedHostCatalog, CatalogSyncEffect, ChatSyncEffect,
    ClientConnectionState, DialFailureKind, DialRetryDecision, SubagentSyncEffect, SyncPageConfig,
    SyncRpcError,
};
use nmd_remote_core::transport_policy::{
    DialErrorKind, PairedHostEndpoints, TransportConstants, WS_CLOSE_DEVICE_REVOKED,
    WS_CLOSE_HOST_OFFLINE, WS_CLOSE_KEEPALIVE_TIMEOUT, WS_CLOSE_PAIRING_FAILED,
    WS_CLOSE_RELAY_QUOTA, WS_CLOSE_VERSION_MISMATCH, WsCloseClassification, WsCloseKind,
};
use schemars::generate::SchemaSettings;
use schemars::{JsonSchema, SchemaGenerator};
use serde_json::Value;

use crate::schema::ProtocolConstants;

const TS_OUTPUT_REL: &str = "web/src/protocol/generated.ts";
const SWIFT_OUTPUT_REL: &str = "mobile/ios/NiuMaDev/Generated/ProtocolModels.swift";

const PROTOCOL_CONSTANTS: ProtocolConstants<'static> = ProtocolConstants {
    remote_protocol_major: REMOTE_PROTOCOL_MAJOR,
    ws_close_version_mismatch: WS_CLOSE_VERSION_MISMATCH,
    ws_close_pairing_failed: WS_CLOSE_PAIRING_FAILED,
    ws_close_device_revoked: WS_CLOSE_DEVICE_REVOKED,
    ws_close_host_offline: WS_CLOSE_HOST_OFFLINE,
    ws_close_keepalive_timeout: WS_CLOSE_KEEPALIVE_TIMEOUT,
    ws_close_relay_quota: WS_CLOSE_RELAY_QUOTA,
    mcp_allow_session_option_id: MCP_ALLOW_SESSION_OPTION_ID,
    mcp_allow_always_option_id: MCP_ALLOW_ALWAYS_OPTION_ID,
    html_render_document_csp: HTML_RENDER_DOCUMENT_CSP,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Write,
    Check,
}

fn register<T: JsonSchema + ?Sized>(generator: &mut SchemaGenerator) {
    let _ = generator.subschema_for::<T>();
}

fn register_shared_sync_and_transport(generator: &mut SchemaGenerator) {
    register::<DerivedChatSlots>(generator);
    register::<TransportConstants>(generator);
    register::<WsCloseKind>(generator);
    register::<DialErrorKind>(generator);
    register::<WsCloseClassification>(generator);
    register::<PairedHostEndpoints>(generator);
    register::<PushRegistrationPlan>(generator);
    register::<PushRegistrationPlanInput>(generator);
    register::<HostPushRegistrationState>(generator);
    register::<ClientConnectionState>(generator);
    register::<DialFailureKind>(generator);
    register::<DialRetryDecision>(generator);
    register::<SyncRpcError>(generator);
    register::<SyncPageConfig>(generator);
    register::<CachedHostCatalog>(generator);
    register::<ChatSyncEffect>(generator);
    register::<SubagentSyncEffect>(generator);
    register::<BackgroundTaskSyncEffect>(generator);
    register::<CatalogSyncEffect>(generator);
}

fn collect_ts_definitions() -> BTreeMap<String, Value> {
    let mut generator = SchemaSettings::draft2020_12()
        .for_serialize()
        .into_generator();

    register::<ChatRenderPayload<'_>>(&mut generator);
    register::<SubagentRenderPayload<'_>>(&mut generator);
    register::<DiffResultPayload>(&mut generator);
    register::<GroupedRow>(&mut generator);
    register::<ViewSlots>(&mut generator);
    register::<ConversationOutline>(&mut generator);
    register::<BackgroundTaskOutputSnapshot>(&mut generator);
    register::<BackgroundTaskOutputDelta>(&mut generator);
    register::<ProviderQuotaSnapshot>(&mut generator);
    register::<RemoteConnectionPath>(&mut generator);
    register::<RemoteClientHello>(&mut generator);
    register::<RemoteHostHello>(&mut generator);
    register::<RemoteHostInfo>(&mut generator);
    register::<RemoteHostDelta>(&mut generator);
    register::<RemoteCatalogCursor>(&mut generator);
    register::<RemoteResumeCursor>(&mut generator);
    register::<RemoteInitialChatAttach>(&mut generator);
    register::<RemoteProviderModelsPayload>(&mut generator);
    register::<RemoteComposerMetaPayload>(&mut generator);
    register::<RemoteBackgroundTaskOutputPage>(&mut generator);
    register::<RemoteTranscriptItemDetail>(&mut generator);
    register::<RemoteBotDetailPayload>(&mut generator);
    register::<RemoteBotItemDetailPayload>(&mut generator);
    register::<RemoteBotItemsPage>(&mut generator);
    register::<RemoteBotRunsPage>(&mut generator);
    register::<RemoteBotFilesMetaPayload>(&mut generator);
    register::<RemoteBotFilePayload>(&mut generator);
    register::<RemoteBotMemoryHistoryPage>(&mut generator);
    register::<RemoteFeedEntry>(&mut generator);
    register::<RemoteFeedBlocker>(&mut generator);
    register::<RemoteAttachResult>(&mut generator);
    register::<RemoteBlobPutResult>(&mut generator);
    register::<RemoteBinaryTransferMeta>(&mut generator);
    register::<RemoteEvent>(&mut generator);
    register::<RemoteCommand>(&mut generator);
    register::<RemoteControlMessage>(&mut generator);
    register::<RemotePushPayload>(&mut generator);
    register::<RemotePushRegistration>(&mut generator);
    register_shared_sync_and_transport(&mut generator);

    generator.take_definitions(false).into_iter().collect()
}

fn collect_swift_definitions() -> BTreeMap<String, Value> {
    let mut generator = SchemaSettings::draft2020_12()
        .for_serialize()
        .into_generator();

    register::<ChatRenderPayload<'_>>(&mut generator);
    register::<SubagentRenderPayload<'_>>(&mut generator);
    register::<DiffResultPayload>(&mut generator);
    register::<GroupedRow>(&mut generator);
    register::<ViewSlots>(&mut generator);
    register::<ConversationOutline>(&mut generator);
    register::<BackgroundTaskOutputSnapshot>(&mut generator);
    register::<RemoteHostInfo>(&mut generator);
    register::<RemoteHostDelta>(&mut generator);
    register::<RemoteCatalogCursor>(&mut generator);
    register::<RemoteResumeCursor>(&mut generator);
    register::<RemoteInitialChatAttach>(&mut generator);
    register::<RemoteProviderModelsPayload>(&mut generator);
    register::<RemoteComposerMetaPayload>(&mut generator);
    register::<RemoteBackgroundTaskOutputPage>(&mut generator);
    register::<RemoteTranscriptItemDetail>(&mut generator);
    register::<RemoteBotDetailPayload>(&mut generator);
    register::<RemoteBotItemDetailPayload>(&mut generator);
    register::<RemoteBotItemsPage>(&mut generator);
    register::<RemoteBotRunsPage>(&mut generator);
    register::<RemoteBotFilesMetaPayload>(&mut generator);
    register::<RemoteBotFilePayload>(&mut generator);
    register::<RemoteBotMemoryHistoryPage>(&mut generator);
    register::<RemoteFeedEntry>(&mut generator);
    register::<RemoteFeedBlocker>(&mut generator);
    register::<RemotePushPayload>(&mut generator);
    register_shared_sync_and_transport(&mut generator);

    generator.take_definitions(false).into_iter().collect()
}

fn workspace_root() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));

    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| env::current_dir().expect("current directory"))
}

fn parse_mode() -> Result<Option<Mode>, String> {
    let mut args = env::args().skip(1);

    match args.next().as_deref() {
        None | Some("--write") => {
            if let Some(extra) = args.next() {
                return Err(format!("unexpected argument: {extra}"));
            }
            Ok(Some(Mode::Write))
        }
        Some("--check") => {
            if let Some(extra) = args.next() {
                return Err(format!("unexpected argument: {extra}"));
            }
            Ok(Some(Mode::Check))
        }
        Some("--help" | "-h") => Ok(None),
        Some(other) => Err(format!("unknown option: {other}")),
    }
}

fn first_diff_line(expected: &str, actual: &str) -> usize {
    let exp_lines: Vec<&str> = expected.lines().collect();
    let act_lines: Vec<&str> = actual.lines().collect();

    for (idx, (a, b)) in exp_lines.iter().zip(act_lines.iter()).enumerate() {
        if a != b {
            return idx + 1;
        }
    }

    exp_lines.len().min(act_lines.len()) + 1
}

fn sync_target(path: &Path, expected: &str, mode: Mode) -> Result<bool, String> {
    match mode {
        Mode::Write => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
            }

            let unchanged = fs::read_to_string(path).is_ok_and(|existing| existing == expected);

            if !unchanged {
                fs::write(path, expected)
                    .map_err(|err| format!("failed to write {}: {err}", path.display()))?;
            }

            Ok(true)
        }
        Mode::Check => match fs::read_to_string(path) {
            Ok(existing) if existing == expected => Ok(true),
            Ok(existing) => {
                let line = first_diff_line(expected, &existing);
                eprintln!(
                    "protocol-codegen: {} is out of date (first difference at line {line}); run `cargo run -q -p protocol-codegen` to regenerate",
                    path.display()
                );
                Ok(false)
            }
            Err(_) => {
                eprintln!(
                    "protocol-codegen: missing generated file {}; run `cargo run -q -p protocol-codegen` to generate",
                    path.display()
                );
                Ok(false)
            }
        },
    }
}

fn main() -> ExitCode {
    let mode = match parse_mode() {
        Ok(Some(mode)) => mode,
        Ok(None) => {
            println!("Usage: protocol-codegen [--write | --check]");
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("protocol-codegen: {err}");
            eprintln!("Usage: protocol-codegen [--write | --check]");
            return ExitCode::from(2);
        }
    };

    let root = workspace_root();
    let ts_defs = collect_ts_definitions();
    let swift_defs = collect_swift_definitions();

    let ts_output = ts::emit_typescript(&ts_defs, PROTOCOL_CONSTANTS);
    let swift_output = swift::emit_swift(&swift_defs, PROTOCOL_CONSTANTS);

    let targets = [
        (root.join(TS_OUTPUT_REL), ts_output),
        (root.join(SWIFT_OUTPUT_REL), swift_output),
    ];

    let mut ok = true;

    for (path, content) in &targets {
        match sync_target(path, content, mode) {
            Ok(passed) => ok &= passed,
            Err(err) => {
                eprintln!("protocol-codegen: {err}");
                return ExitCode::from(2);
            }
        }
    }

    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};

    use super::*;

    #[derive(Serialize, Deserialize, Default, JsonSchema)]
    #[serde(rename_all = "snake_case")]
    enum SampleStatus {
        #[default]
        Pending,
        InProgress,
        /// Documented variant exercises `oneOf` + `const` schema output.
        Done,
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase")]
    struct SampleItem {
        id: String,
        #[serde(default)]
        status: SampleStatus,
        #[serde(default)]
        enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        nullable_count: Option<u32>,
        #[schemars(with = "String", extend("x-swift-decode-u64-fallback" = true))]
        content_hash: u64,
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    #[schemars(extend("x-swift-unknown-with-id" = true))]
    enum SampleRow {
        Entry { item: SampleItem },
        Divider { id: String, turn: u32 },
    }

    #[test]
    fn emits_ts_and_swift_for_structs_optional_fields_enums_and_tagged_unions() {
        let mut generator = SchemaSettings::draft2020_12()
            .for_serialize()
            .into_generator();
        register::<SampleRow>(&mut generator);
        let defs: BTreeMap<String, Value> = generator.take_definitions(false).into_iter().collect();

        let ts_code = ts::emit_typescript(&defs, PROTOCOL_CONSTANTS);

        assert!(ts_code.contains("export const WS_CLOSE_DEVICE_REVOKED = 4403;"));
        assert!(ts_code.contains("export const MCP_ALLOW_SESSION_OPTION_ID ="));
        assert!(ts_code.contains("export const HTML_RENDER_DOCUMENT_CSP ="));
        assert!(
            ts_code
                .contains("export type SampleStatus = \"pending\" | \"in_progress\" | \"done\";")
        );
        assert!(ts_code.contains("export interface SampleItem {"));
        assert!(ts_code.contains("  enabled: boolean;"));
        assert!(ts_code.contains("  note?: string;"));
        assert!(ts_code.contains("  nullableCount: number | null;"));
        assert!(ts_code.contains("  contentHash: string;"));
        assert!(ts_code.contains("export type SampleRow ="));
        assert!(ts_code.contains("| { kind: \"entry\"; item: SampleItem }"));
        assert!(ts_code.contains("| { kind: \"divider\"; id: string; turn: number };"));

        let swift_code = swift::emit_swift(&defs, PROTOCOL_CONSTANTS);

        assert!(swift_code.contains("enum ProtocolConstants {"));
        assert!(swift_code.contains("static let wsCloseDeviceRevoked: UInt16 = 4403"));
        assert!(swift_code.contains("static let mcpAllowAlwaysOptionId ="));
        assert!(
            swift_code
                .contains("enum SampleStatus: RawRepresentable, Codable, Hashable, Sendable {")
        );
        assert!(swift_code.contains("    case inProgress"));
        assert!(swift_code.contains("    case unknown(String)"));
        assert!(swift_code.contains("case \"in_progress\": self = .inProgress"));
        assert!(swift_code.contains("default: self = .unknown(rawValue)"));
        assert!(swift_code.contains("case .unknown(let value): value"));
        assert!(swift_code.contains("struct SampleItem: Codable, Hashable, Sendable {"));
        assert!(swift_code.contains("let status: SampleStatus"));
        assert!(swift_code.contains(
            "try container.decodeIfPresent(SampleStatus.self, forKey: .status) ?? .pending"
        ));
        assert!(swift_code.contains("let note: String?"));
        assert!(swift_code.contains("let nullableCount: UInt32?"));
        assert!(
            swift_code
                .contains("try container.decodeIfPresent(Bool.self, forKey: .enabled) ?? false")
        );
        assert!(
            swift_code.contains("String(try container.decode(UInt64.self, forKey: .contentHash))")
        );
        assert!(swift_code.contains("enum SampleRow: Codable, Hashable, Sendable {"));
        assert!(swift_code.contains("case entry(SampleItem)"));
        assert!(swift_code.contains("case divider(id: String, turn: UInt32)"));
        assert!(swift_code.contains("case unknown(id: String, kind: String)"));
    }
}
