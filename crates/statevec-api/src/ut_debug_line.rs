use super::*;
use crate::plugin::ffi::CORE_DEBUG_LINE_BYTES;

struct Failing;
impl fmt::Display for Failing {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        Err(fmt::Error)
    }
}

struct Panicking;
impl fmt::Display for Panicking {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        panic!("formatter panicked")
    }
}

/// A panic payload whose own `Drop` panics again.
struct PanicsOnDrop;
impl Drop for PanicsOnDrop {
    fn drop(&mut self) {
        panic!("payload drop panicked")
    }
}

#[test]
fn a_line_that_fits_is_kept_whole() {
    let line = format_line(&|out| write!(out, "limit {} below amount {}", 7, 9));
    assert_eq!((line.text(), line.flags()), ("limit 7 below amount 9", 0));
}

#[test]
fn a_long_line_keeps_its_prefix_before_a_cut_character() {
    // Two-byte characters after one byte: the bound falls inside one.
    let line = format_line(&|out| write!(out, "a{}", "é".repeat(CORE_DEBUG_LINE_BYTES)));
    assert_eq!(line.text().len(), CORE_DEBUG_LINE_BYTES - 1);
    assert!(line.text().starts_with("aé"));
    assert_eq!((line.truncated(), line.failed(), line.flags()), (true, false, CORE_DEBUG_LINE_TRUNCATED));
}

#[test]
fn a_formatter_error_loses_the_line() {
    let line = format_line(&|out| write!(out, "best bid={}", Failing));
    assert_eq!((line.text(), line.flags()), ("", CORE_DEBUG_LINE_FORMAT_FAILED));
}

#[test]
fn a_panic_loses_the_line_and_does_not_unwind() {
    let bids: Vec<u64> = Vec::new();
    let empty_book = format_line(&|out| write!(out, "best bid={}", bids[0]));
    let formatter = format_line(&|out| write!(out, "{}", Panicking));
    for line in [empty_book, formatter] {
        assert_eq!((line.text(), line.flags()), ("", CORE_DEBUG_LINE_FORMAT_FAILED));
    }
}

#[test]
fn a_payload_whose_drop_panics_is_forgotten() {
    let line = format_line(&|_| std::panic::panic_any(PanicsOnDrop));
    assert!(line.failed());
}
