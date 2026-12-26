//! 凍結スナップショット: 全モニタを Windows.Graphics.Capture で 1 フレームずつ取り、GPU の texture のまま持つ。
//! 選んだ矩形の切り出し (`crop`) もここで、その矩形だけを CPU の BGRA に読み戻す。座標は仮想画面の物理 px。

use std::cell::RefCell;
use std::time::{Duration, Instant};

use windows::Foundation::Metadata::ApiInformation;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{BOOL, Interface, Result, h};

use crate::ui::gfx;

/// 物理 px の画像 (BGRA、α=255)。
#[derive(Clone)]
pub struct Image {
    pub w: u32,
    pub h: u32,
    pub bgra: Vec<u8>,
}

/// 1 モニタの凍結画像。`rect` は仮想画面の物理 px。`texture` は `gfx()` の device 上の
/// `w`×`h` の BGRA (`D3D11_BIND_SHADER_RESOURCE`)。α は不定 (`crop` が 255 にする)。
pub struct Shot {
    pub monitor: HMONITOR,
    pub rect: RECT,
    pub w: u32,
    pub h: u32,
    pub texture: ID3D11Texture2D,
}

pub fn monitors() -> Vec<(HMONITOR, RECT, RECT)> {
    unsafe extern "system" fn each(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let list = unsafe { &mut *(data.0 as *mut Vec<(HMONITOR, RECT, RECT)>) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(m, &mut info) }.as_bool() {
            list.push((m, info.rcMonitor, info.rcWork));
        }
        true.into()
    }
    let mut list: Vec<(HMONITOR, RECT, RECT)> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&raw mut list as isize));
    }
    list
}

thread_local! {
    /// モニタごとの `GraphicsCaptureItem`。どのプロセスもモニタの item を持っていないと、`CreateForMonitor` は
    /// 1 回約 45 ms 掛かる (持っていれば約 3 ms、t261207-fdee) ので、凍結をまたいで持ち回す。
    /// item だけでは撮らず、黄色い枠も出ない。今の `monitors()` に無いモニタの物は次の `freeze` で落ち、
    /// 構成が変わったら `forget_items` で全部捨てる。
    static ITEMS: RefCell<Vec<(isize, GraphicsCaptureItem)>> = const { RefCell::new(Vec::new()) };
}

/// 持ち回している item を全部捨てる (モニタの構成が変わったとき)。
pub fn forget_items() {
    ITEMS.with(|i| i.borrow_mut().clear());
}

/// 全モニタを凍結する。セッションを全部始めてから、それぞれの最初のフレームを待つ。
pub fn freeze(cursor: bool) -> Result<Vec<Shot>> {
    crate::insight_scope!("capture_freeze");
    let started = Instant::now();
    let (device, interop, border_api, mons) = {
        crate::insight_scope!("freeze_prologue");
        let (device, interop, border_api) = prologue()?;
        (device, interop, border_api, monitors())
    };
    let mut kept = ITEMS.with(|i| std::mem::take(&mut *i.borrow_mut()));
    let mut items = Vec::new();
    let mut pending = Vec::new();
    for (monitor, rect, _) in mons {
        crate::insight_scope!("freeze_start");
        let key = monitor.0 as isize;
        let new_item = || -> Result<GraphicsCaptureItem> {
            crate::insight_scope!("fz_item");
            unsafe { interop.CreateForMonitor(monitor) }
        };
        // `fz_item` は取得か作成の全体を囲む (再利用でも集計に入り、n = 凍結の回数になる)。
        let (item, reused) = {
            crate::insight_scope!("fz_item");
            match kept.iter().position(|(m, _)| *m == key) {
                Some(i) => (kept.swap_remove(i).1, true),
                None => (unsafe { interop.CreateForMonitor(monitor)? }, false),
            }
        };
        let white = {
            crate::insight_scope!("fz_white");
            sdr_white(monitor)
        };
        let format = pixel_format(white);
        let start = |item: &GraphicsCaptureItem| start(&device, item, format, cursor, border_api);
        let (item, (pool, session)) = match start(&item) {
            Ok(started) => (item, started),
            // 持ち回した item が閉じていたら (モニタが消えた・ドライバが替わった)、作り直して 1 回だけやり直す。
            Err(e) if reused => {
                eprintln!("capture: kept item failed ({e}), recreating");
                let item = new_item()?;
                let started = start(&item)?;
                (item, started)
            }
            Err(e) => return Err(e),
        };
        items.push((key, item));
        pending.push((monitor, rect, white, pool, session));
    }
    ITEMS.with(|i| *i.borrow_mut() = items);
    let mut shots = Vec::new();
    let mut whites = Vec::new();
    for (monitor, rect, white, pool, session) in pending {
        let (texture, w, h) =
            first_frame(&pool, &session, white).inspect_err(|_| forget_items())?;
        whites.push(white);
        shots.push(Shot {
            monitor,
            rect,
            w,
            h,
            texture,
        });
    }
    eprintln!(
        "capture: froze {} monitor(s) in {:.1} ms (SDR white per monitor, None = SDR: {whites:?})",
        shots.len(),
        started.elapsed().as_secs_f64() * 1000.0
    );
    Ok(shots)
}

/// WGC を始める物: WinRT のデバイス、item の作り手、枠線を消す口 (`IsBorderRequired`) の有無。
fn prologue() -> Result<(IDirect3DDevice, IGraphicsCaptureItemInterop, bool)> {
    let g = gfx();
    let device: IDirect3DDevice =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&g.dxgi)? }.cast()?;
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    // 古い Win10 には IsBorderRequired が無い。
    let border_api = ApiInformation::IsPropertyPresent(
        h!("Windows.Graphics.Capture.GraphicsCaptureSession"),
        h!("IsBorderRequired"),
    )
    .unwrap_or(false);
    Ok((device, interop, border_api))
}

/// HDR のモニタを BGRA8 で撮ると、SDR の白 (scRGB で 1 を超える) が切り詰められて白飛びする。
/// fp16 (scRGB) で撮って、`to_sdr_gpu` (失敗したら `to_sdr`) で SDR の白を 1 にそろえる。
pub(crate) fn pixel_format(white: Option<f32>) -> DirectXPixelFormat {
    if white.is_some() {
        DirectXPixelFormat::R16G16B16A16Float
    } else {
        DirectXPixelFormat::B8G8R8A8UIntNormalized
    }
}

/// `item` の撮影を始める (枠 1 つ)。
fn start(
    device: &IDirect3DDevice,
    item: &GraphicsCaptureItem,
    format: DirectXPixelFormat,
    cursor: bool,
    border_api: bool,
) -> Result<(Direct3D11CaptureFramePool, GraphicsCaptureSession)> {
    // 大きさは毎回読む (保持しない)。
    let size = {
        crate::insight_scope!("fz_size");
        item.Size()?
    };
    let pool = {
        crate::insight_scope!("fz_pool");
        Direct3D11CaptureFramePool::CreateFreeThreaded(device, format, 1, size)?
    };
    let session: GraphicsCaptureSession = {
        crate::insight_scope!("fz_session");
        let session: GraphicsCaptureSession = pool.CreateCaptureSession(item)?;
        let _ = session.SetIsCursorCaptureEnabled(cursor);
        if border_api {
            let _ = session.SetIsBorderRequired(false);
        }
        session
    };
    {
        crate::insight_scope!("fz_start");
        session.StartCapture()?;
    }
    Ok((pool, session))
}

/// 最初のフレームを待ち、自前の BGRA8 の texture へ写して閉じる。
fn first_frame(
    pool: &Direct3D11CaptureFramePool,
    session: &GraphicsCaptureSession,
    white: Option<f32>,
) -> Result<(ID3D11Texture2D, u32, u32)> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let frame = loop {
        crate::insight_scope!("freeze_wait_poll");
        if let Ok(f) = pool.TryGetNextFrame() {
            break f;
        }
        if Instant::now() > deadline {
            let _ = session.Close();
            let _ = pool.Close();
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                "capture: no frame within 2 s",
            ));
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    crate::insight_scope!("freeze_read");
    let surface = frame.Surface()?;
    let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
    let source: ID3D11Texture2D = unsafe { access.GetInterface()? };
    // frame pool は `Close` の後に texture を使い回す。自前の texture へ写してから閉じる。
    let copied = match white {
        Some(white) => {
            crate::insight_scope!("capture_to_sdr");
            // 計測専用の強制の口: 実機で CPU の経路 (戻り先) を確かめる (`MANENT_RECORD_HDR_CPU` と同じ)。
            #[cfg(feature = "insight")]
            let forced = std::env::var_os("MANENT_FREEZE_HDR_CPU").is_some();
            #[cfg(not(feature = "insight"))]
            let forced = false;
            let gpu = if forced {
                Err(windows::core::Error::new(
                    windows::Win32::Foundation::E_FAIL,
                    "MANENT_FREEZE_HDR_CPU",
                ))
            } else {
                to_sdr_gpu(&source, white)
            };
            gpu.or_else(|e| {
                eprintln!("capture: hdr gpu failed, using cpu: {e}");
                to_sdr(&source, white)
            })
        }
        None => copy_texture(&source),
    };
    let _ = frame.Close();
    let _ = session.Close();
    let _ = pool.Close();
    copied
}

pub(crate) fn window_item(hwnd: HWND) -> Result<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    unsafe { interop.CreateForWindow(hwnd) }
}

/// 窓 `hwnd` だけを 1 枚撮る (手前に重なった物は写らない)。`rect` はその窓の `frame_bounds`。
/// カーソルは写さない (撮るのは選んだ後なので、写るのはオーバーレイの十字)。
/// 窓の透けた所 (角丸の外、縁の 1 px) は `crop` で黒になる。下の画面を敷くと、手前に重なった物が透ける。
pub fn window(hwnd: HWND, rect: RECT) -> Result<Shot> {
    crate::insight_scope!("capture_window");
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let white = sdr_white(monitor);
    let (device, _, border_api) = prologue()?;
    let item = window_item(hwnd)?;
    let (pool, session) = start(&device, &item, pixel_format(white), false, border_api)?;
    let (texture, w, h) = first_frame(&pool, &session, white)?;
    Ok(Shot {
        monitor,
        rect,
        w,
        h,
        texture,
    })
}

/// モニタが HDR (advanced color) なら、SDR の白の明るさを scRGB の値で返す (1.0 = 80 nit)。
/// SDR なら、またはモニタを DisplayConfig の経路と結び付けられなければ None。
pub(crate) fn sdr_white(monitor: HMONITOR) -> Option<f32> {
    use windows::Win32::Devices::Display::*;
    crate::insight_scope!("sdr_white");
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    unsafe {
        if !GetMonitorInfoW(monitor, &mut info as *mut _ as *mut MONITORINFO).as_bool() {
            return None;
        }
        let (mut np, mut nm) = (0u32, 0u32);
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm)
            .ok()
            .ok()?;
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut np,
            paths.as_mut_ptr(),
            &mut nm,
            modes.as_mut_ptr(),
            None,
        )
        .ok()
        .ok()?;
        for path in &paths[..np as usize] {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0
                || source.viewGdiDeviceName != info.szDevice
            {
                continue;
            }
            let target = |r#type, size| DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type,
                size,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            };
            let mut color = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
                header: target(
                    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
                    size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32,
                ),
                ..Default::default()
            };
            // value の bit 1 が advancedColorEnabled。
            if DisplayConfigGetDeviceInfo(&mut color.header) != 0 || color.Anonymous.value & 2 == 0
            {
                return None;
            }
            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: target(
                    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                ),
                SDRWhiteLevel: 0,
            };
            // SDRWhiteLevel は 1000 が 80 nit (= scRGB の 1.0)。
            let dc = (DisplayConfigGetDeviceInfo(&mut white.header) == 0
                && white.SDRWhiteLevel != 0)
                .then(|| white.SDRWhiteLevel as f32 / 1000.0);
            let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: target(
                    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                ),
                ..Default::default()
            };
            let store = if DisplayConfigGetDeviceInfo(&mut name.header) == 0 {
                monitor_data_store_white(
                    path.targetInfo.id,
                    name.edidManufactureId,
                    name.edidProductCodeId,
                )
                .1
                .map(|v| v as f32 / 1000.0)
            } else {
                None
            };
            // t261207-4ae2: DWM の合成の白は MonitorDataStore の値 (モニタ 1 枚の F23I39 で DisplayConfig は 1.0、合成は 3.5)。
            // DisplayConfig が読めないときも advanced color は有効なので、MonitorDataStore が在ればそれを使う。
            // 値の組が変わったときだけ書く (毎回書くと、stderr がファイルのとき 1 回 1.3 ms かかった)。
            static LOGGED: std::sync::Mutex<Option<(f32, f32)>> = std::sync::Mutex::new(None);
            if let (Some(d), Some(s)) = (dc, store)
                && d != s
                && LOGGED
                    .lock()
                    .map_or(true, |mut l| l.replace((d, s)) != Some((d, s)))
            {
                eprintln!(
                    "capture: sdr_white DisplayConfig {d} MonitorDataStore {s}, using MonitorDataStore"
                );
            }
            return store.or(dc);
        }
        None
    }
}

/// `HKLM\SYSTEM\CurrentControlSet\Control\GraphicsDrivers\MonitorDataStore\<key>` の `SDRWhiteLevel` (1000 = 80 nit)。
/// 戻り値は (作れたキー, 読めた 0 でない値)。devnode は `Enum\DISPLAY\<PnP id>\…UID<target id>` で、1 つに決まらなければ (None, None)。
/// キーの形は F23I39 の VG28UQL1A でしか確かめていない (t261207-937e)。読めなければ呼び手は DisplayConfig の値に戻る。
pub(crate) fn monitor_data_store_white(
    target_id: u32,
    manufacture_id: u16,
    product_id: u16,
) -> (Option<String>, Option<u32>) {
    use windows::Win32::System::Registry::*;
    use windows::core::HSTRING;
    let pnp = pnp_id(manufacture_id, product_id);
    let base = format!(r"SYSTEM\CurrentControlSet\Enum\DISPLAY\{pnp}");
    let suffix = format!("UID{target_id}");
    let mut found = Vec::new();
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(&base),
            None,
            KEY_READ,
            &mut key,
        )
        .is_err()
        {
            return (None, None);
        }
        let mut buf = [0u16; 256];
        for i in 0.. {
            if RegEnumKeyW(key, i, Some(&mut buf)).is_err() {
                break;
            }
            let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
            let child = String::from_utf16_lossy(&buf[..len]);
            if child.to_ascii_uppercase().ends_with(&suffix) {
                found.push(child);
            }
        }
        let _ = RegCloseKey(key);
    }
    let [instance] = found.as_slice() else {
        return (None, None);
    };
    let mut edid = [0u8; 1024];
    let mut size = edid.len() as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(format!(r"{base}\{instance}\Device Parameters")),
            windows::core::w!("EDID"),
            RRF_RT_REG_BINARY,
            None,
            Some(edid.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if read.is_err() {
        return (None, None);
    }
    let Some(name) = monitor_data_store_key(&pnp, &edid[..size as usize]) else {
        return (None, None);
    };
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(format!(
                r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers\MonitorDataStore\{name}"
            )),
            windows::core::w!("SDRWhiteLevel"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    let value = (read.is_ok() && value != 0).then_some(value);
    (Some(name), value)
}

/// `DISPLAYCONFIG_TARGET_DEVICE_NAME` の EDID の ID から PnP id (`AUS28A0`)。
/// 製造者は EDID の 8・9 バイト目 (big endian) を little endian で読んだ値なので、バイトを入れ替えてから 5 ビット × 3 の文字にする。
fn pnp_id(manufacture_id: u16, product_id: u16) -> String {
    let m = manufacture_id.swap_bytes();
    let c = |shift: u16| (b'@' + ((m >> shift) & 0x1F) as u8) as char;
    format!("{}{}{}{product_id:04X}", c(10), c(5), c(0))
}

/// MonitorDataStore のキー: `<PnP id><シリアルの文字列>_<週 hex2>_<年 hex4>_<checksum hex2>`。
/// EDID が 128 バイト未満、またはシリアルの文字列の記述子 (0xFF) が無ければ None。
fn monitor_data_store_key(pnp: &str, edid: &[u8]) -> Option<String> {
    if edid.len() < 128 {
        return None;
    }
    let serial = [54, 72, 90, 108]
        .into_iter()
        .find(|&o| edid[o] == 0 && edid[o + 3] == 0xFF)
        .map(|o| {
            String::from_utf8_lossy(&edid[o + 5..o + 18])
                .trim_matches(|c: char| c == ' ' || c == '\n')
                .to_string()
        })?;
    Some(format!(
        "{pnp}{serial}_{:02X}_{:04X}_{:02X}",
        edid[16],
        1990 + u16::from(edid[17]),
        edid[127]
    ))
}

/// `to_sdr` と同じ変換を GPU で行う (`hdr_gpu::Gpu`、t261204-e327)。全面の読み戻しと送り直しが無い。GPU は待たない。
/// 描き先の `rt` は描画に結ばれたままなので、`copy_texture` で自前の texture へ写して返す。`staging` は `Map` しない。
fn to_sdr_gpu(source: &ID3D11Texture2D, white: f32) -> Result<(ID3D11Texture2D, u32, u32)> {
    let g = Dev::of(source)?;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { source.GetDesc(&mut desc) };
    let gpu = crate::hdr_gpu::Gpu::new(&g.d3d, (desc.Width, desc.Height))?;
    gpu.convert(&g.d3d, &g.d3d_ctx, source, (0, 0), white)?;
    copy_texture(&gpu.rt)
}

/// fp16 (scRGB、線形) の texture を、SDR の白 `white` を 1 とした BGRA8 (sRGB) の texture にする。
/// `copy_texture` と同じ形 (`USAGE_DEFAULT` + `BIND_SHADER_RESOURCE`) で作る。GPU の経路 (`to_sdr_gpu`) が失敗したときの戻り先。
fn to_sdr(source: &ID3D11Texture2D, white: f32) -> Result<(ID3D11Texture2D, u32, u32)> {
    crate::insight_scope!("capture_to_sdr_cpu");
    let g = Dev::of(source)?;
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        source.GetDesc(&mut desc);
        let (w, h) = (desc.Width, desc.Height);
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: desc.Format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging = None;
        g.d3d
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
        let staging = staging.unwrap();
        g.d3d_ctx.CopyResource(&staging, source);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        g.d3d_ctx
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let lut = sdr_lut(white);
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for r in 0..h as usize {
            let src = std::slice::from_raw_parts(
                (mapped.pData as *const u8).add(r * mapped.RowPitch as usize) as *const u16,
                w as usize * 4,
            );
            let dst = &mut bgra[r * w as usize * 4..(r + 1) * w as usize * 4];
            hdr_to_sdr_row(src, dst, &lut);
        }
        g.d3d_ctx.Unmap(&staging, 0);
        let own = D3D11_TEXTURE2D_DESC {
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            ..staging_desc
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: bgra.as_ptr() as *const _,
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut texture = None;
        g.d3d
            .CreateTexture2D(&own, Some(&data), Some(&mut texture))?;
        Ok((texture.unwrap(), w, h))
    }
}

/// fp16 RGBA の 1 行を BGRA8 に変換し、α を 255 にそろえる。
pub(crate) fn hdr_to_sdr_row(src: &[u16], dst: &mut [u8], lut: &[u8]) {
    for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        d[0] = lut[s[2] as usize];
        d[1] = lut[s[1] as usize];
        d[2] = lut[s[0] as usize];
        d[3] = 255;
    }
}

/// fp16 のビット列 → sRGB の 8 bit。SDR の白 `white` を 255 にする。
/// ponytail: 白より明るい所 (HDR の光) は切り詰める。Snipping Tool と同じ。丸めたいならトーンマップを足す。
pub(crate) fn sdr_lut(white: f32) -> Vec<u8> {
    (0..=u16::MAX)
        .map(|bits| {
            let v = (half(bits) / white).clamp(0.0, 1.0); // NaN は clamp を素通りするので下で 0 になる。
            let s = if v <= 0.0031308 {
                v * 12.92
            } else {
                1.055 * v.powf(1.0 / 2.4) - 0.055
            };
            (s * 255.0).round() as u8
        })
        .collect()
}

/// IEEE 754 半精度のビット列を f32 にする。
fn half(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let e = ((bits >> 10) & 0x1f) as i32;
    let m = (bits & 0x3ff) as f32;
    sign * match e {
        0 => m * 2f32.powi(-24),
        31 if m == 0.0 => f32::INFINITY,
        31 => f32::NAN,
        _ => (1.0 + m / 1024.0) * 2f32.powi(e - 15),
    }
}

/// 写した texture を D2D が bitmap にできる形 (`D3D11_USAGE_DEFAULT` + `BIND_SHADER_RESOURCE`) で作る。
/// 表示は GPU のまま描き (`ui::bitmap_from_texture`)、CPU への読み戻しは `crop` が選んだ矩形だけする。
fn copy_texture(source: &ID3D11Texture2D) -> Result<(ID3D11Texture2D, u32, u32)> {
    let g = Dev::of(source)?;
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        source.GetDesc(&mut desc);
        let texture = crate::hdr_gpu::texture(
            &g.d3d,
            (desc.Width, desc.Height),
            desc.Format,
            D3D11_USAGE_DEFAULT,
            D3D11_BIND_SHADER_RESOURCE,
            None,
        )?;
        g.d3d_ctx.CopyResource(&texture, source);
        Ok((texture, desc.Width, desc.Height))
    }
}

/// texture の (`x`, `y`) から `w`×`h` を CPU の BGRA に読み戻す。α はそろえない。
fn read_region(texture: &ID3D11Texture2D, x: u32, y: u32, w: u32, h: u32) -> Result<Image> {
    let g = Dev::of(texture)?;
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        let staging = crate::hdr_gpu::texture(
            &g.d3d,
            (w, h),
            desc.Format,
            D3D11_USAGE_STAGING,
            D3D11_BIND_FLAG(0),
            None,
        )?;
        g.d3d_ctx.CopySubresourceRegion(
            &staging,
            0,
            0,
            0,
            0,
            texture,
            0,
            Some(&D3D11_BOX {
                left: x,
                top: y,
                front: 0,
                right: x + w,
                bottom: y + h,
                back: 1,
            }),
        );
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        {
            crate::insight_scope!("capture_crop_map");
            g.d3d_ctx
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        }
        let row = w as usize * 4;
        let mut bgra = vec![0u8; row * h as usize];
        for r in 0..h as usize {
            let src = std::slice::from_raw_parts(
                (mapped.pData as *const u8).add(r * mapped.RowPitch as usize),
                row,
            );
            bgra[r * row..(r + 1) * row].copy_from_slice(src);
        }
        g.d3d_ctx.Unmap(&staging, 0);
        // デスクトップの α は不定。読み戻した後の合成で不透明にする。
        Ok(Image { w, h, bgra })
    }
}

/// 凍結画像から仮想画面の矩形を切り出す。モニタの無い所は黒。
/// GPU から読み戻すのは、各モニタと矩形の重なりだけ。
pub fn crop(shots: &[Shot], r: RECT) -> Image {
    crate::insight_scope!("capture_crop");
    let mut parts = Vec::new();
    let mut read_failed = false;
    for shot in shots {
        let m = shot.rect;
        // texture の外 (モニタの矩形と大きさが食い違うとき) は読まない。
        let (l, t) = (r.left.max(m.left), r.top.max(m.top));
        let rr = r.right.min(m.right).min(m.left + shot.w as i32);
        let b = r.bottom.min(m.bottom).min(m.top + shot.h as i32);
        if l >= rr || t >= b {
            continue;
        }
        let (x, y) = ((l - m.left) as u32, (t - m.top) as u32);
        match read_region(&shot.texture, x, y, (rr - l) as u32, (b - t) as u32) {
            Ok(image) => parts.push((
                RECT {
                    left: l,
                    top: t,
                    right: rr,
                    bottom: b,
                },
                image,
            )),
            Err(e) => {
                read_failed = true;
                eprintln!("capture: read failed: {e}");
            }
        }
    }
    crate::insight_scope!("capture_crop_compose");
    compose_crop(parts, r, read_failed)
}

fn compose_crop(mut parts: Vec<(RECT, Image)>, r: RECT, read_failed: bool) -> Image {
    if !read_failed
        && let [(m, image)] = parts.as_mut_slice()
        && *m == r
        && r.right > r.left
        && r.bottom > r.top
        && image.w == (r.right - r.left) as u32
        && image.h == (r.bottom - r.top) as u32
    {
        let mut bgra = std::mem::take(&mut image.bgra);
        make_opaque(&mut bgra);
        return Image {
            w: image.w,
            h: image.h,
            bgra,
        };
    }
    paste(&parts, r)
}

/// 仮想画面の矩形 `r` に、各片 (`(片の矩形, 画像)`) を貼る。片の無い所は黒。結果は不透明。
fn paste(parts: &[(RECT, Image)], r: RECT) -> Image {
    let (w, h) = (
        (r.right - r.left).max(1) as u32,
        (r.bottom - r.top).max(1) as u32,
    );
    let mut out = vec![0u8; (w * h * 4) as usize];
    for (m, image) in parts {
        let (l, t) = (r.left.max(m.left), r.top.max(m.top));
        let (rr, b) = (r.right.min(m.right), r.bottom.min(m.bottom));
        if l >= rr || t >= b {
            continue;
        }
        let iw = image.w as i32;
        for y in t..b {
            let sy = (y - m.top).min(image.h as i32 - 1);
            let sx0 = (l - m.left).min(iw);
            let sx1 = (rr - m.left).min(iw);
            if sx0 >= sx1 {
                continue;
            }
            let src = &image.bgra[((sy * iw + sx0) * 4) as usize..((sy * iw + sx1) * 4) as usize];
            let dy = (y - r.top) as u32;
            let dx = (l - r.left) as u32;
            let at = ((dy * w + dx) * 4) as usize;
            out[at..at + src.len()].copy_from_slice(src);
        }
    }
    // 凍結画像の α は不定。モニタの無い所 (黒) も含めて不透明にする。
    make_opaque(&mut out);
    Image { w, h, bgra: out }
}

fn make_opaque(bgra: &mut [u8]) {
    for p in bgra.chunks_exact_mut(4) {
        p[3] = 255;
    }
}

/// texture を作ったデバイス。`gfx()` がデバイスを作り直しても、texture は自分のデバイスでだけ扱う。
struct Dev {
    d3d: ID3D11Device,
    d3d_ctx: ID3D11DeviceContext,
}

impl Dev {
    fn of(texture: &ID3D11Texture2D) -> Result<Self> {
        unsafe {
            let d3d = texture.GetDevice()?;
            let d3d_ctx = d3d.GetImmediateContext()?;
            Ok(Self { d3d, d3d_ctx })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MonitorDataStore のキーの形 (F23I39 の VG28UQL1A の実物、t261207-937e の devnode.txt)。
    fn edid_with_serial() -> [u8; 128] {
        let mut e = [0u8; 128];
        e[16] = 0x04;
        e[17] = (0x07E5 - 1990) as u8;
        e[127] = 0x25;
        // 72 番の記述子をシリアルの文字列にする (54 番は詳細タイミング)。
        e[54] = 1;
        e[72 + 3] = 0xFF;
        e[72 + 5..72 + 18].copy_from_slice(b"1322131231233");
        e
    }

    #[test]
    fn monitor_data_store_key_matches_the_registry_name() {
        assert_eq!(
            monitor_data_store_key("AUS28A0", &edid_with_serial()).as_deref(),
            Some("AUS28A01322131231233_04_07E5_25")
        );
        // 13 文字に満たないシリアルは改行と空白で埋まる。
        let mut e = edid_with_serial();
        e[72 + 5..72 + 18].copy_from_slice(b"ABC12\n       ");
        assert_eq!(
            monitor_data_store_key("AUS28A0", &e).as_deref(),
            Some("AUS28A0ABC12_04_07E5_25")
        );
    }

    #[test]
    fn monitor_data_store_key_needs_128_bytes_and_a_serial_string() {
        let e = edid_with_serial();
        assert_eq!(monitor_data_store_key("AUS28A0", &e[..127]), None);
        let mut no_serial = e;
        no_serial[72 + 3] = 0xFC;
        assert_eq!(monitor_data_store_key("AUS28A0", &no_serial), None);
    }

    #[test]
    fn pnp_id_from_display_config_ids() {
        // probe の出力 `edid b306/28a0` (t261207-937e)。
        assert_eq!(pnp_id(0xb306, 0x28a0), "AUS28A0");
    }

    /// 凍結画像の α は不定 (`read_region` はそろえない)。切り出しは必ず不透明で、色は保つ。
    /// GPU の読み戻しは実機でしか動かないので、`crop` の CPU 側 (`paste`) を確かめる。
    #[test]
    fn crop_is_opaque_even_when_the_frozen_alpha_is_not() {
        let part = (
            RECT {
                left: 0,
                top: 0,
                right: 2,
                bottom: 1,
            },
            Image {
                w: 2,
                h: 1,
                bgra: vec![10, 20, 30, 0, 40, 50, 60, 7],
            },
        );
        // 右へ 1 px はみ出す (モニタの無い所は黒)。
        let r = RECT {
            left: 1,
            top: 0,
            right: 3,
            bottom: 1,
        };
        assert_eq!(paste(&[part], r).bgra, [40, 50, 60, 255, 0, 0, 0, 255]);
    }

    fn crop_rect(x: i32, y: i32, w: u32, h: u32) -> RECT {
        RECT {
            left: x,
            top: y,
            right: x + w as i32,
            bottom: y + h as i32,
        }
    }

    fn crop_image(w: u32, h: u32) -> Image {
        Image {
            w,
            h,
            bgra: (0..w as usize * h as usize * 4).map(|i| i as u8).collect(),
        }
    }

    #[test]
    fn single_exact_crop_reuses_pixels_and_normalizes_alpha() {
        let r = crop_rect(-9, 3, 3, 2);
        let parts = vec![(r, crop_image(3, 2))];
        let ptr = parts[0].1.bgra.as_ptr();
        let expected = paste(&parts, r);
        let out = compose_crop(parts, r, false);
        assert_eq!(out.bgra.as_ptr(), ptr);
        assert_eq!(
            (out.w, out.h, out.bgra),
            (expected.w, expected.h, expected.bgra)
        );
    }

    #[test]
    fn incomplete_and_overlapping_crops_use_composition() {
        let r = crop_rect(-4, 1, 3, 2);
        let part = (r, crop_image(3, 2));
        let inset = (crop_rect(-3, 1, 2, 1), crop_image(2, 1));
        for (parts, read_failed) in [
            (vec![inset.clone()], false),
            (vec![part.clone(), inset], false),
            (vec![(r, crop_image(2, 1))], false),
            (vec![part], true),
            (vec![], true),
        ] {
            let ptr = parts.first().map(|(_, image)| image.bgra.as_ptr());
            let expected = paste(&parts, r);
            let out = compose_crop(parts, r, read_failed);
            assert_ne!(Some(out.bgra.as_ptr()), ptr);
            assert_eq!(
                (out.w, out.h, out.bgra),
                (expected.w, expected.h, expected.bgra)
            );
        }
    }

    #[test]
    #[ignore = "release CPU A/B"]
    fn measure_single_crop_composition() {
        for (w, h) in [(64, 32), (1920, 1080), (3840, 2160)] {
            let r = crop_rect(-100, 25, w, h);
            let template = crop_image(w, h);
            let mut samples = [Vec::new(), Vec::new()];
            for round in 0..36 {
                for slot in 0..2 {
                    let path = (round + slot) % 2;
                    let parts = vec![(r, template.clone())];
                    let t = Instant::now();
                    let out = if path == 0 {
                        paste(&parts, r)
                    } else {
                        compose_crop(parts, r, false)
                    };
                    std::hint::black_box(&out.bgra);
                    let elapsed = t.elapsed().as_nanos();
                    if round >= 4 {
                        samples[path].push(elapsed);
                    }
                }
            }
            for (path, times) in samples.iter_mut().enumerate() {
                times.sort_unstable();
                eprintln!(
                    "{w}x{h} path={path} median={} ns p95={} ns",
                    (times[15] + times[16]) / 2,
                    times[30]
                );
            }
        }
    }

    /// HDR の SDR 変換: SDR の白 (scRGB で `white`) が 255 になり、半分の線形値は sRGB の 188 になる。
    /// 白より上は 255、負と NaN は 0。白で割り忘れると白飛び、ガンマを忘れると暗くなる。
    #[test]
    fn hdr_sdr_white_maps_to_255() {
        let lut = sdr_lut(2.5);
        // 半精度のビット列: 2.5 = 0x4100、1.25 = 0x3D00、10.0 = 0x4900、-1.0 = 0xBC00、NaN = 0x7E00。
        assert_eq!(lut[0x4100], 255);
        assert_eq!(lut[0x3D00], 188);
        assert_eq!(lut[0x4900], 255);
        assert_eq!(lut[0xBC00], 0);
        assert_eq!(lut[0x7E00], 0);
        assert_eq!(lut[0], 0);
    }

    #[test]
    fn hdr_to_sdr_row_writes_bgra_and_preserves_padding() {
        let lut = sdr_lut(2.5);
        let src = [0x4100, 0x3D00, 0, 0, 0x3D00, 0, 0x4100, 0x3C00];
        let mut dst = [17; 12];

        hdr_to_sdr_row(&src, &mut dst[..8], &lut);

        assert_eq!(dst[..8], [0, 188, 255, 255, 255, 0, 188, 255]);
        assert_eq!(dst[8..], [17; 4]);
    }
}
