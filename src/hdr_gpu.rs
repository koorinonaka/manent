//! HDR の録画と静止画の凍結の変換 (WGC の fp16 → BGRA8) を GPU で行う (t261204-890b の試作を t261204-108a で移した)。
//! 録画 (`record::capture_loop`)、静止画の凍結 (`capture::to_sdr_gpu`、t261204-e327)、probe (`--probe hdr` / `hdrdiff`) が使う。
//! ピクセルシェーダーで `capture::sdr_lut` と同じ式を当てて BGRA8 に描き、BGRA8 の staging へ写す。CPU の表引きとの差は全チャンネル ±1 以内。

use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Result, s};

/// `sdr_lut` と同じ式: v = saturate(half / white) (NaN も 0 になる) → sRGB の OETF。8 bit への丸めは出力の UNORM の変換。
const SHADER: &str = r"
Texture2D<float4> src : register(t0);
cbuffer C : register(b0) { float white; int2 off; };
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}
float4 ps(float4 p : SV_Position) : SV_Target {
    float3 v = saturate(src.Load(int3(int2(p.xy) + off, 0)).rgb / white);
    float3 s = v <= 0.0031308 ? v * 12.92 : 1.055 * pow(v, 1.0 / 2.4) - 0.055;
    return float4(s, 1);
}";

#[repr(C)]
struct Cb {
    white: f32,
    off: [i32; 2],
    _pad: i32,
}

fn compile(entry: windows::core::PCSTR, target: windows::core::PCSTR) -> Result<Vec<u8>> {
    unsafe {
        let (mut code, mut err) = (None, None);
        let r = D3DCompile(
            SHADER.as_ptr() as *const _,
            SHADER.len(),
            s!("hdr"),
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut err),
        );
        if let Some(e) = &err {
            let m =
                std::slice::from_raw_parts(e.GetBufferPointer() as *const u8, e.GetBufferSize());
            eprintln!("hdr: shader: {}", String::from_utf8_lossy(m));
        }
        r?;
        let b: ID3DBlob = code.unwrap();
        Ok(
            std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())
                .to_vec(),
        )
    }
}

/// `init` は fp16 の RGBA (行の間隔 w×8 バイト) のときだけ渡す。
pub(crate) fn texture(
    d3d: &ID3D11Device,
    (w, h): (u32, u32),
    format: DXGI_FORMAT,
    usage: D3D11_USAGE,
    bind: D3D11_BIND_FLAG,
    init: Option<&[u16]>,
) -> Result<ID3D11Texture2D> {
    let staging = usage == D3D11_USAGE_STAGING;
    let data = init.map(|d| D3D11_SUBRESOURCE_DATA {
        pSysMem: d.as_ptr() as *const _,
        SysMemPitch: w * 8,
        SysMemSlicePitch: 0,
    });
    let mut t = None;
    unsafe {
        d3d.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: usage,
                BindFlags: bind.0 as u32,
                CPUAccessFlags: if staging {
                    D3D11_CPU_ACCESS_READ.0 as u32
                } else {
                    0
                },
                MiscFlags: 0,
            },
            data.as_ref().map(|d| d as *const _),
            Some(&mut t),
        )?;
    }
    Ok(t.unwrap())
}

/// GPU の変換: 入力の矩形 (左上 `off`、大きさ w×h) を BGRA8 の render target に描き、BGRA8 の staging へ写す。
pub(crate) struct Gpu {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cb: ID3D11Buffer,
    rtv: ID3D11RenderTargetView,
    /// 描き先。静止画の凍結は `convert` の後にこれを `copy_texture` で複製して使う (描画に結ばれたままなので直には渡さない)。
    pub(crate) rt: ID3D11Texture2D,
    /// WGC のフレームが SRV にできないときだけ使う、矩形を写す fp16 の texture。
    inp: ID3D11Texture2D,
    /// 描いた BGRA8 を読む staging。呼び手が `Map` する。
    pub(crate) staging: ID3D11Texture2D,
    size: (u32, u32),
}

impl Gpu {
    pub(crate) fn new(d3d: &ID3D11Device, size: (u32, u32)) -> Result<Self> {
        crate::insight_scope!("rec_gpu_new");
        unsafe {
            let (mut vs, mut ps, mut cb, mut rtv) = (None, None, None, None);
            let (vsb, psb) = {
                // 2 つのシェーダーのコンパイルの合計 (t261204-108a: 埋め込むかを決める値)。
                crate::insight_scope!("rec_shader_compile");
                (
                    compile(s!("vs"), s!("vs_5_0"))?,
                    compile(s!("ps"), s!("ps_5_0"))?,
                )
            };
            d3d.CreateVertexShader(&vsb, None, Some(&mut vs))?;
            d3d.CreatePixelShader(&psb, None, Some(&mut ps))?;
            d3d.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: size_of::<Cb>() as u32,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut cb),
            )?;
            let rt = texture(
                d3d,
                size,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_USAGE_DEFAULT,
                D3D11_BIND_RENDER_TARGET,
                None,
            )?;
            d3d.CreateRenderTargetView(&rt, None, Some(&mut rtv))?;
            Ok(Self {
                vs: vs.unwrap(),
                ps: ps.unwrap(),
                cb: cb.unwrap(),
                rtv: rtv.unwrap(),
                rt,
                inp: texture(
                    d3d,
                    size,
                    DXGI_FORMAT_R16G16B16A16_FLOAT,
                    D3D11_USAGE_DEFAULT,
                    D3D11_BIND_SHADER_RESOURCE,
                    None,
                )?,
                staging: texture(
                    d3d,
                    size,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    D3D11_USAGE_STAGING,
                    D3D11_BIND_FLAG(0),
                    None,
                )?,
                size,
            })
        }
    }

    /// 描いて staging へ写すまでを積む (待たない。待つのは呼び手の `Map`)。戻り値は入力を SRV にできたか。
    /// 失敗しうるのは SRV を作る所だけ (描画と写しは結果を返さない。GPU の失敗は呼び手の `Map` に出る)。
    pub(crate) fn convert(
        &self,
        d3d: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        off: (u32, u32),
        white: f32,
    ) -> Result<bool> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            src.GetDesc(&mut desc);
            let direct = desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 != 0;
            let (input, off) = if direct {
                (src, off)
            } else {
                ctx.CopySubresourceRegion(
                    &self.inp,
                    0,
                    0,
                    0,
                    0,
                    src,
                    0,
                    Some(&D3D11_BOX {
                        left: off.0,
                        top: off.1,
                        front: 0,
                        right: off.0 + self.size.0,
                        bottom: off.1 + self.size.1,
                        back: 1,
                    }),
                );
                (&self.inp, (0, 0))
            };
            let mut srv = None;
            d3d.CreateShaderResourceView(input, None, Some(&mut srv))?;
            let cb = Cb {
                white,
                off: [off.0 as i32, off.1 as i32],
                _pad: 0,
            };
            ctx.UpdateSubresource(&self.cb, 0, None, &cb as *const _ as *const _, 0, 0);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetShaderResources(0, Some(&[srv]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.OMSetRenderTargets(Some(&[Some(self.rtv.clone())]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.size.0 as f32,
                Height: self.size.1 as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            ctx.Draw(3, 0);
            // フレームはプールへ返すので、SRV に掴んだままにしない。
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.CopyResource(&self.staging, &self.rt);
            Ok(direct)
        }
    }
}
