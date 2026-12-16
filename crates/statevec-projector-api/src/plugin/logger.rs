//! The Projector's `log` logger. The host lends its sink through
//! `install_log` before any author code runs, so this logger is the plugin's
//! global logger; an author's own `set_logger` then fails and has no effect.
//! Records above the host's level are never formatted, even when author
//! code raises `log::max_level`: the logger keeps the host's level. A message is
//! formatted into a fixed buffer and cut at a whole character when it does
//! not fit; the host then counts it truncated.
use super::super::ffi::{PROJECTOR_LOG_LEVEL_TRACE, SvBytes, SvProjectorLogHost};
use super::{A, SvStatus, caught, pointer};
use std::ffi::c_void;
use std::fmt::{self, Write as _};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU32, Ordering};

/// The longest message passed to the host; the host's record holds 4 KiB.
const MESSAGE_BYTES: usize = 4096;

type RecordFn = unsafe extern "C" fn(*mut c_void, u32, SvBytes, SvBytes, u32);

#[derive(Clone, Copy)]
struct Host {
    context: *mut c_void,
    record: RecordFn,
}
// SAFETY: the host promises that `context` and `record` stay valid for the
// process lifetime and that `record` may be called from any thread.
unsafe impl Send for Host {}
// SAFETY: as for Send; the pair is only read and passed back to the host.
unsafe impl Sync for Host {}

static HOST: RwLock<Option<Host>> = RwLock::new(None);
/// The host's `max_level`, 0 (off) to 5 (trace), as `log::Level` numbers.
static HOST_LEVEL: AtomicU32 = AtomicU32::new(0);
static LOGGER: HostLogger = HostLogger;

struct HostLogger;

impl log::Log for HostLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() as u32 <= HOST_LEVEL.load(Ordering::Relaxed)
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let Some(host) = *HOST.read().unwrap_or_else(|poisoned| poisoned.into_inner()) else { return };
        let mut message = Bounded { bytes: [0; MESSAGE_BYTES], len: 0 };
        let truncated = message.write_fmt(*record.args()).is_err();
        let target = record.target().as_bytes();
        // SAFETY: the host's process-lifetime callback; both spans are live
        // for the call and the host copies them before returning.
        unsafe {
            (host.record)(
                host.context,
                record.level() as u32,
                SvBytes::borrowed(target),
                SvBytes::borrowed(&message.bytes[..message.len]),
                u32::from(truncated),
            );
        }
    }

    fn flush(&self) {}
}

/// A fixed message buffer that keeps whole characters only.
struct Bounded {
    bytes: [u8; MESSAGE_BYTES],
    len: usize,
}

impl fmt::Write for Bounded {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let room = MESSAGE_BYTES - self.len;
        let mut take = text.len().min(room);
        while !text.is_char_boundary(take) {
            take -= 1;
        }
        self.bytes[self.len..self.len + take].copy_from_slice(&text.as_bytes()[..take]);
        self.len += take;
        if take < text.len() { Err(fmt::Error) } else { Ok(()) }
    }
}

/// The table's `install_log`: lends the host's sink to the plugin's logger
/// and sets its level. A later call replaces the sink and level.
pub(super) unsafe extern "C" fn install_log(host: *const SvProjectorLogHost) -> SvStatus {
    caught(|| {
        if let Err(cause) = pointer(host) {
            return (&cause).into();
        }
        // SAFETY: `host` passed `pointer` above and the host lends it for this call.
        let host = unsafe { host.read() };
        let Some(record) = host.record else { return (&A::NullPointer).into() };
        if host.max_level > PROJECTOR_LOG_LEVEL_TRACE {
            return (&A::Flag { actual: host.max_level }).into();
        }
        if host.reserved != 0 {
            return (&A::Reserved { actual: u64::from(host.reserved) }).into();
        }
        *HOST.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Host { context: host.context, record });
        HOST_LEVEL.store(host.max_level, Ordering::Relaxed);
        // Before any author code, so this is the plugin's logger; a second
        // call finds it already set.
        let _ = log::set_logger(&LOGGER);
        let level = log::LevelFilter::iter()
            .nth(host.max_level as usize)
            .unwrap_or(log::LevelFilter::Off);
        log::set_max_level(level);
        SvStatus::SUCCESS
    })
}
