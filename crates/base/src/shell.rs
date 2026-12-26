//! Quote-aware shell argument parsing and formatting shared across workspace crates.

use std::mem;

/// Splits a shell-style argument string supporting single quotes, double quotes, and escapes.
///
/// On Windows, unquoted backslashes stay literal path separators unless escaping whitespace or quotes.
pub fn parse_shell_args(raw: &str) -> Vec<String> {
    parse_shell_args_for_platform(raw, cfg!(windows))
}

/// Splits a shell-style argument string using platform-specific unquoted backslash rules.
pub fn parse_shell_args_for_platform(raw: &str, windows_paths: bool) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }

            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => {
                    if let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\' | '$' | '`')
                    {
                        current.push(chars.next().unwrap_or(ch));
                    } else {
                        current.push(ch);
                    }
                }
                _ => current.push(ch),
            }

            continue;
        }

        match ch {
            '\'' => {
                in_single = true;
                in_token = true;
            }
            '"' => {
                in_double = true;
                in_token = true;
            }
            '\\' => {
                in_token = true;

                if windows_paths {
                    if let Some(&next) = chars.peek()
                        && (next.is_whitespace() || matches!(next, '"' | '\''))
                    {
                        current.push(chars.next().unwrap_or(ch));
                    } else {
                        current.push(ch);
                    }
                } else if let Some(escaped) = chars.next() {
                    current.push(escaped);
                }
            }
            c if c.is_whitespace() => {
                if in_token {
                    args.push(mem::take(&mut current));
                    in_token = false;
                }
            }
            _ => {
                in_token = true;
                current.push(ch);
            }
        }
    }

    if in_token {
        args.push(current);
    }

    args
}

/// Formats CLI arguments back into a single shell-escaped string compatible with [`parse_shell_args`].
pub fn format_shell_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| quote_shell_token(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Quotes and escapes a single shell argument token when it is empty or contains shell-sensitive characters.
pub fn quote_shell_token(token: &str) -> String {
    if token.is_empty() {
        return "\"\"".to_string();
    }

    let needs_quotes = token
        .chars()
        .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\' | '$' | '`'));

    if !needs_quotes {
        return token.to_string();
    }

    let escaped = token.replace('\\', "\\\\").replace('"', "\\\"");

    format!("\"{escaped}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_quotes_spaces_empty_and_backslashes_on_unix_and_windows() {
        let original = vec![
            "-NoLogo".to_string(),
            "-Command".to_string(),
            r#"echo "hello world""#.to_string(),
            "a b".to_string(),
            r"C:\Program Files\Git\bin".to_string(),
            r"foo\bar".to_string(),
            r"a\\b".to_string(),
            "".to_string(),
            "$HOME".to_string(),
        ];

        let formatted = format_shell_args(&original);
        assert_eq!(parse_shell_args_for_platform(&formatted, false), original);
        assert_eq!(parse_shell_args_for_platform(&formatted, true), original);
    }

    #[test]
    fn preserves_windows_unquoted_paths_while_supporting_unix_escapes() {
        assert_eq!(
            parse_shell_args_for_platform(r"C:\Users\dev\tool.exe --flag", true),
            vec![r"C:\Users\dev\tool.exe", "--flag"]
        );
        assert_eq!(
            parse_shell_args_for_platform(r"foo\ bar 'single \' literal'", false),
            vec!["foo bar", r"single \", "literal"]
        );
    }
}
