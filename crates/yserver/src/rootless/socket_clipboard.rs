//! The socket host's clipboard: the host's native clipboard as the
//! clipboard bridge's [`Pasteboard`] (`crate::surface::clipboard`), which
//! keeps X's CLIPBOARD and it in step as text.
//!
//! Text travels whole in a sealed memfd, either way: `HOST_CLIPBOARD`
//! when the native clipboard changed, `SERVER_CLIPBOARD` when an X client
//! took CLIPBOARD and its text was converted. The core thread reads the
//! host's messages and records them here; the bridge, on its own thread,
//! polls the change count and writes through its own descriptor of the
//! socket. A `SOCK_SEQPACKET` packet is sent whole, so the two threads'
//! sends never interleave.

use std::{
    fs::File,
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::FileExt,
    },
    sync::{Arc, Mutex},
    time::Duration,
};

use super::socket_host::{Body, Outgoing, msg, send_packet};
use crate::surface::clipboard::Pasteboard;

/// The most text either end takes, in bytes.
pub(crate) const MAX_TEXT: usize = 16 << 20;
/// How long a blocked send waits for the host before the text is dropped.
const SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// What the host last said its clipboard holds.
#[derive(Debug, Default)]
struct State {
    /// Bumped by every change from either side.
    count: i64,
    /// The text, `None` when the clipboard holds none.
    text: Option<String>,
    /// The text the bridge wrote last: the host's echo of it is no change.
    written: Option<String>,
}

/// The core thread's half: records what the host sends.
#[derive(Clone, Debug, Default)]
pub(crate) struct ClipboardState(Arc<Mutex<State>>);

impl ClipboardState {
    /// The host's `HOST_CLIPBOARD`: `size` bytes of UTF-8 in `fd`, none
    /// when `size` is 0.
    pub(crate) fn host_changed(&self, size: u32, fd: Option<OwnedFd>) {
        let text = match (size, fd) {
            (0, _) => None,
            (size, Some(fd)) => read_text(&fd, size as usize),
            (_, None) => return,
        };
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if text.is_some() && text == state.written {
            // What the bridge just wrote, coming back: X already has it,
            // and owning CLIPBOARD for it would take it from its client.
            return;
        }
        state.written = None;
        state.text = text;
        state.count += 1;
    }
}

/// The bridge's half: the host clipboard over the socket.
pub(crate) struct SocketPasteboard {
    state: ClipboardState,
    socket: OwnedFd,
}

impl SocketPasteboard {
    /// A pasteboard sending on `socket`, a descriptor of the host's socket
    /// of its own, and reading what the core thread records in `state`.
    pub(crate) fn new(state: ClipboardState, socket: OwnedFd) -> Self {
        Self { state, socket }
    }

    fn send(&self, text: &str) -> io::Result<()> {
        let bytes = text.as_bytes();
        if bytes.len() > MAX_TEXT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "clipboard text too long",
            ));
        }
        let size = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        let fd = (size > 0).then(|| text_memfd(bytes)).transpose()?;
        let mut body = Body::default();
        body.u32(size).u32(0);
        let packet = Outgoing::new(msg::SERVER_CLIPBOARD, &body, fd);
        let deadline = std::time::Instant::now() + SEND_TIMEOUT;
        loop {
            if send_packet(self.socket.as_raw_fd(), &packet)? {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the host takes no clipboard",
                ));
            }
            let mut poll = libc::pollfd {
                fd: self.socket.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            let wait = i32::try_from(left.as_millis()).unwrap_or(i32::MAX);
            // SAFETY: one valid pollfd.
            unsafe {
                libc::poll(&raw mut poll, 1, wait);
            }
        }
    }
}

impl Pasteboard for SocketPasteboard {
    fn change_count(&mut self) -> i64 {
        self.state.0.lock().unwrap_or_else(|e| e.into_inner()).count
    }

    fn read_text(&mut self) -> Option<String> {
        self.state
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .text
            .clone()
    }

    fn write_text(&mut self, text: &str) -> i64 {
        if let Err(e) = self.send(text) {
            log::warn!("socket host: clipboard not sent: {e}");
        }
        let mut state = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        state.count += 1;
        state.text = Some(text.to_owned());
        state.written = Some(text.to_owned());
        state.count
    }
}

/// `size` bytes of UTF-8 from the start of `fd`; invalid sequences become
/// U+FFFD.
fn read_text(fd: &OwnedFd, size: usize) -> Option<String> {
    if size > MAX_TEXT {
        log::warn!("socket host: clipboard text of {size} bytes ignored");
        return None;
    }
    let file = File::from(fd.try_clone().ok()?);
    let mut bytes = vec![0u8; size];
    // Positioned: the host's writes moved the shared file offset.
    if let Err(e) = file.read_exact_at(&mut bytes, 0) {
        log::warn!("socket host: clipboard read: {e}");
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// A sealed memfd holding `bytes`.
fn text_memfd(bytes: &[u8]) -> io::Result<OwnedFd> {
    // SAFETY: a NUL-terminated name and valid flags.
    let raw = unsafe {
        libc::memfd_create(
            c"yserver-clipboard".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a new descriptor this function owns.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut file = File::from(fd);
    file.write_all(bytes)?;
    let fd = OwnedFd::from(file);
    // SAFETY: a valid descriptor and seal set.
    unsafe {
        libc::fcntl(
            fd.as_raw_fd(),
            libc::F_ADD_SEALS,
            libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE | libc::F_SEAL_SEAL,
        );
    }
    Ok(fd)
}

#[cfg(test)]
pub(super) mod tests {
    use std::os::fd::OwnedFd;

    use super::{ClipboardState, SocketPasteboard, text_memfd};
    use crate::surface::clipboard::Pasteboard;

    /// A sealed memfd of `bytes`, as the host sends.
    pub(in crate::rootless) fn memfd(bytes: &[u8]) -> OwnedFd {
        text_memfd(bytes).expect("memfd")
    }

    fn pasteboard() -> (ClipboardState, SocketPasteboard, OwnedFd) {
        let (ours, theirs) = super::super::socket_host::tests::pair();
        let state = ClipboardState::default();
        (state.clone(), SocketPasteboard::new(state, ours), theirs)
    }

    #[test]
    fn host_text_is_a_change() {
        let (state, mut pasteboard, _host) = pasteboard();
        let before = pasteboard.change_count();
        state.host_changed(5, Some(text_memfd(b"hello").unwrap()));
        assert_ne!(pasteboard.change_count(), before);
        assert_eq!(pasteboard.read_text().as_deref(), Some("hello"));
        state.host_changed(0, None);
        assert_eq!(pasteboard.read_text(), None);
    }

    #[test]
    fn written_text_reaches_the_host_and_its_echo_is_no_change() {
        let (state, mut pasteboard, host) = pasteboard();
        let count = pasteboard.write_text("from X");
        let (kind, body, fd) = super::super::socket_host::tests::recv(&host);
        assert_eq!(kind, super::msg::SERVER_CLIPBOARD);
        assert_eq!(u32::from_ne_bytes(body[..4].try_into().unwrap()), 6);
        let text = super::read_text(&fd.expect("a memfd"), 6);
        assert_eq!(text.as_deref(), Some("from X"));
        // The host stores it and says its clipboard changed.
        state.host_changed(6, Some(text_memfd(b"from X").unwrap()));
        assert_eq!(pasteboard.change_count(), count);
        // A real change after that counts.
        state.host_changed(3, Some(text_memfd(b"new").unwrap()));
        assert_ne!(pasteboard.change_count(), count);
    }
}
