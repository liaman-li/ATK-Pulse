// SPDX-License-Identifier: GPL-3.0-or-later
//! Match Qt's logical font sizing before per-monitor scaling.
use super::{view::px, wide};
use std::io;
use windows_sys::Win32::Graphics::Gdi::*;

pub(super) const fn pt(points: i32) -> i32 {
    (points * 96 + 36) / 72
}

#[derive(Default)]
pub(super) struct Fonts {
    pub brand: HFONT,
    pub heading: HFONT,
    pub nav: HFONT,
    pub nav_active: HFONT,
    pub body: HFONT,
    pub control: HFONT,
    pub primary: HFONT,
    pub muted: HFONT,
    pub tooltip: HFONT,
    pub refresh: HFONT,
    pub axis: HFONT,
    pub empty: HFONT,
}
impl Fonts {
    pub fn new(dpi: u32) -> io::Result<Self> {
        let create = |face: &str, size, weight, quality: u8| unsafe {
            CreateFontW(
                -px(size, dpi),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                quality as u32,
                0,
                wide(face).as_ptr(),
            )
        };
        let ui = |size, weight| create("Microsoft YaHei UI", size, weight, ANTIALIASED_QUALITY);
        let fonts = Self {
            brand: ui(16, 700),
            heading: ui(14, 700),
            nav: ui(pt(10), 600),
            nav_active: ui(pt(10), 700),
            body: ui(12, 400),
            control: ui(12, 600),
            primary: ui(12, 700),
            muted: ui(11, 400),
            refresh: ui(11, 700),
            axis: create("Segoe UI", pt(8), 400, ANTIALIASED_QUALITY),
            tooltip: create(
                "Microsoft YaHei UI",
                12,
                400,
                CLEARTYPE_NATURAL_QUALITY as u8,
            ),
            empty: ui(pt(10), 400),
        };
        if fonts.handles().iter().any(|h| h.is_null()) {
            return Err(io::Error::last_os_error());
        }
        Ok(fonts)
    }
    fn handles(&self) -> [HFONT; 12] {
        [
            self.brand,
            self.heading,
            self.nav,
            self.nav_active,
            self.body,
            self.control,
            self.primary,
            self.muted,
            self.tooltip,
            self.refresh,
            self.axis,
            self.empty,
        ]
    }
}
impl Drop for Fonts {
    fn drop(&mut self) {
        for h in self.handles() {
            if !h.is_null() {
                unsafe {
                    DeleteObject(h);
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn logical_sizes_match_reference() {
        assert_eq!([8, 9, 10, 11, 34].map(pt), [11, 12, 13, 15, 45]);
        for dpi in [96, 120, 144, 192] {
            let f = Fonts::new(dpi).unwrap();
            for (handle, size, weight, face) in [
                (f.axis, 11, 400, "Segoe UI"),
                (f.nav, 13, 600, "Microsoft YaHei UI"),
                (f.heading, 14, 700, "Microsoft YaHei UI"),
                (f.tooltip, 12, 400, "Microsoft YaHei UI"),
                (f.control, 12, 600, "Microsoft YaHei UI"),
            ] {
                let mut desc = LOGFONTW::default();
                let bytes = std::mem::size_of::<LOGFONTW>() as i32;
                assert_eq!(
                    unsafe { GetObjectW(handle, bytes, (&mut desc as *mut LOGFONTW).cast()) },
                    bytes
                );
                assert_eq!(desc.lfHeight, -px(size, dpi));
                assert_eq!(desc.lfWeight, weight);
                if handle == f.tooltip {
                    assert_eq!(desc.lfQuality, CLEARTYPE_NATURAL_QUALITY as u8);
                }
                assert!(desc.lfFaceName.starts_with(&wide(face)));
            }
        }
    }
}
