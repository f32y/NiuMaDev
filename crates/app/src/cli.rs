//! Command-line and `nmd://action/...` URL parsing for shell integration and single-instance IPC.

use std::path::{self, Path, PathBuf};

use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

use crate::app_identity::AWAIT_EXIT_FLAG;

const MCP_BRIDGE_URL_FLAG: &str = "--mcp-bridge-url";
const OPEN_FLAG: &str = "--open";
pub const TESTING_FLAG: &str = "--testing";

/// Action parsed from command-line arguments or forwarded from a secondary launch over IPC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliAction {
    Open { path: PathBuf },
    Activate,
}

/// Startup flags and optional action parsed from command-line arguments after `argv[0]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartupCliArgs {
    /// Whether `--testing` was passed to isolate user data under `<data_dir>/testing`.
    pub testing: bool,
    /// Optional action parsed from the first action argument (`--open`, path, or `nmd://` URL).
    pub action: Option<CliAction>,
    /// Validation error produced while parsing the first action argument, if any.
    pub action_error: Option<String>,
}

/// Serializes an action into its canonical `nmd://action/...` IPC string.
///
/// Paths are assumed to be absolute after parsing so the primary process resolves the exact
/// directory regardless of its own working directory.
pub fn format_action_url(action: &CliAction) -> String {
    match action {
        CliAction::Activate => "nmd://action/activate".to_string(),
        CliAction::Open { path } => format!(
            "nmd://action/open?path={}",
            utf8_percent_encode(&path.to_string_lossy(), NON_ALPHANUMERIC)
        ),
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
            let resolved = path::absolute(Path::new(decoded.as_ref()))
                .map_err(|err| format!("cannot resolve path in {url}: {err}"))?;
            Ok(CliAction::Open { path: resolved })
        }
        other => Err(format!("unknown action {other:?} in {url}")),
    }
}

/// Parses startup flags and the first CLI action from arguments after `argv[0]`.
///
/// Known internal flags (`--await-exit`, `--mcp-bridge-url`) are skipped along with their values.
/// `--testing` may appear anywhere in the argument list (before or after an action).
pub fn parse_startup_cli_args<I, S>(args: I) -> StartupCliArgs
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let mut parsed = StartupCliArgs::default();

    while let Some(raw) = iter.next() {
        let arg = raw.as_ref().trim();

        if arg.is_empty() {
            continue;
        }
        if arg == TESTING_FLAG {
            parsed.testing = true;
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
            let result = match iter.next() {
                Some(value) => parse_directory_arg(value.as_ref()),
                None => Err("missing path argument for --open".to_string()),
            };

            record_action_result(&mut parsed, result);
            continue;
        }
        if let Some(value) = arg.strip_prefix("--open=") {
            record_action_result(&mut parsed, parse_directory_arg(value));
            continue;
        }
        if arg.starts_with("nmd://") || arg.starts_with("nmt://") {
            record_action_result(&mut parsed, parse_action_url(arg));
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }

        record_action_result(&mut parsed, parse_directory_arg(arg));
    }

    parsed
}

fn record_action_result(parsed: &mut StartupCliArgs, result: Result<CliAction, String>) {
    if parsed.action.is_some() || parsed.action_error.is_some() {
        return;
    }

    match result {
        Ok(action) => parsed.action = Some(action),
        Err(error) => parsed.action_error = Some(error),
    }
}

fn parse_directory_arg(raw: &str) -> Result<CliAction, String> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return Err("directory path argument is empty".to_string());
    }

    let resolved = path::absolute(Path::new(trimmed))
        .map_err(|err| format!("cannot resolve path {trimmed:?}: {err}"))?;
    Ok(CliAction::Open { path: resolved })
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::path::PathBuf;

    use super::{
        CliAction, StartupCliArgs, format_action_url, parse_action_url, parse_startup_cli_args,
    };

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
        assert_eq!(
            parse_startup_cli_args(["--await-exit", "4242"]),
            StartupCliArgs::default()
        );
        let from_url =
            parse_startup_cli_args(["--await-exit", "4242", "nmd://action/open?path=demo"]);

        assert_eq!(
            from_url,
            StartupCliArgs {
                testing: false,
                action: Some(CliAction::Open {
                    path: cwd.join("demo"),
                }),
                action_error: None,
            }
        );

        let from_flag = parse_startup_cli_args(["--open", "proj"]);

        assert_eq!(
            from_flag,
            StartupCliArgs {
                testing: false,
                action: Some(CliAction::Open {
                    path: cwd.join("proj"),
                }),
                action_error: None,
            }
        );

        let from_positional = parse_startup_cli_args(["repo"]);

        assert_eq!(
            from_positional,
            StartupCliArgs {
                testing: false,
                action: Some(CliAction::Open {
                    path: PathBuf::from(&cwd).join("repo"),
                }),
                action_error: None,
            }
        );
    }

    #[test]
    fn parses_testing_flag_alone_and_around_actions() {
        let cwd = env::current_dir().unwrap();

        assert_eq!(
            parse_startup_cli_args(["--testing"]),
            StartupCliArgs {
                testing: true,
                action: None,
                action_error: None,
            }
        );

        assert_eq!(
            parse_startup_cli_args(["--testing", "--open", "proj"]),
            StartupCliArgs {
                testing: true,
                action: Some(CliAction::Open {
                    path: cwd.join("proj"),
                }),
                action_error: None,
            }
        );

        assert_eq!(
            parse_startup_cli_args(["--open", "proj", "--testing"]),
            StartupCliArgs {
                testing: true,
                action: Some(CliAction::Open {
                    path: cwd.join("proj"),
                }),
                action_error: None,
            }
        );

        assert_eq!(
            parse_startup_cli_args(["repo", "--testing"]),
            StartupCliArgs {
                testing: true,
                action: Some(CliAction::Open {
                    path: cwd.join("repo"),
                }),
                action_error: None,
            }
        );

        assert_eq!(
            parse_startup_cli_args(["--await-exit", "4242", "--testing"]),
            StartupCliArgs {
                testing: true,
                action: None,
                action_error: None,
            }
        );

        let missing_open_path = parse_startup_cli_args(["--testing", "--open"]);
        assert!(missing_open_path.testing);
        assert_eq!(missing_open_path.action, None);
        assert!(missing_open_path.action_error.is_some());
    }
}
