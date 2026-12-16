//! Formatting of one `sv_debug!` line, shared by the plugin SDK, `TestHost`
//! and the engine's native contexts so each cuts and fails a line the same
//! way. Not part of the stable API.
use crate::plugin::ffi::{CORE_DEBUG_LINE_BYTES, CORE_DEBUG_LINE_FORMAT_FAILED, CORE_DEBUG_LINE_TRUNCATED};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// The closure `sv_debug!` passes: the whole formatting, its argument
/// expressions included. `Fn`, so an argument cannot mutate a local.
pub type DebugLineFormat<'a> = &'a dyn Fn(&mut dyn fmt::Write) -> fmt::Result;

/// One formatted line: at most `CORE_DEBUG_LINE_BYTES` of whole characters.
pub struct FormattedLine {
    bytes: [u8; CORE_DEBUG_LINE_BYTES],
    len: usize,
    truncated: bool,
    failed: bool,
}

impl FormattedLine {
    /// The line, empty when formatting failed.
    pub fn text(&self) -> &str {
        // SAFETY: `write_str` copies whole characters of `&str` only.
        unsafe { std::str::from_utf8_unchecked(&self.bytes[..self.len]) }
    }
    /// The line did not fit and keeps its prefix.
    pub fn truncated(&self) -> bool {
        self.truncated
    }
    /// The formatting returned an error or panicked; the line is lost.
    pub fn failed(&self) -> bool {
        self.failed
    }
    /// The `CORE_DEBUG_LINE_*` flags of this line.
    pub fn flags(&self) -> u32 {
        if self.failed {
            CORE_DEBUG_LINE_FORMAT_FAILED
        } else if self.truncated {
            CORE_DEBUG_LINE_TRUNCATED
        } else {
            0
        }
    }
}

impl fmt::Write for FormattedLine {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let room = CORE_DEBUG_LINE_BYTES - self.len;
        let mut take = text.len().min(room);
        while !text.is_char_boundary(take) {
            take -= 1;
        }
        self.bytes[self.len..self.len + take].copy_from_slice(&text.as_bytes()[..take]);
        self.len += take;
        if take < text.len() {
            // Stop the formatting: the rest cannot be kept.
            self.truncated = true;
            return Err(fmt::Error);
        }
        Ok(())
    }
}

/// Runs `format` into a bounded buffer. A formatter's error or panic loses
/// only this line: the panic is caught here, and its payload is dropped in a
/// second guard, so a payload whose `Drop` panics again is forgotten rather
/// than unwinding into the transaction.
pub fn format_line(format: DebugLineFormat<'_>) -> FormattedLine {
    let mut line = FormattedLine { bytes: [0; CORE_DEBUG_LINE_BYTES], len: 0, truncated: false, failed: false };
    match catch_unwind(AssertUnwindSafe(|| format(&mut line))) {
        Ok(Ok(())) => {}
        // The buffer's own refusal keeps the prefix; any other error is the
        // formatter's.
        Ok(Err(fmt::Error)) if line.truncated => {}
        Ok(Err(fmt::Error)) => line.fail(),
        Err(payload) => {
            if let Err(again) = catch_unwind(AssertUnwindSafe(move || drop(payload))) {
                std::mem::forget(again);
            }
            line.fail();
        }
    }
    line
}

impl FormattedLine {
    fn fail(&mut self) {
        self.len = 0;
        self.truncated = false;
        self.failed = true;
    }
}

#[cfg(test)]
#[path = "ut_debug_line.rs"]
mod tests;
