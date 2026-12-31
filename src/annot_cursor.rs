//! 描く道具のカーソル: 線の道具はペン先の点 (描く線の色と太さ)、面の道具は中抜きの十字。
//! どちらも白と黒の縁を持ち、明るい画像でも暗い画像でも見える。ほかのカーソルは Windows 標準のまま。

use std::cell::Cell;

use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyCursor, HCURSOR, IDC_CROSS, LoadCursorW, SetCursor,
};
use windows::core::w;

/// 点の直径の上限 (画面の px)。これより太い線は、線より小さい点になる。
const MAX_DOT: u32 = 240;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Drawn {
    /// `d` は直径 (画面の px)、`alpha` は中の塗りの不透明度。
    Dot {
        d: u32,
        rgb: u32,
        alpha: f32,
    },
    Cross,
}

thread_local! {
    /// 今のカーソルと、作ったときの形と倍率。
    static NOW: Cell<Option<(Drawn, f32, HCURSOR)>> = const { Cell::new(None) };
}

/// 自作のカーソルに替える。`s` は DPI の倍率。作れなければ標準の十字。
pub fn set(shape: Drawn, s: f32) {
    let u = s * pointer_scale();
    let old = NOW.with(Cell::get);
    if let Some((_, _, c)) = old.filter(|o| o.0 == shape && o.1 == u) {
        unsafe { SetCursor(Some(c)) };
        return;
    }
    let (size, bits) = pixels(shape, u);
    let hot = size / 2;
    match crate::mark::icon_from(size, &bits, Some((hot, hot))) {
        Ok(icon) => {
            let c = HCURSOR(icon.0);
            unsafe { SetCursor(Some(c)) };
            NOW.with(|n| n.set(Some((shape, u, c))));
            // 使っている間は消せないので、替えた後に消す。
            if let Some((_, _, c)) = old {
                let _ = unsafe { DestroyCursor(c) };
            }
        }
        Err(e) => {
            eprintln!("cursor: {e}");
            unsafe { SetCursor(LoadCursorW(None, IDC_CROSS).ok()) };
        }
    }
}

/// Windows の設定の「マウス ポインターのサイズ」(既定 32 を 1 とする)。標準のカーソルと揃えて大きくする。
fn pointer_scale() -> f32 {
    let mut value = 32u32;
    let mut size = size_of::<u32>() as u32;
    let _ = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Control Panel\Cursors"),
            w!("CursorBaseSize"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    value.clamp(32, 256) as f32 / 32.0
}

/// (辺, 画素)。画素は BGRA、straight alpha。辺は奇数で、中央の画素が描く位置。
fn pixels(shape: Drawn, u: f32) -> (u32, Vec<u8>) {
    let half = match shape {
        Drawn::Dot { d, .. } => dot_radius(d, u) + 2.5 * u,
        Drawn::Cross => 12.0 * u,
    }
    .ceil() as i32
        + 1;
    let size = (half * 2 + 1) as u32;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in -half..=half {
        for x in -half..=half {
            let (rgb, a) = match shape {
                Drawn::Dot { d, rgb, alpha } => dot(
                    ((x * x + y * y) as f32).sqrt(),
                    dot_radius(d, u),
                    u,
                    rgb,
                    alpha,
                ),
                Drawn::Cross => cross(x.abs(), y.abs(), u),
            };
            let ch = |shift: u32| (rgb >> shift) as u8;
            out.extend([ch(0), ch(8), ch(16), (a * 255.0).round() as u8]);
        }
    }
    (size, out)
}

/// 細い線でも見失わないよう、直径は 4 (100% の px) より小さくしない。
fn dot_radius(d: u32, u: f32) -> f32 {
    (d.min(MAX_DOT) as f32).max(4.0 * u) / 2.0
}

/// 中心から `dist` の画素: 中は線の色、外に白 1.5、その外に黒 1。
fn dot(dist: f32, r: f32, u: f32, rgb: u32, alpha: f32) -> (u32, f32) {
    let cover = |r: f32| (r - dist + 0.5).clamp(0.0, 1.0);
    let (core, white) = (cover(r), cover(r + 1.5 * u));
    let ch = |shift: u32| {
        let c = ((rgb >> shift) & 0xFF) as f32;
        let ring = 255.0 * white;
        ((ring + (c - ring) * core).round() as u32) << shift
    };
    (
        ch(16) | ch(8) | ch(0),
        cover(r + 2.5 * u) * (1.0 + (alpha - 1.0) * core),
    )
}

/// 中心から (x, y) 離れた画素: 黒い腕 (中心から 4〜11、太さ 1) と、白の縁 1。中心は空ける。
fn cross(x: i32, y: i32, u: f32) -> (u32, f32) {
    let at = |v: f32| (v * u).round() as i32;
    let (across, along) = (x.min(y), x.max(y));
    // 中央の画素に揃うよう、太さは奇数 (半分を整数で持つ)。
    let (half, rim) = ((u / 2.0) as i32, at(1.0));
    let arm = |g: i32| across <= half + g && along >= at(4.0) - g && along <= at(11.0) + g;
    if arm(0) {
        (0x000000, 1.0)
    } else if arm(rim) {
        (0xFFFFFF, 1.0)
    } else {
        (0, 0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 中央の画素が描く位置: 点は線の色と太さを出し、十字は中央を隠さない。どちらも白と黒の縁を持つ。
    #[test]
    fn cursors_show_the_drawing_point() {
        let at = |(size, bits): &(u32, Vec<u8>), dx: u32| {
            let i = ((size / 2 * size + size / 2 + dx) * 4) as usize;
            [bits[i], bits[i + 1], bits[i + 2], bits[i + 3]]
        };
        let (white, black) = ([255, 255, 255, 255], [0, 0, 0, 255]);
        let red = |d, alpha| {
            let rgb = 0xE8382F;
            pixels(Drawn::Dot { d, rgb, alpha }, 2.0)
        };
        let p = red(20, 1.0);
        assert_eq!(at(&p, 0), [0x2F, 0x38, 0xE8, 255]);
        assert_eq!(at(&p, 9), [0x2F, 0x38, 0xE8, 255]);
        assert_eq!(at(&p, 12), white);
        assert_eq!(at(&p, 14), black);
        // 蛍光ペンは下の画像が透ける。
        assert_eq!(at(&red(20, 0.4), 0)[3], 102);
        // 細すぎる線と太すぎる線は、点の大きさを止める。
        assert_eq!(red(1, 1.0).0, red(8, 1.0).0);
        assert_eq!(red(9999, 1.0).0, red(MAX_DOT, 1.0).0);

        for u in [1.0, 1.25, 1.5, 2.0] {
            let p = pixels(Drawn::Cross, u);
            assert_eq!(at(&p, 0)[3], 0, "{u}");
            assert_eq!(at(&p, (7.0 * u) as u32), black, "{u}");
            assert_eq!(at(&p, (11.0 * u).round() as u32 + 1), white, "{u}");
        }
    }
}
