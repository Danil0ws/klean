//! Captured command runner: child stdout/stderr are piped and streamed line
//! by line to a callback, never inherited. This is what keeps `brew
//! uninstall` (and friends) from painting over the TUI alternate screen.

use anyhow::{bail, Result};
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::sync::mpsc;

/// Strip ANSI escape sequences and control characters from one output line.
/// Progress redraws (`\r`) collapse to their last segment.
pub fn sanitize_line(raw: &str) -> String {
    let segment = raw.rsplit('\r').next().unwrap_or(raw);
    let mut out = String::with_capacity(segment.len());
    let mut chars = segment.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: ESC [ params final-byte (0x40..=0x7e)
                Some('[') => {
                    for n in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&n) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... BEL or ESC \
                Some(']') => {
                    let mut prev = '\0';
                    for n in chars.by_ref() {
                        if n == '\u{7}' || (prev == '\u{1b}' && n == '\\') {
                            break;
                        }
                        prev = n;
                    }
                }
                _ => {}
            },
            '\t' => out.push_str("  "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.trim_end().to_string()
}

fn pump<R: Read + Send + 'static>(reader: R, tx: mpsc::Sender<String>) {
    std::thread::spawn(move || {
        let mut lines = BufReader::new(reader).lines();
        while let Some(Ok(line)) = lines.next() {
            let clean = sanitize_line(&line);
            if !clean.trim().is_empty() && tx.send(clean).is_err() {
                break;
            }
        }
    });
}

/// Run `cmd args…` with stdin closed and both output streams captured.
/// Each sanitized line goes to `on_line` as it arrives. On failure the
/// error carries the last output line (the full log already streamed).
pub fn run_captured(cmd: &str, args: &[&str], on_line: &mut dyn FnMut(String)) -> Result<()> {
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Plain output: no colors, no Homebrew hints polluting the log.
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .env("HOMEBREW_NO_ENV_HINTS", "1")
        .env("HOMEBREW_NO_AUTO_UPDATE", "1")
        .spawn()?;

    let (tx, rx) = mpsc::channel::<String>();
    if let Some(out) = child.stdout.take() {
        pump(out, tx.clone());
    }
    if let Some(err) = child.stderr.take() {
        pump(err, tx.clone());
    }
    drop(tx);

    let mut last = String::new();
    for line in rx {
        last = line.clone();
        on_line(line);
    }
    let status = child.wait()?;
    if !status.success() {
        if last.is_empty() {
            bail!("{cmd} {} failed ({status})", args.join(" "));
        }
        bail!("{last}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_ansi_and_cr() {
        assert_eq!(
            sanitize_line("\u{1b}[31mError:\u{1b}[0m refusing"),
            "Error: refusing"
        );
        assert_eq!(sanitize_line("progress 10%\rprogress 90%"), "progress 90%");
        assert_eq!(sanitize_line("\u{1b}]8;;http://x\u{7}link"), "link");
        assert_eq!(sanitize_line("a\tb\u{7}"), "a  b");
    }

    #[cfg(unix)]
    #[test]
    fn captured_output_never_inherits_terminal() {
        let mut lines = Vec::new();
        run_captured(
            "sh",
            &[
                "-c",
                "echo out; echo err >&2; printf '\\033[32mgreen\\033[0m\\n'",
            ],
            &mut |l| lines.push(l),
        )
        .unwrap();
        assert!(lines.contains(&"out".to_string()));
        assert!(lines.contains(&"err".to_string()));
        assert!(lines.contains(&"green".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn failure_carries_last_line() {
        let mut lines = Vec::new();
        let err = run_captured("sh", &["-c", "echo boom >&2; exit 3"], &mut |l| {
            lines.push(l)
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "boom");
        assert_eq!(lines, vec!["boom".to_string()]);
    }
}
