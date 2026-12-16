// SPDX-License-Identifier: GPL-3.0-or-later
use std::{
    io,
    mem::{size_of, zeroed},
    ptr::null_mut,
};

use windows_sys::Win32::{Foundation::*, Graphics::Gdi::*};

use super::wide;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Key {
    pub percent: Option<i32>,
    pub stale: bool,
    pub light: bool,
    pub hovered: bool,
    pub unlocked: bool,
    pub dpi: u32,
    pub height: i32,
    pub low_threshold: i32,
}

pub(super) struct Raster {
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u8>,
}

type Color = [u8; 4];

#[derive(Debug, PartialEq, Eq)]
struct Style {
    text: Color,
    outline: Color,
    fill: Color,
    wheel: Color,
}

fn style(percent: Option<i32>, stale: bool, light: bool, threshold: i32) -> Style {
    let dim = stale || percent.is_none();
    let low = !dim && percent.is_some_and(|p| p <= threshold.clamp(1, 99));
    let (text, outline, fill) = match (light, dim, low) {
        (true, true, _) => (
            [134, 126, 150, 166],
            [134, 126, 150, 166],
            [134, 126, 150, 150],
        ),
        (false, true, _) => (
            [154, 147, 168, 166],
            [154, 147, 168, 166],
            [154, 147, 168, 150],
        ),
        (true, false, true) => ([196, 85, 69, 255], [30, 30, 36, 255], [214, 104, 83, 235]),
        (false, false, true) => (
            [242, 139, 118, 255],
            [243, 244, 246, 255],
            [214, 104, 83, 235],
        ),
        (true, false, false) => ([30, 30, 36, 255], [30, 30, 36, 255], [124, 100, 184, 224]),
        (false, false, false) => (
            [243, 244, 246, 255],
            [243, 244, 246, 255],
            [166, 142, 230, 235],
        ),
    };
    let wheel = if percent.is_some_and(|p| p >= 75) {
        let alpha = if dim { 200 } else { 255 };
        if light {
            [255, 255, 255, alpha]
        } else {
            [30, 30, 36, alpha]
        }
    } else {
        outline
    };
    Style {
        text,
        outline,
        fill,
        wheel,
    }
}

#[derive(Clone, Copy)]
struct Shape {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

impl Shape {
    fn inset(self, amount: f32) -> Self {
        Self {
            x: self.x + amount,
            y: self.y + amount,
            width: self.width - 2.0 * amount,
            height: self.height - 2.0 * amount,
        }
    }

    fn contains(self, x: f32, y: f32, radius: f32) -> bool {
        if self.width <= 0.0 || self.height <= 0.0 {
            return false;
        }
        let r = radius.max(0.0).min(self.width.min(self.height) / 2.0);
        let dx = ((x - (self.x + self.width / 2.0)).abs() - self.width / 2.0 + r).max(0.0);
        let dy = ((y - (self.y + self.height / 2.0)).abs() - self.height / 2.0 + r).max(0.0);
        dx * dx + dy * dy <= r * r
    }

    fn on_outline(self, x: f32, y: f32, radius: f32, stroke: f32) -> bool {
        let half = stroke / 2.0;
        self.inset(-half).contains(x, y, radius + half)
            && !self.inset(half).contains(x, y, radius - half)
    }

    fn guide_dash(self, x: f32, y: f32, scale: f32) -> bool {
        let dx = x - self.x;
        let dy = y - self.y;
        let distance = if dy.min(self.height - dy) <= dx.min(self.width - dx) {
            dx
        } else {
            dy
        };
        distance.rem_euclid(5.0 * scale) < 3.0 * scale
    }
}

fn composite(pixel: &mut [u8], color: Color, coverage: u8) {
    let [r, g, b, a] = color;
    let alpha = (u16::from(a) * u16::from(coverage) + 127) / 255;
    let term = 255 - alpha;
    for (value, source) in pixel.iter_mut().zip([b, g, r, 255]) {
        *value = ((u16::from(source) * alpha + u16::from(*value) * term + 127) / 255) as u8;
    }
}

fn paint(raster: &mut Raster, bounds: Shape, color: Color, inside: impl Fn(f32, f32) -> bool) {
    let x0 = (bounds.x.floor() as i32).max(0);
    let y0 = (bounds.y.floor() as i32).max(0);
    let x1 = ((bounds.x + bounds.width).ceil() as i32).min(raster.width);
    let y1 = ((bounds.y + bounds.height).ceil() as i32).min(raster.height);
    for y in y0..y1 {
        for x in x0..x1 {
            let mut samples = 0;
            for sy in [0.125, 0.375, 0.625, 0.875] {
                for sx in [0.125, 0.375, 0.625, 0.875] {
                    samples += u16::from(inside(x as f32 + sx, y as f32 + sy));
                }
            }
            if samples != 0 {
                let i = ((y * raster.width + x) * 4) as usize;
                composite(
                    &mut raster.pixels[i..i + 4],
                    color,
                    ((samples * 255 + 8) / 16) as u8,
                );
            }
        }
    }
}

fn draw_hint(raster: &mut Raster, key: Key, scale: f32) {
    if !key.unlocked && !key.hovered {
        return;
    }
    let frame = Shape {
        x: 0.0,
        y: 0.0,
        width: raster.width as f32,
        height: raster.height as f32,
    };
    let (color, border, inset) = if key.unlocked {
        let (fill, dash) = if key.light {
            (
                [124, 100, 184, if key.hovered { 18 } else { 10 }],
                [110, 90, 168, 145],
            )
        } else {
            (
                [166, 142, 230, if key.hovered { 28 } else { 14 }],
                [184, 166, 238, 165],
            )
        };
        (fill, dash, 1.5)
    } else if key.light {
        ([0, 0, 0, 14], [0, 0, 0, 12], 2.0)
    } else {
        ([255, 255, 255, 20], [255, 255, 255, 18], 2.0)
    };
    let rect = frame.inset((inset * scale).round());
    let radius = 5.5 * scale;
    paint(raster, rect, color, |x, y| rect.contains(x, y, radius));
    paint(raster, rect.inset(-scale / 2.0), border, |x, y| {
        rect.on_outline(x, y, radius, scale) && (!key.unlocked || rect.guide_dash(x, y, scale))
    });
}

fn draw_mouse(raster: &mut Raster, body: Shape, scale: f32, percent: Option<i32>, style: &Style) {
    let radius = body.width * 0.46;
    let stroke = 1.35 * scale;
    let gap = stroke / 2.0 + scale;
    let inner = body.inset(gap);
    if let Some(percent) = percent.filter(|&p| p > 0) {
        let height = (inner.height * percent as f32 / 100.0)
            .max(2.0 * scale)
            .min(inner.height);
        let fill = Shape {
            y: inner.y + inner.height - height,
            height,
            ..inner
        };
        paint(raster, fill, style.fill, |x, y| {
            inner.contains(x, y, (radius - gap).max(1.5))
                && fill.contains(x, y, (1.2 * scale).min(height * 0.35))
        });
    }
    paint(raster, body.inset(-stroke / 2.0), style.outline, |x, y| {
        body.on_outline(x, y, radius, stroke)
    });
    let wheel = Shape {
        x: body.x + (body.width - stroke) / 2.0,
        y: body.y + body.height * 0.21 - stroke / 2.0,
        width: stroke,
        height: body.height * 0.18 + stroke,
    };
    paint(raster, wheel, style.wheel, |x, y| {
        wheel.contains(x, y, stroke / 2.0)
    });
}

struct Font {
    dc: HDC,
    font: HFONT,
    previous: HGDIOBJ,
}

impl Font {
    fn new(pixels: i32, face: &str) -> io::Result<Self> {
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return Err(io::Error::last_os_error());
            }
            let font = CreateFontW(
                -pixels,
                0,
                0,
                0,
                FW_NORMAL as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                CLEARTYPE_NATURAL_QUALITY as u32,
                DEFAULT_PITCH as u32,
                wide(face).as_ptr(),
            );
            if font.is_null() {
                let error = io::Error::last_os_error();
                DeleteDC(dc);
                return Err(error);
            }
            let previous = SelectObject(dc, font);
            if previous.is_null() {
                let error = io::Error::last_os_error();
                DeleteObject(font);
                DeleteDC(dc);
                return Err(error);
            }
            Ok(Self { dc, font, previous })
        }
    }

    fn width(&self, text: &[u16]) -> io::Result<i32> {
        let mut size = SIZE::default();
        let ok =
            unsafe { GetTextExtentPoint32W(self.dc, text.as_ptr(), text.len() as i32, &mut size) };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(size.cx)
        }
    }

    fn draw(
        &self,
        raster: &mut Raster,
        text: &mut [u16],
        mut rect: RECT,
        align: u32,
        color: Color,
    ) -> io::Result<()> {
        let mut info: BITMAPINFO = unsafe { zeroed() };
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = raster.width;
        info.bmiHeader.biHeight = -raster.height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bits = null_mut();
        unsafe {
            let bitmap = CreateDIBSection(self.dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                let error = io::Error::last_os_error();
                if !bitmap.is_null() {
                    DeleteObject(bitmap);
                }
                return Err(error);
            }
            let old_bitmap = SelectObject(self.dc, bitmap);
            if old_bitmap.is_null() {
                let error = io::Error::last_os_error();
                DeleteObject(bitmap);
                return Err(error);
            }
            let len = raster.pixels.len();
            bits.cast::<u8>().write_bytes(0, len);
            SetBkMode(self.dc, TRANSPARENT as i32);
            SetTextColor(self.dc, 0x00ff_ffff);
            let written = DrawTextW(
                self.dc,
                text.as_mut_ptr(),
                text.len() as i32,
                &mut rect,
                align | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            let error = (written == 0).then(io::Error::last_os_error);
            GdiFlush();
            if error.is_none() {
                let mask = std::slice::from_raw_parts(bits.cast::<u8>(), len);
                for (pixel, mask) in raster.pixels.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
                    composite(
                        pixel,
                        color,
                        ((mask[0] as u16 + 2 * mask[1] as u16 + mask[2] as u16) / 4) as u8,
                    );
                }
            }
            SelectObject(self.dc, old_bitmap);
            DeleteObject(bitmap);
            error.map_or(Ok(()), Err)
        }
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.previous);
            DeleteObject(self.font);
            DeleteDC(self.dc);
        }
    }
}

pub(super) fn render(key: Key) -> io::Result<Raster> {
    if !(1..=512).contains(&key.height) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid badge height",
        ));
    }
    let scale = key.dpi.clamp(96, 768) as f32 / 96.0;
    let percent = key.percent.map(|p| p.clamp(0, 100));
    let label = percent.map_or_else(|| "--%".to_owned(), |p| format!("{p}%"));
    let mut text: Vec<u16> = label.encode_utf16().collect();
    let font = Font::new(
        (13.5 * scale).round_ties_even().max(11.) as i32,
        "Segoe UI Semibold",
    )?;
    let text_width = font.width(&text)?.max(font.width(&[56, 56, 37])?);
    let pad = (8.0 * scale).round();
    let spacing = (5.5 * scale).round();
    let icon_w = 11.5 * scale;
    let icon_h = 17.5 * scale;
    let text_x = pad + icon_w + spacing;
    let width = ((text_x + pad).round() as i32 + text_width).max(46);
    let base = if key.light {
        [0, 0, 0, 1]
    } else {
        [1, 1, 1, 1]
    };
    let mut raster = Raster {
        width,
        height: key.height,
        pixels: base.repeat((width * key.height) as usize),
    };
    let style = style(percent, key.stale, key.light, key.low_threshold);

    draw_hint(&mut raster, key, scale);
    draw_mouse(
        &mut raster,
        Shape {
            x: pad,
            y: (key.height as f32 - icon_h) / 2.0,
            width: icon_w,
            height: icon_h,
        },
        scale,
        percent,
        &style,
    );
    font.draw(
        &mut raster,
        &mut text,
        RECT {
            left: text_x.floor() as i32,
            top: 0,
            right: width - pad as i32 + 1,
            bottom: key.height,
        },
        DT_RIGHT,
        style.text,
    )?;
    Ok(raster)
}

pub(super) fn render_tip(text: &str, dpi: u32, max_width: i32) -> io::Result<Raster> {
    let dpi = dpi.clamp(96, 768);
    let p = |x| super::view::px(x, dpi);
    let font = Font::new(p(12), "Microsoft YaHei UI")?;
    let mut lines = Vec::new();
    let pad = p(6);
    let limit = (max_width - 2 * pad).max(1);
    let mut longest = 0;
    for line in text.lines() {
        let units: Vec<u16> = line.encode_utf16().collect();
        let width = font.width(&units)?;
        if width <= limit {
            longest = longest.max(width);
            lines.push(units);
            continue;
        }
        let mut current = Vec::new();
        for ch in line.chars() {
            let n = current.len();
            current.extend_from_slice(ch.encode_utf16(&mut [0; 2]));
            if n > 0 && font.width(&current)? > limit {
                let tail = current.split_off(n);
                longest = longest.max(font.width(&current)?);
                lines.push(current);
                current = tail;
            }
        }
        longest = longest.max(font.width(&current)?);
        lines.push(current);
    }
    let width = longest + 2 * pad;
    let line_h = p(16);
    let height = lines.len() as i32 * line_h + 2 * p(2);
    let mut image = Raster {
        width,
        height,
        pixels: vec![0; (width * height * 4) as usize],
    };
    let box_rect = Shape {
        x: 0.,
        y: 0.,
        width: width as f32,
        height: height as f32,
    };
    let radius = p(4) as f32;
    paint(&mut image, box_rect, [196, 196, 196, 255], |x, y| {
        box_rect.contains(x, y, radius)
    });
    let inner = box_rect.inset(1.);
    paint(&mut image, inner, [243, 243, 243, 255], |x, y| {
        inner.contains(x, y, radius - 1.)
    });
    for (i, line) in lines.iter_mut().enumerate() {
        if line.is_empty() {
            continue;
        }
        let top = p(2) + i as i32 * line_h;
        font.draw(
            &mut image,
            line,
            RECT {
                left: pad,
                right: width - 1,
                top,
                bottom: top + line_h,
            },
            DT_LEFT,
            [0, 0, 0, 255],
        )?;
    }
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Key {
        Key {
            percent: Some(42),
            stale: false,
            light: true,
            hovered: false,
            unlocked: false,
            dpi: 96,
            height: 34,
            low_threshold: 20,
        }
    }

    #[test]
    fn idle_stale_and_drag_keep_the_entire_badge_clickable() -> io::Result<()> {
        for light in [true, false] {
            for (stale, hovered, unlocked) in [
                (false, false, false),
                (true, false, false),
                (false, true, false),
                (true, true, true),
            ] {
                let key = Key {
                    percent: if stale { None } else { Some(42) },
                    stale,
                    light,
                    hovered,
                    unlocked,
                    ..base()
                };
                let image = render(key)?;
                assert_eq!(
                    image.pixels.len(),
                    (image.width * image.height * 4) as usize
                );
                assert_eq!(image.pixels[3], 1);
                assert!(image.pixels.chunks_exact(4).all(|pixel| {
                    pixel[3] > 0 && pixel[..3].iter().all(|&channel| channel <= pixel[3])
                }));
                assert!(image.pixels.chunks_exact(4).any(|pixel| pixel[3] > 80));
                if hovered || unlocked {
                    let upper_center_alpha = ((image.width * 4 + image.width / 2) * 4 + 3) as usize;
                    assert!(image.pixels[upper_center_alpha] > 1);
                }
                assert!(
                    image
                        .pixels
                        .chunks_exact(4)
                        .enumerate()
                        .any(|(index, pixel)| {
                            index % (image.width as usize) > image.width as usize / 2
                                && pixel[3] > 80
                        })
                );
            }
        }
        Ok(())
    }

    #[test]
    fn percentage_allows_100_and_grows_for_high_dpi() -> io::Result<()> {
        let size = |percent, dpi, height| {
            render(Key {
                percent: Some(percent),
                dpi,
                height,
                ..base()
            })
        };
        assert_eq!(size(9, 96, 34)?.width, size(99, 96, 34)?.width);
        let full = size(100, 96, 34)?;
        assert!(full.width > size(99, 96, 34)?.width);
        assert!(size(100, 144, 48)?.width > full.width);
        assert_eq!(size(100, 144, 48)?.height, 48);
        Ok(())
    }

    #[test]
    fn wheel_has_contrast_and_low_color_applies_only_to_fresh_values() {
        for light in [true, false] {
            assert_eq!(
                style(Some(74), false, light, 20).wheel,
                style(Some(74), false, light, 20).outline
            );
            assert_ne!(
                style(Some(75), false, light, 20).wheel,
                style(Some(75), false, light, 20).outline
            );
            assert_eq!(style(Some(20), false, light, 20).fill, [214, 104, 83, 235]);
            assert_ne!(style(Some(21), false, light, 20).fill, [214, 104, 83, 235]);
            assert_ne!(style(Some(20), true, light, 20).fill, [214, 104, 83, 235]);
        }
        assert_ne!(
            style(Some(82), false, true, 20),
            style(Some(82), false, false, 20)
        );
    }
}
