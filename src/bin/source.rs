// source: a test window with known motion at a fixed frame rate, for Glide.
// Usage: source [fps] [seconds]   (defaults 30 fps, 20 s)

use std::time::{Duration, Instant};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::Fxc::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

#[unsafe(no_mangle)]
pub static NvOptimusEnablement: u32 = 1;

const W: u32 = 1280;
const H: u32 = 720;

const HLSL: &str = r#"
cbuffer K : register(b0) { float time; float3 pad; };
float hash(float2 p) { p = frac(p * float2(123.34, 456.21)); p += dot(p, p + 45.32); return frac(p.x * p.y); }
float noise(float2 p) {
    float2 i = floor(p), f = frac(p); float2 u = f * f * (3 - 2 * f);
    return lerp(lerp(hash(i), hash(i + float2(1, 0)), u.x), lerp(hash(i + float2(0, 1)), hash(i + float2(1, 1)), u.x), u.y);
}
float fbm(float2 p) { float s = 0, a = 1, n = 0; for (int o = 0; o < 6; o++) { s += a * noise(p); n += a; a *= 0.6; p *= 2; } return s / n; }
float4 vs(uint id : SV_VertexID) : SV_Position { float2 uv = float2((id << 1) & 2, id & 2); return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1); }
float4 ps(float4 pos : SV_Position) : SV_Target {
    float2 x = pos.xy;
    float b = fbm((x + float2(240 * time, 0)) / 96);
    float3 col = float3(1 - b, b * 0.8, b);
    float2 c = float2(640 + 300 * cos(time * 1.7), 360 + 200 * sin(time * 1.7));
    float2 d = abs(x - c);
    if (max(d.x, d.y) < 90) { float q = fbm((x - c) / 40 + 7); col = float3(q * 0.5, q, 1 - q * 0.6); }
    return float4(col, 1);
}
"#;

extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if m == WM_DESTROY {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        DefWindowProcW(h, m, w, l)
    }
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    unsafe {
        let mut code = None;
        let mut errs = None;
        D3DCompile(HLSL.as_ptr() as _, HLSL.len(), s!("src.hlsl"), None, None, entry, target, 0, 0, &mut code, Some(&mut errs))?;
        Ok(code.unwrap())
    }
}

fn main() -> Result<()> {
    let fps: f64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(30.0);
    let secs: f64 = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(20.0);
    unsafe {
        let inst = GetModuleHandleW(None)?;
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: inst.into(), lpszClassName: w!("GlideSource"), hCursor: LoadCursorW(None, IDC_ARROW)?, ..Default::default() };
        RegisterClassW(&wc);
        let mut r = RECT { left: 0, top: 0, right: W as i32, bottom: H as i32 };
        AdjustWindowRect(&mut r, WS_OVERLAPPEDWINDOW, false)?;
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("GlideSource"), w!("Glide test source"), WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            100, 100, r.right - r.left, r.bottom - r.top, None, None, Some(inst.into()), None)?;

        let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let mut device = None;
        let mut ctx = None;
        D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]), D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut ctx))?;
        let device: ID3D11Device = device.unwrap();
        let ctx: ID3D11DeviceContext = ctx.unwrap();
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: W, Height: H, Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT, BufferCount: 2, SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD, ..Default::default()
        };
        let swap = factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)?;
        let vsb = compile(s!("vs"), s!("vs_5_0"))?;
        let psb = compile(s!("ps"), s!("ps_5_0"))?;
        let bytes = |b: &ID3DBlob| std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize());
        let mut vs = None;
        device.CreateVertexShader(bytes(&vsb), None, Some(&mut vs))?;
        let mut ps = None;
        device.CreatePixelShader(bytes(&psb), None, Some(&mut ps))?;
        let bd = D3D11_BUFFER_DESC { ByteWidth: 16, Usage: D3D11_USAGE_DYNAMIC, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32, ..Default::default() };
        let mut cb = None;
        device.CreateBuffer(&bd, None, Some(&mut cb))?;
        let cb = cb.unwrap();

        let start = Instant::now();
        let period = Duration::from_secs_f64(1.0 / fps);
        let mut next = Instant::now();
        let mut msg = MSG::default();
        let mut frame = 0u64;
        while start.elapsed().as_secs_f64() < secs {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return Ok(());
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            // Content time advances in exact 1/fps steps.
            let t = frame as f32 / fps as f32;
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
            *(m.pData as *mut [f32; 4]) = [t, 0.0, 0.0, 0.0];
            ctx.Unmap(&cb, 0);
            let bb: ID3D11Texture2D = swap.GetBuffer(0)?;
            let mut rtv = None;
            device.CreateRenderTargetView(&bb, None, Some(&mut rtv))?;
            ctx.OMSetRenderTargets(Some(&[rtv]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { Width: W as f32, Height: H as f32, MaxDepth: 1.0, ..Default::default() }]));
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(vs.as_ref(), None);
            ctx.PSSetShader(ps.as_ref(), None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(cb.clone())]));
            ctx.Draw(3, 0);
            swap.Present(0, DXGI_PRESENT(0)).ok()?;
            frame += 1;
            next += period;
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            } else {
                next = now;
            }
        }
    }
    Ok(())
}
