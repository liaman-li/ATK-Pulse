// SPDX-License-Identifier: GPL-3.0-or-later
//! One off-screen bitmap. Only an unchanged, passive dashboard can be replayed.
//! Its pixels are compressed in RAM when the Direct2D surface is released.
use super::{HEIGHT, HistoryView, Point, Snapshot, View, WIDTH, px};
use crate::{estimate::Time, trend};
use std::{
    ffi::c_void,
    mem::size_of,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{Graphics::Gdi::*, Storage::Compression::*};

#[derive(PartialEq, Eq)]
pub(super) struct Key {
    size: (i32, i32),
    dpi: u32,
    selection: HistoryView,
    indicator: (bool, i32),
    status: String,
    snapshot: Snapshot,
    age: String,
    utc_offset: i32,
    range: std::ops::Range<usize>,
}

impl Key {
    // refresh_display discards the frame on any reading, history or configuration
    // update. Check time-dependent content separately, including a rolling cutoff.
    pub(super) fn current(
        view: &View,
        size: (i32, i32),
        s: &Snapshot,
        rows: &[Point],
        indicator: (bool, i32),
        now: Time,
    ) -> Option<Self> {
        let dpi = view.dpi.get();
        if !view.is_home()
            || size != (px(WIDTH, dpi), px(HEIGHT, dpi))
            || view.pressed.get().is_some()
            || view.key_focus.get().is_some()
            || view.refresh_busy.get().is_some()
            || view.receiver.borrow().is_some()
            || !view.warnings.borrow().is_empty()
            || view.legacy_only.get()
            || view.over_button()
            || crate::overview::overview_chart::HoverMap::coordinates(view.cursor.get(), dpi)
                .is_some()
            || s.status == "protocol_pending_capture"
        {
            return None;
        }
        let selection = view.home_selection();
        let cycle = s.cycle_start.or_else(|| rows.first().map(|p| p.at));
        Some(Self {
            size,
            dpi,
            selection,
            indicator,
            status: view.status.borrow().clone(),
            snapshot: s.clone(),
            age: super::home::reading_age(s, now),
            utc_offset: now.offset().local_minus_utc(),
            range: trend::sample_range(rows, selection.period, now, cycle),
        })
    }
}

pub(super) struct Bitmap {
    pub(super) handle: HBITMAP,
    bits: *mut c_void,
    len: usize,
}
impl Drop for Bitmap {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.handle);
        }
    }
}
impl Bitmap {
    pub(super) fn new((width, height): (i32, i32)) -> Option<Self> {
        if !(1..=8192).contains(&width) || !(1..=8192).contains(&height) {
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = null_mut();
        let handle = unsafe {
            CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0)
        };
        if handle.is_null() {
            return None;
        }
        let bitmap = Self {
            handle,
            bits,
            len: width as usize * height as usize * 4,
        };
        (!bits.is_null()).then_some(bitmap)
    }
    fn pack(&self) -> Option<Box<[u8]>> {
        // Drop unusually large frames instead of adding unbounded work at hide time.
        if self.len > 16 * 1024 * 1024 {
            return None;
        }
        let mut output = vec![0u8; 1024 * 1024];
        let mut len = 0;
        unsafe {
            let mut codec = null_mut();
            if GdiFlush() == 0
                || CreateCompressor(COMPRESS_ALGORITHM_XPRESS, null(), &mut codec) == 0
            {
                return None;
            }
            // Top-down 32-bit DIBs have no row padding. The bitmap is deselected
            // and stays alive through this synchronous read of its pixel storage.
            let ok = Compress(
                codec,
                self.bits,
                self.len,
                output.as_mut_ptr().cast(),
                output.len(),
                &mut len,
            );
            CloseCompressor(codec);
            if ok == 0 {
                return None;
            }
        }
        output.truncate(len);
        Some(output.into_boxed_slice())
    }
    fn unpack(&mut self, bytes: &[u8]) -> bool {
        unsafe {
            let mut codec = null_mut();
            if CreateDecompressor(COMPRESS_ALGORITHM_XPRESS, null(), &mut codec) == 0 {
                return false;
            }
            let mut len = 0;
            let ok = Decompress(
                codec,
                bytes.as_ptr().cast(),
                bytes.len(),
                self.bits,
                self.len,
                &mut len,
            );
            CloseDecompressor(codec);
            ok != 0 && len == self.len
        }
    }
}

pub(super) enum Frame {
    Visible(Key, Bitmap),
    Hidden(Key, Box<[u8]>),
}
impl Frame {
    pub(super) fn hide(self) -> Option<Self> {
        match self {
            Self::Visible(key, bitmap) => bitmap.pack().map(|bytes| Self::Hidden(key, bytes)),
            hidden => Some(hidden),
        }
    }
    pub(super) fn restore(self, current: &Key) -> Option<Bitmap> {
        match self {
            Self::Visible(key, bitmap) if key == *current => Some(bitmap),
            Self::Hidden(key, bytes) if key == *current => {
                let mut bitmap = Bitmap::new(key.size)?;
                bitmap.unpack(&bytes).then_some(bitmap)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::observe::demo_history;
    use chrono::TimeDelta;
    use windows_sys::Win32::{System::LibraryLoader::GetModuleHandleW, UI::WindowsAndMessaging::*};

    fn with_view(f: impl FnOnce(&View, windows_sys::Win32::Foundation::HWND)) {
        unsafe {
            let instance = GetModuleHandleW(null());
            let hwnd = CreateWindowExW(
                0,
                windows_sys::core::w!("STATIC"),
                null(),
                WS_POPUP,
                0,
                0,
                WIDTH,
                HEIGHT,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            assert!(!hwnd.is_null());
            let view = View::new(hwnd, instance, 96).unwrap();
            f(&view, hwnd);
            DestroyWindow(hwnd);
        }
    }

    #[test]
    fn passive_frame_expires_on_time_range_interaction_and_page_changes() {
        with_view(|view, hwnd| {
            let (mut rows, frames) = demo_history();
            let mut s = frames[2].snapshot.clone();
            let now = chrono::Local::now().fixed_offset();
            s.last_read_at = Some(now);
            rows[0].at = now - TimeDelta::days(1);
            let key = |t| Key::current(view, (WIDTH, HEIGHT), &s, &rows, (false, 20), t);
            let first = key(now).unwrap();
            assert!(first.range.start == 0);
            let later = key(now + TimeDelta::seconds(1)).unwrap();
            assert!(later.range.start == 1 && later != first);
            assert!(later.age != key(now + TimeDelta::minutes(1)).unwrap().age);
            assert!(Key::current(view, (WIDTH - 1, HEIGHT), &s, &rows, (false, 20), now).is_none());
            view.cursor.set(Some((500, 300)));
            assert!(key(now).is_none());
            view.cursor.set(None);
            view.select(hwnd, super::super::VOLTAGE_TREND);
            assert!(key(now).unwrap() != first);
            view.select(hwnd, super::super::HISTORY);
            assert!(key(now).is_none());
        });
    }

    #[test]
    fn hidden_frame_is_lossless_and_rejects_changed_readings() {
        with_view(|view, hwnd| unsafe {
            let (rows, frames) = demo_history();
            let mut s = frames[2].snapshot.clone();
            s.last_read_at = Some(chrono::Local::now().fixed_offset());
            let out = Bitmap::new((WIDTH, HEIGHT)).unwrap();
            let dc = CreateCompatibleDC(null_mut());
            let old = SelectObject(dc, out.handle);
            assert!(!old.is_null());
            let paint = |s: &Snapshot| {
                view.paint(hwnd, dc, s, &rows, (false, 20), None);
                GdiFlush();
                std::slice::from_raw_parts(out.bits.cast::<u8>(), out.len).to_vec()
            };
            let first = paint(&s);
            assert!(first.iter().any(|&b| b != 0));
            for _ in 0..3 {
                view.hide_surface();
                assert!(matches!(*view.frame.borrow(), Some(Frame::Hidden(..))));
                assert!(paint(&s) == first);
            }
            view.hide_surface();
            s.display_percent = Some(3);
            assert!(paint(&s) != first);
            view.hide_surface();
            view.scale(hwnd, 120).unwrap();
            assert!(view.frame.borrow().is_none());
            SelectObject(dc, old);
            DeleteDC(dc);
        });
    }

    #[test]
    fn invalid_or_oversized_frame_is_not_reused() {
        assert!(Bitmap::new((0, 1)).is_none());
        assert!(Bitmap::new((i32::MAX, 1)).is_none());
        let mut small = Bitmap::new((32, 32)).unwrap();
        let large = Bitmap::new((64, 64)).unwrap();
        assert!(!small.unpack(&large.pack().unwrap()));
        assert!(!small.unpack(&[0; 8]));
    }
}
