//! Значок в трее: тот же чип со шкалой, что и у программы, но без подложки и с толстыми линиями —
//! в 16 точках видно каждую. Чип красится в цвет профиля, шкала показывает загрузку.
//! Вместо него можно показывать температуру цифрами.

use windows_sys::Win32::UI::WindowsAndMessaging::HICON;

use crate::win::wide;

/// Цвета профилей: голубой, зелёный, янтарный, коралловый.
pub const ACCENTS: [u32; 4] = [0x38BDF8, 0x34D399, 0xFBBF24, 0xF87171];
const GREY: u32 = 0x8D9AAC;
const HOT: u32 = 0xF87171;
const GREEN: u32 = 0x34D399;
const BODY: u32 = 0x121417;
const TRACK: u32 = 0x4B5563;
const WHITE: u32 = 0xF8FAFC;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Look {
    /// Цвет профиля (None — профиль не выбран или драйвер молчит), загрузка в пятых долях, упёрлись ли в нагрев.
    Chip {
        accent: Option<u8>,
        level: u8,
        hot: bool,
    },
    Digits {
        temp: u32,
        hot: bool,
        light_taskbar: bool,
    },
}

pub fn make(look: Look, size: i32) -> HICON {
    let s = size.clamp(8, 256);
    to_icon(&pixels(look, s), s)
}

/// ARGB, строки сверху вниз.
pub fn pixels(look: Look, s: i32) -> Vec<u32> {
    match look {
        Look::Chip { accent, level, hot } => chip(accent, level, hot, s as usize),
        Look::Digits {
            temp,
            hot,
            light_taskbar,
        } => digits(temp, hot, light_taskbar, s),
    }
}

/// Рисуем в клетке 16×16, как видит глаз на обычном экране; расстояния до линий дают гладкие края
/// в любом размере.
fn chip(accent: Option<u8>, level: u8, hot: bool, s: usize) -> Vec<u32> {
    let k = 16.0 / s as f32;
    let color = accent.map_or(GREY, |a| ACCENTS[a.min(3) as usize]);
    let value = if hot { HOT } else { GREEN };
    let fill = f32::from(level.min(5)) / 5.0;
    let mut out = Vec::with_capacity(s * s);
    for y in 0..s {
        for x in 0..s {
            let (px, py) = ((x as f32 + 0.5) * k, (y as f32 + 0.5) * k);
            let (dx, dy) = ((px - 8.0).abs(), (py - 8.0).abs());
            // край линии размываем ровно на одну точку экрана
            let ink = |d: f32| (0.5 - d / k).clamp(0.0, 1.0);
            let mut c = Layer::default();
            // ножки: по три с каждой стороны, а в мелком значке по две, иначе сливаются
            let (a, b) = (dx.max(dy), dx.min(dy));
            let pin = if s >= 24 {
                b.min((b - 3.5).abs())
            } else {
                (b - 2.5).abs()
            };
            c.over(color, ink((pin - 0.5).max((a - 7.0).abs() - 1.0)));
            // корпус со скруглением
            let q = |half: f32, r: f32| {
                let (ex, ey) = ((dx - half + r).max(0.0), (dy - half + r).max(0.0));
                (ex * ex + ey * ey).sqrt() + (dx - half + r).max(dy - half + r).min(0.0) - r
            };
            c.over(color, ink(q(6.5, 2.0)));
            c.over(BODY, ink(q(5.0, 0.8)));
            // шкала: дуга 240° от левого низа через верх
            let (cx, cy) = (px - 8.0, py - 8.6);
            let r = (cx * cx + cy * cy).sqrt();
            let turn = (cx.atan2(-cy).to_degrees() + 120.0) / 240.0;
            let arc = ink((r - 3.3).abs() - 0.75);
            if (0.0..=1.0).contains(&turn) {
                c.over(
                    if turn <= fill && accent.is_some() {
                        value
                    } else {
                        TRACK
                    },
                    arc,
                );
            }
            // стрелка
            let at = (fill * 240.0 - 120.0).to_radians();
            let (nx, ny) = (at.sin(), -at.cos());
            let along = (cx * nx + cy * ny).clamp(0.0, 2.4);
            let d = ((cx - nx * along).powi(2) + (cy - ny * along).powi(2)).sqrt();
            c.over(WHITE, ink(d - 0.6));
            out.push(c.argb());
        }
    }
    out
}

#[derive(Default)]
struct Layer {
    rgb: [f32; 3],
    a: f32,
}

impl Layer {
    fn over(&mut self, color: u32, a: f32) {
        let out = a + self.a * (1.0 - a);
        if out <= 0.0 {
            return;
        }
        for (i, v) in self.rgb.iter_mut().enumerate() {
            let c = (color >> (16 - 8 * i) & 0xFF) as f32;
            *v = (c * a + *v * self.a * (1.0 - a)) / out;
        }
        self.a = out;
    }
    fn argb(&self) -> u32 {
        let b = |v: f32| v.round().clamp(0.0, 255.0) as u32;
        b(self.a * 255.0) << 24 | b(self.rgb[0]) << 16 | b(self.rgb[1]) << 8 | b(self.rgb[2])
    }
}

fn digits(temp: u32, hot: bool, light_taskbar: bool, s: i32) -> Vec<u32> {
    let ink = match (hot, light_taskbar) {
        (true, false) => HOT,
        (true, true) => 0xC42B1C,
        (false, false) => 0xFFFFFF,
        (false, true) => 0x1B1B1B,
    };
    let text = temp.min(199).to_string();
    coverage(&text, s)
        .iter()
        .map(|c| ((c * 255.0).round() as u32) << 24 | ink)
        .collect()
}

/// Число самым крупным шрифтом, который влезает: покрытие 0..1 на точку.
fn coverage(text: &str, s: i32) -> Vec<f32> {
    use windows_sys::Win32::Foundation::{RECT, SIZE};
    use windows_sys::Win32::Graphics::Gdi::*;
    let (w, face) = (wide(text), wide("Segoe UI"));
    // SAFETY: DC, шрифт и картинку создаём и удаляем здесь; точки читаем после GdiFlush
    unsafe {
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        let mut bits = std::ptr::null_mut();
        let bmp = CreateDIBSection(
            dc,
            &bitmap_info(s),
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        if bits.is_null() {
            DeleteDC(dc);
            return vec![0.0; (s * s) as usize];
        }
        let old_bmp = SelectObject(dc, bmp);
        let mut h = s + s / 6;
        let font = loop {
            let font = CreateFontW(
                -h,
                0,
                0,
                0,
                700,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                ANTIALIASED_QUALITY as u32,
                0,
                face.as_ptr(),
            );
            let old = SelectObject(dc, font);
            let mut size = SIZE { cx: 0, cy: 0 };
            GetTextExtentPoint32W(dc, w.as_ptr(), w.len() as i32 - 1, &mut size);
            SelectObject(dc, old);
            if size.cx <= s + 1 || h <= 6 {
                break font;
            }
            DeleteObject(font);
            h -= 1;
        };
        let old_font = SelectObject(dc, font);
        SetTextColor(dc, 0xFFFFFF);
        SetBkMode(dc, TRANSPARENT as i32);
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: s,
            bottom: s,
        };
        DrawTextW(
            dc,
            w.as_ptr(),
            w.len() as i32 - 1,
            &mut rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOCLIP,
        );
        GdiFlush();
        let px = std::slice::from_raw_parts(bits as *const u32, (s * s) as usize);
        let out = px.iter().map(|p| (p >> 8 & 0xFF) as f32 / 255.0).collect();
        SelectObject(dc, old_font);
        DeleteObject(font);
        SelectObject(dc, old_bmp);
        DeleteObject(bmp);
        DeleteDC(dc);
        out
    }
}

fn bitmap_info(s: i32) -> windows_sys::Win32::Graphics::Gdi::BITMAPINFO {
    use windows_sys::Win32::Graphics::Gdi::{BITMAPINFO, BITMAPINFOHEADER};
    // SAFETY: структура из чисел, нули допустимы
    let mut bi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    (bi.bmiHeader.biWidth, bi.bmiHeader.biHeight) = (s, -s);
    (bi.bmiHeader.biPlanes, bi.bmiHeader.biBitCount) = (1, 32);
    bi
}

fn to_icon(px: &[u32], s: i32) -> HICON {
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, ICONINFO};
    // SAFETY: картинки создаём, копируем точки и удаляем: значок держит свои копии
    unsafe {
        let mut bits = std::ptr::null_mut();
        let color = CreateDIBSection(
            std::ptr::null_mut(),
            &bitmap_info(s),
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        if bits.is_null() {
            return std::ptr::null_mut();
        }
        std::ptr::copy_nonoverlapping(px.as_ptr(), bits.cast::<u32>(), px.len());
        let mask_bits = vec![0u8; ((s + 15) / 16 * 2 * s) as usize];
        let mask = CreateBitmap(s, s, 1, 1, mask_bits.as_ptr().cast());
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        });
        DeleteObject(color);
        DeleteObject(mask);
        icon
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(px: &[u32], s: i32, x: i32, y: i32) -> u32 {
        px[(y * s + x) as usize]
    }

    #[test]
    fn chip_keeps_its_parts_at_16() {
        let px = pixels(
            Look::Chip {
                accent: Some(0),
                level: 2,
                hot: false,
            },
            16,
        );
        assert_eq!(at(&px, 16, 0, 0) >> 24, 0, "угол прозрачный");
        let edge = at(&px, 16, 2, 8);
        assert!(
            edge >> 24 > 200 && edge & 0xFF > 0xC0,
            "корпус голубой: {edge:08x}"
        );
        assert!(
            at(&px, 16, 5, 0) >> 24 > 100 && at(&px, 16, 10, 0) >> 24 > 100,
            "ножки"
        );
        assert!(at(&px, 16, 8, 0) >> 24 < 60, "между ножками просвет");
    }

    #[test]
    fn digits_are_drawn() {
        for t in [7, 52, 100] {
            let px = pixels(
                Look::Digits {
                    temp: t,
                    hot: false,
                    light_taskbar: false,
                },
                16,
            );
            assert!(px.iter().filter(|p| *p >> 24 > 128).count() > 10, "{t}");
        }
    }

    /// Посмотреть глазами: `cargo test dump_icons -- --ignored` → target/icons.ppm.
    #[test]
    #[ignore]
    fn dump_icons() {
        let chip = |accent, level, hot| Look::Chip { accent, level, hot };
        let looks = [
            chip(Some(0), 1, false),
            chip(Some(1), 3, false),
            chip(Some(2), 5, false),
            chip(Some(2), 5, true),
            chip(None, 0, false),
            Look::Digits {
                temp: 52,
                hot: false,
                light_taskbar: false,
            },
            Look::Digits {
                temp: 95,
                hot: true,
                light_taskbar: false,
            },
        ];
        let sizes = [16, 20, 24, 32, 48];
        let (cell, zoom) = (56usize, 4usize);
        let (w, h) = (cell * looks.len() * zoom, cell * sizes.len() * zoom);
        let mut img = vec![0u8; w * h * 3];
        for (row, s) in sizes.into_iter().enumerate() {
            for (col, look) in looks.into_iter().enumerate() {
                let px = pixels(look, s);
                for y in 0..cell * zoom {
                    for x in 0..cell * zoom {
                        let (ix, iy) = ((x / zoom) as i32 - 4, (y / zoom) as i32 - 4);
                        let p = if ix >= 0 && iy >= 0 && ix < s && iy < s {
                            at(&px, s, ix, iy)
                        } else {
                            0
                        };
                        let a = (p >> 24) as f32 / 255.0;
                        let o = ((row * cell * zoom + y) * w + col * cell * zoom + x) * 3;
                        for k in 0..3 {
                            let c = (p >> (16 - 8 * k) & 0xFF) as f32;
                            img[o + k] = (c * a + 32.0 * (1.0 - a)) as u8;
                        }
                    }
                }
            }
        }
        let mut f = format!("P6 {w} {h} 255\n").into_bytes();
        f.extend(img);
        std::fs::write(concat!(env!("CARGO_MANIFEST_DIR"), "/target/icons.ppm"), f).unwrap();
    }
}
