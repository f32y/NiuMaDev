//! Command-line and `nmd://action/...` URL parsing for shell integration and single-instance IPC.

use std::io;
use std::path::{self, Path, PathBuf};

use nmd_updater::AWAIT_EXIT_FLAG;
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

const MCP_BRIDGE_URL_FLAG: &str = "--mcp-bridge-url";
const OPEN_FLAG: &str = "--open";

/// Action parsed from command-line arguments or forwarded from a secondary launch over IPC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliAction {
    Open { path: PathBuf },
    Activate,
}

/// Serializes an action into its canonical `nmd://action/...` IPC string.
///
/// Paths are assumed to be absolute after parsing so the primary process resolves the exact
/// directory regardless of its own working directory.
pub fn format_action_url(action: &CliAction) -> String {
    match action {
        CliAction::Activate => "nmd://action/activate".to_string(),
        CliAction::Open { path } => format!("nmd://action/open?path={}", encode_path(path)),
    }
}

/// Parses an `nmd://action/...` (or legacy `nmt://action/...`) URL into a `CliAction`.
pub fn parse_action_url(url: &str) -> Result<CliAction, String> {
    let rest = url
        .strip_prefix("nmd://action/")
        .or_else(|| url.strip_prefix("nmt://action/"))
        .ok_or_else(|| format!("unsupported action url: {url}"))?;

    let (verb, query) = rest.split_once('?').unwrap_or((rest, ""));

    match verb {
        "activate" => Ok(CliAction::Activate),
        "open" | "new_tab" | "new_window" => {
            let encoded = query
                .split('&')
                .find_map(|part| part.strip_prefix("path="))
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("missing path parameter in {url}"))?;

            let decoded = percent_decode_str(encoded)
                .decode_utf8()
                .map_err(|err| format!("path in {url} is not valid UTF-8: {err}"))?;

            let resolved = resolve_absolute_path(decoded.as_ref())
                .map_err(|err| format!("cannot resolve path in {url}: {err}"))?;

            Ok(CliAction::Open { path: resolved })
        }
        other => Err(format!("unknown action {other:?} in {url}")),
    }
}

/// Extracts a startup CLI action from arguments after `argv[0]`.
///
/// Known internal flags (`--await-exit`, `--mcp-bridge-url`) are skipped along with their values.
/// Returns `None` for a plain launch without an action argument.
pub fn parse_startup_cli_action<I, S>(args: I) -> Option<Result<CliAction, String>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();

    while let Some(raw) = iter.next() {
        let arg = raw.as_ref().trim();

        if arg.is_empty() {
            continue;
        }

        if arg == AWAIT_EXIT_FLAG || arg == MCP_BRIDGE_URL_FLAG {
            let _ = iter.next();

            continue;
        }

        if arg.starts_with("--await-exit=") || arg.starts_with("--mcp-bridge-url=") {
            continue;
        }

        if arg == OPEN_FLAG {
            let Some(value) = iter.next() else {
                return Some(Err("missing path argument for --open".to_string()));
            };

            return Some(parse_directory_arg(value.as_ref()));
        }

        if let Some(value) = arg.strip_prefix("--open=") {
            return Some(parse_directory_arg(value));
        }

        if arg.starts_with("nmd://") || arg.starts_with("nmt://") {
            return Some(parse_action_url(arg));
        }

        if arg.starts_with('-') {
            continue;
        }

        return Some(parse_directory_arg(arg));
    }

    None
}

fn parse_directory_arg(raw: &str) -> Result<CliAction, String> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return Err("directory path argument is empty".to_string());
    }

    let resolved = resolve_absolute_path(trimmed)
        .map_err(|err| format!("cannot resolve path {trimmed:?}: {err}"))?;

    Ok(CliAction::Open { path: resolved })
}

fn resolve_absolute_path(raw: &str) -> io::Result<PathBuf> {
    path::absolute(Path::new(raw))
}

fn encode_path(path: &Path) -> String {
    utf8_percent_encode(&path.to_string_lossy(), NON_ALPHANUMERIC).to_string()
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::path::PathBuf;

    use super::{CliAction, format_action_url, parse_action_url, parse_startup_cli_action};

    #[test]
    fn round_trips_open_and_activate_action_urls() {
        let target = env::current_dir().unwrap().join("sample folder 中文");

        let open = CliAction::Open {
            path: target.clone(),
        };

        let encoded = format_action_url(&open);

        assert!(encoded.starts_with("nmd://action/open?path="));
        assert_eq!(parse_action_url(&encoded), Ok(open));

        let activate = format_action_url(&CliAction::Activate);

        assert_eq!(activate, "nmd://action/activate");
        assert_eq!(parse_action_url(&activate), Ok(CliAction::Activate));
    }

    #[test]
    fn accepts_legacy_nmt_urls_and_rejects_malformed_urls() {
        let cwd = env::current_dir().unwrap();
        let parsed = parse_action_url("nmt://action/new_tab?path=sub%2Fdir").unwrap();

        assert_eq!(
            parsed,
            CliAction::Open {
                path: cwd.join("sub").join("dir"),
            }
        );

        assert!(parse_action_url("https://example.com").is_err());
        assert!(parse_action_url("nmd://action/open").is_err());
        assert!(parse_action_url("nmd://action/open?path=").is_err());
        assert!(parse_action_url("nmd://action/unknown?path=abc").is_err());
    }

    #[test]
    fn parses_startup_cli_args_while_skipping_internal_flags() {
        let cwd = env::current_dir().unwrap();

        assert_eq!(parse_startup_cli_action(["--await-exit", "4242"]), None);

        let from_url =
            parse_startup_cli_action(["--await-exit", "4242", "nmd://action/open?path=demo"])
                .unwrap()
                .unwrap();

        assert_eq!(
            from_url,
            CliAction::Open {
                path: cwd.join("demo"),
            }
        );

        let from_flag = parse_startup_cli_action(["--open", "proj"])
            .unwrap()
            .unwrap();

        assert_eq!(
            from_flag,
            CliAction::Open {
                path: cwd.join("proj"),
            }
        );

        let from_positional = parse_startup_cli_action(["repo"]).unwrap().unwrap();

        assert_eq!(
            from_positional,
            CliAction::Open {
                path: PathBuf::from(&cwd).join("repo"),
            }
        );
    }
}
