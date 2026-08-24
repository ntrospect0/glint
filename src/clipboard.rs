// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ntrospect0

//! Cross-platform clipboard helper.
//!
//! Desktop platforms use `arboard` for direct OS clipboard access, with
//! OSC 52 as the copy fallback for SSH / tmux / headless environments.
//!
//! Android/Termux uses the `termux-clipboard-set` and
//! `termux-clipboard-get` commands. Android subprocesses are bounded by a
//! short timeout so a missing or wedged Termux:API service cannot freeze the
//! TUI event loop.
//!
//! OSC 52 is used only for clipboard writes. Clipboard reads intentionally
//! do not use OSC 52 because terminal clipboard reads are generally disabled
//! and attempting them can block waiting for a response.

use std::io::{self, Write};

#[cfg(target_os = "android")]
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

#[cfg(target_os = "android")]
const ANDROID_CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(2);

/// Copy `text` to the system clipboard.
///
/// Desktop platforms try the direct OS clipboard first and then fall back
/// to OSC 52. Android/Termux tries the Termux clipboard service first and
/// then falls back to OSC 52.
pub fn copy(text: &str) -> io::Result<()> {
    if write_os_clipboard(text) {
        return Ok(());
    }

    write_osc52(text)
}

// ─────────────────────────────────────────────────────────────────────────────
// Desktop implementation
// ─────────────────────────────────────────────────────────────────────────────

/// Direct OS clipboard write for non-Android platforms.
#[cfg(not(target_os = "android"))]
fn write_os_clipboard(text: &str) -> bool {
    match arboard::Clipboard::new() {
        Ok(mut clipboard) => clipboard.set_text(text.to_owned()).is_ok(),
        Err(_) => false,
    }
}

/// Read text from the system clipboard on non-Android platforms.
#[cfg(not(target_os = "android"))]
pub fn paste() -> Option<String> {
    let mut clipboard = arboard::Clipboard::new().ok()?;
    clipboard.get_text().ok()
}

// ─────────────────────────────────────────────────────────────────────────────
// Android / Termux implementation
// ─────────────────────────────────────────────────────────────────────────────

/// Direct Android clipboard write through Termux:API.
///
/// If Termux:API is unavailable, broken, or hangs, return `false` so
/// [`copy`] can fall back to OSC 52 rather than blocking the TUI indefinitely.
#[cfg(target_os = "android")]
fn write_os_clipboard(text: &str) -> bool {
    let mut child = match Command::new("termux-clipboard-set")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };

    let Some(mut stdin) = child.stdin.take() else {
        terminate_child(&mut child);
        return false;
    };

    if stdin.write_all(text.as_bytes()).is_err() {
        terminate_child(&mut child);
        return false;
    }

    // Closing stdin tells termux-clipboard-set that the complete payload
    // has been supplied.
    drop(stdin);

    wait_with_timeout(&mut child, ANDROID_CLIPBOARD_TIMEOUT)
}

/// Read text from the Android clipboard through Termux:API.
///
/// A bounded wait prevents a broken Termux:API service from freezing the TUI.
#[cfg(target_os = "android")]
pub fn paste() -> Option<String> {
    let mut child = Command::new("termux-clipboard-get")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    if !wait_with_timeout(&mut child, ANDROID_CLIPBOARD_TIMEOUT) {
        return None;
    }

    // `wait_with_timeout` only returns true after `try_wait()` reports an
    // exited child, so `wait_with_output()` does not introduce another
    // unbounded wait in the successful case.
    let output = child.wait_with_output().ok()?;

    if !output.status.success() {
        return None;
    }

    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Wait for an Android subprocess without allowing it to block forever.
///
/// This is intentionally synchronous: clipboard operations are tiny and
/// bounded, and the helper avoids introducing another async abstraction just
/// for process management.
#[cfg(target_os = "android")]
fn wait_with_timeout(child: &mut Child, timeout: Duration) -> bool {
    let started = Instant::now();

    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),

            Ok(None) if started.elapsed() >= timeout => {
                terminate_child(child);
                return false;
            }

            Ok(None) => {
                std::thread::sleep(Duration::from_millis(10));
            }

            Err(_) => {
                terminate_child(child);
                return false;
            }
        }
    }
}

/// Best-effort termination of an Android clipboard subprocess.
#[cfg(target_os = "android")]
fn terminate_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

// ─────────────────────────────────────────────────────────────────────────────
// OSC 52
// ─────────────────────────────────────────────────────────────────────────────

/// Write a clipboard update using OSC 52.
///
/// This is a write-only fallback. We deliberately do not implement OSC 52
/// reads because terminal clipboard queries are commonly disabled and can
/// block waiting for a response.
fn write_osc52(text: &str) -> io::Result<()> {
    let encoded = base64_encode(text.as_bytes());
    let payload = format!("\x1b]52;c;{encoded}\x1b\\");

    let mut stdout = io::stdout().lock();
    stdout.write_all(payload.as_bytes())?;
    stdout.flush()
}

/// RFC 4648 base64.
///
/// Kept local to avoid pulling in a dependency for this single small use.
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHA: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);

    for chunk in bytes.chunks(3) {
        let (b0, b1, b2, pad) = match chunk.len() {
            3 => (chunk[0], chunk[1], chunk[2], 0),
            2 => (chunk[0], chunk[1], 0, 1),
            1 => (chunk[0], 0, 0, 2),
            _ => unreachable!(),
        };

        let n = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);

        out.push(ALPHA[((n >> 18) & 0x3f) as usize] as char);
        out.push(ALPHA[((n >> 12) & 0x3f) as usize] as char);

        if pad < 2 {
            out.push(ALPHA[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }

        if pad < 1 {
            out.push(ALPHA[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        // RFC 4648 canonical examples.
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn base64_handles_full_byte_range() {
        let input: Vec<u8> = (0..=255u8).collect();
        let output = base64_encode(&input);

        assert_eq!(output.len() % 4, 0);
        assert!(output
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '='));
    }
}
