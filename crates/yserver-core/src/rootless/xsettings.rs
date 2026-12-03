//! The host's screen scale for X clients, as a desktop's settings daemon
//! gives it (`xsettingsd`, GNOME's `gsd-xsettings`): an XSETTINGS manager
//! (`Xft/DPI`, `Gdk/WindowScalingFactor`, `Gdk/UnscaledDPI`) that GTK and
//! others follow while they run, `Xft.dpi` in `RESOURCE_MANAGER` for what
//! reads resources at startup (Xft, Qt, Xlib programs), and screen
//! millimetres that give the same DPI to what computes it from RandR.
//!
//! The root is in X pixels, the host's pixels times its scale, so clients
//! drawing at this DPI match the host's own windows. GTK's integer window
//! scale is the one first published and does not change after: GTK resizes
//! its windows to keep their size in its own units when it changes (a
//! window would double, and outgrow the screen, going from 150% to 200%).
//! Later scales change the DPI only, which GTK follows without a resize.
//! The manager window
//! owns `_XSETTINGS_S0` from before the first client and never gives it up,
//! so no `MANAGER` announcement is needed.

use yserver_protocol::x11::AtomId;

use crate::{
    backend::Backend,
    core_loop::process_request::{apply_set_selection_owner, change_property_as_server},
    properties::PropertyFormat,
    resources::{ROOT_WINDOW, ROOTLESS_XSETTINGS_WINDOW, SERVER_OWNER},
    server::ServerState,
};
use yserver_protocol::x11::SequenceNumber;

/// `STRING`, the type of `RESOURCE_MANAGER`.
const XA_STRING: u32 = 31;

/// What a scale tells X clients.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScaleSettings {
    /// Dots per inch: 96 times the scale.
    pub dpi: u32,
    /// GTK's integer window scale: the scale rounded down, at least 1
    /// (the first one published, see the module's documentation).
    pub window_scale: u32,
    /// The DPI left for text once the window scale is applied (GTK's
    /// `Gdk/UnscaledDPI`), times 1024.
    pub unscaled_dpi_1024: u32,
}

impl ScaleSettings {
    /// For a scale in thousandths (1500 for 150%); below 1 counts as 1.
    #[must_use]
    pub fn for_scale(scale_milli: u32) -> Self {
        Self::with_window_scale(scale_milli, scale_milli.max(1000) / 1000)
    }

    /// For a scale with GTK's window scale already chosen (at least 1).
    #[must_use]
    pub fn with_window_scale(scale_milli: u32, window_scale: u32) -> Self {
        let milli = scale_milli.max(1000);
        let dpi = (96 * milli + 500) / 1000;
        let window_scale = window_scale.max(1);
        let unscaled_dpi_1024 = (96 * 1024 * milli / window_scale + 500) / 1000;
        Self {
            dpi,
            window_scale,
            unscaled_dpi_1024,
        }
    }
}

/// The `_XSETTINGS_SETTINGS` value: little-endian, three integer settings,
/// each changed at `serial`.
#[must_use]
pub fn encode_settings(settings: ScaleSettings, serial: u32) -> Vec<u8> {
    let entries: [(&str, u32); 3] = [
        ("Gdk/UnscaledDPI", settings.unscaled_dpi_1024),
        ("Gdk/WindowScalingFactor", settings.window_scale),
        ("Xft/DPI", settings.dpi * 1024),
    ];
    let mut out = vec![0u8, 0, 0, 0]; // LSBFirst, 3 unused
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&u32::try_from(entries.len()).unwrap_or(0).to_le_bytes());
    for (name, value) in entries {
        out.push(0); // XSettingsTypeInteger
        out.push(0);
        out.extend_from_slice(&u16::try_from(name.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend_from_slice(&serial.to_le_bytes()); // last-change-serial
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

/// `RESOURCE_MANAGER` with its `Xft.dpi` line set to `dpi` and every other
/// line kept (what `xrdb` loaded).
#[must_use]
pub fn with_xft_dpi(resources: &str, dpi: u32) -> String {
    let mut out: String = resources
        .lines()
        .filter(|line| !line.trim_start().starts_with("Xft.dpi:"))
        .map(|line| format!("{line}\n"))
        .collect();
    out.push_str(&format!("Xft.dpi:\t{dpi}\n"));
    out
}

/// Give X clients the host's scale (thousandths).
pub fn set_scale(state: &mut ServerState, backend: &mut dyn Backend, scale_milli: u32) {
    let first = ScaleSettings::for_scale(scale_milli).window_scale;
    let window_scale = state.rootless.as_mut().map_or(first, |r| {
        if r.xsettings_window_scale == 0 {
            r.xsettings_window_scale = first;
        }
        r.xsettings_window_scale
    });
    let settings = ScaleSettings::with_window_scale(scale_milli, window_scale);

    // The manager window and its selection.
    if state.resources.window(ROOTLESS_XSETTINGS_WINDOW).is_none() {
        super::wm::create_input_only_as_server(state, ROOTLESS_XSETTINGS_WINDOW);
    }
    let selection = state.atoms.intern("_XSETTINGS_S0", false);
    if state.selections.get(&selection).map(|s| s.window) != Some(ROOTLESS_XSETTINGS_WINDOW) {
        apply_set_selection_owner(
            state,
            SERVER_OWNER,
            SequenceNumber(0),
            ROOTLESS_XSETTINGS_WINDOW,
            selection,
            0,
        );
    }

    let serial = state.rootless.as_mut().map_or(0, |r| {
        r.xsettings_serial = r.xsettings_serial.wrapping_add(1);
        r.xsettings_serial
    });
    let settings_atom = state.atoms.intern("_XSETTINGS_SETTINGS", false);
    change_property_as_server(
        state,
        backend,
        ROOTLESS_XSETTINGS_WINDOW,
        settings_atom,
        settings_atom,
        PropertyFormat::F8,
        encode_settings(settings, serial),
    );

    let resource_manager = state.atoms.intern("RESOURCE_MANAGER", false);
    let current = state
        .resources
        .window_property(ROOT_WINDOW, resource_manager)
        .map(|p| String::from_utf8_lossy(&p.data).into_owned())
        .unwrap_or_default();
    change_property_as_server(
        state,
        backend,
        ROOT_WINDOW,
        resource_manager,
        AtomId(XA_STRING),
        PropertyFormat::F8,
        with_xft_dpi(&current, settings.dpi).into_bytes(),
    );

    // Millimetres of the same DPI for what computes it from the screen.
    let (width, height) = (state.randr.screen_width, state.randr.screen_height);
    state.randr.width_mm = (u32::from(width) * 254 / (settings.dpi * 10)).max(1);
    state.randr.height_mm = (u32::from(height) * 254 / (settings.dpi * 10)).max(1);
    log::info!(
        "rootless: scale {scale_milli}/1000: {} dpi, window scale {}",
        settings.dpi,
        settings.window_scale
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_give_gtk_and_xft_values() {
        assert_eq!(
            ScaleSettings::for_scale(1000),
            ScaleSettings {
                dpi: 96,
                window_scale: 1,
                unscaled_dpi_1024: 96 * 1024
            }
        );
        // 150%: no integer window scale; all of it as DPI.
        assert_eq!(
            ScaleSettings::for_scale(1500),
            ScaleSettings {
                dpi: 144,
                window_scale: 1,
                unscaled_dpi_1024: 144 * 1024
            }
        );
        // 200%: window scale 2, text at 96 within it.
        assert_eq!(
            ScaleSettings::for_scale(2000),
            ScaleSettings {
                dpi: 192,
                window_scale: 2,
                unscaled_dpi_1024: 96 * 1024
            }
        );
        assert_eq!(ScaleSettings::for_scale(0).dpi, 96);
    }

    #[test]
    fn a_kept_window_scale_leaves_the_rest_to_the_dpi() {
        // started at 100%, now 200%: text at 192 within window scale 1
        assert_eq!(
            ScaleSettings::with_window_scale(2000, 1),
            ScaleSettings {
                dpi: 192,
                window_scale: 1,
                unscaled_dpi_1024: 192 * 1024
            }
        );
        // started at 200%, now 100%: text at 48 within window scale 2
        assert_eq!(
            ScaleSettings::with_window_scale(1000, 2).unscaled_dpi_1024,
            48 * 1024
        );
    }

    #[test]
    fn settings_are_encoded_as_the_spec_says() {
        let bytes = encode_settings(ScaleSettings::for_scale(2000), 7);
        assert_eq!(&bytes[..4], &[0, 0, 0, 0]);
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 7);
        assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()), 3);
        // first: type 0, name length 15, "Gdk/UnscaledDPI" + 1 pad
        assert_eq!(bytes[12], 0);
        assert_eq!(u16::from_le_bytes([bytes[14], bytes[15]]), 15);
        assert_eq!(&bytes[16..31], b"Gdk/UnscaledDPI");
        assert_eq!(u32::from_le_bytes(bytes[32..36].try_into().unwrap()), 7);
        assert_eq!(
            u32::from_le_bytes(bytes[36..40].try_into().unwrap()),
            96 * 1024
        );
        assert_eq!(bytes.len() % 4, 0);
        assert!(bytes.windows(7).any(|w| w == b"Xft/DPI"));
    }

    #[test]
    fn xft_dpi_replaces_its_line_and_keeps_the_others() {
        assert_eq!(with_xft_dpi("", 144), "Xft.dpi:\t144\n");
        assert_eq!(
            with_xft_dpi("Xft.dpi:\t96\nXTerm*faceName:\tMono\n", 192),
            "XTerm*faceName:\tMono\nXft.dpi:\t192\n"
        );
    }
}
