use std::path::PathBuf;
use std::time::SystemTime;
use std::{mem, str};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use memchr::memchr;

const OSC133_PREFIX: &[u8] = b"\x1b]133;";
const OSC133_MAX: usize = 16 * 1024;
const SHORT_MARK_MAX: usize = 32;

/// FinalTerm OSC 133 stream region.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PromptRegion {
    #[default]
    None,
    Prompt,
    Command,
    Output,
}

/// Metadata emitted when a trusted command begins execution (`;C`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandStart {
    pub seq: u64,
    pub command: Option<String>,
    pub cwd: Option<PathBuf>,
    pub started_at: SystemTime,
}

/// Metadata emitted when a trusted command finishes (`;D`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandCapture {
    pub seq: u64,
    pub command: Option<String>,
    pub exit_code: Option<i32>,
    pub cwd: Option<PathBuf>,
    pub started_at: SystemTime,
    pub ended_at: SystemTime,
}

/// One parsed OSC 133 mark delivered at its exact byte position in the PTY stream.
pub struct SnifferMark<'a> {
    pub bytes: &'a [u8],
    pub sub: u8,
    pub trusted: bool,
    pub prompt_started: bool,
    pub command_started: Option<CommandStart>,
    pub command_finished: Option<CommandCapture>,
    pub history_cleared: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ShellBoundaryTrust {
    #[default]
    Untrusted,
    Trusted,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ShellLifecycleProgress {
    #[default]
    AwaitPrompt,
    InPrompt,
    InCommand,
    InOutput,
}

/// High-throughput OSC 133 sniffer using `memchr(0x1b)` to skip plain output
/// bytes without copying, while tracking trust and chunk-split marks via a
/// reusable carry buffer.
#[derive(Default)]
pub struct PromptSniffer {
    region: PromptRegion,
    boundary_trust: ShellBoundaryTrust,
    boundary_trust_changed: Option<bool>,
    lifecycle: ShellLifecycleProgress,
    carry: Vec<u8>,
    command_buf: Vec<u8>,
    command_started_at: Option<SystemTime>,
    current_command: Option<String>,
    prompt_start_edge: bool,
    command_started_edge: bool,
    command_finished: Option<CommandCapture>,
    history_cleared_edge: bool,
}

impl PromptSniffer {
    pub fn boundary_trusted(&self) -> bool {
        self.boundary_trust == ShellBoundaryTrust::Trusted
    }

    pub fn region(&self) -> PromptRegion {
        self.region
    }

    pub fn take_boundary_trust_changed(&mut self) -> Option<bool> {
        self.boundary_trust_changed.take()
    }

    /// Scans `input`, forwarding non-mark slices in order and invoking `on_mark`
    /// at each recognized OSC 133 mark's exact position.
    pub fn feed_hooked(
        &mut self,
        input: &[u8],
        mut forward: impl FnMut(PromptRegion, bool, &[u8]),
        mut on_mark: impl FnMut(SnifferMark<'_>),
    ) {
        let mut pos = 0usize;

        if !self.carry.is_empty() {
            let cl = self.carry.len();
            let take = (OSC133_MAX - cl).min(input.len());

            let mut buf = mem::take(&mut self.carry);

            buf.extend_from_slice(&input[..take]);

            match parse_sniffed_osc(&buf) {
                SniffedOsc::Mark {
                    len,
                    sub,
                    exit,
                    next,
                    cmdline,
                } => {
                    self.apply(sub, next, exit, cmdline);

                    let mark = self.drain_mark(&buf[..len], sub);

                    on_mark(mark);

                    pos = len - cl;
                }
                SniffedOsc::Incomplete if cl + take < OSC133_MAX => {
                    self.carry = buf;

                    return;
                }
                SniffedOsc::NotMark => {
                    self.pre_forward(&buf[..cl]);

                    forward(self.region, self.boundary_trusted(), &buf[..cl]);
                }
                _ => {
                    self.reset_boundary_state();

                    forward(self.region, self.boundary_trusted(), &buf[..cl]);
                }
            }

            buf.clear();

            self.carry = buf;
        }

        let mut seg_start = pos;

        while pos < input.len() {
            match memchr(0x1b, &input[pos..]) {
                None => break,
                Some(off) => {
                    let esc = pos + off;

                    match parse_sniffed_osc(&input[esc..]) {
                        SniffedOsc::Mark {
                            len,
                            sub,
                            exit,
                            next,
                            cmdline,
                        } => {
                            if esc > seg_start {
                                self.pre_forward(&input[seg_start..esc]);

                                forward(
                                    self.region,
                                    self.boundary_trusted(),
                                    &input[seg_start..esc],
                                );
                            }

                            self.apply(sub, next, exit, cmdline);

                            let mark = self.drain_mark(&input[esc..esc + len], sub);

                            on_mark(mark);

                            pos = esc + len;
                            seg_start = pos;
                        }
                        SniffedOsc::Incomplete => {
                            if esc > seg_start {
                                self.pre_forward(&input[seg_start..esc]);

                                forward(
                                    self.region,
                                    self.boundary_trusted(),
                                    &input[seg_start..esc],
                                );
                            }

                            let tail = &input[esc..];

                            self.carry
                                .extend_from_slice(&tail[..tail.len().min(OSC133_MAX)]);

                            return;
                        }
                        SniffedOsc::NotMark => pos = esc + 1,
                        SniffedOsc::Malformed => {
                            if esc > seg_start {
                                self.pre_forward(&input[seg_start..esc]);

                                forward(
                                    self.region,
                                    self.boundary_trusted(),
                                    &input[seg_start..esc],
                                );
                            }

                            self.reset_boundary_state();

                            pos = esc + 1;
                            seg_start = esc;
                        }
                    }
                }
            }
        }

        if input.len() > seg_start {
            self.pre_forward(&input[seg_start..]);

            forward(self.region, self.boundary_trusted(), &input[seg_start..]);
        }
    }

    fn drain_mark<'a>(&mut self, bytes: &'a [u8], sub: u8) -> SnifferMark<'a> {
        SnifferMark {
            bytes,
            sub,
            trusted: self.boundary_trusted(),
            prompt_started: mem::take(&mut self.prompt_start_edge),
            command_started: mem::take(&mut self.command_started_edge).then(|| CommandStart {
                seq: 0,
                command: self.current_command.clone(),
                cwd: None,
                started_at: self.command_started_at.unwrap_or_else(SystemTime::now),
            }),
            command_finished: self.command_finished.take(),
            history_cleared: mem::take(&mut self.history_cleared_edge),
        }
    }

    fn pre_forward(&mut self, seg: &[u8]) {
        if self.region == PromptRegion::Command {
            self.command_buf.extend_from_slice(seg);
        }
    }

    fn apply(
        &mut self,
        sub: u8,
        next: Option<PromptRegion>,
        exit: Option<i32>,
        cmdline: Option<String>,
    ) {
        let Some(next_region) = next else {
            if sub == b'K' {
                self.history_cleared_edge = true;
            }

            return;
        };

        let was_trusted = self.boundary_trusted();

        if !matches!(
            (self.region, next_region),
            (PromptRegion::None, PromptRegion::None)
                | (PromptRegion::None, PromptRegion::Prompt)
                | (PromptRegion::Prompt, PromptRegion::Prompt)
                | (PromptRegion::Prompt, PromptRegion::Command)
                | (PromptRegion::Command, PromptRegion::Command)
                | (PromptRegion::Command, PromptRegion::Output)
                | (PromptRegion::Output, PromptRegion::None)
                | (PromptRegion::Output, PromptRegion::Prompt)
        ) || !self.advance_lifecycle(next_region)
        {
            self.reset_boundary_state();

            return;
        }

        if next_region == PromptRegion::Prompt {
            self.prompt_start_edge = true;
        }

        if next_region == PromptRegion::Output && self.region != PromptRegion::Output {
            let (command, executed) = match cmdline {
                Some(text) if text.trim().is_empty() => (None, false),
                Some(text) => (Some(text), true),
                None => {
                    let echo = render_command_echo(&self.command_buf);

                    ((!echo.is_empty()).then_some(echo), true)
                }
            };

            self.current_command = command;
            self.command_started_at = executed.then(SystemTime::now);
            self.command_started_edge = was_trusted && executed;
        }

        if next_region == PromptRegion::Command {
            self.command_buf.clear();
        }

        if sub == b'D' && next_region == PromptRegion::None {
            let started_at = self.command_started_at.take();
            let command = mem::take(&mut self.current_command);

            self.command_buf.clear();

            if was_trusted && let Some(started_at) = started_at {
                self.command_finished = Some(CommandCapture {
                    seq: 0,
                    command,
                    exit_code: exit,
                    cwd: None,
                    started_at,
                    ended_at: SystemTime::now(),
                });
            }
        }

        self.region = next_region;
    }

    fn advance_lifecycle(&mut self, next: PromptRegion) -> bool {
        match (self.lifecycle, next) {
            (ShellLifecycleProgress::AwaitPrompt, PromptRegion::Prompt)
            | (ShellLifecycleProgress::InPrompt, PromptRegion::Prompt) => {
                self.lifecycle = ShellLifecycleProgress::InPrompt;

                true
            }
            (ShellLifecycleProgress::InPrompt, PromptRegion::Command)
            | (ShellLifecycleProgress::InCommand, PromptRegion::Command) => {
                self.lifecycle = ShellLifecycleProgress::InCommand;

                true
            }
            (ShellLifecycleProgress::InCommand, PromptRegion::Output) => {
                self.lifecycle = ShellLifecycleProgress::InOutput;

                true
            }
            (ShellLifecycleProgress::InOutput, PromptRegion::None) => {
                self.lifecycle = ShellLifecycleProgress::AwaitPrompt;

                self.set_boundary_trust(true);

                true
            }
            _ => false,
        }
    }

    fn reset_boundary_state(&mut self) {
        self.set_boundary_trust(false);

        self.lifecycle = ShellLifecycleProgress::AwaitPrompt;
        self.region = PromptRegion::None;

        self.command_buf.clear();

        self.command_started_at = None;
        self.current_command = None;
        self.prompt_start_edge = false;
        self.command_started_edge = false;
    }

    fn set_boundary_trust(&mut self, trusted: bool) {
        let next = if trusted {
            ShellBoundaryTrust::Trusted
        } else {
            ShellBoundaryTrust::Untrusted
        };

        if self.boundary_trust != next {
            self.boundary_trust = next;
            self.boundary_trust_changed = Some(trusted);
        }
    }
}

enum SniffedOsc {
    Mark {
        len: usize,
        sub: u8,
        exit: Option<i32>,
        next: Option<PromptRegion>,
        cmdline: Option<String>,
    },
    Incomplete,
    NotMark,
    Malformed,
}

fn region_for(sub: u8) -> Option<PromptRegion> {
    match sub {
        b'A' => Some(PromptRegion::Prompt),
        b'B' => Some(PromptRegion::Command),
        b'C' => Some(PromptRegion::Output),
        b'D' => Some(PromptRegion::None),
        _ => None,
    }
}

fn parse_sniffed_osc(s: &[u8]) -> SniffedOsc {
    let pn = s.len().min(OSC133_PREFIX.len());

    if s[..pn] != OSC133_PREFIX[..pn] {
        return SniffedOsc::NotMark;
    }

    if s.len() <= OSC133_PREFIX.len() {
        return SniffedOsc::Incomplete;
    }

    let sub = s[OSC133_PREFIX.len()];
    let arg_start = OSC133_PREFIX.len() + 1;

    let exit_at = |term: usize| {
        (sub == b'D')
            .then(|| {
                let digits = s[arg_start..term].strip_prefix(b";")?;

                str::from_utf8(digits).ok()?.parse().ok()
            })
            .flatten()
    };

    let cmdline_at = |term: usize| {
        (sub == b'C')
            .then(|| {
                let encoded = s[arg_start..term].strip_prefix(b";cmdline=")?;

                String::from_utf8(STANDARD.decode(encoded).ok()?).ok()
            })
            .flatten()
    };

    let limit = if sub == b'C' {
        OSC133_MAX
    } else {
        SHORT_MARK_MAX
    };

    let end = s.len().min(limit);

    let mut i = OSC133_PREFIX.len();

    while i < end {
        match s[i] {
            0x07 => {
                return SniffedOsc::Mark {
                    len: i + 1,
                    sub,
                    exit: exit_at(i),
                    next: region_for(sub),
                    cmdline: cmdline_at(i),
                };
            }
            0x1b if i + 1 < s.len() && s[i + 1] == 0x5c => {
                return SniffedOsc::Mark {
                    len: i + 2,
                    sub,
                    exit: exit_at(i),
                    next: region_for(sub),
                    cmdline: cmdline_at(i),
                };
            }
            0x1b if i + 1 == s.len() => return SniffedOsc::Incomplete,
            0x1b => return SniffedOsc::Malformed,
            _ => i += 1,
        }
    }

    if s.len() < limit {
        SniffedOsc::Incomplete
    } else {
        SniffedOsc::Malformed
    }
}

/// Emulates a single edited line over `;B..;C` bytes so PSReadLine/ConPTY
/// cursor redraws resolve cleanly when `;C;cmdline=` was omitted.
pub fn render_command_echo(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let chars: Vec<char> = text.chars().collect();

    let mut line: Vec<char> = Vec::new();
    let mut col = 0usize;
    let mut i = 0;

    while i < chars.len() {
        match chars[i] {
            '\x1b' => {
                i += 1;

                match chars.get(i) {
                    Some('[') => {
                        i += 1;

                        let params_start = i;

                        while i < chars.len() && !('\x40'..='\x7e').contains(&chars[i]) {
                            i += 1;
                        }

                        let Some(&fin) = chars.get(i) else { break };

                        let params: String = chars[params_start..i].iter().collect();

                        i += 1;

                        let nth = |n: usize, def: usize| {
                            params
                                .split(';')
                                .nth(n)
                                .and_then(|s| s.parse::<usize>().ok())
                                .unwrap_or(def)
                        };

                        match fin {
                            'H' | 'f' => col = nth(1, 1).saturating_sub(1),
                            'G' => col = nth(0, 1).saturating_sub(1),
                            'C' => col += nth(0, 1).max(1),
                            'D' => col = col.saturating_sub(nth(0, 1).max(1)),
                            'K' => match nth(0, 0) {
                                0 => line.truncate(col),
                                2 => line.clear(),
                                _ => {
                                    for c in line.iter_mut().take(col) {
                                        *c = ' ';
                                    }
                                }
                            },
                            'X' => {
                                let end = (col + nth(0, 1).max(1)).min(line.len());

                                for c in line.iter_mut().take(end).skip(col) {
                                    *c = ' ';
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(']') => {
                        i += 1;

                        while i < chars.len() {
                            if chars[i] == '\x07' {
                                i += 1;

                                break;
                            }

                            if chars[i] == '\x1b' && chars.get(i + 1) == Some(&'\\') {
                                i += 2;

                                break;
                            }

                            i += 1;
                        }
                    }
                    _ => i += 1,
                }
            }
            '\r' => {
                col = 0;
                i += 1;
            }
            '\x08' => {
                col = col.saturating_sub(1);
                i += 1;
            }
            c if c >= ' ' => {
                while line.len() < col {
                    line.push(' ');
                }

                if col < line.len() {
                    line[col] = c;
                } else {
                    line.push(c);
                }

                col += 1;
                i += 1;
            }
            _ => i += 1,
        }
    }

    line.into_iter().collect::<String>().trim().to_string()
}

#[cfg(test)]
mod tests {
    use std::slice;

    use super::*;

    #[test]
    fn handles_chunk_split_marks_base64_cmdline_and_exit_codes() {
        let mut sniffer = PromptSniffer::default();

        let encoded = STANDARD.encode("cargo test --lib");

        let stream = format!(
            "\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07\x1b]133;D;0\x07\
             \x1b]133;A\x07$ \x1b]133;B\x07cargo test\x1b]133;C;cmdline={encoded}\x07\
             ok\r\n\x1b]133;D;42\x07"
        );

        let mut started = Vec::new();
        let mut finished = Vec::new();

        // Feed 1 byte at a time to stress-test the carry buffer across every boundary.
        for byte in stream.as_bytes() {
            sniffer.feed_hooked(
                slice::from_ref(byte),
                |_, _, _| {},
                |mark| {
                    if let Some(cmd) = mark.command_started {
                        started.push(cmd);
                    }

                    if let Some(done) = mark.command_finished {
                        finished.push(done);
                    }
                },
            );
        }

        assert!(sniffer.boundary_trusted());
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].command.as_deref(), Some("cargo test --lib"));
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].command.as_deref(), Some("cargo test --lib"));
        assert_eq!(finished[0].exit_code, Some(42));
    }

    #[test]
    fn empty_cmdline_produces_no_command_block_and_k_marks_clear() {
        let mut sniffer = PromptSniffer::default();

        let prime = b"\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07\x1b]133;D;0\x07";

        let empty_enter =
            b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]133;C;cmdline=\x07\x1b]133;D;0\x07\x1b]133;K\x07";

        let mut finished_count = 0usize;
        let mut cleared = false;

        for chunk in [&prime[..], &empty_enter[..]] {
            sniffer.feed_hooked(
                chunk,
                |_, _, _| {},
                |mark| {
                    if mark.command_finished.is_some() {
                        finished_count += 1;
                    }

                    if mark.history_cleared {
                        cleared = true;
                    }
                },
            );
        }

        assert_eq!(finished_count, 0);
        assert!(cleared);
    }
}
