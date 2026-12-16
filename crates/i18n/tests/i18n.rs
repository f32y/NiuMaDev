use std::collections::{BTreeMap, BTreeSet};
use std::env::consts::OS;

#[cfg(feature = "gpui")]
use gpui::TestAppContext;
#[cfg(feature = "gpui")]
use nmd_i18n::{ActiveLocale, UiLocale, open_in_file_manager_label, reveal_file_label, tr};
use nmd_i18n::{
    ResolvedLocale, open_in_file_manager_key, open_in_file_manager_key_for_os, reveal_file_key,
    reveal_file_key_for_os, translate_args_for, translate_dynamic_for, translate_for,
};
use serde_json::Value;

const EN_JSON: &str = include_str!("../../../assets/locales/en.json");
const ZH_CN_JSON: &str = include_str!("../../../assets/locales/zh-CN.json");

fn flatten_locale_json(prefix: &str, value: &Value, out: &mut BTreeMap<String, String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let full_key = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };

                flatten_locale_json(&full_key, child, out);
            }
        }
        Value::String(text) => {
            out.insert(prefix.to_string(), text.clone());
        }
        other => panic!("unexpected non-string locale entry at '{prefix}': {other:?}"),
    }
}

fn extract_placeholders(template: &str) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    let mut rest = template;

    while let Some(open) = rest.find("%{") {
        let after = &rest[open + 2..];

        if let Some(close) = after.find('}') {
            set.insert(after[..close].to_string());

            rest = &after[close + 1..];
        } else {
            break;
        }
    }

    set
}

#[test]
fn locale_json_files_have_identical_keys_and_placeholders() {
    let en_val: Value = serde_json::from_str(EN_JSON).expect("parse en.json");
    let zh_val: Value = serde_json::from_str(ZH_CN_JSON).expect("parse zh-CN.json");

    let mut en_map = BTreeMap::new();
    let mut zh_map = BTreeMap::new();

    flatten_locale_json("", &en_val, &mut en_map);
    flatten_locale_json("", &zh_val, &mut zh_map);

    assert!(!en_map.is_empty());

    let en_keys: BTreeSet<&String> = en_map.keys().collect();
    let zh_keys: BTreeSet<&String> = zh_map.keys().collect();

    assert_eq!(en_keys, zh_keys, "en.json and zh-CN.json keys must match");

    for (key, en_text) in &en_map {
        let zh_text = zh_map.get(key).expect("zh key exists");

        assert!(!en_text.trim().is_empty(), "empty en value for {key}");
        assert!(!zh_text.trim().is_empty(), "empty zh-CN value for {key}");

        let en_ph = extract_placeholders(en_text);
        let zh_ph = extract_placeholders(zh_text);

        assert_eq!(
            en_ph, zh_ph,
            "placeholder mismatch for key '{key}': en={en_ph:?}, zh-CN={zh_ph:?}"
        );

        assert_eq!(translate_dynamic_for(ResolvedLocale::En, key), *en_text);
        assert_eq!(translate_dynamic_for(ResolvedLocale::ZhCn, key), *zh_text);
    }
}

#[test]
fn interpolation_formats_named_placeholders_across_locales() {
    assert_eq!(
        translate_args_for(ResolvedLocale::En, "workspace.count", &[("count", "3")]).as_ref(),
        "3 workspaces"
    );
    assert_eq!(
        translate_args_for(ResolvedLocale::ZhCn, "workspace.count", &[("count", "3")]).as_ref(),
        "3 个工作区"
    );
    assert_eq!(
        translate_args_for(
            ResolvedLocale::En,
            "confirm.delete_workspace_title",
            &[("name", "NiuMaDev")]
        )
        .as_ref(),
        "Remove workspace \"NiuMaDev\"?"
    );
    assert_eq!(
        translate_args_for(
            ResolvedLocale::ZhCn,
            "confirm.delete_chat_message",
            &[("title", "Demo")]
        )
        .as_ref(),
        "将从本地 SQLite 中永久删除“Demo”及其历史记录。"
    );
}

#[test]
fn file_manager_labels_match_target_os_across_locales() {
    assert_eq!(
        translate_for(ResolvedLocale::En, reveal_file_key_for_os("macos")).as_ref(),
        "Reveal in Finder"
    );
    assert_eq!(
        translate_for(ResolvedLocale::ZhCn, reveal_file_key_for_os("macos")).as_ref(),
        "在访达中显示"
    );
    assert_eq!(
        translate_for(ResolvedLocale::En, reveal_file_key_for_os("windows")).as_ref(),
        "Reveal in File Explorer"
    );
    assert_eq!(
        translate_for(ResolvedLocale::ZhCn, reveal_file_key_for_os("windows")).as_ref(),
        "在文件资源管理器中显示"
    );
    assert_eq!(
        translate_for(ResolvedLocale::En, reveal_file_key_for_os("linux")).as_ref(),
        "Reveal in File Manager"
    );
    assert_eq!(
        translate_for(ResolvedLocale::ZhCn, reveal_file_key_for_os("linux")).as_ref(),
        "在文件管理器中显示"
    );
    assert_eq!(
        reveal_file_key_for_os("freebsd"),
        reveal_file_key_for_os("linux")
    );

    assert_eq!(
        translate_for(ResolvedLocale::En, open_in_file_manager_key_for_os("macos")).as_ref(),
        "Open in Finder"
    );
    assert_eq!(
        translate_for(
            ResolvedLocale::ZhCn,
            open_in_file_manager_key_for_os("macos")
        )
        .as_ref(),
        "在访达中打开"
    );
    assert_eq!(
        translate_for(
            ResolvedLocale::En,
            open_in_file_manager_key_for_os("windows")
        )
        .as_ref(),
        "Open in File Explorer"
    );
    assert_eq!(
        translate_for(
            ResolvedLocale::ZhCn,
            open_in_file_manager_key_for_os("windows")
        )
        .as_ref(),
        "在文件资源管理器中打开"
    );
    assert_eq!(
        translate_for(ResolvedLocale::En, open_in_file_manager_key_for_os("linux")).as_ref(),
        "Open in File Manager"
    );
    assert_eq!(
        translate_for(
            ResolvedLocale::ZhCn,
            open_in_file_manager_key_for_os("linux")
        )
        .as_ref(),
        "在文件管理器中打开"
    );
    assert_eq!(
        open_in_file_manager_key_for_os("freebsd"),
        open_in_file_manager_key_for_os("linux")
    );
    assert_eq!(reveal_file_key(), reveal_file_key_for_os(OS));
    assert_eq!(
        open_in_file_manager_key(),
        open_in_file_manager_key_for_os(OS)
    );
}

#[cfg(feature = "gpui")]
#[gpui::test]
fn tr_macro_tracks_gpui_locale_global_and_formats_arguments(cx: &mut TestAppContext) {
    cx.update(|cx| {
        UiLocale::init(cx, ResolvedLocale::En);

        assert_eq!(tr!(cx, "nav.new_chat").as_ref(), "New Chat");
        assert_eq!(
            tr!(cx, "workspace.count", count = 4).as_ref(),
            "4 workspaces"
        );
        assert_eq!(
            reveal_file_label(cx).as_ref(),
            translate_for(ResolvedLocale::En, reveal_file_key()).as_ref()
        );
        assert_eq!(
            open_in_file_manager_label(cx).as_ref(),
            translate_for(ResolvedLocale::En, open_in_file_manager_key()).as_ref()
        );

        UiLocale::set(cx, ResolvedLocale::ZhCn);

        assert_eq!(cx.ui_locale(), ResolvedLocale::ZhCn);
        assert_eq!(tr!(cx, "nav.new_chat").as_ref(), "新建对话");
        assert_eq!(tr!(cx, "workspace.count", count = 4).as_ref(), "4 个工作区");
        assert_eq!(
            tr!(cx, "confirm.delete_workspace_title", name = "NiuMaDev").as_ref(),
            "移除工作区“NiuMaDev”？"
        );
        assert_eq!(
            reveal_file_label(cx).as_ref(),
            translate_for(ResolvedLocale::ZhCn, reveal_file_key()).as_ref()
        );
        assert_eq!(
            open_in_file_manager_label(cx).as_ref(),
            translate_for(ResolvedLocale::ZhCn, open_in_file_manager_key()).as_ref()
        );
    });
}
