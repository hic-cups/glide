// Glide's window and the FPS counter drawn over the target window.
//
// Look: hic-cups' own design (made as an HTML mockup); sizes below are its CSS
// pixels, used as Direct2D DIPs so they scale with the monitor's DPI.
// The frame work itself runs in a hidden second copy of glide.exe (--worker): the flow
// engine's quality is fixed per process, so changing quality restarts the worker.
// Window -> worker: "start <hwnd>", "stop", "mult <n>", "gen 0|1", "quit" on stdin.
// Worker -> window: "@ready", "@started", "@error <text>", "@stopped <why>",
//                   "@stats <src fps> <shown fps> <generated> <gpu ms> <delay ms>".

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;
use windows_numerics::Vector2;

// ---------- design values ----------
const W: f32 = 492.0; // client width (the design's 540px frame minus its 24px padding)
const X0: f32 = 20.0;
const X1: f32 = W - 20.0;
const ROW_H: f32 = 46.0; // window list row: 6 + 34 (two text lines) + 6
const ROWS_SHOWN: usize = 5;
const LIST_H: f32 = 2.0 + 8.0 + ROWS_SHOWN as f32 * ROW_H + (ROWS_SHOWN - 1) as f32 * 2.0;
const SET_ROW_H: f32 = 35.0; // label + hint
const CARD2_H: f32 = 2.0 + 28.0 + 2.0 * SET_ROW_H + 29.0;
const H: f32 = 8.0 + 27.0 + LIST_H + 16.0 + CARD2_H + 16.0 + CARD2_H + 16.0 + 70.0 + 16.0 + 50.0 + 20.0;

const INK: u32 = 0x1A1A1A;
const INK2: u32 = 0x5F5F5F;
const ACCENT: u32 = 0x0067C0;
const LINE: u32 = 0xE3E3E3;
const SOFT: u32 = 0xEDEDED;

const HOTKEY_G: i32 = 1;
const HOTKEY_F: i32 = 2;
const TIMER_LIST: usize = 1;
const TIMER_FOLLOW: usize = 2;
const WM_WORKER: u32 = WM_APP + 1;

const QUALITY: [(&str, &str, &str); 3] =
    [("fast", "Fast", "Lightest on your GPU"), ("medium", "Medium", "Balanced"), ("slow", "Slow", "Best looking, uses the most GPU")];
const TINTS: [u32; 6] = [0xD13D6B, 0x2E8B6B, 0x2F6FC4, 0xB07000, 0x7A4FC4, 0xC4572F];

fn rgb(c: u32) -> D2D1_COLOR_F {
    rgba(c, 1.0)
}
fn rgba(c: u32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: ((c >> 16) & 255) as f32 / 255.0, g: ((c >> 8) & 255) as f32 / 255.0, b: (c & 255) as f32 / 255.0, a }
}
fn rc(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: l, top: t, right: r, bottom: b }
}
fn inside(r: &D2D_RECT_F, x: f32, y: f32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Hit {
    Row(usize),
    Mult(usize),
    Quality(usize),
    Gen,
    Fps,
    Start,
}

struct Win {
    hwnd: HWND,
    title: String,
    exe: String,
}

#[derive(Clone, Copy)]
struct Stats {
    src: f64,
    shown: f64,
    generated: u32,
    gpu: f64,
    delay: f64,
}

#[derive(PartialEq)]
enum Run {
    Off,
    Waiting, // "use the window I focus": waiting for the user to click a window
    On(HWND),
}

struct Worker {
    child: Child,
    stdin: ChildStdin,
    id: u64,
}

struct Fonts {
    t14: IDWriteTextFormat,
    t14b: IDWriteTextFormat,
    t12: IDWriteTextFormat,
    t12b: IDWriteTextFormat,
    t15b: IDWriteTextFormat,
    mono: IDWriteTextFormat,
}

struct App {
    hwnd: HWND,
    counter: HWND,
    d2d: ID2D1Factory,
    dw: IDWriteFactory,
    wic: IWICImagingFactory,
    f: Fonts,
    rt: Option<ID2D1HwndRenderTarget>,
    brush: Option<ID2D1SolidColorBrush>,
    rt_dpi: f32,
    counter_rt: ID2D1DCRenderTarget,
    icons: HashMap<isize, Option<ID2D1Bitmap>>,
    wins: Vec<Win>,
    sel: Option<HWND>, // None = "use the window I focus"
    scroll: usize,
    mult: usize,
    quality: usize,
    fgen: bool,
    fps: bool,
    run: Run,
    run_title: String,
    note: Option<String>, // last error, shown in the status line
    stats: Option<Stats>,
    hits: Vec<(D2D_RECT_F, Hit)>,
    list_rect: D2D_RECT_F,
    worker: Option<Worker>,
    next_id: u64,
    tx: Sender<(u64, Option<String>)>,
    rx: Receiver<(u64, Option<String>)>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

// ---------- window list ----------

fn window_text(h: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn class_name(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn exe_name(h: HWND) -> (u32, String) {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let mut name = String::new();
        if let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok() {
                let full = String::from_utf16_lossy(&buf[..len as usize]);
                name = full.rsplit('\\').next().unwrap_or("").to_string();
            }
            let _ = CloseHandle(p);
        }
        (pid, name)
    }
}

/// A normal app window someone could want to scale (what Alt+Tab would show).
fn listable(h: HWND) -> bool {
    unsafe {
        if !IsWindowVisible(h).as_bool() {
            return false;
        }
        if GetWindow(h, GW_OWNER).is_ok_and(|o| !o.is_invalid()) {
            return false;
        }
        if (GetWindowLongW(h, GWL_EXSTYLE) as u32) & WS_EX_TOOLWINDOW.0 != 0 {
            return false;
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut _, 4);
        if cloaked != 0 {
            return false;
        }
        let cls = class_name(h);
        if matches!(cls.as_str(), "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "Progman" | "WorkerW") {
            return false;
        }
        !window_text(h).trim().is_empty()
    }
}

fn list_windows() -> Vec<Win> {
    unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> BOOL {
        unsafe {
            let v = &mut *(l.0 as *mut Vec<HWND>);
            v.push(h);
        }
        TRUE
    }
    let mut all: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut all as *mut _ as isize));
    }
    let me = unsafe { GetCurrentProcessId() };
    let mut out = Vec::new();
    for h in all {
        if !listable(h) {
            continue;
        }
        let (pid, exe) = exe_name(h);
        if pid == me {
            continue;
        }
        out.push(Win { hwnd: h, title: window_text(h), exe });
    }
    out
}

fn letter_of(title: &str) -> String {
    title.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().to_string()).unwrap_or("?".into())
}

fn tint_of(exe: &str) -> u32 {
    let h = exe.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    TINTS[h as usize % TINTS.len()]
}

// ---------- app icon (the design's two overlapping squares) ----------

fn make_icon(size: i32) -> HICON {
    let s = size as f32 / 16.0;
    // rounded-rect test in the design's 16x16 space
    let inrr = |x: f32, y: f32, l: f32, t: f32, w: f32, h: f32, r: f32| -> bool {
        if x < l || y < t || x > l + w || y > t + h {
            return false;
        }
        let cx = x.clamp(l + r, l + w - r);
        let cy = y.clamp(t + r, t + h - r);
        (x - cx).powi(2) + (y - cy).powi(2) <= r * r
    };
    let mut px = vec![0u32; (size * size) as usize];
    for py in 0..size {
        for pxx in 0..size {
            let (mut r, mut g, mut b, mut n) = (0f32, 0f32, 0f32, 0f32);
            for sy in 0..4 {
                for sx in 0..4 {
                    let x = (pxx as f32 + (sx as f32 + 0.5) / 4.0) / s;
                    let y = (py as f32 + (sy as f32 + 0.5) / 4.0) / s;
                    let c = if inrr(x, y, 5.0, 4.0, 9.0, 9.0, 2.0) {
                        Some(ACCENT)
                    } else if inrr(x, y, 1.0, 3.0, 9.0, 9.0, 2.0) {
                        Some(0x9CC3EE)
                    } else {
                        None
                    };
                    if let Some(c) = c {
                        r += ((c >> 16) & 255) as f32;
                        g += ((c >> 8) & 255) as f32;
                        b += (c & 255) as f32;
                        n += 1.0;
                    }
                }
            }
            if n > 0.0 {
                let a = (n / 16.0 * 255.0).round() as u32;
                px[(py * size + pxx) as usize] =
                    (a << 24) | (((r / n) as u32) << 16) | (((g / n) as u32) << 8) | (b / n) as u32;
            }
        }
    }
    unsafe {
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let color = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap_or_default();
        if !bits.is_null() {
            std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u32, px.len());
        }
        let zeros = vec![0u8; (size * size / 8 + 64) as usize];
        let mask = CreateBitmap(size, size, 1, 1, Some(zeros.as_ptr() as *const _));
        let ii = ICONINFO { fIcon: TRUE, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&ii).unwrap_or_default();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

// ---------- the app ----------

impl App {
    fn font(dw: &IDWriteFactory, family: PCWSTR, weight: DWRITE_FONT_WEIGHT, size: f32) -> Result<IDWriteTextFormat> {
        unsafe {
            let f = dw.CreateTextFormat(family, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
            f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            let sign = dw.CreateEllipsisTrimmingSign(&f)?;
            let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
            f.SetTrimming(&trim, &sign)?;
            Ok(f)
        }
    }

    fn new(hwnd: HWND, counter: HWND) -> Result<App> {
        unsafe {
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let ui = w!("Segoe UI Variable Text");
            let f = Fonts {
                t14: Self::font(&dw, ui, DWRITE_FONT_WEIGHT_NORMAL, 14.0)?,
                t14b: Self::font(&dw, ui, DWRITE_FONT_WEIGHT_SEMI_BOLD, 14.0)?,
                t12: Self::font(&dw, ui, DWRITE_FONT_WEIGHT_NORMAL, 12.0)?,
                t12b: Self::font(&dw, ui, DWRITE_FONT_WEIGHT_SEMI_BOLD, 12.0)?,
                t15b: Self::font(&dw, ui, DWRITE_FONT_WEIGHT_SEMI_BOLD, 15.0)?,
                mono: Self::font(&dw, w!("Consolas"), DWRITE_FONT_WEIGHT_BOLD, 18.0)?,
            };
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                ..Default::default()
            };
            let counter_rt = d2d.CreateDCRenderTarget(&props)?;
            counter_rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let (tx, rx) = channel();
            Ok(App {
                hwnd,
                counter,
                d2d,
                dw,
                wic,
                f,
                rt: None,
                brush: None,
                rt_dpi: 96.0,
                counter_rt,
                icons: HashMap::new(),
                wins: Vec::new(),
                sel: None,
                scroll: 0,
                mult: 2,
                quality: 1,
                fgen: true,
                fps: true,
                run: Run::Off,
                run_title: String::new(),
                note: None,
                stats: None,
                hits: Vec::new(),
                list_rect: rc(0.0, 0.0, 0.0, 0.0),
                worker: None,
                next_id: 1,
                tx,
                rx,
            })
        }
    }

    // ----- worker -----

    fn spawn_worker(&mut self) {
        let Ok(exe) = std::env::current_exe() else { return };
        let child = Command::new(exe)
            .args(["--worker", "--quality", QUALITY[self.quality].0, "--multiplier", &self.mult.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                self.note = Some(format!("Could not start the engine: {e}"));
                return;
            }
        };
        let id = self.next_id;
        self.next_id += 1;
        let stdout = child.stdout.take().unwrap();
        let stdin = child.stdin.take().unwrap();
        let tx = self.tx.clone();
        let hwnd = self.hwnd.0 as isize;
        std::thread::spawn(move || {
            let post = || unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_WORKER, WPARAM(0), LPARAM(0));
            };
            for line in BufReader::new(stdout).lines() {
                let Ok(l) = line else { break };
                if l.starts_with('@') {
                    let _ = tx.send((id, Some(l)));
                    post();
                }
            }
            let _ = tx.send((id, None));
            post();
        });
        self.worker = Some(Worker { child, stdin, id });
        self.send(&format!("gen {}", self.fgen as u8));
    }

    /// Stop the worker and wait for it to exit: a second flow session must never
    /// overlap the first (it hangs the GPU on this driver).
    fn stop_worker(&mut self) {
        if let Some(Worker { mut child, mut stdin, .. }) = self.worker.take() {
            let _ = writeln!(stdin, "quit");
            let _ = stdin.flush();
            drop(stdin);
            for _ in 0..100 {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn send(&mut self, cmd: &str) {
        if let Some(w) = &mut self.worker {
            let _ = writeln!(w.stdin, "{cmd}");
            let _ = w.stdin.flush();
        }
    }

    fn worker_lines(&mut self) {
        while let Ok((id, line)) = self.rx.try_recv() {
            if self.worker.as_ref().map(|w| w.id) != Some(id) {
                continue; // from a worker we already replaced
            }
            let Some(line) = line else {
                // the worker died: say so and get a fresh one ready
                self.worker = None;
                if self.run != Run::Off {
                    self.set_off();
                }
                self.note = Some("The engine stopped unexpectedly and was restarted".into());
                self.spawn_worker();
                continue;
            };
            let mut it = line.splitn(2, ' ');
            match (it.next().unwrap_or(""), it.next().unwrap_or("")) {
                ("@stats", rest) => {
                    let v: Vec<f64> = rest.split_whitespace().filter_map(|s| s.parse().ok()).collect();
                    if v.len() == 5 {
                        self.stats = Some(Stats { src: v[0], shown: v[1], generated: v[2] as u32, gpu: v[3], delay: v[4] });
                        self.update_counter();
                    }
                }
                ("@error", rest) => {
                    self.set_off();
                    self.note = Some(format!("Could not capture that window: {rest}"));
                }
                ("@stopped", why) => {
                    if self.run != Run::Off {
                        self.set_off();
                        self.note = Some(if why == "closed" { "Stopped: the window was closed".into() } else { "Stopped after an error".into() });
                    }
                }
                _ => {}
            }
            self.invalidate();
        }
    }

    // ----- running -----

    fn start_on(&mut self, target: HWND) {
        self.run_title = window_text(target);
        self.run = Run::On(target);
        self.note = None;
        self.stats = None;
        self.send(&format!("start {}", target.0 as isize));
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_FOLLOW, 100, None);
        }
    }

    fn set_off(&mut self) {
        self.run = Run::Off;
        self.stats = None;
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_FOLLOW);
            let _ = ShowWindow(self.counter, SW_HIDE);
        }
    }

    fn stop(&mut self) {
        self.send("stop");
        self.set_off();
    }

    /// Start button or Ctrl+Alt+G. `fg`: the window in front when the hotkey was pressed.
    fn toggle(&mut self, fg: Option<HWND>) {
        if self.run != Run::Off {
            self.stop();
            return;
        }
        match self.sel {
            Some(h) => self.start_on(h),
            None => match fg {
                Some(h) if self.is_target(h) => self.start_on(h),
                _ => {
                    // wait for the user to click the window they want
                    self.run = Run::Waiting;
                    self.note = None;
                    unsafe {
                        SetTimer(Some(self.hwnd), TIMER_FOLLOW, 100, None);
                    }
                }
            },
        }
    }

    fn is_target(&self, h: HWND) -> bool {
        !h.is_invalid() && h != self.hwnd && listable(h) && exe_name(h).0 != unsafe { GetCurrentProcessId() }
    }

    fn follow_tick(&mut self) {
        match self.run {
            Run::Waiting => {
                let fg = unsafe { GetForegroundWindow() };
                if self.is_target(fg) {
                    self.start_on(fg);
                    self.invalidate();
                }
            }
            Run::On(_) => self.place_counter(),
            Run::Off => {}
        }
    }

    fn set_quality(&mut self, q: usize) {
        if q == self.quality {
            return;
        }
        self.quality = q;
        // Quality is fixed inside a flow session: restart the worker and pick up where we were.
        let was = match self.run {
            Run::On(h) => Some(h),
            _ => None,
        };
        self.stop_worker();
        self.spawn_worker();
        if let Some(h) = was {
            self.start_on(h);
        }
    }

    fn refresh_list(&mut self) {
        let wins = list_windows();
        let same = wins.len() == self.wins.len() && wins.iter().zip(&self.wins).all(|(a, b)| a.hwnd == b.hwnd && a.title == b.title);
        if same {
            return;
        }
        self.wins = wins;
        if let Some(s) = self.sel {
            if !self.wins.iter().any(|w| w.hwnd == s) {
                self.sel = None;
            }
        }
        let live: Vec<isize> = self.wins.iter().map(|w| w.hwnd.0 as isize).collect();
        self.icons.retain(|k, _| live.contains(k));
        self.scroll = self.scroll.min((self.wins.len() + 1).saturating_sub(ROWS_SHOWN));
        self.invalidate();
    }

    fn invalidate(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn click(&mut self, x: f32, y: f32) {
        let Some(&(_, hit)) = self.hits.iter().find(|(r, _)| inside(r, x, y)) else { return };
        match hit {
            Hit::Row(0) => self.sel = None,
            Hit::Row(i) => self.sel = self.wins.get(i - 1).map(|w| w.hwnd),
            Hit::Mult(i) => {
                self.mult = i + 2;
                self.send(&format!("mult {}", self.mult));
            }
            Hit::Quality(i) => self.set_quality(i),
            Hit::Gen => {
                self.fgen = !self.fgen;
                self.send(&format!("gen {}", self.fgen as u8));
                self.update_counter();
            }
            Hit::Fps => {
                self.fps = !self.fps;
                self.update_counter();
            }
            Hit::Start => self.toggle(None),
        }
        self.invalidate();
    }

    fn wheel(&mut self, x: f32, y: f32, notches: i32) {
        if !inside(&self.list_rect, x, y) {
            return;
        }
        let max = (self.wins.len() + 1).saturating_sub(ROWS_SHOWN) as i32;
        self.scroll = (self.scroll as i32 - notches).clamp(0, max) as usize;
        self.invalidate();
    }

    // ----- drawing helpers -----

    fn rt(&self) -> &ID2D1HwndRenderTarget {
        self.rt.as_ref().unwrap()
    }

    fn color(&self, c: D2D1_COLOR_F) -> &ID2D1SolidColorBrush {
        let b = self.brush.as_ref().unwrap();
        unsafe { b.SetColor(&c) };
        b
    }

    fn fill(&self, r: D2D_RECT_F, radius: f32, c: u32) {
        unsafe {
            self.rt().FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius }, self.color(rgb(c)));
        }
    }

    fn stroke(&self, r: D2D_RECT_F, radius: f32, c: u32) {
        // 1px border inside the box, like CSS
        let r = rc(r.left + 0.5, r.top + 0.5, r.right - 0.5, r.bottom - 0.5);
        unsafe {
            self.rt().DrawRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: radius - 0.5, radiusY: radius - 0.5 }, self.color(rgb(c)), 1.0, None);
        }
    }

    fn layout(&self, s: &str, f: &IDWriteTextFormat, maxw: f32) -> IDWriteTextLayout {
        unsafe { self.dw.CreateTextLayout(&wide(s), f, maxw.max(1.0), 200.0).unwrap() }
    }

    /// (width including trailing spaces, line height)
    fn measure(&self, s: &str, f: &IDWriteTextFormat) -> (f32, f32) {
        let l = self.layout(s, f, 4000.0);
        let mut m = DWRITE_TEXT_METRICS::default();
        unsafe {
            let _ = l.GetMetrics(&mut m);
        }
        (m.widthIncludingTrailingWhitespace, m.height)
    }

    /// Text with its line box vertically centred on `cy`, cut with "…" past `maxw`.
    fn text(&self, s: &str, f: &IDWriteTextFormat, x: f32, cy: f32, maxw: f32, c: u32) {
        let l = self.layout(s, f, maxw);
        let mut m = DWRITE_TEXT_METRICS::default();
        unsafe {
            let _ = l.GetMetrics(&mut m);
            self.rt().DrawTextLayout(Vector2 { x: x, y: cy - m.height / 2.0 }, &l, self.color(rgb(c)), D2D1_DRAW_TEXT_OPTIONS_NONE);
        }
    }

    fn icon_for(&mut self, h: HWND) -> Option<ID2D1Bitmap> {
        let key = h.0 as isize;
        if let Some(b) = self.icons.get(&key) {
            return b.clone();
        }
        let b = unsafe {
            let mut res = 0usize;
            let _ = SendMessageTimeoutW(h, WM_GETICON, WPARAM(ICON_BIG as usize), LPARAM(0), SMTO_ABORTIFHUNG, 50, Some(&mut res));
            if res == 0 {
                res = GetClassLongPtrW(h, GCLP_HICON);
            }
            if res == 0 {
                let _ = SendMessageTimeoutW(h, WM_GETICON, WPARAM(ICON_SMALL2 as usize), LPARAM(0), SMTO_ABORTIFHUNG, 50, Some(&mut res));
            }
            if res == 0 {
                None
            } else {
                (|| -> Result<ID2D1Bitmap> {
                    let wb = self.wic.CreateBitmapFromHICON(HICON(res as *mut _))?;
                    let conv = self.wic.CreateFormatConverter()?;
                    conv.Initialize(&wb, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
                    self.rt().CreateBitmapFromWicBitmap(&conv, None)
                })()
                .ok()
            }
        };
        self.icons.insert(key, b.clone());
        b
    }

    fn ensure_rt(&mut self) -> Result<()> {
        unsafe {
            let dpi = GetDpiForWindow(self.hwnd) as f32;
            let mut cr = RECT::default();
            GetClientRect(self.hwnd, &mut cr)?;
            let size = D2D_SIZE_U { width: (cr.right - cr.left).max(1) as u32, height: (cr.bottom - cr.top).max(1) as u32 };
            if let Some(rt) = &self.rt {
                let cur = rt.GetPixelSize();
                if cur.width != size.width || cur.height != size.height {
                    rt.Resize(&size)?;
                }
                if dpi != self.rt_dpi {
                    rt.SetDpi(dpi, dpi);
                    self.rt_dpi = dpi;
                }
                return Ok(());
            }
            let props = D2D1_RENDER_TARGET_PROPERTIES { dpiX: dpi, dpiY: dpi, ..Default::default() };
            let hp = D2D1_HWND_RENDER_TARGET_PROPERTIES { hwnd: self.hwnd, pixelSize: size, presentOptions: D2D1_PRESENT_OPTIONS_NONE };
            let rt = self.d2d.CreateHwndRenderTarget(&props, &hp)?;
            self.brush = Some(rt.CreateSolidColorBrush(&rgb(0), None)?);
            self.rt = Some(rt);
            self.rt_dpi = dpi;
            self.icons.clear();
            Ok(())
        }
    }

    // ----- the window -----

    fn paint(&mut self) -> Result<()> {
        self.ensure_rt()?;
        unsafe {
            self.rt().BeginDraw();
            self.rt().Clear(Some(&rgb(0xF3F3F3)));
        }
        self.hits.clear();
        let mut y = 8.0;

        // 1. window list
        self.text("Window to scale", &self.f.t14b.clone(), X0 + 2.0, y + 9.5, 400.0, INK);
        y += 27.0;
        let card = rc(X0, y, X1, y + LIST_H);
        self.fill(card, 8.0, 0xFFFFFF);
        self.stroke(card, 8.0, LINE);
        self.list_rect = card;
        let total = self.wins.len() + 1;
        let end = total.min(self.scroll + ROWS_SHOWN);
        for i in self.scroll..end {
            let ry = y + 5.0 + (i - self.scroll) as f32 * (ROW_H + 2.0);
            let row = rc(X0 + 5.0, ry, X1 - 5.0, ry + ROW_H);
            let selected = match (i, self.sel) {
                (0, None) => true,
                (0, Some(_)) => false,
                (i, Some(s)) => self.wins[i - 1].hwnd == s,
                _ => false,
            };
            if selected {
                self.fill(row, 4.0, 0xEAEAEA);
                self.fill(rc(row.left, ry + 10.0, row.left + 3.0, ry + ROW_H - 10.0), 1.5, ACCENT);
            }
            let (title, sub, hwnd) = if i == 0 {
                ("Use the window I focus".to_string(), "Picks the window in front when you press Ctrl+Alt+G".to_string(), None)
            } else {
                let w = &self.wins[i - 1];
                (w.title.clone(), w.exe.clone(), Some(w.hwnd))
            };
            let ix = row.left + 14.0;
            let cy = ry + ROW_H / 2.0;
            let tile = rc(ix, cy - 14.0, ix + 28.0, cy + 14.0);
            let icon = hwnd.and_then(|h| self.icon_for(h));
            if let Some(b) = icon {
                unsafe {
                    self.rt().DrawBitmap(&b, Some(&rc(ix + 2.0, cy - 12.0, ix + 26.0, cy + 12.0)), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
                }
            } else {
                let (letter, tint) = if i == 0 { ("↗".to_string(), INK2) } else { (letter_of(&title), tint_of(&sub)) };
                self.fill(tile, 6.0, tint);
                let (lw, _) = self.measure(&letter, &self.f.t14b);
                self.text(&letter, &self.f.t14b.clone(), ix + 14.0 - lw / 2.0, cy, 28.0, 0xFFFFFF);
            }
            let tx = ix + 28.0 + 12.0;
            let tw = row.right - 12.0 - tx;
            self.text(&title, &self.f.t14.clone(), tx, cy - 8.0, tw, INK);
            self.text(&sub, &self.f.t12.clone(), tx, cy + 9.0, tw, INK2);
            self.hits.push((row, Hit::Row(i)));
        }
        if total > ROWS_SHOWN {
            // thin scroll position bar on the right edge of the list
            let inner = LIST_H - 16.0;
            let bar = inner * ROWS_SHOWN as f32 / total as f32;
            let top = y + 8.0 + (inner - bar) * self.scroll as f32 / (total - ROWS_SHOWN) as f32;
            self.fill(rc(X1 - 5.0, top, X1 - 3.0, top + bar), 1.0, 0xC8C8C8);
        }
        y += LIST_H + 16.0;

        // 2. multiplier + quality
        let card = rc(X0, y, X1, y + CARD2_H);
        self.fill(card, 8.0, 0xFFFFFF);
        self.stroke(card, 8.0, LINE);
        let r1 = y + 15.0;
        self.setting_label("Multiplier", "Frames shown per game frame", r1, 200.0);
        let mults = ["2×", "3×", "4×"];
        self.segmented(r1 + SET_ROW_H / 2.0, &mults, 56.0, self.mult - 2, Hit::Mult);
        let d = r1 + SET_ROW_H + 14.0;
        self.fill(rc(X0 + 17.0, d, X1 - 17.0, d + 1.0), 0.0, SOFT);
        let r2 = d + 15.0;
        self.setting_label("Quality", QUALITY[self.quality].2, r2, 200.0);
        let qs = [QUALITY[0].1, QUALITY[1].1, QUALITY[2].1];
        self.segmented(r2 + SET_ROW_H / 2.0, &qs, 66.0, self.quality, Hit::Quality);
        y += CARD2_H + 16.0;

        // 3. switches
        let card = rc(X0, y, X1, y + CARD2_H);
        self.fill(card, 8.0, 0xFFFFFF);
        self.stroke(card, 8.0, LINE);
        let r1 = y + 15.0;
        self.setting_label("Frame generation", "Turn off to compare with the original picture", r1, 330.0);
        self.switch(r1, self.fgen, Hit::Gen);
        let d = r1 + SET_ROW_H + 14.0;
        self.fill(rc(X0 + 17.0, d, X1 - 17.0, d + 1.0), 0.0, SOFT);
        let r2 = d + 15.0;
        self.setting_label("FPS counter", "Show a small counter in the corner of the window", r2, 330.0);
        self.switch(r2, self.fps, Hit::Fps);
        y += CARD2_H + 16.0;

        // 4. start / stop
        let running = self.run != Run::Off;
        let b = rc(X0, y, X1, y + 44.0);
        let (bg, border) = if running { (0xC42B1C, 0xA8241A) } else { (ACCENT, 0x005AA8) };
        self.fill(b, 6.0, bg);
        self.stroke(b, 6.0, border);
        let label = if running { "Stop" } else { "Start" };
        let (lw, _) = self.measure(label, &self.f.t15b);
        let gx = (X0 + X1) / 2.0 - (14.0 + 10.0 + lw) / 2.0;
        let cy = y + 22.0;
        if running {
            self.fill(rc(gx + 2.0, cy - 5.0, gx + 12.0, cy + 5.0), 1.5, 0xFFFFFF);
        } else {
            self.play_icon(gx, cy - 7.0);
        }
        self.text(label, &self.f.t15b.clone(), gx + 24.0, cy, 200.0, 0xFFFFFF);
        self.hits.push((b, Hit::Start));
        y += 44.0 + 10.0;

        let (dot, status) = self.status();
        let cy = y + 8.0;
        unsafe {
            let e = D2D1_ELLIPSE { point: Vector2 { x: X0 + 6.0, y: cy }, radiusX: 4.0, radiusY: 4.0 };
            self.rt().FillEllipse(&e, self.color(rgb(dot)));
        }
        self.text(&status, &self.f.t12.clone(), X0 + 18.0, cy, X1 - X0 - 18.0, INK2);
        y += 16.0 + 16.0;

        // 5. hotkey footer
        self.fill(rc(X0, y, X1, y + 1.0), 0.0, LINE);
        self.footer(y + 11.0);

        unsafe {
            if let Err(e) = self.rt().EndDraw(None, None) {
                if e.code() == D2DERR_RECREATE_TARGET {
                    self.rt = None;
                    self.brush = None;
                    self.icons.clear();
                }
            }
        }
        Ok(())
    }

    fn status(&self) -> (u32, String) {
        if let Some(n) = &self.note {
            return (0xC42B1C, n.clone());
        }
        let sel_title = self.sel.and_then(|s| self.wins.iter().find(|w| w.hwnd == s)).map(|w| w.title.clone());
        match (&self.run, sel_title) {
            (Run::On(_), _) => (0x0F7B0F, format!("Running on {}", self.run_title)),
            (Run::Waiting, _) => (0x0F7B0F, "Waiting: click the window you want to scale".into()),
            (Run::Off, Some(t)) => (0x9A9A9A, format!("Not running. Ready for {t}")),
            (Run::Off, None) => (0x9A9A9A, "Not running. Will use the window you focus".into()),
        }
    }

    fn setting_label(&self, title: &str, hint: &str, top: f32, maxw: f32) {
        self.text(title, &self.f.t14.clone(), X0 + 17.0, top + 9.5, 240.0, INK);
        self.text(hint, &self.f.t12.clone(), X0 + 17.0, top + 9.5 + 18.0, maxw, INK2);
    }

    fn segmented(&mut self, cy: f32, labels: &[&str], bw: f32, on: usize, hit: fn(usize) -> Hit) {
        let n = labels.len() as f32;
        let right = X1 - 17.0;
        let left = right - (2.0 + n * bw + (n - 1.0) * 2.0 + 2.0);
        self.fill(rc(left, cy - 17.0, right, cy + 17.0), 6.0, SOFT);
        for (i, l) in labels.iter().enumerate() {
            let bx = left + 2.0 + i as f32 * (bw + 2.0);
            let b = rc(bx, cy - 15.0, bx + bw, cy + 15.0);
            let fg = if i == on {
                self.fill(b, 4.0, ACCENT);
                0xFFFFFF
            } else {
                INK
            };
            let (lw, _) = self.measure(l, &self.f.t14);
            self.text(l, &self.f.t14.clone(), bx + bw / 2.0 - lw / 2.0, cy, bw, fg);
            self.hits.push((b, hit(i)));
        }
    }

    fn switch(&mut self, top: f32, on: bool, hit: Hit) {
        let cy = top + SET_ROW_H / 2.0;
        let right = X1 - 17.0;
        let sw = rc(right - 40.0, cy - 10.0, right, cy + 10.0);
        let word = if on { "On" } else { "Off" };
        let (ww, _) = self.measure(word, &self.f.t12);
        self.text(word, &self.f.t12.clone(), sw.left - 10.0 - ww, cy, 30.0, INK2);
        let kx = if on {
            self.fill(sw, 10.0, ACCENT);
            right - 1.0 - 3.0 - 6.0
        } else {
            self.stroke(sw, 10.0, 0x6B6B6B);
            sw.left + 1.0 + 3.0 + 6.0
        };
        unsafe {
            let e = D2D1_ELLIPSE { point: Vector2 { x: kx, y: cy }, radiusX: 6.0, radiusY: 6.0 };
            self.rt().FillEllipse(&e, self.color(rgb(if on { 0xFFFFFF } else { 0x3A3A3A })));
        }
        // the whole row toggles, not just the small switch
        self.hits.push((rc(X0 + 1.0, top - 6.0, X1 - 1.0, top + SET_ROW_H + 6.0), hit));
    }

    fn play_icon(&self, x: f32, y: f32) {
        // the design's path "M3 1.5v11l9-5.5z" in a 14x14 box
        unsafe {
            let Ok(g) = self.d2d.CreatePathGeometry() else { return };
            let Ok(sink) = g.Open() else { return };
            sink.BeginFigure(Vector2 { x: x + 3.0, y: y + 1.5 }, D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLine(Vector2 { x: x + 3.0, y: y + 12.5 });
            sink.AddLine(Vector2 { x: x + 12.0, y: y + 7.0 });
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            let _ = sink.Close();
            self.rt().FillGeometry(&g, self.color(rgb(0xFFFFFF)), None);
        }
    }

    /// "[Ctrl] + [Alt] + [G] start or stop. ..." wrapped over the footer width.
    fn footer(&self, top: f32) {
        enum T<'a> {
            K(&'a str),
            Wd(&'a str),
        }
        use T::*;
        let toks = [
            K("Ctrl"), Wd("+"), K("Alt"), Wd("+"), K("G"), Wd("start"), Wd("or"), Wd("stop."),
            K("Ctrl"), Wd("+"), K("Alt"), Wd("+"), K("F"), Wd("turn"), Wd("frame"), Wd("generation"), Wd("on"), Wd("or"), Wd("off."),
            Wd("Both"), Wd("work"), Wd("without"), Wd("this"), Wd("window."),
        ];
        let space = self.measure(" ", &self.f.t12).0;
        let lh = 19.2;
        let (left, right) = (X0 + 2.0, X1 - 2.0);
        let (mut x, mut line) = (left, 0);
        for t in toks {
            let w = match t {
                K(s) => self.measure(s, &self.f.t12b).0 + 12.0,
                Wd(s) => self.measure(s, &self.f.t12).0,
            };
            if x + w > right && x > left {
                x = left;
                line += 1;
            }
            let cy = top + line as f32 * lh + lh / 2.0;
            match t {
                K(s) => {
                    let b = rc(x, cy - 9.0, x + w, cy + 9.0);
                    self.fill(b, 4.0, 0xD1D1D1);
                    self.fill(rc(b.left + 1.0, b.top + 1.0, b.right - 1.0, b.bottom - 2.0), 3.0, 0xFFFFFF);
                    self.text(s, &self.f.t12b.clone(), x + 6.0, cy - 0.5, w, INK);
                }
                Wd(s) => self.text(s, &self.f.t12.clone(), x, cy, w + 4.0, INK2),
            }
            x += w + space;
        }
    }

    // ----- FPS counter over the target window -----

    fn counter_segments(&self) -> Option<Vec<(String, f32, bool, u32)>> {
        let Run::On(target) = self.run else { return None };
        let s = self.stats?;
        if !self.fps || unsafe { IsIconic(target).as_bool() } {
            return None;
        }
        let gray = 0xB5B5B5;
        if self.fgen && s.generated > 0 {
            Some(vec![
                (format!("{:.0}", s.src), 18.0, false, gray),
                ("→".into(), 18.0, true, 0x6CCB5F),
                (format!("{:.0}", s.shown), 18.0, true, 0xFFFFFF),
                ("fps".into(), 12.0, false, gray),
                (format!("· GPU {:.1} ms · +{:.0} ms", s.gpu, s.delay), 12.0, false, gray),
            ])
        } else {
            let fps = if s.src > 0.0 { s.src } else { s.shown };
            Some(vec![(format!("{fps:.0}"), 18.0, true, 0xFFFFFF), ("fps".into(), 12.0, false, gray)])
        }
    }

    fn update_counter(&mut self) {
        let Some(segs) = self.counter_segments() else {
            unsafe {
                let _ = ShowWindow(self.counter, SW_HIDE);
            }
            return;
        };
        let Run::On(target) = self.run else { return };
        let _ = self.draw_counter(target, &segs);
    }

    fn draw_counter(&self, target: HWND, segs: &[(String, f32, bool, u32)]) -> Result<()> {
        unsafe {
            // one text run; gaps are 12px spaces (about the design's 6px flex gap)
            let mut text = String::new();
            let mut ranges = Vec::new();
            for (i, (s, size, bold, c)) in segs.iter().enumerate() {
                if i > 0 {
                    let at = text.encode_utf16().count() as u32;
                    text.push(' ');
                    ranges.push((at, 1, 12.0, false, 0xFFFFFF));
                }
                let at = text.encode_utf16().count() as u32;
                text.push_str(s);
                ranges.push((at, s.encode_utf16().count() as u32, *size, *bold, *c));
            }
            let l = self.dw.CreateTextLayout(&wide(&text), &self.f.mono, 2000.0, 200.0)?;
            let rt = &self.counter_rt;
            for &(start, len, size, bold, c) in &ranges {
                let r = DWRITE_TEXT_RANGE { startPosition: start, length: len };
                l.SetFontSize(size, r)?;
                l.SetFontWeight(if bold { DWRITE_FONT_WEIGHT_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL }, r)?;
                let b = rt.CreateSolidColorBrush(&rgb(c), None)?;
                l.SetDrawingEffect(&b.cast::<IUnknown>()?, r)?;
            }
            let mut m = DWRITE_TEXT_METRICS::default();
            l.GetMetrics(&mut m)?;
            let dpi = GetDpiForWindow(target).max(96) as f32;
            let k = dpi / 96.0;
            let (bw, bh) = (m.width + 20.0, m.height + 8.0);
            let (pw, ph) = ((bw * k).ceil() as i32, (bh * k).ceil() as i32);

            let bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: pw,
                    biHeight: -ph,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let dc = CreateCompatibleDC(None);
            let old = SelectObject(dc, dib.into());
            rt.SetDpi(dpi, dpi);
            rt.BindDC(dc, &RECT { left: 0, top: 0, right: pw, bottom: ph })?;
            rt.BeginDraw();
            rt.Clear(Some(&rgba(0, 0.0)));
            let bg = rt.CreateSolidColorBrush(&rgba(0x141414, 0.72), None)?;
            rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rc(0.0, 0.0, bw, bh), radiusX: 4.0, radiusY: 4.0 }, &bg);
            rt.DrawTextLayout(Vector2 { x: 10.0, y: 4.0 }, &l, &bg, D2D1_DRAW_TEXT_OPTIONS_NONE);
            let res = rt.EndDraw(None, None);

            let mut o = POINT { x: 0, y: 0 };
            let _ = ClientToScreen(target, &mut o);
            let pos = POINT { x: o.x + (12.0 * k) as i32, y: o.y + (12.0 * k) as i32 };
            let size = SIZE { cx: pw, cy: ph };
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
            let up = if res.is_ok() {
                UpdateLayeredWindow(self.counter, None, Some(&pos), Some(&size), Some(dc), Some(&POINT { x: 0, y: 0 }), COLORREF(0), Some(&blend), ULW_ALPHA)
            } else {
                res
            };
            SelectObject(dc, old);
            let _ = DeleteDC(dc);
            let _ = DeleteObject(dib.into());
            up?;
            let _ = SetWindowPos(self.counter, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
            Ok(())
        }
    }

    /// Keep the counter in the target's corner when the window moves.
    fn place_counter(&self) {
        let Run::On(target) = self.run else { return };
        unsafe {
            if !IsWindowVisible(self.counter).as_bool() {
                return;
            }
            if IsIconic(target).as_bool() {
                let _ = ShowWindow(self.counter, SW_HIDE);
                return;
            }
            let k = GetDpiForWindow(target).max(96) as f32 / 96.0;
            let mut o = POINT { x: 0, y: 0 };
            let _ = ClientToScreen(target, &mut o);
            let _ = SetWindowPos(
                self.counter,
                Some(HWND_TOPMOST),
                o.x + (12.0 * k) as i32,
                o.y + (12.0 * k) as i32,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    fn handle(&mut self, h: HWND, m: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
        let dip = |px: i32| px as f32 * 96.0 / unsafe { GetDpiForWindow(h) } as f32;
        match m {
            WM_PAINT => {
                unsafe {
                    let mut ps = PAINTSTRUCT::default();
                    BeginPaint(h, &mut ps);
                    let _ = self.paint();
                    let _ = EndPaint(h, &ps);
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN => {
                let (x, y) = ((l.0 & 0xFFFF) as i16 as i32, ((l.0 >> 16) & 0xFFFF) as i16 as i32);
                self.click(dip(x), dip(y));
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let mut p = POINT { x: (l.0 & 0xFFFF) as i16 as i32, y: ((l.0 >> 16) & 0xFFFF) as i16 as i32 };
                unsafe {
                    let _ = ScreenToClient(h, &mut p);
                }
                let delta = ((w.0 >> 16) & 0xFFFF) as i16 as i32;
                self.wheel(dip(p.x), dip(p.y), delta / 120);
                Some(LRESULT(0))
            }
            WM_HOTKEY => {
                match w.0 as i32 {
                    HOTKEY_G => {
                        let fg = unsafe { GetForegroundWindow() };
                        self.toggle(Some(fg));
                    }
                    HOTKEY_F => {
                        self.fgen = !self.fgen;
                        self.send(&format!("gen {}", self.fgen as u8));
                        self.update_counter();
                    }
                    _ => {}
                }
                self.invalidate();
                Some(LRESULT(0))
            }
            WM_WORKER => {
                self.worker_lines();
                Some(LRESULT(0))
            }
            WM_TIMER => {
                match w.0 {
                    TIMER_LIST => self.refresh_list(),
                    TIMER_FOLLOW => self.follow_tick(),
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_ACTIVATE => {
                self.refresh_list();
                None
            }
            WM_DESTROY => {
                self.stop_worker();
                unsafe { PostQuitMessage(0) };
                Some(LRESULT(0))
            }
            _ => None,
        }
    }
}

extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match m {
            WM_DPICHANGED => {
                // Windows suggests the new outer rect; the render target picks up DPI and size on paint.
                let r = &*(l.0 as *const RECT);
                let _ = SetWindowPos(h, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                let _ = InvalidateRect(Some(h), None, false);
                return LRESULT(0);
            }
            WM_SIZE => {
                let _ = InvalidateRect(Some(h), None, false);
            }
            WM_ERASEBKGND => return LRESULT(1),
            _ => {}
        }
    }
    let r = APP.with(|a| {
        let Ok(mut g) = a.try_borrow_mut() else { return None };
        g.as_mut()?.handle(h, m, w, l)
    });
    r.unwrap_or_else(|| unsafe { DefWindowProcW(h, m, w, l) })
}

pub fn run() -> Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let inst: HINSTANCE = GetModuleHandleW(None)?.into();
        let big = make_icon(32);
        let small = make_icon(16);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst,
            lpszClassName: w!("GlideWindow"),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: big,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("GlideWindow"), w!("Glide"), style, CW_USEDEFAULT, CW_USEDEFAULT, 600, 800, None, None, Some(inst), None)?;
        let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(small.0 as isize)));
        let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(big.0 as isize)));

        // the design's title bar: light grey caption, grey border
        let caption = COLORREF(0xF3F3F3);
        let border = COLORREF(0xBDBDBD);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, &caption as *const _ as *const _, 4);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &border as *const _ as *const _, 4);

        // client area = the design's size at this monitor's DPI
        let dpi = GetDpiForWindow(hwnd);
        let k = dpi as f32 / 96.0;
        let mut r = RECT { left: 0, top: 0, right: (W * k).round() as i32, bottom: (H * k).round() as i32 };
        AdjustWindowRectExForDpi(&mut r, style, false, WINDOW_EX_STYLE(0), dpi)?;
        let _ = SetWindowPos(hwnd, None, 0, 0, r.right - r.left, r.bottom - r.top, SWP_NOMOVE | SWP_NOZORDER);

        // the counter: click-through, never focused, kept above the game
        let cc = WNDCLASSW { lpfnWndProc: Some(counter_proc), hInstance: inst, lpszClassName: w!("GlideCounter"), ..Default::default() };
        RegisterClassW(&cc);
        let counter = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("GlideCounter"),
            w!("Glide counter"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(inst),
            None,
        )?;

        let mut app = App::new(hwnd, counter)?;
        app.refresh_list();
        app.spawn_worker();
        APP.with(|a| *a.borrow_mut() = Some(app));

        let _ = RegisterHotKey(Some(hwnd), HOTKEY_G, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, 'G' as u32);
        let _ = RegisterHotKey(Some(hwnd), HOTKEY_F, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, 'F' as u32);
        SetTimer(Some(hwnd), TIMER_LIST, 1500, None);
        let _ = ShowWindow(hwnd, SW_SHOW);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        APP.with(|a| {
            if let Some(mut app) = a.borrow_mut().take() {
                app.stop_worker();
            }
        });
        Ok(())
    }
}

extern "system" fn counter_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}
