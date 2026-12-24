//! Borderless text copy helpers: OS clipboard tools with an OSC 52 fallback.

use std::io::Write;
use std::process::{Command, Stdio};

/// Self-contained base64 encoder so clipboard support needs no extra crate.
pub(crate) fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Builds the OSC 52 sequence that asks the terminal to place `text` on the clipboard.
pub(crate) fn osc52_sequence(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()))
}

fn pipe_into(command: &mut Command, text: &str) -> Result<(), String> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|e| e.to_string())?;
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("clipboard tool exited with {status}"))
    }
}

/// Copies `text` to the system clipboard without any TUI borders.
///
/// Returns the backend that handled the copy (`"pbcopy"`, `"clip"`,
/// `"wl-copy"`, `"xclip"`, `"xsel"`, or `"OSC 52"`).
pub(crate) fn copy_to_clipboard(text: &str) -> Result<&'static str, String> {
    // Over SSH the tools below would fill the clipboard of the far computer. The terminal
    // knows the one in front of the person.
    if std::env::var_os("SSH_CONNECTION").is_some() {
        return copy_with_terminal(text);
    }
    #[cfg(target_os = "macos")]
    {
        if pipe_into(&mut Command::new("pbcopy"), text).is_ok() {
            return Ok("pbcopy");
        }
    }

    #[cfg(windows)]
    {
        if pipe_into(&mut Command::new("clip"), text).is_ok() {
            return Ok("clip");
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let attempts: [(&'static str, &[&str]); 3] = [
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ];
        for (program, args) in attempts {
            let mut cmd = Command::new(program);
            cmd.args(args);
            if pipe_into(&mut cmd, text).is_ok() {
                return Ok(program);
            }
        }
    }

    copy_with_terminal(text)
}

/// Asks the terminal itself to take `text`, which also works on a far computer.
fn copy_with_terminal(text: &str) -> Result<&'static str, String> {
    let sequence = osc52_sequence(text);
    let mut stdout = std::io::stdout();
    stdout
        .write_all(sequence.as_bytes())
        .and_then(|_| stdout.flush())
        .map_err(|e| format!("OSC 52 write failed: {e}"))?;
    Ok("OSC 52")
}
