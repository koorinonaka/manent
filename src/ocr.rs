//! 絵の文字の読み取り (t261222-fcad)。Windows に入っている OCR (`Windows.Media.Ocr`) を使う。
//! 読む前に 2 倍に拡大し、返った語を箱の位置から画面の行に組み直す。
//! 数値の出どころは KNOWLEDGE.md「Windows の OCR」。

use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICImagingFactory,
    WICBitmapInterpolationModeCubic,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::core::Result;

use crate::capture::Image;

/// 読み取りの結果。
pub enum Outcome {
    /// 上から下の行の順の文字 (改行は `\r\n`)。空ではない。
    Text(String),
    NoText,
    /// Windows に認識の言語が 1 つも無い。
    NoLanguage,
    Failed(windows::core::Error),
}

/// `image` の文字を全部読む。4K で 2 秒前後かかるので、UI スレッドでは呼ばない
/// (呼んだスレッドの COM を MTA で初期化し、非同期の処理を待つ)。
pub fn read(image: Image) -> Outcome {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let t0 = std::time::Instant::now();
    let (w, h) = (image.w, image.h);
    let out = recognize(image).unwrap_or_else(Outcome::Failed);
    // 読んだ文字はログに書かない。
    let what = match &out {
        Outcome::Text(t) => format!("{} chars", t.chars().count()),
        Outcome::NoText => "no text".into(),
        Outcome::NoLanguage => "no language".into(),
        Outcome::Failed(e) => format!("failed: {e}"),
    };
    eprintln!("ocr: {w}x{h} in {} ms, {what}", t0.elapsed().as_millis());
    out
}

fn recognize(image: Image) -> Result<Outcome> {
    let Some(engine) = engine()? else {
        return Ok(Outcome::NoLanguage);
    };
    let (w, h) = scaled((image.w, image.h), OcrEngine::MaxImageDimension()?);
    let writer = DataWriter::new()?;
    writer.WriteBytes(&resize(image, w, h)?)?;
    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
        &writer.DetachBuffer()?,
        BitmapPixelFormat::Bgra8,
        w as i32,
        h as i32,
    )?;
    let mut lines = Vec::new();
    for line in engine.RecognizeAsync(&bitmap)?.join()?.Lines()? {
        let mut words = Vec::new();
        for word in line.Words()? {
            let r = word.BoundingRect()?;
            words.push(Word {
                text: word.Text()?.to_string(),
                x: r.X,
                y: r.Y,
                w: r.Width,
                h: r.Height,
            });
        }
        lines.push(words);
    }
    let text = rows(lines);
    Ok(if text.is_empty() {
        Outcome::NoText
    } else {
        Outcome::Text(text)
    })
}

/// ユーザーの表示言語のエンジン。作れなければ、入っている認識の言語の先頭。1 つも無ければ `None`。
fn engine() -> Result<Option<OcrEngine>> {
    // 対応する言語が無いとき、WinRT は null を返し、windows-rs はそれを `Err` にする。
    if let Ok(engine) = OcrEngine::TryCreateFromUserProfileLanguages() {
        return Ok(Some(engine));
    }
    let languages = OcrEngine::AvailableRecognizerLanguages()?;
    if languages.Size()? == 0 {
        return Ok(None);
    }
    OcrEngine::TryCreateFromLanguage(&languages.GetAt(0)?).map(Some)
}

/// 読むときの大きさ: 2 倍。長辺が `max` を超えるなら、`max` に収まる倍率 (元が超えていれば縮む)。
fn scaled((w, h): (u32, u32), max: u32) -> (u32, u32) {
    let k = (f64::from(max) / f64::from(w.max(h))).min(2.0);
    let side = |v: u32| ((f64::from(v) * k).round() as u32).clamp(1, max);
    (side(w), side(h))
}

/// WIC の Cubic で `w` × `h` にした画素 (BGRA)。
fn resize(image: Image, w: u32, h: u32) -> Result<Vec<u8>> {
    unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let source = wic.CreateBitmapFromMemory(
            image.w,
            image.h,
            &GUID_WICPixelFormat32bppBGRA,
            image.w * 4,
            &image.bgra,
        )?;
        // WIC が写しを持ったので、拡大の前に手放す。
        drop(image);
        let scaler = wic.CreateBitmapScaler()?;
        scaler.Initialize(&source, w, h, WICBitmapInterpolationModeCubic)?;
        let mut out = vec![0; w as usize * h as usize * 4];
        scaler.CopyPixels(std::ptr::null(), w * 4, &mut out)?;
        Ok(out)
    }
}

/// 語とその箱。和字は 1 字が 1 語になる。
struct Word {
    text: String,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

/// OCR の行 1 つ (`words`) とその上端・下端。
struct Line {
    top: f32,
    bottom: f32,
    words: Vec<Word>,
}

impl Line {
    fn center(&self) -> f32 {
        (self.top + self.bottom) / 2.0
    }

    /// 画面の同じ行か: 互いの縦の中心が相手の上下の間に入る。
    fn beside(&self, other: &Line) -> bool {
        (other.top..=other.bottom).contains(&self.center())
            && (self.top..=self.bottom).contains(&other.center())
    }
}

/// OCR の行を画面の行に組み直し、改行でつなぐ。OCR の行は画面の順ではなく (表は列ごとに来る)、
/// 離れた語は別の行になっているため。
fn rows(lines: Vec<Vec<Word>>) -> String {
    let mut lines: Vec<Line> = lines
        .into_iter()
        .filter(|words| !words.is_empty())
        .map(|words| Line {
            top: words.iter().map(|w| w.y).fold(f32::MAX, f32::min),
            bottom: words.iter().map(|w| w.y + w.h).fold(f32::MIN, f32::max),
            words,
        })
        .collect();
    lines.sort_by(|a, b| a.center().total_cmp(&b.center()));
    let mut rows: Vec<Vec<Line>> = Vec::new();
    for line in lines {
        match rows
            .iter_mut()
            .find(|row| row.iter().any(|l| l.beside(&line)))
        {
            Some(row) => row.push(line),
            None => rows.push(vec![line]),
        }
    }
    let rows: Vec<String> = rows.into_iter().map(join).collect();
    rows.join("\r\n")
}

/// 1 行の語を左からつなぐ。隙間が行の高さに比べて広い所だけに空白を入れる。
fn join(row: Vec<Line>) -> String {
    let height = row.iter().map(|l| l.bottom - l.top).fold(0.0, f32::max);
    let mut words: Vec<Word> = row.into_iter().flat_map(|l| l.words).collect();
    words.sort_by(|a, b| a.x.total_cmp(&b.x));
    let mut out = String::new();
    let mut right = 0.0;
    for w in words {
        if let (Some(a), Some(b)) = (out.chars().last(), w.text.chars().next()) {
            // 和字どうしは字の間が広い。2 つの係数は 11 枚の画像で決めた。
            let k = if is_wide(a) && is_wide(b) { 0.7 } else { 0.2 };
            if w.x - right > height * k {
                out.push(' ');
            }
        }
        out.push_str(&w.text);
        right = w.x + w.w;
    }
    out
}

/// 和字 (漢字・かな・全角の記号) か。
fn is_wide(c: char) -> bool {
    matches!(c, '\u{3000}'..='\u{30FF}' | '\u{3400}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}' | '\u{FF00}'..='\u{FFEF}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_follow_the_screen_and_keep_only_real_gaps() {
        // 1 語 = (文字, x, y, 幅)。高さは 20。
        type W = (&'static str, f32, f32, f32);
        let cases: [(&str, &[&[W]], &str); 7] = [
            ("empty", &[], ""),
            (
                "a table that comes column by column",
                &[
                    &[("Name", 0.0, 0.0, 40.0)],
                    &[("Rust", 0.0, 40.0, 40.0)],
                    &[("Size", 200.0, 3.0, 40.0)],
                    &[("12", 200.0, 38.0, 20.0)],
                ],
                "Name Size\r\nRust 12",
            ),
            (
                "touching kanji",
                &[&[("設", 0.0, 0.0, 19.0), ("定", 23.0, 0.0, 19.0)]],
                "設定",
            ),
            (
                "kanji far apart",
                &[
                    &[("保", 0.0, 0.0, 19.0), ("存", 21.0, 0.0, 19.0)],
                    &[("閉", 60.0, 0.0, 19.0)],
                ],
                "保存 閉",
            ),
            (
                "English words",
                &[&[("Read", 0.0, 0.0, 40.0), ("text", 46.0, 0.0, 35.0)]],
                "Read text",
            ),
            (
                "kanji beside Latin: the narrower gap counts",
                &[&[
                    ("を", 0.0, 0.0, 19.0),
                    ("PNG", 24.0, 0.0, 40.0),
                    ("で", 66.0, 0.0, 19.0),
                ]],
                "を PNGで",
            ),
            (
                "rows closer than a line stay apart",
                &[&[("b", 0.0, 22.0, 9.0)], &[("a", 0.0, 0.0, 9.0)]],
                "a\r\nb",
            ),
        ];
        for (what, lines, want) in cases {
            let lines = lines
                .iter()
                .map(|line| {
                    line.iter()
                        .map(|&(text, x, y, w)| Word {
                            text: text.into(),
                            x,
                            y,
                            w,
                            h: 20.0,
                        })
                        .collect()
                })
                .collect();
            assert_eq!(rows(lines), want, "{what}");
        }
    }

    #[test]
    fn images_are_read_at_double_size_within_the_limit() {
        for (size, want) in [
            ((640, 360), (1280, 720)),
            ((5000, 100), (10000, 200)),
            ((5001, 100), (10000, 200)),
            ((100, 9999), (100, 10000)),
            ((10000, 2), (10000, 2)),
            ((16384, 1), (10000, 1)),
            ((1, 1), (2, 2)),
        ] {
            assert_eq!(scaled(size, 10000), want, "{size:?}");
        }
    }
}
