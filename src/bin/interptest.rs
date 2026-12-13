// interptest: offline quality + speed test of flow + interpolation.
// Scene: textured background drifting left, textured square moving right/down
// (so there is covering and uncovering). Ground truth for the middle frame is
// drawn exactly, and the result is scored with PSNR against it, next to two
// references: repeating the previous frame, and a plain 50/50 blend.
// Usage: interptest [fast|medium|slow] [tau]

#[path = "../nvof.rs"]
mod nvof;
#[path = "../interp.rs"]
mod interp;

use std::time::Instant;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

#[unsafe(no_mangle)]
pub static NvOptimusEnablement: u32 = 1;

const W: u32 = 1920;
const H: u32 = 1080;
const BG_V: (f64, f64) = (-6.0, 0.0);
const FG_V: (f64, f64) = (22.0, 7.0);
const FG0: (f64, f64) = (500.0, 300.0);
const FG_SIZE: f64 = 320.0;

fn hash(ix: i64, iy: i64, seed: u64) -> f64 {
    let mut h = (ix as u64).wrapping_mul(0x9E3779B97F4A7C15) ^ (iy as u64).wrapping_mul(0xC2B2AE3D27D4EB4F) ^ seed;
    h ^= h >> 29;
    h = h.wrapping_mul(0xBF58476D1CE4E5B9);
    h ^= h >> 32;
    (h >> 11) as f64 / (1u64 << 53) as f64
}

fn noise(u: f64, v: f64, seed: u64) -> f64 {
    let (iu, iv) = (u.floor(), v.floor());
    let (fu, fv) = (u - iu, v - iv);
    let (su, sv) = (fu * fu * (3.0 - 2.0 * fu), fv * fv * (3.0 - 2.0 * fv));
    let (a, b) = (iu as i64, iv as i64);
    let l0 = hash(a, b, seed) * (1.0 - su) + hash(a + 1, b, seed) * su;
    let l1 = hash(a, b + 1, seed) * (1.0 - su) + hash(a + 1, b + 1, seed) * su;
    l0 * (1.0 - sv) + l1 * sv
}

/// Fractal (1/f-like) noise, roughly natural-image statistics. Range ~0..255.
fn pat(u: f64, v: f64) -> f64 {
    let (mut sum, mut amp, mut freq, mut norm) = (0.0, 1.0, 1.0 / 96.0, 0.0);
    for o in 0..6 {
        sum += amp * noise(u * freq, v * freq, o as u64 * 7919);
        norm += amp;
        amp *= 0.6;
        freq *= 2.0;
    }
    (sum / norm - 0.5) * 2.2 * 255.0 + 128.0
}

/// BGRA image of the scene at (possibly fractional) time `f`.
fn draw(f: f64) -> Vec<u8> {
    let mut img = vec![0u8; (W * H * 4) as usize];
    let (bx, by) = (BG_V.0 * f, BG_V.1 * f);
    let (fx, fy) = (FG0.0 + FG_V.0 * f, FG0.1 + FG_V.1 * f);
    for y in 0..H as usize {
        for x in 0..W as usize {
            let (xc, yc) = (x as f64 + 0.5, y as f64 + 0.5);
            let b = pat(xc - bx, yc - by);
            let bg = [255.0 - b, b * 0.8, b];
            // coverage of the square (1 px soft edge to avoid aliasing)
            let cov = |d: f64| d.clamp(0.0, 1.0);
            let a = cov(xc - fx + 0.5) * cov(fx + FG_SIZE - xc + 0.5) * cov(yc - fy + 0.5) * cov(fy + FG_SIZE - yc + 0.5);
            let q = pat((xc - fx) * 1.3 + 77.0, (yc - fy) * 1.3 + 5.0);
            let fg = [q * 0.5, q, 255.0 - q * 0.6];
            let i = (y * W as usize + x) * 4;
            for k in 0..3 {
                img[i + k] = (bg[k] * (1.0 - a) + fg[k] * a).clamp(0.0, 255.0) as u8;
            }
            img[i + 3] = 255;
        }
    }
    img
}

fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let mut se = 0f64;
    let mut n = 0f64;
    for (pa, pb) in a.chunks(4).zip(b.chunks(4)) {
        for k in 0..3 {
            let d = pa[k] as f64 - pb[k] as f64;
            se += d * d;
            n += 1.0;
        }
    }
    10.0 * (255.0f64 * 255.0 / (se / n).max(1e-9)).log10()
}

fn save_bmp(path: &str, px: &[u8]) {
    let row = (W * 3 + 3) & !3;
    let size = 54 + row * H;
    let mut f = Vec::with_capacity(size as usize);
    f.extend_from_slice(b"BM");
    f.extend_from_slice(&size.to_le_bytes());
    f.extend_from_slice(&0u32.to_le_bytes());
    f.extend_from_slice(&54u32.to_le_bytes());
    f.extend_from_slice(&40u32.to_le_bytes());
    f.extend_from_slice(&(W as i32).to_le_bytes());
    f.extend_from_slice(&(-(H as i32)).to_le_bytes());
    f.extend_from_slice(&1u16.to_le_bytes());
    f.extend_from_slice(&24u16.to_le_bytes());
    f.extend_from_slice(&[0u8; 24]);
    for y in 0..H as usize {
        let start = f.len();
        for x in 0..W as usize {
            let i = (y * W as usize + x) * 4;
            f.extend_from_slice(&[px[i], px[i + 1], px[i + 2]]);
        }
        while f.len() - start < row as usize {
            f.push(0);
        }
    }
    let _ = std::fs::write(path, f);
}

unsafe fn gpu_wait(device: &ID3D11Device, ctx: &ID3D11DeviceContext) -> Result<()> {
    unsafe {
        let mut q = None;
        device.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut q))?;
        let q = q.unwrap();
        ctx.End(&q);
        ctx.Flush();
        loop {
            let mut done = BOOL(0);
            let _ = ctx.GetData(&q, Some(&mut done as *mut _ as *mut _), 4, 0);
            if done.as_bool() {
                return Ok(());
            }
        }
    }
}

fn main() -> Result<()> {
    let perf = match std::env::args().nth(1).as_deref() {
        Some("fast") => nvof::PERF_FAST,
        Some("slow") => nvof::PERF_SLOW,
        _ => nvof::PERF_MEDIUM,
    };
    let tau: f32 = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(1.5);
    let sc: u32 = if std::env::args().nth(3).as_deref() == Some("half") { 2 } else { 1 };
    let mode: f32 = std::env::args().nth(4).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    // Time of the generated frame between previous (0) and current (1); 0.5 for 2x.
    let tt: f32 = std::env::args().nth(5).and_then(|s| s.parse().ok()).unwrap_or(0.5);
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut adapter = None;
        let mut i = 0;
        while let Ok(a) = factory.EnumAdapters1(i) {
            if a.GetDesc1()?.VendorId == 0x10DE {
                adapter = Some(a);
                break;
            }
            i += 1;
        }
        let mut device = None;
        let mut ctx = None;
        D3D11CreateDevice(&adapter.unwrap(), D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1]), D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut ctx))?;
        let device: ID3D11Device = device.unwrap();
        let ctx: ID3D11DeviceContext = ctx.unwrap();

        let grid = 4 / sc;
        let flow = nvof::Flow::create_once(&device, &ctx, &nvof::Settings { width: W / sc, height: H / sc, grid, perf, grayscale: false, cost: false })?;
        let ip = interp::Interp::new(&device, (flow.out_w, flow.out_h))?;
        // full-resolution colour frames (the flow inputs themselves when sc == 1)
        let color: [ID3D11Texture2D; 2] = if sc == 1 {
            [flow.input(0).clone(), flow.input(1).clone()]
        } else {
            let cd = D3D11_TEXTURE2D_DESC {
                Width: W, Height: H, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32, CPUAccessFlags: 0, MiscFlags: 0,
            };
            let mk = || -> Result<ID3D11Texture2D> { let mut t = None; device.CreateTexture2D(&cd, None, Some(&mut t))?; Ok(t.unwrap()) };
            [mk()?, mk()?]
        };
        let in_srv = [interp::srv(&device, &color[0], DXGI_FORMAT_B8G8R8A8_UNORM)?, interp::srv(&device, &color[1], DXGI_FORMAT_B8G8R8A8_UNORM)?];
        let mk_rtv = |t: &ID3D11Texture2D| -> Result<ID3D11RenderTargetView> { let mut v = None; device.CreateRenderTargetView(t, None, Some(&mut v))?; Ok(v.unwrap()) };
        let flow_rtv = [mk_rtv(flow.input(0))?, mk_rtv(flow.input(1))?];
        let fwd_srv = interp::srv(&device, flow.fwd(), flow.flow_format)?;
        let bwd_srv = interp::srv(&device, flow.bwd(), flow.flow_format)?;

        let od = D3D11_TEXTURE2D_DESC {
            Width: W, Height: H, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32, CPUAccessFlags: 0, MiscFlags: 0,
        };
        let mut out = None;
        device.CreateTexture2D(&od, None, Some(&mut out))?;
        let out: ID3D11Texture2D = out.unwrap();
        let mut rtv = None;
        device.CreateRenderTargetView(&out, None, Some(&mut rtv))?;
        let rtv = rtv.unwrap();
        let sd = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, ..od };
        let mut stg = None;
        device.CreateTexture2D(&sd, None, Some(&mut stg))?;
        let stg: ID3D11Texture2D = stg.unwrap();

        let read = |tex: &ID3D11Texture2D| -> Result<Vec<u8>> {
            ctx.CopyResource(&stg, tex);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&stg, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let mut v = vec![0u8; (W * H * 4) as usize];
            for y in 0..H as usize {
                std::ptr::copy_nonoverlapping((m.pData as *const u8).add(y * m.RowPitch as usize), v.as_mut_ptr().add(y * W as usize * 4), W as usize * 4);
            }
            ctx.Unmap(&stg, 0);
            Ok(v)
        };

        let mut params = interp::Params {
            tex_inv: [1.0 / W as f32, 1.0 / H as f32],
            content: [W as f32, H as f32],
            t: tt,
            grid: grid as f32,
            flow_max: [(flow.out_w - 1) as f32, (flow.out_h - 1) as f32],
            tau,
            mode: 0.0,
            scale: sc as f32,
            pad: 0.0,
        };

        let frames = 8;
        let (mut s_ours, mut s_rep, mut s_blend) = (vec![], vec![], vec![]);
        let mut flow_ms = vec![];
        let mut interp_ms = vec![];
        let mut prev_img: Vec<u8> = vec![];
        for f in 0..frames {
            let cur = f % 2;
            let img = draw(f as f64);
            ctx.UpdateSubresource(&color[cur], 0, None, img.as_ptr() as _, W * 4, 0);
            if sc == 2 {
                ip.downscale(&ctx, &flow_rtv[cur], &in_srv[cur], W / 2, H / 2, [1.0 / W as f32, 1.0 / H as f32])?;
            }
            if f > 0 {
                gpu_wait(&device, &ctx)?;
                let t0 = Instant::now();
                flow.execute(cur)?;
                gpu_wait(&device, &ctx)?;
                let t1 = Instant::now();
                params.mode = mode;
                ip.draw(&ctx, &rtv, [&in_srv[1 - cur], &in_srv[cur], &fwd_srv, &bwd_srv], &params)?;
                gpu_wait(&device, &ctx)?;
                let t2 = Instant::now();
                flow_ms.push((t1 - t0).as_secs_f64() * 1000.0);
                interp_ms.push((t2 - t1).as_secs_f64() * 1000.0);

                let ours = read(&out)?;
                let truth = draw(f as f64 - 1.0 + tt as f64);
                let blend: Vec<u8> = prev_img.iter().zip(img.iter()).map(|(a, b)| (*a as f32 * (1.0 - tt) + *b as f32 * tt).round() as u8).collect();
                s_ours.push(psnr(&ours, &truth));
                s_rep.push(psnr(&prev_img, &truth));
                s_blend.push(psnr(&blend, &truth));
                if f == frames - 1 {
                    std::fs::create_dir_all("scratchpad").ok();
                    save_bmp("scratchpad/interp_ours.bmp", &ours);
                    save_bmp("scratchpad/interp_truth.bmp", &truth);
                    // error image, amplified x4
                    let diff: Vec<u8> = ours.chunks(4).zip(truth.chunks(4)).flat_map(|(a, b)| {
                        let d = (0..3).map(|k| (a[k] as i32 - b[k] as i32).unsigned_abs()).max().unwrap();
                        let v = (d * 4).min(255) as u8;
                        [v, v, v, 255]
                    }).collect();
                    save_bmp("scratchpad/interp_error_x4.bmp", &diff);
                }
            }
            prev_img = img;
        }
        let avg = |v: &Vec<f64>| v.iter().sum::<f64>() / v.len() as f64;
        println!("mode {mode}, t {tt}, flow input {}x{}, tau {tau}: PSNR vs true frame: ours {:.2} dB | repeat previous {:.2} dB | blend {:.2} dB",
            W / sc, H / sc, avg(&s_ours), avg(&s_rep), avg(&s_blend));
        println!("GPU time per generated frame: flow {:.2} ms + interpolation {:.2} ms (first frames include warm-up: {:?})",
            avg(&flow_ms[2..].to_vec()), avg(&interp_ms[2..].to_vec()),
            interp_ms.iter().map(|v| (v * 100.0).round() / 100.0).collect::<Vec<_>>());
    }
    Ok(())
}
