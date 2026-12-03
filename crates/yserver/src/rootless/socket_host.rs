//! A rootless host on the other end of a socket (`--host-fd N`): a native
//! window system's own program shows each top-level and sends its input,
//! over one `SOCK_SEQPACKET` socket the core loop polls (spec
//! `docs/superpowers/specs/2026-11-28-socket-host-design.md`).
//!
//! Frames travel as CPU frames through shared memory: one memfd per
//! top-level holding [`SLOTS`] images, sent once per backing; a frame
//! message names the slot just written, and the host's release of that slot
//! is the frame's delivery.

use std::{
    collections::{HashMap, VecDeque},
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    ptr::NonNull,
    sync::{Arc, atomic::AtomicBool},
};

use ash::vk;
use yserver_core::{
    backend::{ActiveCursorImage, Backend},
    core_loop::{
        HostInputEvent, handle_host_input,
        message::{SYNTH_SCROLL_DOWN, SYNTH_SCROLL_LEFT, SYNTH_SCROLL_RIGHT, SYNTH_SCROLL_UP},
    },
    rootless::{
        CoordinatePolicy, Geometry, HostOutput, HostRequest, HostSerial, NetWmState, RootlessEvent,
        RootlessInput, ToplevelId, ToplevelKind, WindowInfo, WindowType, WmRequest,
    },
    server::ServerState,
};

use super::{
    display::{DisplayHost, HostScreen, HostWork},
    host::{CpuFrame, FrameEvent, FrameSeq, HandoffKind, RootlessHost},
    socket_clipboard::{ClipboardState, SocketPasteboard},
};
use crate::{
    kms::vk::device::VkContext,
    surface::{
        clipboard::HostClipboard,
        input::{
            devices::{announcements, pointer_origin},
            keymap::x_keycode_of_evdev,
            translate::key_event,
        },
    },
};

/// The protocol version both ends speak.
pub(crate) const VERSION: u32 = 2;
/// Images per backing.
const SLOTS: usize = 2;
/// The largest packet either end sends.
const MAX_PACKET: usize = 65536;
/// The longest title or class sent.
const MAX_TEXT: usize = 1024;

/// Message types (`host_message_type` in the host's header).
pub(super) mod msg {
    pub(in crate::rootless) const HOST_HELLO: u16 = 1;
    pub(in crate::rootless) const HOST_ACTIVATED: u16 = 2;
    pub(in crate::rootless) const HOST_DEACTIVATED: u16 = 3;
    pub(in crate::rootless) const HOST_MOVED: u16 = 4;
    pub(in crate::rootless) const HOST_RESIZED: u16 = 5;
    pub(in crate::rootless) const HOST_CLOSE_REQUESTED: u16 = 6;
    pub(in crate::rootless) const HOST_STATE_CHANGED: u16 = 7;
    pub(in crate::rootless) const HOST_KEY: u16 = 8;
    pub(in crate::rootless) const HOST_POINTER: u16 = 9;
    pub(in crate::rootless) const HOST_BUTTON: u16 = 10;
    pub(in crate::rootless) const HOST_SCROLL: u16 = 11;
    pub(in crate::rootless) const HOST_FRAME_RELEASED: u16 = 12;
    pub(in crate::rootless) const HOST_SCREEN_CHANGED: u16 = 13;
    pub(in crate::rootless) const HOST_WINDOW_READY: u16 = 14;
    pub(in crate::rootless) const HOST_CLIPBOARD: u16 = 15;
    pub(in crate::rootless) const HOST_KEYBOARD_LAYOUT: u16 = 16;

    pub(in crate::rootless) const SERVER_HELLO: u16 = 0x101;
    pub(in crate::rootless) const SERVER_MAPPED: u16 = 0x102;
    pub(in crate::rootless) const SERVER_UNMAPPED: u16 = 0x103;
    pub(in crate::rootless) const SERVER_DESTROYED: u16 = 0x104;
    pub(in crate::rootless) const SERVER_CONFIGURED: u16 = 0x105;
    pub(in crate::rootless) const SERVER_RESTACKED: u16 = 0x106;
    pub(in crate::rootless) const SERVER_INFO: u16 = 0x107;
    pub(in crate::rootless) const SERVER_WM_REQUEST: u16 = 0x108;
    pub(in crate::rootless) const SERVER_BACKING: u16 = 0x109;
    pub(in crate::rootless) const SERVER_FRAME: u16 = 0x10a;
    pub(in crate::rootless) const SERVER_CURSOR: u16 = 0x10b;
    pub(in crate::rootless) const SERVER_POINTER_LOCK: u16 = 0x10c;
    pub(in crate::rootless) const SERVER_CLIPBOARD: u16 = 0x10d;
}

const WINDOW_NOT_RESIZABLE: u32 = 1;
const WINDOW_MODAL: u32 = 1 << 1;
const WINDOW_DIALOG: u32 = 1 << 2;
const WINDOW_SKIP_TASKBAR: u32 = 1 << 3;

const STATE_MAXIMIZED: u32 = 1;
const STATE_FULLSCREEN: u32 = 1 << 1;
const STATE_MINIMIZED: u32 = 1 << 2;

const POINTER_ENTER: u32 = 0;
const POINTER_MOTION: u32 = 1;
const POINTER_LEAVE: u32 = 2;

/// A message body under construction, in the C layout of the host's header
/// (natural alignment, host byte order).
#[derive(Default)]
pub(super) struct Body(Vec<u8>);

impl Body {
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_ne_bytes());
        self
    }
    pub(super) fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_ne_bytes());
        self
    }
    fn i32(&mut self, v: i32) -> &mut Self {
        self.0.extend_from_slice(&v.to_ne_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_ne_bytes());
        self
    }
    fn pad(&mut self, n: usize) -> &mut Self {
        self.0.resize(self.0.len() + n, 0);
        self
    }
    /// `host_geometry`: 12 bytes.
    fn geometry(&mut self, g: &Geometry) -> &mut Self {
        self.i32(g.x).i32(g.y).u16(g.width).u16(g.height)
    }
    fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.0.extend_from_slice(b);
        self
    }
}

/// Reads a received body; a short body reads as zeros, which every
/// message treats as absent or invalid.
struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }
    fn take<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0; N];
        if let Some(src) = self.data.get(self.at..self.at + N) {
            out.copy_from_slice(src);
        }
        self.at += N;
        out
    }
    fn u8(&mut self) -> u8 {
        self.take::<1>()[0]
    }
    fn u16(&mut self) -> u16 {
        u16::from_ne_bytes(self.take())
    }
    fn u32(&mut self) -> u32 {
        u32::from_ne_bytes(self.take())
    }
    fn i32(&mut self) -> i32 {
        i32::from_ne_bytes(self.take())
    }
    fn u64(&mut self) -> u64 {
        u64::from_ne_bytes(self.take())
    }
    fn f64(&mut self) -> f64 {
        f64::from_ne_bytes(self.take())
    }
    fn skip(&mut self, n: usize) {
        self.at += n;
    }
    /// A NUL-padded string of `n` bytes.
    fn text(&mut self, n: usize) -> String {
        let start = self.at.min(self.data.len());
        let end = (self.at + n).min(self.data.len());
        self.at += n;
        let raw = &self.data[start..end];
        let raw = raw.split(|&b| b == 0).next().unwrap_or_default();
        String::from_utf8_lossy(raw).into_owned()
    }
}

/// A shared-memory backing: [`SLOTS`] images of `height * stride` bytes.
struct Backing {
    generation: u64,
    width: u16,
    height: u16,
    stride: u32,
    depth: u8,
    map: NonNull<u8>,
    len: usize,
}

impl Backing {
    fn slot_len(&self) -> usize {
        usize::from(self.height) * self.stride as usize
    }

    /// A new memfd of `SLOTS` images, mapped; the fd goes to the host.
    fn create(
        generation: u64,
        width: u16,
        height: u16,
        stride: u32,
        depth: u8,
    ) -> io::Result<(Self, OwnedFd)> {
        let slot = usize::from(height) * stride as usize;
        let len = slot.checked_mul(SLOTS).filter(|&n| n > 0).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "empty or oversized backing")
        })?;
        // SAFETY: a NUL-terminated name and valid flags.
        let raw = unsafe {
            libc::memfd_create(
                c"yserver-backing".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a new descriptor this function owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let size = libc::off_t::try_from(len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "backing too large"))?;
        // SAFETY: a valid descriptor.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), size) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // The host may map it but never resize it.
        // SAFETY: a valid descriptor and seal set.
        unsafe {
            libc::fcntl(
                fd.as_raw_fd(),
                libc::F_ADD_SEALS,
                libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL,
            );
        }
        // SAFETY: a fresh shared mapping of the whole file.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if map == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let map = NonNull::new(map.cast::<u8>()).ok_or_else(io::Error::last_os_error)?;
        Ok((
            Self {
                generation,
                width,
                height,
                stride,
                depth,
                map,
                len,
            },
            fd,
        ))
    }

    fn matches(&self, frame: &CpuFrame) -> bool {
        self.width == frame.width
            && self.height == frame.height
            && self.stride == frame.stride
            && self.depth == frame.depth
    }

    fn write(&mut self, slot: usize, pixels: &[u8]) {
        let len = self.slot_len().min(pixels.len());
        // SAFETY: `slot < SLOTS`, so the range is inside the mapping, which
        // only this process writes while the host does not hold the slot.
        unsafe {
            std::ptr::copy_nonoverlapping(
                pixels.as_ptr(),
                self.map.as_ptr().add(slot * self.slot_len()),
                len,
            );
        }
    }
}

impl Drop for Backing {
    fn drop(&mut self) {
        // SAFETY: the mapping `create` made, unmapped once.
        unsafe {
            libc::munmap(self.map.as_ptr().cast(), self.len);
        }
    }
}

/// What the host holds of a slot: the frame shown from it, and the bytes
/// the presenter gets back when it is released.
struct Held {
    generation: u64,
    seq: FrameSeq,
    pixels: Vec<u8>,
}

#[derive(Default)]
struct Window {
    backing: Option<Backing>,
    slots: [Option<Held>; SLOTS],
    /// Released frames whose backing was already replaced.
    stale: Vec<Held>,
}

impl Window {
    fn free_slot(&self) -> Option<usize> {
        self.slots.iter().position(Option::is_none)
    }
}

/// A packet waiting for the socket, with the descriptor it carries.
pub(super) struct Outgoing {
    bytes: Vec<u8>,
    fd: Option<OwnedFd>,
}

impl Outgoing {
    /// A packet of type `kind`; `None` when it would not fit one.
    pub(super) fn new(kind: u16, body: &Body, fd: Option<OwnedFd>) -> Self {
        let size = u32::try_from(body.0.len()).unwrap_or(u32::MAX);
        let mut bytes = Vec::with_capacity(8 + body.0.len());
        bytes.extend_from_slice(&kind.to_ne_bytes());
        bytes.extend_from_slice(&0u16.to_ne_bytes());
        bytes.extend_from_slice(&size.to_ne_bytes());
        bytes.extend_from_slice(&body.0);
        Self { bytes, fd }
    }
}

/// The rootless host on the other end of `--host-fd`.
pub(crate) struct SocketHost {
    socket: OwnedFd,
    screen: HostScreen,
    layout: Option<(String, String)>,
    /// The host's scale in thousandths, and whether the core was told it.
    scale_milli: u32,
    scale_told: bool,
    out: VecDeque<Outgoing>,
    windows: HashMap<ToplevelId, Window>,
    next_generation: u64,
    /// Keys the host reported down, in X keycodes: a press of one already
    /// down is the host's autorepeat, and X makes its own.
    keys: Vec<u8>,
    /// Wheel steps not yet whole.
    scroll: (f64, f64),
    announced: bool,
    /// What the host's clipboard holds, for the clipboard bridge.
    clipboard: ClipboardState,
}

impl SocketHost {
    /// Take over `fd` and wait for the host's hello: its screen and
    /// keyboard layout, needed before the root is sized.
    ///
    /// # Errors
    ///
    /// `fd` is not a connected socket, the host closed it, or it speaks
    /// another version.
    pub(crate) fn connect(fd: RawFd) -> io::Result<Self> {
        // SAFETY: the launcher hands this process the descriptor; nothing
        // else owns it.
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: a valid descriptor; close-on-exec for the children the
        // server never starts anyway.
        unsafe {
            libc::fcntl(socket.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        }
        let mut buf = vec![0u8; MAX_PACKET];
        let (kind, body) = loop {
            // SAFETY: a valid buffer of its own length.
            let n =
                unsafe { libc::recv(socket.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the host closed before its hello",
                ));
            }
            let n = usize::try_from(n).unwrap_or(0);
            let mut header = Reader::new(&buf[..n]);
            let kind = header.u16();
            break (kind, buf[8.min(n)..n].to_vec());
        };
        if kind != msg::HOST_HELLO {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the host's first message is {kind:#x}, not its hello"),
            ));
        }
        let mut r = Reader::new(&body);
        let version = r.u32();
        if version != VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the host speaks version {version}, this server {VERSION}"),
            ));
        }
        let width = r.u16();
        let height = r.u16();
        let refresh_mhz = u64::from(r.u32());
        let scale_milli = r.u32();
        let layout = r.text(32);
        let variant = r.text(32);
        set_nonblocking(&socket)?;
        let mut host = Self {
            socket,
            screen: HostScreen {
                width,
                height,
                refresh_mhz,
            },
            layout: (!layout.is_empty()).then_some((layout, variant)),
            scale_milli,
            scale_told: false,
            out: VecDeque::new(),
            windows: HashMap::new(),
            next_generation: 1,
            keys: Vec::new(),
            scroll: (0.0, 0.0),
            announced: false,
            clipboard: ClipboardState::default(),
        };
        let mut hello = Body::default();
        hello.u32(VERSION).u32(0);
        host.queue(msg::SERVER_HELLO, hello, None);
        log::info!("socket host: connected, screen {width}x{height} at {refresh_mhz} mHz");
        Ok(host)
    }

    fn queue(&mut self, kind: u16, body: Body, fd: Option<OwnedFd>) {
        let packet = Outgoing::new(kind, &body, fd);
        if packet.bytes.len() > MAX_PACKET {
            log::warn!(
                "socket host: message {kind:#x} of {} bytes not sent",
                packet.bytes.len()
            );
            return;
        }
        self.out.push_back(packet);
    }

    /// The host's clipboard for the clipboard bridge, which sends on a
    /// descriptor of the socket of its own.
    ///
    /// # Errors
    ///
    /// The socket could not be duplicated.
    pub(crate) fn clipboard(&self) -> io::Result<HostClipboard> {
        Ok(HostClipboard {
            pasteboard: Box::new(SocketPasteboard::new(
                self.clipboard.clone(),
                self.socket.try_clone()?,
            )),
            sync: Arc::new(AtomicBool::new(true)),
        })
    }

    fn window_message(&mut self, kind: u16, id: ToplevelId) {
        let mut body = Body::default();
        body.u64(id.get());
        self.queue(kind, body, None);
    }

    /// `server_mapped`'s and `server_info`'s tail: title then class.
    fn info_tail(info: &WindowInfo) -> (Vec<u8>, Vec<u8>) {
        let mut title = info.title.as_bytes().to_vec();
        title.truncate(MAX_TEXT);
        let mut class = Vec::new();
        if let Some((instance, name)) = &info.class {
            class.extend_from_slice(instance.as_bytes());
            class.push(0);
            class.extend_from_slice(name.as_bytes());
            class.truncate(MAX_TEXT);
        }
        (title, class)
    }

    fn info_flags(info: &WindowInfo) -> u32 {
        let mut flags = 0;
        if let (Some(min), Some(max)) = (info.size_hints.min, info.size_hints.max)
            && min == max
        {
            flags |= WINDOW_NOT_RESIZABLE;
        }
        if info.state.modal {
            flags |= WINDOW_MODAL;
        }
        if matches!(info.window_type, WindowType::Dialog) {
            flags |= WINDOW_DIALOG;
        }
        if info.state.skip_taskbar {
            flags |= WINDOW_SKIP_TASKBAR;
        }
        flags
    }

    fn size_limit(v: Option<(u32, u32)>) -> (u16, u16) {
        v.map_or((0, 0), |(w, h)| {
            (
                u16::try_from(w).unwrap_or(u16::MAX),
                u16::try_from(h).unwrap_or(u16::MAX),
            )
        })
    }

    fn mapped(
        &mut self,
        id: ToplevelId,
        kind: &ToplevelKind,
        geometry: &Geometry,
        depth: u8,
        info: &WindowInfo,
        above: Option<ToplevelId>,
    ) {
        self.windows.insert(id, Window::default());
        let (kind, parent) = match kind {
            ToplevelKind::Managed => (0u32, info.transient_for),
            ToplevelKind::Popup { parent } => (1u32, *parent),
        };
        let (title, class) = Self::info_tail(info);
        let (min_w, min_h) = Self::size_limit(info.size_hints.min);
        let (max_w, max_h) = Self::size_limit(info.size_hints.max);
        let mut body = Body::default();
        body.u64(id.get())
            .u64(parent.map_or(0, ToplevelId::get))
            .u64(above.map_or(0, ToplevelId::get))
            .geometry(geometry)
            .u32(kind)
            .u32(Self::info_flags(info))
            .u16(min_w)
            .u16(min_h)
            .u16(max_w)
            .u16(max_h)
            .u8(depth)
            .pad(3)
            .u32(info.pid.unwrap_or(0))
            .u16(u16::try_from(title.len()).unwrap_or(0))
            .u16(u16::try_from(class.len()).unwrap_or(0))
            .bytes(&title)
            .bytes(&class);
        self.queue(msg::SERVER_MAPPED, body, None);
    }

    fn info_changed(&mut self, id: ToplevelId, info: &WindowInfo) {
        let (title, class) = Self::info_tail(info);
        let (min_w, min_h) = Self::size_limit(info.size_hints.min);
        let (max_w, max_h) = Self::size_limit(info.size_hints.max);
        let mut body = Body::default();
        body.u64(id.get())
            .u32(Self::info_flags(info))
            .u16(min_w)
            .u16(min_h)
            .u16(max_w)
            .u16(max_h)
            .u16(u16::try_from(title.len()).unwrap_or(0))
            .u16(u16::try_from(class.len()).unwrap_or(0))
            .bytes(&title)
            .bytes(&class);
        self.queue(msg::SERVER_INFO, body, None);
    }

    fn wm_request(&mut self, id: ToplevelId, request: &WmRequest) {
        let (request, arg) = match *request {
            WmRequest::SetFullscreen(on) => (1, u32::from(on)),
            WmRequest::SetMaximized(on) => (2, u32::from(on)),
            WmRequest::Minimize => (3, 0),
            WmRequest::Activate => (4, 0),
            WmRequest::Close => (5, 0),
            WmRequest::BeginMove { button } => (6, u32::from(button)),
            WmRequest::BeginResize { edge, button } => {
                (7, ((edge as u32) << 8) | u32::from(button))
            }
            WmRequest::SetLayer(_) => return,
        };
        let mut body = Body::default();
        body.u64(id.get()).u32(request).u32(arg);
        self.queue(msg::SERVER_WM_REQUEST, body, None);
    }

    /// One packet from the host into `work`.
    fn handle(&mut self, kind: u16, body: &[u8], fd: Option<OwnedFd>, work: &mut HostWork) {
        let mut r = Reader::new(body);
        match kind {
            msg::HOST_CLIPBOARD => {
                let size = r.u32();
                self.clipboard.host_changed(size, fd);
            }
            msg::HOST_WINDOW_READY => {
                if let Some(id) = self.known(r.u64()) {
                    work.frame(FrameEvent::SetupDone { id });
                    work.frame(FrameEvent::Ready { id });
                }
            }
            msg::HOST_FRAME_RELEASED => {
                let raw = r.u64();
                let generation = r.u64();
                let seq = FrameSeq(r.u64());
                let slot = r.u32() as usize;
                self.released(raw, generation, seq, slot, work);
            }
            msg::HOST_ACTIVATED => {
                if let Some(id) = self.known(r.u64()) {
                    work.request(HostRequest::Activated { id });
                }
            }
            msg::HOST_DEACTIVATED => work.request(HostRequest::Deactivated),
            msg::HOST_MOVED | msg::HOST_RESIZED => {
                let Some(id) = self.known(r.u64()) else {
                    return;
                };
                let serial = HostSerial(r.u64());
                let x = r.i32();
                let y = r.i32();
                let width = r.u16();
                let height = r.u16();
                work.request(if kind == msg::HOST_MOVED {
                    HostRequest::Moved { id, x, y, serial }
                } else {
                    HostRequest::Resized {
                        id,
                        width: width.max(1),
                        height: height.max(1),
                        serial,
                    }
                });
            }
            msg::HOST_CLOSE_REQUESTED => {
                if let Some(id) = self.known(r.u64()) {
                    work.request(HostRequest::CloseRequested { id });
                }
            }
            msg::HOST_STATE_CHANGED => {
                let Some(id) = self.known(r.u64()) else {
                    return;
                };
                let bits = r.u32();
                let maximized = bits & STATE_MAXIMIZED != 0;
                let state = NetWmState {
                    fullscreen: bits & STATE_FULLSCREEN != 0,
                    maximized_vert: maximized,
                    maximized_horz: maximized,
                    hidden: bits & STATE_MINIMIZED != 0,
                    ..NetWmState::default()
                };
                work.request(HostRequest::StateChanged { id, state });
            }
            msg::HOST_KEY => {
                let time = r.u32();
                let code = r.u16();
                let pressed = r.u8() != 0;
                self.key(code, pressed, time, work);
            }
            msg::HOST_POINTER => {
                let raw = r.u64();
                let local = (r.f64(), r.f64());
                let time = r.u32();
                let kind = r.u32();
                let origin = pointer_origin();
                let input = match (kind, self.known(raw)) {
                    (POINTER_LEAVE, _) => RootlessInput::PointerLeave { origin, time },
                    (POINTER_ENTER, Some(toplevel)) => RootlessInput::PointerEnter {
                        origin,
                        toplevel,
                        local,
                        time,
                    },
                    (POINTER_MOTION, Some(toplevel)) => RootlessInput::PointerMotionLocal {
                        origin,
                        toplevel,
                        local,
                        time,
                    },
                    _ => return,
                };
                work.input(HostInputEvent::Rootless(input));
            }
            msg::HOST_BUTTON => {
                let time = r.u32();
                let button = r.u16();
                let pressed = r.u8() != 0;
                work.input(HostInputEvent::PointerButton {
                    origin: pointer_origin(),
                    button,
                    pressed,
                    time,
                });
            }
            msg::HOST_SCROLL => {
                let time = r.u32();
                r.skip(4);
                let dx = r.f64();
                let dy = r.f64();
                self.scroll_steps(dx, dy, time, work);
            }
            msg::HOST_SCREEN_CHANGED => {
                let width = r.u16();
                let height = r.u16();
                let refresh_mhz = u64::from(r.u32());
                let scale_milli = r.u32();
                self.screen = HostScreen {
                    width,
                    height,
                    refresh_mhz,
                };
                work.request(HostRequest::ScreenLayout {
                    outputs: vec![HostOutput {
                        x: 0,
                        y: 0,
                        width,
                        height,
                    }],
                });
                // After the layout, whose resize resets the millimetres.
                if scale_milli != 0 && scale_milli != self.scale_milli {
                    self.scale_milli = scale_milli;
                    work.request(HostRequest::ScreenScale { scale_milli });
                }
            }
            msg::HOST_KEYBOARD_LAYOUT => {
                let layout = r.text(32);
                let variant = r.text(32);
                let options = r.text(128);
                if !layout.is_empty() {
                    self.layout = Some((layout.clone(), variant.clone()));
                    work.request(HostRequest::KeyboardLayout {
                        layout,
                        variant,
                        options,
                    });
                }
            }
            other => log::debug!("socket host: unknown message {other:#x} ignored"),
        }
    }

    fn known(&self, raw: u64) -> Option<ToplevelId> {
        let id = (raw != 0).then(|| ToplevelId::fake(raw))?;
        self.windows.contains_key(&id).then_some(id)
    }

    fn released(
        &mut self,
        raw: u64,
        generation: u64,
        seq: FrameSeq,
        slot: usize,
        work: &mut HostWork,
    ) {
        let Some(id) = self.known(raw) else {
            return;
        };
        let Some(window) = self.windows.get_mut(&id) else {
            return;
        };
        let held = match window.slots.get_mut(slot) {
            Some(entry)
                if entry
                    .as_ref()
                    .is_some_and(|h| h.generation == generation && h.seq == seq) =>
            {
                entry.take()
            }
            _ => window
                .stale
                .iter()
                .position(|h| h.generation == generation && h.seq == seq)
                .map(|at| window.stale.swap_remove(at)),
        };
        let Some(held) = held else {
            return;
        };
        work.frame(FrameEvent::Delivered { id, seq });
        work.frame(FrameEvent::Ready { id });
        work.frame(FrameEvent::Released {
            id,
            seq,
            pixels: held.pixels,
        });
    }

    fn key(&mut self, code: u16, pressed: bool, time: u32, work: &mut HostWork) {
        let keycode = x_keycode_of_evdev(code);
        let held = self.keys.iter().position(|&k| k == keycode);
        match (pressed, held) {
            (true, None) => {
                self.keys.push(keycode);
                work.input(key_event(keycode, true, time));
            }
            (false, Some(at)) => {
                self.keys.remove(at);
                work.input(key_event(keycode, false, time));
            }
            _ => {}
        }
    }

    /// Whole wheel steps as X buttons 4-7, the remainder kept.
    fn scroll_steps(&mut self, dx: f64, dy: f64, time: u32, work: &mut HostWork) {
        self.scroll.0 += dx;
        self.scroll.1 += dy;
        let emit = |button: u16, work: &mut HostWork| {
            for pressed in [true, false] {
                work.input(HostInputEvent::PointerButton {
                    origin: pointer_origin(),
                    button,
                    pressed,
                    time,
                });
            }
        };
        while self.scroll.1 >= 1.0 {
            self.scroll.1 -= 1.0;
            emit(SYNTH_SCROLL_DOWN, work);
        }
        while self.scroll.1 <= -1.0 {
            self.scroll.1 += 1.0;
            emit(SYNTH_SCROLL_UP, work);
        }
        while self.scroll.0 >= 1.0 {
            self.scroll.0 -= 1.0;
            emit(SYNTH_SCROLL_RIGHT, work);
        }
        while self.scroll.0 <= -1.0 {
            self.scroll.0 += 1.0;
            emit(SYNTH_SCROLL_LEFT, work);
        }
    }

    /// Send one packet; `false` when the socket takes no more now.
    fn send(&self, packet: &Outgoing) -> io::Result<bool> {
        send_packet(self.socket.as_raw_fd(), packet)
    }
}

/// Send one packet on `socket`; `false` when it takes no more now.
pub(super) fn send_packet(socket: RawFd, packet: &Outgoing) -> io::Result<bool> {
    let mut iov = libc::iovec {
        iov_base: packet.bytes.as_ptr().cast_mut().cast(),
        iov_len: packet.bytes.len(),
    };
    // SAFETY: zeroed msghdr / cmsg buffer are valid initial states.
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &raw mut iov;
    hdr.msg_iovlen = 1;
    let mut cmsg_buf = [0u8; 64];
    if let Some(fd) = &packet.fd {
        // SAFETY: CMSG_* compute sizes and offsets inside `cmsg_buf`,
        // which is large enough for one descriptor.
        unsafe {
            let space = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize;
            hdr.msg_control = cmsg_buf.as_mut_ptr().cast();
            hdr.msg_controllen = space;
            let cmsg = libc::CMSG_FIRSTHDR(&raw const hdr);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as usize;
            std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>(), fd.as_raw_fd());
        }
    }
    loop {
        // SAFETY: `hdr` points at live buffers.
        let n = unsafe {
            libc::sendmsg(
                socket,
                &raw const hdr,
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if n >= 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => return Ok(false),
            _ => return Err(error),
        }
    }
}

fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: a valid descriptor.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid descriptor and flags.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl RootlessHost for SocketHost {
    fn handoff(&self, _id: ToplevelId, _depth: u8) -> HandoffKind {
        HandoffKind::Cpu
    }

    fn create_surface(&mut self, _id: ToplevelId, _vk: &VkContext) -> io::Result<vk::SurfaceKHR> {
        Err(io::Error::other("the socket host takes CPU frames"))
    }

    fn submit_cpu(&mut self, frame: CpuFrame) {
        let Some(window) = self.windows.get_mut(&frame.id) else {
            return;
        };
        let mut backing_fd = None;
        if !window.backing.as_ref().is_some_and(|b| b.matches(&frame)) {
            let generation = self.next_generation;
            self.next_generation += 1;
            match Backing::create(
                generation,
                frame.width,
                frame.height,
                frame.stride,
                frame.depth,
            ) {
                Ok((backing, fd)) => {
                    // Frames the host still holds come back by generation.
                    let held = window.slots.iter_mut().filter_map(Option::take);
                    window.stale.extend(held);
                    window.backing = Some(backing);
                    backing_fd = Some((generation, fd));
                }
                Err(error) => {
                    log::warn!("socket host: backing for {:?}: {error}", frame.id);
                    return;
                }
            }
        }
        let Some(slot) = window.free_slot() else {
            // The presenter waits for Ready, sent only with a free slot.
            log::warn!(
                "socket host: frame {:?} of {:?} has no free slot",
                frame.seq,
                frame.id
            );
            return;
        };
        let Some(backing) = window.backing.as_mut() else {
            return;
        };
        backing.write(slot, &frame.pixels);
        let generation = backing.generation;
        window.slots[slot] = Some(Held {
            generation,
            seq: frame.seq,
            pixels: frame.pixels,
        });
        let id = frame.id;
        if let Some((generation, fd)) = backing_fd {
            let mut body = Body::default();
            body.u64(id.get())
                .u64(generation)
                .u16(frame.width)
                .u16(frame.height)
                .u32(frame.stride)
                .u8(frame.depth)
                .pad(7);
            self.queue(msg::SERVER_BACKING, body, Some(fd));
        }
        let mut body = Body::default();
        let damage: Vec<_> = frame.damage.iter().take(4096).collect();
        body.u64(id.get())
            .u64(generation)
            .u64(frame.seq.0)
            .u32(u32::try_from(slot).unwrap_or(0))
            .u32(u32::try_from(damage.len()).unwrap_or(0));
        for rect in damage {
            body.i32(rect.x)
                .i32(rect.y)
                .u16(rect.width)
                .u16(rect.height);
        }
        self.queue(msg::SERVER_FRAME, body, None);
    }

    fn first_frame(&mut self, _id: ToplevelId) {}

    fn on_events(&mut self, events: &[RootlessEvent]) {
        for event in events {
            match event {
                RootlessEvent::Mapped {
                    id,
                    kind,
                    geometry,
                    depth,
                    info,
                    above,
                    ..
                } => self.mapped(*id, kind, geometry, *depth, info, *above),
                RootlessEvent::Unmapped { id } => {
                    self.windows.remove(id);
                    self.window_message(msg::SERVER_UNMAPPED, *id);
                }
                RootlessEvent::Destroyed { id } => {
                    self.windows.remove(id);
                    self.window_message(msg::SERVER_DESTROYED, *id);
                }
                RootlessEvent::Configured {
                    id,
                    geometry,
                    acked,
                    ..
                } => {
                    let mut body = Body::default();
                    body.u64(id.get())
                        .u64(acked.map_or(0, |s| s.0))
                        .geometry(geometry)
                        .pad(4);
                    self.queue(msg::SERVER_CONFIGURED, body, None);
                }
                RootlessEvent::Restacked {
                    id, above, acked, ..
                } => {
                    let mut body = Body::default();
                    body.u64(id.get())
                        .u64(above.map_or(0, ToplevelId::get))
                        .u64(acked.map_or(0, |s| s.0));
                    self.queue(msg::SERVER_RESTACKED, body, None);
                }
                RootlessEvent::InfoChanged { id, info, .. } => self.info_changed(*id, info),
                RootlessEvent::WmRequest { id, request } => self.wm_request(*id, request),
                RootlessEvent::PointerLock { id } => {
                    let mut body = Body::default();
                    body.u64(id.map_or(0, ToplevelId::get));
                    self.queue(msg::SERVER_POINTER_LOCK, body, None);
                }
                RootlessEvent::Reshaped { .. }
                | RootlessEvent::ParentChanged { .. }
                | RootlessEvent::ScreenChanged { .. } => {}
            }
        }
    }

    fn set_cursor(&mut self, cursor: Option<&ActiveCursorImage>) {
        let mut body = Body::default();
        match cursor {
            Some(c) => {
                body.u16(c.width).u16(c.height).u16(c.hot_x).u16(c.hot_y);
                body.bytes(&c.bgra_bytes);
            }
            None => {
                body.u16(0).u16(0).u16(0).u16(0);
            }
        }
        self.queue(msg::SERVER_CURSOR, body, None);
    }
}

impl DisplayHost for SocketHost {
    fn fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }

    fn dispatch(&mut self, work: &mut HostWork) -> io::Result<()> {
        // The hello's scale, once the core is there to take it.
        if !self.scale_told {
            self.scale_told = true;
            work.request(HostRequest::ScreenScale {
                scale_milli: self.scale_milli,
            });
        }
        let mut buf = vec![0u8; MAX_PACKET];
        loop {
            let mut iov = libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            };
            let mut cmsg = [0u8; 64];
            // SAFETY: a zeroed msghdr is valid; it points at live buffers.
            let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
            hdr.msg_iov = &raw mut iov;
            hdr.msg_iovlen = 1;
            hdr.msg_control = cmsg.as_mut_ptr().cast();
            hdr.msg_controllen = cmsg.len();
            // SAFETY: as above.
            let n = unsafe {
                libc::recvmsg(
                    self.socket.as_raw_fd(),
                    &raw mut hdr,
                    libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC,
                )
            };
            if n < 0 {
                let error = io::Error::last_os_error();
                match error.kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock => return Ok(()),
                    _ => return Err(error),
                }
            }
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the host closed its socket",
                ));
            }
            // SAFETY: CMSG_* walk the control buffer recvmsg filled; a
            // passed descriptor is this process's to own.
            let fd = unsafe {
                let c = libc::CMSG_FIRSTHDR(&raw const hdr);
                (!c.is_null()
                    && (*c).cmsg_level == libc::SOL_SOCKET
                    && (*c).cmsg_type == libc::SCM_RIGHTS)
                    .then(|| {
                        OwnedFd::from_raw_fd(std::ptr::read_unaligned(
                            libc::CMSG_DATA(c).cast::<RawFd>(),
                        ))
                    })
            };
            let n = usize::try_from(n).unwrap_or(0);
            if n < 8 {
                continue;
            }
            let kind = u16::from_ne_bytes([buf[0], buf[1]]);
            let body = buf[8..n].to_vec();
            self.handle(kind, &body, fd, work);
        }
    }

    fn service(&mut self, state: &mut ServerState, backend: &mut dyn Backend) {
        if self.announced {
            return;
        }
        self.announced = true;
        for event in announcements(0) {
            handle_host_input(state, backend, event);
        }
    }

    fn flush(&mut self) {
        while let Some(packet) = self.out.front() {
            match self.send(packet) {
                Ok(true) => {
                    self.out.pop_front();
                }
                Ok(false) => return,
                Err(error) => {
                    log::warn!("socket host: send: {error}");
                    self.out.clear();
                    return;
                }
            }
        }
    }

    fn screen(&self) -> Option<HostScreen> {
        Some(self.screen)
    }

    fn keyboard_layout(&self) -> Option<(String, String)> {
        self.layout.clone()
    }

    fn output_name(&self) -> &'static str {
        "HOST-1"
    }

    /// The host's screen is the X root, one to one.
    fn coordinate_policy(&self) -> CoordinatePolicy {
        CoordinatePolicy::Global { origin: (0, 0) }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};

    use yserver_core::{
        core_loop::HostInputEvent,
        rootless::{Geometry, Rect, RootlessEvent, ToplevelId, ToplevelKind, WindowInfo},
    };
    use yserver_protocol::x11::ResourceId;

    use super::{
        super::{
            display::{DisplayHost, HostItem, HostWork},
            host::{CpuFrame, FrameEvent, FrameSeq, RootlessHost},
        },
        Body, Reader, SocketHost, VERSION, msg,
    };

    pub(in crate::rootless) fn pair() -> (OwnedFd, OwnedFd) {
        let mut fds = [0 as RawFd; 2];
        // SAFETY: a valid out array of two descriptors.
        let rc =
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0, fds.as_mut_ptr()) };
        assert_eq!(rc, 0, "socketpair");
        // SAFETY: two new descriptors this test owns.
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn send(fd: &OwnedFd, kind: u16, body: &Body) {
        let mut bytes = kind.to_ne_bytes().to_vec();
        bytes.extend_from_slice(&0u16.to_ne_bytes());
        bytes.extend_from_slice(&u32::try_from(body.0.len()).unwrap().to_ne_bytes());
        bytes.extend_from_slice(&body.0);
        // SAFETY: a valid buffer of its own length.
        let n = unsafe { libc::send(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len(), 0) };
        assert_eq!(usize::try_from(n).unwrap(), bytes.len());
    }

    /// The next packet's type, body and descriptor.
    pub(in crate::rootless) fn recv(fd: &OwnedFd) -> (u16, Vec<u8>, Option<OwnedFd>) {
        let mut buf = vec![0u8; super::MAX_PACKET];
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        let mut cmsg = [0u8; 64];
        // SAFETY: zeroed msghdr is valid; it points at live buffers.
        let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
        hdr.msg_iov = &raw mut iov;
        hdr.msg_iovlen = 1;
        hdr.msg_control = cmsg.as_mut_ptr().cast();
        hdr.msg_controllen = cmsg.len();
        // SAFETY: as above.
        let n = unsafe { libc::recvmsg(fd.as_raw_fd(), &raw mut hdr, libc::MSG_DONTWAIT) };
        assert!(n >= 8, "a packet waits");
        let n = usize::try_from(n).unwrap();
        // SAFETY: CMSG_* walk the control buffer recvmsg filled.
        let passed = unsafe {
            let c = libc::CMSG_FIRSTHDR(&raw const hdr);
            (!c.is_null() && (*c).cmsg_type == libc::SCM_RIGHTS).then(|| {
                OwnedFd::from_raw_fd(std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<RawFd>()))
            })
        };
        let kind = u16::from_ne_bytes([buf[0], buf[1]]);
        (kind, buf[8..n].to_vec(), passed)
    }

    fn hello(width: u16, height: u16, layout: &str) -> Body {
        let mut body = Body::default();
        body.u32(VERSION)
            .u16(width)
            .u16(height)
            .u32(60_000)
            .u32(1000);
        let mut text = layout.as_bytes().to_vec();
        text.resize(32, 0);
        body.bytes(&text).pad(32);
        body
    }

    fn connected_raw() -> (SocketHost, OwnedFd) {
        let (ours, theirs) = pair();
        send(&theirs, msg::HOST_HELLO, &hello(1920, 1080, "es"));
        let host = SocketHost::connect(ours.into_raw_fd()).expect("connect");
        (host, theirs)
    }

    /// Connected, past the first dispatch (which tells the hello's scale).
    fn connected() -> (SocketHost, OwnedFd) {
        let (mut host, theirs) = connected_raw();
        host.dispatch(&mut HostWork::default()).expect("dispatch");
        (host, theirs)
    }

    fn items(work: HostWork) -> Vec<HostItem> {
        work.into_iter().collect()
    }

    fn map(host: &mut SocketHost, id: ToplevelId) {
        let info = WindowInfo {
            title: "xterm".into(),
            ..WindowInfo::default()
        };
        host.on_events(&[RootlessEvent::Mapped {
            id,
            window: ResourceId(0x40_0001),
            kind: ToplevelKind::Managed,
            geometry: Geometry {
                x: 10,
                y: 20,
                width: 4,
                height: 2,
                border: 0,
            },
            depth: 24,
            info,
            above: None,
        }]);
    }

    #[test]
    fn hello_gives_the_screen_and_layout_and_is_answered() {
        let (mut host, theirs) = connected();
        let screen = host.screen().expect("a screen");
        assert_eq!(
            (screen.width, screen.height, screen.refresh_mhz),
            (1920, 1080, 60_000)
        );
        assert_eq!(host.keyboard_layout(), Some(("es".into(), String::new())));
        host.flush();
        let (kind, body, _) = recv(&theirs);
        assert_eq!(kind, msg::SERVER_HELLO);
        assert_eq!(Reader::new(&body).u32(), VERSION);
    }

    #[test]
    fn a_keyboard_layout_change_becomes_a_request() {
        let (mut host, theirs) = connected();
        let mut body = Body::default();
        for (text, size) in [("de", 32), ("nodeadkeys", 32), ("ctrl:nocaps", 128)] {
            let mut field = text.as_bytes().to_vec();
            field.resize(size, 0);
            body.bytes(&field);
        }
        send(&theirs, msg::HOST_KEYBOARD_LAYOUT, &body);
        let mut work = HostWork::default();
        host.dispatch(&mut work).expect("dispatch");
        let got = items(work);
        assert!(
            matches!(
                got.as_slice(),
                [HostItem::Request(yserver_core::rootless::HostRequest::KeyboardLayout {
                    layout,
                    variant,
                    options,
                })] if layout == "de" && variant == "nodeadkeys" && options == "ctrl:nocaps"
            ),
            "{got:?}"
        );
        assert_eq!(
            host.keyboard_layout(),
            Some(("de".into(), "nodeadkeys".into()))
        );
    }

    #[test]
    fn the_scale_is_told_first_and_when_it_changes() {
        let (mut host, theirs) = connected_raw();
        let mut work = HostWork::default();
        host.dispatch(&mut work).expect("dispatch");
        assert!(matches!(
            items(work).as_slice(),
            [HostItem::Request(
                yserver_core::rootless::HostRequest::ScreenScale { scale_milli: 1000 }
            )]
        ),);
        let mut body = Body::default();
        body.u16(2880).u16(1620).u32(60_000).u32(1500).u32(0);
        send(&theirs, msg::HOST_SCREEN_CHANGED, &body);
        let mut work = HostWork::default();
        host.dispatch(&mut work).expect("dispatch");
        let got = items(work);
        assert!(
            matches!(
                got.as_slice(),
                [
                    HostItem::Request(yserver_core::rootless::HostRequest::ScreenLayout { .. }),
                    HostItem::Request(yserver_core::rootless::HostRequest::ScreenScale {
                        scale_milli: 1500
                    }),
                ]
            ),
            "{got:?}"
        );
    }

    #[test]
    fn another_version_is_refused() {
        let (ours, theirs) = pair();
        let mut body = hello(800, 600, "");
        body.0[..4].copy_from_slice(&(VERSION + 1).to_ne_bytes());
        send(&theirs, msg::HOST_HELLO, &body);
        assert!(SocketHost::connect(ours.into_raw_fd()).is_err());
    }

    #[test]
    fn a_frame_goes_through_shared_memory_and_comes_back_on_release() {
        let (mut host, theirs) = connected();
        let id = ToplevelId::fake(5);
        map(&mut host, id);
        host.flush();
        assert_eq!(recv(&theirs).0, msg::SERVER_HELLO);
        let (kind, body, _) = recv(&theirs);
        assert_eq!(kind, msg::SERVER_MAPPED);
        let mut r = Reader::new(&body);
        assert_eq!(r.u64(), 5);
        r.skip(16);
        assert_eq!((r.i32(), r.i32(), r.u16(), r.u16()), (10, 20, 4, 2));
        r.skip(8 + 8 + 1 + 3 + 4);
        let title = usize::from(r.u16());
        assert_eq!(&body[64..64 + title], b"xterm");

        // The native window exists: setup done and ready.
        let mut ready = Body::default();
        ready.u64(5);
        send(&theirs, msg::HOST_WINDOW_READY, &ready);
        let mut work = HostWork::default();
        host.dispatch(&mut work).expect("dispatch");
        let got = items(work);
        assert!(matches!(got[0], HostItem::Frame(FrameEvent::SetupDone { id: i }) if i == id));
        assert!(matches!(got[1], HostItem::Frame(FrameEvent::Ready { id: i }) if i == id));

        let pixels: Vec<u8> = (0..32).collect();
        host.submit_cpu(CpuFrame {
            id,
            seq: FrameSeq(1),
            backing_gen: 0,
            width: 4,
            height: 2,
            stride: 16,
            depth: 24,
            pixels: pixels.clone(),
            damage: vec![Rect {
                x: 0,
                y: 0,
                width: 4,
                height: 2,
            }],
        });
        host.flush();
        let (kind, body, memfd) = recv(&theirs);
        assert_eq!(kind, msg::SERVER_BACKING);
        let memfd = memfd.expect("the backing's memfd");
        let mut r = Reader::new(&body);
        assert_eq!(r.u64(), 5);
        let generation = r.u64();
        let mut copy = vec![0u8; 32];
        // SAFETY: a valid descriptor and buffer.
        let n = unsafe { libc::pread(memfd.as_raw_fd(), copy.as_mut_ptr().cast(), 32, 0) };
        assert_eq!(n, 32);
        assert_eq!(copy, pixels, "slot 0 holds the frame");

        let (kind, body, _) = recv(&theirs);
        assert_eq!(kind, msg::SERVER_FRAME);
        let mut r = Reader::new(&body);
        assert_eq!(
            (r.u64(), r.u64(), r.u64(), r.u32(), r.u32()),
            (5, generation, 1, 0, 1)
        );

        let mut release = Body::default();
        release.u64(5).u64(generation).u64(1).u32(0).u32(0);
        send(&theirs, msg::HOST_FRAME_RELEASED, &release);
        let mut work = HostWork::default();
        host.dispatch(&mut work).expect("dispatch");
        let got = items(work);
        assert!(matches!(
            got[0],
            HostItem::Frame(FrameEvent::Delivered {
                seq: FrameSeq(1),
                ..
            })
        ));
        assert!(matches!(got[1], HostItem::Frame(FrameEvent::Ready { .. })));
        match &got[2] {
            HostItem::Frame(FrameEvent::Released { pixels: back, .. }) => assert_eq!(back, &pixels),
            other => panic!("expected the bytes back, got {other:?}"),
        }
    }

    #[test]
    fn autorepeat_presses_are_dropped_and_unknown_windows_ignored() {
        let (mut host, theirs) = connected();
        let mut key = Body::default();
        key.u32(1).u16(30).u8(1).u8(0);
        send(&theirs, msg::HOST_KEY, &key);
        send(&theirs, msg::HOST_KEY, &key);
        let mut up = Body::default();
        up.u32(2).u16(30).u8(0).u8(0);
        send(&theirs, msg::HOST_KEY, &up);
        let mut close = Body::default();
        close.u64(99);
        send(&theirs, msg::HOST_CLOSE_REQUESTED, &close);
        let mut work = HostWork::default();
        host.dispatch(&mut work).expect("dispatch");
        let got = items(work);
        assert_eq!(got.len(), 2, "press and release only: {got:?}");
        for (item, pressed) in got.iter().zip([true, false]) {
            match item {
                HostItem::Input(HostInputEvent::Key(k)) => {
                    assert_eq!(k.keycode, 38, "evdev KEY_A + 8");
                    assert_eq!(k.pressed, pressed);
                }
                other => panic!("expected a key, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_closed_socket_ends_the_host() {
        let (mut host, theirs) = connected();
        drop(theirs);
        assert!(host.dispatch(&mut HostWork::default()).is_err());
    }

    #[test]
    fn host_clipboard_text_arrives_in_its_memfd() {
        let (mut host, theirs) = connected();
        let mut pasteboard = host.clipboard().expect("clipboard").pasteboard;
        let before = pasteboard.change_count();
        let mut body = Body::default();
        body.u32(4).u32(0);
        let fd = super::super::socket_clipboard::tests::memfd(b"copy");
        let packet = super::Outgoing::new(msg::HOST_CLIPBOARD, &body, Some(fd));
        assert!(super::send_packet(theirs.as_raw_fd(), &packet).unwrap());
        host.dispatch(&mut HostWork::default()).unwrap();
        assert_ne!(pasteboard.change_count(), before);
        assert_eq!(pasteboard.read_text().as_deref(), Some("copy"));
    }

    #[test]
    fn body_and_reader_agree() {
        let mut body = Body::default();
        body.u64(7).u32(3).u16(2).u8(1).pad(1).i32(-5);
        let mut r = Reader::new(&body.0);
        assert_eq!(r.u64(), 7);
        assert_eq!(r.u32(), 3);
        assert_eq!(r.u16(), 2);
        assert_eq!(r.u8(), 1);
        r.skip(1);
        assert_eq!(r.i32(), -5);
        assert_eq!(r.u32(), 0, "past the end reads as zero");
    }

    #[test]
    fn text_stops_at_nul() {
        let mut data = b"us".to_vec();
        data.resize(32, 0);
        data.extend_from_slice(b"intl");
        let mut r = Reader::new(&data);
        assert_eq!(r.text(32), "us");
        assert_eq!(r.text(32), "intl");
    }
}
