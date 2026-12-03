# Socket host: rootless on a window system's own program

Date: 2026-11-28. Status: implemented (`crates/yserver/src/rootless/socket_host.rs`).

## Goal

Show every X top-level as a native window of a desktop that has no
display host or built-in shell in yserver yet, without
linking that desktop's toolkit into yserver. The desktop runs a small program
of its own, the *host*, which owns the display, the input devices and the
native windows; yserver runs card-less and rootless on the other end of one
socket.

## Shape

- The host makes an `AF_UNIX` `SOCK_SEQPACKET` socket pair and starts
  `yserver --host-fd N -displayfd M` with one end.
- yserver reads the host's hello first (screen size, refresh, keyboard
  layout), then starts on the card-less KMS platform: no DRM card, no
  console guard, no libinput (`launch::host_owns_input`). Vulkan still
  renders, and DRI3/Present stay on a render node when there is one.
- `SocketHost` is a `DisplayHost` (`rootless/display.rs`): the core loop
  polls its socket, `dispatch` turns packets into `HostWork`, and the
  presenter hands it `CpuFrame`s. The rest of the card-less rootless path
  (`kms/render/backend/kms/rootless.rs`) is unchanged.

## Wire

One message per packet: an 8-byte header (type `u16`, reserved `u16`, body
size `u32`) and a body in the C layout of the host's header, host byte
order. The host's C header is the reference
(`src/servers/x_host/HostProtocol.h` downstream); this module mirrors it, and
both carry the version (`VERSION`, now 2; both ends refuse another).

Server to host: hello, mapped (geometry, kind, flags, size limits, pid,
title, WM_CLASS), unmapped, destroyed, configured (with the acked serial),
restacked, info, WM request (fullscreen, maximize, minimize, activate,
close, begin move/resize), backing (+ memfd), frame (slot, damage), cursor
(straight-alpha BGRA), pointer lock, clipboard (+ memfd).

The pid is `_NET_WM_PID`, else the process of the client that created the
window, from its connection's peer credentials (Xt programs set no
`_NET_WM_PID`); the host registers X programs as applications by it.

Host to server: hello, window ready, frame released, activated,
deactivated, moved, resized (with serials), close requested, state changed,
key (evdev code), pointer enter/motion/leave (local, backing pixels), button
(evdev code), scroll (wheel steps), screen changed (with the scale),
clipboard (+ memfd), keyboard layout.

Descriptors travel as `SCM_RIGHTS` on the packet that names them, both
ways.

## Clipboard

- The clipboard bridge of the window shells (`surface::clipboard`, an
  internal X client) runs with the host's clipboard as its pasteboard
  (`socket_clipboard.rs`): CLIPBOARD and the native clipboard in step, as
  UTF-8 text. PRIMARY is not bridged.
- Either side sends the whole text in a sealed memfd, `size` bytes from its
  start (at most 16 MiB); size 0 and no memfd means no text. The host sends
  its clipboard at start and on every change; the server sends an X
  client's text once the bridge converted it.
- The core thread records the host's text and bumps a change count; the
  bridge polls it (every 250 ms) and sends on a descriptor of the socket of
  its own (a packet is sent whole, so the threads never interleave). The
  host's echo of the text the bridge sent last is no change: owning
  CLIPBOARD for it would take the selection from its X client.

## Keyboard layout and scale

- The host sends its XKB layout, variant and options at start and whenever
  its keymap changes; the core applies them as `setxkbmap` would (rules and
  model kept), so running clients get the new keymap.
- The hello and screen changed carry the host's scale in thousandths, with
  the screen in X pixels (the host's own pixels times the scale). The core
  is told it once at start and on every change, and gives it to X clients
  as a settings daemon does (`xsettings.rs`): an XSETTINGS manager (owner
  of `_XSETTINGS_S0`: `Xft/DPI`, `Gdk/WindowScalingFactor`,
  `Gdk/UnscaledDPI`), `Xft.dpi` in `RESOURCE_MANAGER`, and screen
  millimetres of the same DPI.
- GTK's integer window scale is the first one published and stays: GTK
  resizes its windows to keep their size in its own units when it changes.
  Later scales change the DPI only, which running clients follow with no
  resize.

## Frames

- One memfd per top-level, sealed against resizing, holding two images of
  `height * stride` bytes (`SLOTS`). A new backing (size, stride or depth
  changed) gets a new generation; frames the host still holds in the old one
  are kept as stale until released.
- `submit_cpu` copies the frame into a free slot and sends its slot and
  damage. The host's release of that slot is its delivery: it answers
  `Delivered`, `Ready` and `Released` (the bytes back to the presenter)
  together.
- `Ready` is sent with `SetupDone` (window ready) and with every release,
  so the presenter only ever submits with a slot free.

## Input

- Keys arrive as evdev codes and become X keycodes (`+ 8`); a press of a
  key already down is the host's autorepeat and dropped (X repeats on its
  own). Buttons arrive as evdev codes. Wheel steps become buttons 4-7, the
  fractional remainder kept.
- Pointer positions are local to a top-level (`RootlessInput`), so the core
  maps them with the window's own position.
- The keyboard and pointer are announced once, from the first `service`.

## Not done

- Vulkan surfaces on the host's windows (`HandoffKind::VulkanSurface`):
  frames are CPU copies until the host's window system has a Vulkan WSI.
- Shapes (`Reshaped`), PRIMARY, non-text clipboard data and icons.
- Cursors larger than one packet (64 KiB) are dropped with a warning.
