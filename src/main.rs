// Glide: frame generation for any window.
#![windows_subsystem = "windows"]
//
// Captures a window (Windows Graphics Capture) on the NVIDIA GPU, measures
// motion between consecutive real frames with the GPU's optical-flow hardware,
// builds the frame halfway between them, and shows the result in a
// click-through overlay laid exactly over the window:
//
//   real frame N arrives -> flow(N-1, N) -> show generated N-0.5 immediately
//                        -> show real N half a frame-interval later
//
// That half-interval hold is the minimum delay any 2x interpolation needs.
//
// Keys:  Ctrl+Alt+G  start/stop on the focused window
//        Ctrl+Alt+F  frame generation on/off (A/B compare while running)
// Args:  --quality fast|medium|slow   flow quality (default medium)
//        --multiplier 2|3|4           pictures per source frame (default 2); with 3x/4x
//                                     the in-between frames sit at 1/3, 2/3 (or 1/4, 2/4, 3/4)

#[allow(dead_code)]
mod interp;
#[allow(dead_code)]
mod nvof;
mod ui;

use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::Instant;

use windows::core::*;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::*;
use windows::Win32::System::WinRT::Direct3D11::*;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

// Ask Optimus to run this process on the NVIDIA GPU.
#[unsafe(no_mangle)]
pub static NvOptimusEnablement: u32 = 1;

const HOTKEY_TOGGLE: i32 = 1;
const HOTKEY_FG: i32 = 2;
const FMT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;

static FRAME_EVENT: AtomicIsize = AtomicIsize::new(0);

fn qpc() -> i64 {
    let mut c = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
    }
    c
}

fn qpf() -> i64 {
    let mut f = 0i64;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut f);
    }
    f
}

struct Gpu {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    factory: IDXGIFactory2,
}

fn create_gpu() -> Result<Gpu> {
    unsafe {
        let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let mut chosen: Option<IDXGIAdapter1> = None;
        let mut i = 0;
        while let Ok(a) = factory.EnumAdapters1(i) {
            let d = a.GetDesc1()?;
            if d.VendorId == 0x10DE && chosen.is_none() {
                let name = String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_string();
                println!("GPU: {name}");
                chosen = Some(a);
            }
            i += 1;
        }
        let adapter = chosen.ok_or_else(|| Error::new(E_FAIL, "no NVIDIA adapter found"))?;
        let mut device = None;
        let mut ctx = None;
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut ctx),
        )?;
        let device: ID3D11Device = device.unwrap();
        let dxgi: IDXGIDevice1 = device.cast()?;
        let _ = dxgi.SetMaximumFrameLatency(1);
        let winrt_device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi.cast::<IDXGIDevice>()?)?.cast()?;
        Ok(Gpu { device, ctx: ctx.unwrap(), winrt_device, factory })
    }
}

/// Largest monitor size in physical pixels (the flow session is sized to it once).
fn largest_monitor() -> (u32, u32) {
    unsafe extern "system" fn cb(_: HMONITOR, _: HDC, r: *mut RECT, data: LPARAM) -> BOOL {
        unsafe {
            let best = &mut *(data.0 as *mut (u32, u32));
            let r = &*r;
            best.0 = best.0.max((r.right - r.left) as u32);
            best.1 = best.1.max((r.bottom - r.top) as u32);
        }
        TRUE
    }
    let mut best = (0u32, 0u32);
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut best as *mut _ as isize));
    }
    if best.0 == 0 { (1920, 1080) } else { best }
}

/// Everything created once per process: the flow session can never be freed.
struct Engine {
    flow: &'static mut nvof::Flow,
    interp: interp::Interp,
    color: [ID3D11Texture2D; 2],             // full-resolution real frames
    in_srv: [ID3D11ShaderResourceView; 2],   // views of `color`
    in_rtv: [ID3D11RenderTargetView; 2],     // views of `color` (for clearing)
    flow_rtv: [ID3D11RenderTargetView; 2],   // views of the flow inputs
    scale: u32,                              // screen px per flow-input px
    fwd_srv: ID3D11ShaderResourceView,
    bwd_srv: ID3D11ShaderResourceView,
    size: (u32, u32),
    grid: u32,
    tau: f32,
    // 3x/4x: the 2nd and 3rd in-between frames wait here until their turn
    // (the 1st one is drawn straight to the screen, as in 2x).
    extra: [ID3D11Texture2D; 2],
    extra_rtv: [ID3D11RenderTargetView; 2],
}

fn create_engine(gpu: &Gpu, perf: i32, scale: u32) -> Result<Engine> {
    let (w, h) = largest_monitor();
    // Vectors every 4 screen pixels either way; with a half-size flow input the
    // flow engine reads a quarter of the pixels (measured: same quality, less time).
    let grid = 4 / scale;
    let t = Instant::now();
    let flow = nvof::Flow::create_once(
        &gpu.device,
        &gpu.ctx,
        &nvof::Settings { width: w.div_ceil(scale), height: h.div_ceil(scale), grid, perf, grayscale: false, cost: false },
    )?;
    let interp = interp::Interp::new(&gpu.device, (flow.out_w, flow.out_h))?;
    let cd = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: FMT,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mk = || -> Result<ID3D11Texture2D> {
        let mut t = None;
        unsafe { gpu.device.CreateTexture2D(&cd, None, Some(&mut t))? };
        Ok(t.unwrap())
    };
    let color: [ID3D11Texture2D; 2] = if scale == 1 { [flow.input(0).clone(), flow.input(1).clone()] } else { [mk()?, mk()?] };
    let extra = [mk()?, mk()?];
    let in_srv = [interp::srv(&gpu.device, &color[0], FMT)?, interp::srv(&gpu.device, &color[1], FMT)?];
    let rtv = |t: &ID3D11Texture2D| -> Result<ID3D11RenderTargetView> {
        let mut v = None;
        unsafe { gpu.device.CreateRenderTargetView(t, None, Some(&mut v))? };
        Ok(v.unwrap())
    };
    let in_rtv = [rtv(&color[0])?, rtv(&color[1])?];
    let flow_rtv = [rtv(flow.input(0))?, rtv(flow.input(1))?];
    let extra_rtv = [rtv(&extra[0])?, rtv(&extra[1])?];
    let fwd_srv = interp::srv(&gpu.device, flow.fwd(), flow.flow_format)?;
    let bwd_srv = interp::srv(&gpu.device, flow.bwd(), flow.flow_format)?;
    println!(
        "engine ready: optical flow on {}x{} input, a vector every {} screen px, set up in {:.0} ms",
        w.div_ceil(scale),
        h.div_ceil(scale),
        grid * scale,
        t.elapsed().as_secs_f64() * 1000.0
    );
    Ok(Engine { flow, interp, color, in_srv, in_rtv, flow_rtv, scale, fwd_srv, bwd_srv, size: (w, h), grid, tau: 1.5, extra, extra_rtv })
}

impl Engine {
    /// Run the flow for the real frame in colour slot `slot` against the previous one.
    fn feed_flow(&mut self, ctx: &ID3D11DeviceContext, slot: usize, content: (u32, u32)) -> Result<()> {
        if self.scale == 2 {
            self.interp.downscale(
                ctx,
                &self.flow_rtv[slot],
                &self.in_srv[slot],
                content.0.div_ceil(2),
                content.1.div_ceil(2),
                [1.0 / self.size.0 as f32, 1.0 / self.size.1 as f32],
            )?;
        }
        self.flow.execute(slot)
    }

    fn feed_flow_timed(&mut self, ctx: &ID3D11DeviceContext, slot: usize, content: (u32, u32), mark: &ID3D11Query) -> Result<()> {
        if self.scale == 2 {
            self.interp.downscale(
                ctx,
                &self.flow_rtv[slot],
                &self.in_srv[slot],
                content.0.div_ceil(2),
                content.1.div_ceil(2),
                [1.0 / self.size.0 as f32, 1.0 / self.size.1 as f32],
            )?;
        }
        unsafe { ctx.End(mark) };
        self.flow.execute(slot)
    }
}

/// Screen rect of the target's client area, and its offset inside the captured image.
fn target_geometry(target: HWND) -> Option<(RECT, (i32, i32))> {
    unsafe {
        let mut cr = RECT::default();
        GetClientRect(target, &mut cr).ok()?;
        let mut origin = POINT { x: 0, y: 0 };
        if !ClientToScreen(target, &mut origin).as_bool() {
            return None;
        }
        let mut frame = RECT::default();
        DwmGetWindowAttribute(target, DWMWA_EXTENDED_FRAME_BOUNDS, &mut frame as *mut _ as *mut _, std::mem::size_of::<RECT>() as u32).ok()?;
        let screen = RECT { left: origin.x, top: origin.y, right: origin.x + cr.right, bottom: origin.y + cr.bottom };
        Some((screen, (origin.x - frame.left, origin.y - frame.top)))
    }
}

fn refresh_period_qpc() -> i64 {
    unsafe {
        let mut ti = DWM_TIMING_INFO { cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32, ..Default::default() };
        if DwmGetCompositionTimingInfo(HWND::default(), &mut ti).is_ok() && ti.qpcRefreshPeriod > 0 {
            ti.qpcRefreshPeriod as i64
        } else {
            qpf() / 60
        }
    }
}

#[derive(Default)]
struct Stats {
    captured: u32,
    real_shown: u32,
    generated: u32,
    gpu_ms_sum: f64,
    gpu_ms_n: u32,
    split: [f64; 3], // downscale, flow round trip, interpolation (ms sums)
    hold_ms_sum: f64,
    hold_n: u32,
    skipped_fast: u32,
    skipped_gap: u32,
    capped: u32,       // real frames that got a lower multiplier than asked (display too slow)
    dropped_late: u32, // in-between frames thrown away because their turn had passed
}

/// Something waiting to go on screen at a set time.
#[derive(Clone, Copy)]
enum Show {
    Real(usize),  // flow input slot
    Extra(usize), // index into Engine::extra
}

struct Session {
    target: HWND,
    overlay: HWND,
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    swap: IDXGISwapChain1,
    bb: (u32, u32),
    placed: RECT,
    // pipeline state
    cur: usize,            // flow input slot the next real frame goes into
    have_prev: bool,       // flow input slot (1 - cur) holds the previous real frame
    content: (u32, u32),   // size of the content inside the flow inputs
    last_content_time: i64,
    interval: f64,         // smoothed real-frame interval, QPC ticks
    queue: Vec<(Show, i64)>,  // frames waiting for their QPC time, earliest first; the real one is last
    waiting_gpu: Option<(usize, i64, usize)>, // in-between frames in flight: (real slot, arrival, how many)
    timer: HANDLE,
    gpu_event: HANDLE,
    done_fence: ID3D11Fence,
    done_value: u64,
    ctx4: ID3D11DeviceContext4,
    // GPU timing
    q_disjoint: ID3D11Query,
    q_t0: ID3D11Query,
    q_t1: ID3D11Query,
    q_ta: ID3D11Query, // after downscale, before handing to the flow engine
    q_tb: ID3D11Query, // first D3D11 work after the flow finished
    q_live: bool,
    stats: Stats,
    last_report: Instant,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
        unsafe {
            let _ = DestroyWindow(self.overlay);
        }
    }
}

extern "system" fn overlay_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if m == WM_NCHITTEST {
            return LRESULT(HTTRANSPARENT as isize);
        }
        DefWindowProcW(h, m, w, l)
    }
}

fn query(device: &ID3D11Device, kind: D3D11_QUERY) -> Result<ID3D11Query> {
    let mut q = None;
    unsafe { device.CreateQuery(&D3D11_QUERY_DESC { Query: kind, MiscFlags: 0 }, Some(&mut q))? };
    Ok(q.unwrap())
}

fn start(gpu: &Gpu, target: HWND, timer: HANDLE, gpu_event: HANDLE) -> Result<Session> {
    unsafe {
        let (screen, _) = target_geometry(target).ok_or_else(|| Error::new(E_FAIL, "can't read window geometry"))?;
        let (w, h) = ((screen.right - screen.left).max(1), (screen.bottom - screen.top).max(1));

        let inst = GetModuleHandleW(None)?;
        let class = w!("GlideOverlay");
        let wc = WNDCLASSW { lpfnWndProc: Some(overlay_proc), hInstance: inst.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let overlay = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            class,
            w!("Glide"),
            WS_POPUP,
            screen.left,
            screen.top,
            w,
            h,
            None,
            None,
            Some(inst.into()),
            None,
        )?;
        SetLayeredWindowAttributes(overlay, COLORREF(0), 255, LWA_ALPHA)?;
        let _ = SetWindowDisplayAffinity(overlay, WDA_EXCLUDEFROMCAPTURE);

        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w as u32,
            Height: h as u32,
            Format: FMT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        let swap = gpu.factory.CreateSwapChainForHwnd(&gpu.device, overlay, &desc, None, None)?;

        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = interop.CreateForWindow(target)?;
        let pool_size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&gpu.winrt_device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, pool_size)?;
        pool.FrameArrived(&TypedEventHandler::new(|_, _| {
            let h = FRAME_EVENT.load(Ordering::Relaxed);
            let _ = SetEvent(HANDLE(h as *mut _));
            Ok(())
        }))?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsBorderRequired(false);
        // The real mouse cursor is drawn by Windows above our overlay; capturing it
        // too would smear it through interpolation.
        let _ = session.SetIsCursorCaptureEnabled(false);
        let _ = session.SetMinUpdateInterval(windows_time::TimeSpan { duration: 10_000 });
        session.StartCapture()?;

        let _ = ShowWindow(overlay, SW_SHOWNOACTIVATE);
        let device5: ID3D11Device5 = gpu.device.cast()?;
        let mut done_fence: Option<ID3D11Fence> = None;
        device5.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut done_fence)?;

        Ok(Session {
            target,
            overlay,
            _item: item,
            pool,
            session,
            pool_size,
            swap,
            bb: (w as u32, h as u32),
            placed: screen,
            cur: 0,
            have_prev: false,
            content: (0, 0),
            last_content_time: 0,
            interval: 0.0,
            queue: Vec::new(),
            waiting_gpu: None,
            timer,
            gpu_event,
            done_fence: done_fence.unwrap(),
            done_value: 0,
            ctx4: gpu.ctx.cast()?,
            q_disjoint: query(&gpu.device, D3D11_QUERY_TIMESTAMP_DISJOINT)?,
            q_t0: query(&gpu.device, D3D11_QUERY_TIMESTAMP)?,
            q_t1: query(&gpu.device, D3D11_QUERY_TIMESTAMP)?,
            q_ta: query(&gpu.device, D3D11_QUERY_TIMESTAMP)?,
            q_tb: query(&gpu.device, D3D11_QUERY_TIMESTAMP)?,
            q_live: false,
            stats: Stats::default(),
            last_report: Instant::now(),
        })
    }
}

impl Session {
    fn backbuffer_rtv(&self, gpu: &Gpu) -> Result<ID3D11RenderTargetView> {
        unsafe {
            let bb: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            let mut v = None;
            gpu.device.CreateRenderTargetView(&bb, None, Some(&mut v))?;
            Ok(v.unwrap())
        }
    }

    /// Copy a real frame (from a flow input slot) or a stored in-between frame to the screen.
    fn show(&mut self, gpu: &Gpu, eng: &Engine, what: Show) -> Result<()> {
        unsafe {
            let bb: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            let (w, h) = (self.content.0.min(self.bb.0), self.content.1.min(self.bb.1));
            let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
            let src = match what {
                Show::Real(slot) => &eng.color[slot],
                Show::Extra(i) => &eng.extra[i],
            };
            gpu.ctx.CopySubresourceRegion(&bb, 0, 0, 0, 0, src, 0, Some(&bx));
            self.swap.Present(0, DXGI_PRESENT(0)).ok()?;
            match what {
                Show::Real(_) => self.stats.real_shown += 1,
                Show::Extra(_) => self.stats.generated += 1,
            }
            Ok(())
        }
    }

    /// Wake the main loop at QPC time `due`.
    fn arm(&self, due: i64) {
        let ticks = (due - qpc()).max(0) as i128;
        let rel = -((ticks * 10_000_000 / qpf() as i128) as i64).max(1);
        unsafe {
            let _ = SetWaitableTimer(self.timer, &rel, 0, None, None, false);
        }
    }

    /// Show whatever in the queue is due. `force`: a newer real frame has arrived, so
    /// in-between frames still waiting are stale and the held real frame goes out now.
    /// Returns true if something is still waiting.
    fn service_pending(&mut self, gpu: &Gpu, eng: &Engine, force: bool) -> Result<bool> {
        if self.queue.is_empty() {
            return Ok(false);
        }
        if force {
            let (last, _) = *self.queue.last().unwrap();
            self.stats.dropped_late += self.queue.len() as u32 - 1;
            self.queue.clear();
            self.show(gpu, eng, last)?;
            return Ok(false);
        }
        let now = qpc();
        let due_now = self.queue.iter().take_while(|(_, d)| *d <= now).count();
        if due_now > 0 {
            // Several due at once means we woke late: only the newest of them is worth showing.
            // The real frame is always last in the queue, so it is never the one skipped.
            let (what, _) = self.queue[due_now - 1];
            self.stats.dropped_late += due_now as u32 - 1;
            self.queue.drain(..due_now);
            self.show(gpu, eng, what)?;
        }
        if let Some(&(_, due)) = self.queue.first() {
            self.arm(due);
            return Ok(true);
        }
        Ok(false)
    }

    fn read_gpu_time(&mut self, gpu: &Gpu) {
        if !self.q_live {
            return;
        }
        unsafe {
            let mut dj = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
            let ok = gpu.ctx.GetData(&self.q_disjoint, Some(&mut dj as *mut _ as *mut _), std::mem::size_of_val(&dj) as u32, D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32);
            if ok.is_err() || dj.Frequency == 0 {
                return;
            }
            let (mut a, mut b, mut ta, mut tb) = (0u64, 0u64, 0u64, 0u64);
            if gpu.ctx.GetData(&self.q_t0, Some(&mut a as *mut _ as *mut _), 8, 0).is_ok()
                && gpu.ctx.GetData(&self.q_t1, Some(&mut b as *mut _ as *mut _), 8, 0).is_ok()
                && gpu.ctx.GetData(&self.q_ta, Some(&mut ta as *mut _ as *mut _), 8, 0).is_ok()
                && gpu.ctx.GetData(&self.q_tb, Some(&mut tb as *mut _ as *mut _), 8, 0).is_ok()
                && !dj.Disjoint.as_bool()
                && b > a
            {
                let ms = |x: u64, y: u64| y.saturating_sub(x) as f64 * 1000.0 / dj.Frequency as f64;
                self.stats.gpu_ms_sum += ms(a, b);
                self.stats.split[0] += ms(a, ta);
                self.stats.split[1] += ms(ta, tb);
                self.stats.split[2] += ms(tb, b);
                self.stats.gpu_ms_n += 1;
            }
            self.q_live = false;
        }
    }

    /// The generated frame finished on the GPU: hold the real one for half an interval from now.
    fn service_gpu_done(&mut self) {
        if let Some((slot, arrival, n)) = self.waiting_gpu {
            if unsafe { self.done_fence.GetCompletedValue() } < self.done_value {
                return;
            }
            self.waiting_gpu = None;
            // The 1st in-between frame is on screen now. The others and then the real
            // frame follow at even steps, so with n in-between frames the n+1 pictures
            // per source frame are spaced interval/(n+1) apart.
            let now = qpc();
            let step = self.interval / (n + 1) as f64;
            for k in 1..n {
                self.queue.push((Show::Extra(k - 1), now + (step * k as f64) as i64));
            }
            let due = now + (step * n as f64) as i64;
            self.queue.push((Show::Real(slot), due));
            self.stats.hold_ms_sum += (due - arrival) as f64 * 1000.0 / qpf() as f64;
            self.stats.hold_n += 1;
            self.arm(self.queue[0].1);
        }
    }

    /// Drain capture; process the newest real frame. Returns false if the target is gone.
    fn pump(&mut self, gpu: &Gpu, eng: &mut Engine, fg_on: bool, mult: usize, refresh: i64) -> Result<bool> {
        unsafe {
            if !IsWindow(Some(self.target)).as_bool() {
                return Ok(false);
            }
            self.service_gpu_done();
            self.service_pending(gpu, eng, false)?;

            let mut newest: Option<Direct3D11CaptureFrame> = None;
            while let Ok(f) = self.pool.TryGetNextFrame() {
                self.stats.captured += 1;
                if let Some(old) = newest.replace(f) {
                    let _ = old.Close();
                }
            }
            let Some(frame) = newest else {
                self.report();
                return Ok(true);
            };
            let arrival = qpc();
            // A new real frame is here: anything still held goes out now.
            if let Some((slot, _, _)) = self.waiting_gpu.take() {
                self.queue.push((Show::Real(slot), 0));
            }
            self.service_pending(gpu, eng, true)?;
            self.read_gpu_time(gpu);

            // Follow the target if it moved or resized.
            let Some((screen, offset)) = target_geometry(self.target) else { return Ok(true) };
            if screen != self.placed {
                let (w, h) = ((screen.right - screen.left).max(1), (screen.bottom - screen.top).max(1));
                SetWindowPos(self.overlay, Some(HWND_TOPMOST), screen.left, screen.top, w, h, SWP_NOACTIVATE)?;
                if (w as u32, h as u32) != self.bb {
                    self.swap.ResizeBuffers(0, w as u32, h as u32, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
                    self.bb = (w as u32, h as u32);
                }
                self.placed = screen;
            }
            let size = frame.ContentSize()?;
            if size.Width != self.pool_size.Width || size.Height != self.pool_size.Height {
                self.pool.Recreate(&gpu.winrt_device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
                self.pool_size = size;
            }

            // Region of the capture that is the client area, clipped to the flow size.
            let left = offset.0.max(0) as u32;
            let top = offset.1.max(0) as u32;
            let right = (left + self.bb.0).min(size.Width as u32).min(left + eng.size.0);
            let bottom = (top + self.bb.1).min(size.Height as u32).min(top + eng.size.1);
            if right <= left || bottom <= top {
                let _ = frame.Close();
                return Ok(true);
            }
            let content = (right - left, bottom - top);
            if content != self.content {
                // New size: clear both inputs so stale pixels don't confuse the flow.
                for r in eng.in_rtv.iter().chain(eng.flow_rtv.iter()) {
                    gpu.ctx.ClearRenderTargetView(r, &[0.0, 0.0, 0.0, 1.0]);
                }
                self.content = content;
                self.have_prev = false;
            }

            let tex: ID3D11Texture2D = frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()?;
            let slot = self.cur;
            let bx = D3D11_BOX { left, top, front: 0, right, bottom, back: 1 };
            gpu.ctx.CopySubresourceRegion(&eng.color[slot], 0, 0, 0, 0, &tex, 0, Some(&bx));
            // Content time (QPC units) tells the real cadence of the source.
            let ct = frame.SystemRelativeTime()?.duration as i128 * qpf() as i128 / 10_000_000;
            let ct = ct as i64;
            let _ = frame.Close();

            let dt = if self.last_content_time > 0 { (ct - self.last_content_time) as f64 } else { 0.0 };
            self.last_content_time = ct;
            let gap = dt > 0.0 && (dt > qpf() as f64 * 0.1 || (self.interval > 0.0 && dt > self.interval * 3.0));
            if dt > 0.0 && !gap {
                self.interval = if self.interval == 0.0 { dt } else { self.interval * 0.85 + dt * 0.15 };
            }
            // The display can't show more pictures than its refresh rate, so the multiplier
            // drops to what fits (e.g. 60 fps source on 144 Hz: 4x asked, 2x possible).
            // Generating only helps if at least 2x fits.
            let fits = if self.interval > 0.0 { (self.interval / (refresh as f64 * 0.95)).floor() as usize } else { 0 };
            let m = mult.min(fits).max(1);
            let too_fast = self.interval > 0.0 && m < 2;
            if fg_on && self.have_prev && !too_fast && m < mult {
                self.stats.capped += 1;
            }

            let generate = fg_on && self.have_prev && !gap && !too_fast && self.interval > 0.0;
            if fg_on && self.have_prev && gap {
                self.stats.skipped_gap += 1;
            }
            if fg_on && self.have_prev && too_fast {
                self.stats.skipped_fast += 1;
            }

            if generate {
                gpu.ctx.Begin(&self.q_disjoint);
                gpu.ctx.End(&self.q_t0);
                eng.feed_flow_timed(&gpu.ctx, slot, self.content, &self.q_ta)?;
                gpu.ctx.End(&self.q_tb);
                let rtv = self.backbuffer_rtv(gpu)?;
                let (w, h) = (self.content.0.min(self.bb.0), self.content.1.min(self.bb.1));
                let p = interp::Params {
                    tex_inv: [1.0 / eng.size.0 as f32, 1.0 / eng.size.1 as f32],
                    content: [w as f32, h as f32],
                    t: 1.0 / m as f32,
                    grid: eng.grid as f32,
                    flow_max: [(eng.flow.out_w - 1) as f32, (eng.flow.out_h - 1) as f32],
                    tau: eng.tau,
                    mode: 0.0,
                    scale: eng.scale as f32,
                    pad: 0.0,
                };
                let srvs = [&eng.in_srv[1 - slot], &eng.in_srv[slot], &eng.fwd_srv, &eng.bwd_srv];
                // 1st in-between frame straight to the screen, no extra wait.
                eng.interp.draw(&gpu.ctx, &rtv, srvs, &p)?;
                self.swap.Present(0, DXGI_PRESENT(0)).ok()?;
                self.stats.generated += 1;
                // When the 1st in-between frame is done, the stored frames and then the
                // real one are scheduled evenly over one source interval (see
                // service_gpu_done). The clock starts here, not after the extra frames:
                // the GPU runs in order, so they are finished before anything copies them.
                self.done_value += 1;
                self.ctx4.Signal(&self.done_fence, self.done_value)?;
                // 3x/4x: the rest are drawn now and stored until their turn.
                for k in 2..m {
                    let pk = interp::Params { t: k as f32 / m as f32, ..p };
                    eng.interp.draw(&gpu.ctx, &eng.extra_rtv[k - 2], srvs, &pk)?;
                }
                gpu.ctx.End(&self.q_t1);
                gpu.ctx.End(&self.q_disjoint);
                self.q_live = true;
                self.ctx4.Flush();
                self.done_fence.SetEventOnCompletion(self.done_value, self.gpu_event)?;
                self.waiting_gpu = Some((slot, arrival, m - 1));
            } else {
                if fg_on && self.have_prev {
                    // keep the flow's temporal history consistent
                    eng.feed_flow(&gpu.ctx, slot, self.content)?;
                }
                self.show(gpu, eng, Show::Real(slot))?;
            }
            self.cur = 1 - slot;
            self.have_prev = true;
            self.report();
            Ok(true)
        }
    }

    fn report(&mut self) {
        let dt = self.last_report.elapsed().as_secs_f64();
        if dt < 1.0 {
            return;
        }
        let s = &self.stats;
        let src_fps = if self.interval > 0.0 { qpf() as f64 / self.interval } else { 0.0 };
        println!(
            "source {:5.1} fps | shown {:5.1} fps ({} generated) | GPU per source frame {:4.1} ms{} | real frame delayed {:4.1} ms{}{}{}{}",
            src_fps,
            (s.real_shown + s.generated) as f64 / dt,
            s.generated,
            if s.gpu_ms_n > 0 { s.gpu_ms_sum / s.gpu_ms_n as f64 } else { 0.0 },
            if s.gpu_ms_n > 0 && std::env::var("GLIDE_SPLIT").is_ok() {
                let n = s.gpu_ms_n as f64;
                format!(" (downscale {:.2} + flow {:.2} + interp {:.2})", s.split[0] / n, s.split[1] / n, s.split[2] / n)
            } else {
                String::new()
            },
            if s.hold_n > 0 { s.hold_ms_sum / s.hold_n as f64 } else { 0.0 },
            if s.skipped_fast > 0 { format!(" | {} skipped (source already fast)", s.skipped_fast) } else { String::new() },
            if s.skipped_gap > 0 { format!(" | {} skipped (pause in source)", s.skipped_gap) } else { String::new() },
            if s.capped > 0 { format!(" | {} at lower multiplier (display too slow)", s.capped) } else { String::new() },
            if s.dropped_late > 0 { format!(" | {} in-between frames dropped (late)", s.dropped_late) } else { String::new() },
        );
        if WORKER.load(Ordering::Relaxed) {
            // For the window's FPS counter: source fps, shown fps, generated, GPU ms, delay ms.
            println!(
                "@stats {:.1} {:.1} {} {:.2} {:.1}",
                src_fps,
                (s.real_shown + s.generated) as f64 / dt,
                s.generated,
                if s.gpu_ms_n > 0 { s.gpu_ms_sum / s.gpu_ms_n as f64 } else { 0.0 },
                if s.hold_n > 0 { s.hold_ms_sum / s.hold_n as f64 } else { 0.0 },
            );
        }
        self.stats = Stats::default();
        self.last_report = Instant::now();
    }
}

fn window_title(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// Running as the window's hidden worker: commands on stdin, "@..." status lines on stdout.
static WORKER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static COMMANDS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    // No arguments: the window. It runs the frame work in a second copy of this
    // program (--worker), because the flow engine's quality is fixed per process.
    // --cli (or the --title test helper): the old hotkey-only console mode.
    let worker = args.iter().any(|a| a == "--worker");
    if !worker && !args.iter().any(|a| a == "--cli" || a == "--title") {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        return ui::run();
    }
    WORKER.store(worker, Ordering::Relaxed);
    let quality = args.iter().position(|a| a == "--quality").and_then(|i| args.get(i + 1)).map(|s| s.as_str()).unwrap_or("medium");
    let perf = match quality {
        "fast" => nvof::PERF_FAST,
        "slow" => nvof::PERF_SLOW,
        _ => nvof::PERF_MEDIUM,
    };
    // Pictures shown per source frame: 2, 3 or 4 (fixed).
    let mut mult: usize = args.iter().position(|a| a == "--multiplier").and_then(|i| args.get(i + 1)).and_then(|s| s.parse().ok()).unwrap_or(2).clamp(2, 4);
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        RoInitialize(RO_INIT_MULTITHREADED)?;
        let ev = CreateEventW(None, false, false, None)?;
        FRAME_EVENT.store(ev.0 as isize, Ordering::Relaxed);
        let gpu_event = CreateEventW(None, false, false, None)?;
        let timer = CreateWaitableTimerExW(None, PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)?;
        let _ = timeBeginPeriod(1);

        let gpu = create_gpu()?;
        let scale = if args.iter().any(|a| a == "--full-flow") { 1 } else { 2 };
        let mut eng = create_engine(&gpu, perf, scale)?;
        println!("flow quality: {quality}, multiplier {mult}x");
        if worker {
            // Commands arrive one per line; the main loop is woken to run them.
            // stdin closing (the window went away) means quit.
            std::thread::spawn(|| {
                let wake = || {
                    let _ = SetEvent(HANDLE(FRAME_EVENT.load(Ordering::Relaxed) as *mut _));
                };
                for line in std::io::stdin().lines() {
                    let Ok(l) = line else { break };
                    COMMANDS.lock().unwrap().push(l);
                    wake();
                }
                COMMANDS.lock().unwrap().push("quit".into());
                wake();
            });
            println!("@ready");
        } else {
            RegisterHotKey(None, HOTKEY_TOGGLE, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, 'G' as u32)?;
            RegisterHotKey(None, HOTKEY_FG, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, 'F' as u32)?;
            println!("Glide ready. Focus a window and press Ctrl+Alt+G (again to stop). Ctrl+Alt+F turns frame generation on/off. Ctrl+C here to quit.");
        }

        let mut active: Option<Session> = None;
        let mut fg_on = true;
        let mut refresh = refresh_period_qpc();
        // Test helpers: --title <part of window title> attaches without the hotkey,
        // --seconds <n> quits after n seconds.
        let auto_title = args.iter().position(|a| a == "--title").and_then(|i| args.get(i + 1)).cloned();
        let quit_after = args.iter().position(|a| a == "--seconds").and_then(|i| args.get(i + 1)).and_then(|s| s.parse::<f64>().ok());
        let t_start = Instant::now();
        if let Some(part) = &auto_title {
            let mut found = None;
            for _ in 0..50 {
                let mut cur = GetTopWindow(None).unwrap_or_default();
                while !cur.is_invalid() {
                    if IsWindowVisible(cur).as_bool() && window_title(cur).contains(part.as_str()) {
                        found = Some(cur);
                        break;
                    }
                    cur = GetWindow(cur, GW_HWNDNEXT).unwrap_or_default();
                }
                if found.is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            match found {
                Some(h) => {
                    let _ = SetForegroundWindow(h);
                    match start(&gpu, h, timer, gpu_event) {
                        Ok(s) => {
                            println!("capturing \"{}\" (display {:.0} Hz)", window_title(h), qpf() as f64 / refresh as f64);
                            active = Some(s);
                        }
                        Err(e) => println!("could not capture: {e}"),
                    }
                }
                None => println!("no window with \"{part}\" in its title"),
            }
        }
        let mut msg = MSG::default();
        loop {
            if quit_after.is_some_and(|q| t_start.elapsed().as_secs_f64() > q) {
                return Ok(());
            }
            let _ = MsgWaitForMultipleObjectsEx(Some(&[ev, timer, gpu_event]), 250, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return Ok(());
                }
                if msg.message == WM_HOTKEY && msg.wParam.0 as i32 == HOTKEY_TOGGLE {
                    if active.take().is_some() {
                        println!("stopped");
                    } else {
                        let target = GetForegroundWindow();
                        let title = window_title(target);
                        refresh = refresh_period_qpc();
                        match start(&gpu, target, timer, gpu_event) {
                            Ok(s) => {
                                println!("capturing \"{title}\" (display {:.0} Hz)", qpf() as f64 / refresh as f64);
                                active = Some(s);
                            }
                            Err(e) => println!("could not capture \"{title}\": {e}"),
                        }
                    }
                }
                if msg.message == WM_HOTKEY && msg.wParam.0 as i32 == HOTKEY_FG {
                    fg_on = !fg_on;
                    println!("frame generation {}", if fg_on { "ON" } else { "OFF" });
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if worker {
                let cmds = std::mem::take(&mut *COMMANDS.lock().unwrap());
                for c in cmds {
                    let mut it = c.split_whitespace();
                    match (it.next(), it.next()) {
                        (Some("start"), Some(h)) => {
                            active = None;
                            let target = HWND(h.parse::<isize>().unwrap_or(0) as *mut _);
                            refresh = refresh_period_qpc();
                            match start(&gpu, target, timer, gpu_event) {
                                Ok(s) => {
                                    println!("@started");
                                    active = Some(s);
                                }
                                Err(e) => println!("@error {}", e.message().replace(['\r', '\n'], " ")),
                            }
                        }
                        (Some("stop"), _) => active = None,
                        (Some("mult"), Some(n)) => mult = n.parse::<usize>().unwrap_or(2).clamp(2, 4),
                        (Some("gen"), Some(v)) => fg_on = v == "1",
                        (Some("quit"), _) => return Ok(()),
                        _ => {}
                    }
                }
            }
            if let Some(s) = active.as_mut() {
                match s.pump(&gpu, &mut eng, fg_on, mult, refresh) {
                    Ok(true) => {}
                    Ok(false) => {
                        println!("target window closed");
                        println!("@stopped closed");
                        active = None;
                    }
                    Err(e) => {
                        println!("error: {e}; stopping");
                        println!("@stopped error");
                        active = None;
                    }
                }
            }
        }
    }
}

#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(u: u32) -> u32;
}
