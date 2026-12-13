// Binding to NVIDIA's Optical Flow hardware (NVOFA) via the D3D12 interface of
// nvofapi64.dll (ships with the driver).
//
// Why D3D12: the D3D11 interface gives no way to know when the flow engine has
// finished (measured: reads right after execute returned the previous frame's
// flow). The D3D12 interface takes explicit fence points, so we:
//   - create the flow buffers as shared D3D12 textures, opened in D3D11,
//   - share one fence between D3D12 and D3D11,
//   - D3D11 signals F after writing input; the flow engine waits on F,
//     signals F+1 when done; D3D11 waits on F+1 before reading the flow.

#![allow(non_snake_case, dead_code)]

use std::ffi::c_void;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::*;

type H = *mut c_void;

pub const PERF_SLOW: i32 = 5;
pub const PERF_MEDIUM: i32 = 10;
pub const PERF_FAST: i32 = 20;

const MODE_OPTICALFLOW: i32 = 1;
const USAGE_INPUT: i32 = 1;
const USAGE_OUTPUT: i32 = 2;
const USAGE_COST: i32 = 4;
const FMT_GRAYSCALE8: i32 = 1;
const FMT_ABGR8: i32 = 3;
const PRED_BOTH: i32 = 2;
const CAPS_OUTPUT_GRID_SIZES: i32 = 0;

#[repr(C)]
struct InitParams {
    width: u32,
    height: u32,
    outGridSize: i32,
    hintGridSize: i32,
    mode: i32,
    perfLevel: i32,
    enableExternalHints: i32,
    enableOutputCost: i32,
    hPrivData: H,
    disparityRange: i32,
    enableRoi: i32,
    predDirection: i32,
    enableGlobalFlow: i32,
    inputBufferFormat: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FencePoint {
    fence: H,
    value: u64,
}

#[repr(C)]
struct RegisterParams {
    resource: H,
    inputFencePoint: FencePoint,
    hOFGpuBuffer: *mut H,
    outputFencePoint: FencePoint,
}

#[repr(C)]
struct UnregisterParams {
    hOFGpuBuffer: H,
}

#[repr(C)]
struct ExecIn {
    inputFrame: H,
    referenceFrame: H,
    externalHints: H,
    disableTemporalHints: i32,
    padding: u32,
    hPrivData: H,
    padding2: u32,
    numRois: u32,
    roiData: H,
    padding3: u32,
    numFencePoints: u32,
    fencePoint: *const FencePoint,
}

#[repr(C)]
struct ExecOut {
    outputBuffer: H,
    outputCostBuffer: H,
    hPrivData: H,
    bwdOutputBuffer: H,
    bwdOutputCostBuffer: H,
    globalFlowBuffer: H,
    padding: [u32; 2],
    fencePoint: *const FencePoint,
}

type Fp = Option<unsafe extern "system" fn()>;
#[repr(C)]
#[derive(Default)]
struct ApiList {
    create: Fp,
    init: Fp,
    fmt_count: Fp,
    fmt: Fp,
    register: Fp,
    unregister: Fp,
    execute: Fp,
    destroy: Fp,
    last_error: Fp,
    caps: Fp,
}

type PCreate = unsafe extern "system" fn(*mut c_void, *mut H) -> i32;
type PInit = unsafe extern "system" fn(H, *const InitParams) -> i32;
type PFmtCount = unsafe extern "system" fn(H, i32, i32, *mut u32) -> i32;
type PFmt = unsafe extern "system" fn(H, i32, i32, *mut DXGI_FORMAT) -> i32;
type PRegister = unsafe extern "system" fn(H, *const RegisterParams) -> i32;
type PUnregister = unsafe extern "system" fn(*const UnregisterParams) -> i32;
type PExecute = unsafe extern "system" fn(H, *const ExecIn, *mut ExecOut) -> i32;
type PDestroy = unsafe extern "system" fn(H) -> i32;
type PLastError = unsafe extern "system" fn(H, *mut u8, *mut u32) -> i32;
type PCaps = unsafe extern "system" fn(H, i32, *mut u32, *mut u32) -> i32;

pub struct Settings {
    pub width: u32,
    pub height: u32,
    pub grid: u32, // 1, 2 or 4
    pub perf: i32,
    pub grayscale: bool,
    pub cost: bool,
}

/// One shared texture: the D3D12 resource the flow engine uses and the D3D11 view of it.
struct Shared {
    _d12: ID3D12Resource,
    d11: ID3D11Texture2D,
    reg: H,
}

pub struct Flow {
    api: ApiList,
    handle: H,
    _d12: ID3D12Device,
    fence12: ID3D12Fence,
    fence11: ID3D11Fence,
    ctx4: ID3D11DeviceContext4,
    fence_value: u64,
    bufs: Vec<Shared>, // [in0, in1, fwd, bwd, (fwd_cost, bwd_cost)]
    pub input_format: DXGI_FORMAT,
    pub flow_format: DXGI_FORMAT,
    pub out_w: u32,
    pub out_h: u32,
    first: bool,
}

fn st(what: &str, s: i32, api: &ApiList, h: H) -> Result<()> {
    if s == 0 {
        return Ok(());
    }
    let mut msg = String::new();
    if let (Some(f), false) = (api.last_error, h.is_null()) {
        let f: PLastError = unsafe { std::mem::transmute(f) };
        let mut buf = [0u8; 512];
        let mut n = buf.len() as u32;
        unsafe { f(h, buf.as_mut_ptr(), &mut n) };
        msg = String::from_utf8_lossy(&buf[..buf.iter().position(|&b| b == 0).unwrap_or(0)]).to_string();
    }
    Err(Error::new(E_FAIL, format!("NvOF {what} failed: status {s} {msg}")))
}

impl Flow {
    fn new(device: &ID3D11Device, ctx: &ID3D11DeviceContext, s: &Settings) -> Result<Flow> {
        unsafe {
            // D3D12 device on the same adapter as the D3D11 device.
            let dxgi: IDXGIDevice = device.cast()?;
            let adapter = dxgi.GetAdapter()?;
            let mut d12: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut d12).map_err(|e| Error::new(e.code(), format!("D3D12CreateDevice ({f:?}): {e}", f = 0)))?;
            let d12 = d12.unwrap();

            let lib = LoadLibraryExW(w!("nvofapi64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
            let ci = GetProcAddress(lib, s!("NvOFAPICreateInstanceD3D12"))
                .ok_or_else(|| Error::new(E_FAIL, "NvOFAPICreateInstanceD3D12 missing"))?;
            let ci: unsafe extern "system" fn(u32, *mut ApiList) -> i32 = std::mem::transmute(ci);
            let mut api = ApiList::default();
            st("CreateInstance", ci((5 << 4) | 0, &mut api), &api, std::ptr::null_mut())?;

            let create: PCreate = std::mem::transmute(api.create.unwrap());
            let mut h: H = std::ptr::null_mut();
            st("CreateOpticalFlowD3D12", create(d12.as_raw(), &mut h), &api, h)?;

            let caps: PCaps = std::mem::transmute(api.caps.unwrap());
            let mut n = 0u32;
            caps(h, CAPS_OUTPUT_GRID_SIZES, std::ptr::null_mut(), &mut n);
            let mut grids = vec![0u32; n as usize];
            caps(h, CAPS_OUTPUT_GRID_SIZES, grids.as_mut_ptr(), &mut n);

            let fc: PFmtCount = std::mem::transmute(api.fmt_count.unwrap());
            let ff: PFmt = std::mem::transmute(api.fmt.unwrap());
            let formats = |usage: i32| -> Vec<DXGI_FORMAT> {
                let mut n = 0u32;
                fc(h, usage, MODE_OPTICALFLOW, &mut n);
                let mut v = vec![DXGI_FORMAT(0); n as usize];
                ff(h, usage, MODE_OPTICALFLOW, v.as_mut_ptr());
                v
            };
            let in_fmts = formats(USAGE_INPUT);
            let out_fmts = formats(USAGE_OUTPUT);
            let cost_fmts = formats(USAGE_COST);
            if std::env::var("GLIDE_VERBOSE").is_ok() {
                println!(
                    "NvOF(D3D12) grids {:?}, input fmts {:?}, output fmts {:?}, cost fmts {:?}",
                    grids,
                    in_fmts.iter().map(|f| f.0).collect::<Vec<_>>(),
                    out_fmts.iter().map(|f| f.0).collect::<Vec<_>>(),
                    cost_fmts.iter().map(|f| f.0).collect::<Vec<_>>()
                );
            }
            let input_format = if s.grayscale { DXGI_FORMAT_R8_UNORM } else { DXGI_FORMAT_B8G8R8A8_UNORM };
            if !in_fmts.contains(&input_format) {
                return Err(Error::new(E_FAIL, format!("NvOF input format {:?} not supported", input_format)));
            }
            let flow_format = if out_fmts.contains(&DXGI_FORMAT_R16G16_SINT) { DXGI_FORMAT_R16G16_SINT } else { out_fmts[0] };
            let cost_format = if cost_fmts.contains(&DXGI_FORMAT_R8_UINT) { DXGI_FORMAT_R8_UINT } else { *cost_fmts.first().unwrap_or(&DXGI_FORMAT_R8_UINT) };

            let init = InitParams {
                width: s.width,
                height: s.height,
                outGridSize: s.grid as i32,
                hintGridSize: 0,
                mode: MODE_OPTICALFLOW,
                perfLevel: s.perf,
                enableExternalHints: 0,
                enableOutputCost: s.cost as i32,
                hPrivData: std::ptr::null_mut(),
                disparityRange: 0,
                enableRoi: 0,
                predDirection: PRED_BOTH,
                enableGlobalFlow: 0,
                inputBufferFormat: if s.grayscale { FMT_GRAYSCALE8 } else { FMT_ABGR8 },
            };
            let initf: PInit = std::mem::transmute(api.init.unwrap());
            st("Init", initf(h, &init), &api, h)?;

            // Shared fence.
            let fence12: ID3D12Fence = d12.CreateFence(0, D3D12_FENCE_FLAG_SHARED).map_err(|e| Error::new(e.code(), format!("CreateFence ({f:?}): {e}", f = 0)))?;
            let fh = d12.CreateSharedHandle(&fence12, None, GENERIC_ALL.0, PCWSTR::null()).map_err(|e| Error::new(e.code(), format!("fence CreateSharedHandle ({f:?}): {e}", f = 0)))?;
            let device5: ID3D11Device5 = device.cast()?;
            let mut fence11: Option<ID3D11Fence> = None;
            device5.OpenSharedFence(fh, &mut fence11).map_err(|e| Error::new(e.code(), format!("OpenSharedFence ({f:?}): {e}", f = 0)))?;
            let _ = CloseHandle(fh);
            let fence11 = fence11.unwrap();

            let device1: ID3D11Device1 = device.cast()?;
            let reg: PRegister = std::mem::transmute(api.register.unwrap());
            let mut reg_value = 0u64;
            let mut make = |w: u32, hh: u32, f: DXGI_FORMAT| -> Result<Shared> {
                let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: w as u64,
                    Height: hh,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: f,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    // D3D11 can only open D3D12 textures that allow simultaneous access,
                    // which in turn needs the render-target flag (measured).
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
                    ..Default::default()
                };
                let mut r: Option<ID3D12Resource> = None;
                d12.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_SHARED, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut r).map_err(|e| Error::new(e.code(), format!("CreateCommittedResource ({f:?}): {e}", f = 0)))?;
                let r = r.unwrap();
                let sh = d12.CreateSharedHandle(&r, None, GENERIC_ALL.0, PCWSTR::null()).map_err(|e| Error::new(e.code(), format!("tex CreateSharedHandle ({f:?}): {e}", f = 0)))?;
                let t: ID3D11Texture2D = device1.OpenSharedResource1(sh).map_err(|e| Error::new(e.code(), format!("OpenSharedResource1 ({f:?}): {e}", f = 0)))?;
                let _ = CloseHandle(sh);
                let mut g: H = std::ptr::null_mut();
                let rp = RegisterParams {
                    resource: r.as_raw(),
                    inputFencePoint: FencePoint { fence: fence12.as_raw(), value: reg_value },
                    hOFGpuBuffer: &mut g,
                    outputFencePoint: FencePoint { fence: fence12.as_raw(), value: reg_value + 1 },
                };
                st("RegisterResource", reg(h, &rp), &api, h)?;
                reg_value += 1;
                Ok(Shared { _d12: r, d11: t, reg: g })
            };
            let out_w = s.width.div_ceil(s.grid);
            let out_h = s.height.div_ceil(s.grid);
            let mut bufs = vec![
                make(s.width, s.height, input_format)?,
                make(s.width, s.height, input_format)?,
                make(out_w, out_h, flow_format)?,
                make(out_w, out_h, flow_format)?,
            ];
            if s.cost {
                bufs.push(make(out_w, out_h, cost_format)?);
                bufs.push(make(out_w, out_h, cost_format)?);
            }
            let ctx4: ID3D11DeviceContext4 = ctx.cast()?;
            // D3D11 work must not start before registration finished.
            ctx4.Wait(&fence11, reg_value).map_err(|e| Error::new(e.code(), format!("initial Wait ({f:?}): {e}", f = 0)))?;

            Ok(Flow {
                api,
                handle: h,
                _d12: d12,
                fence12,
                fence11,
                ctx4,
                fence_value: reg_value,
                bufs,
                input_format,
                flow_format,
                out_w,
                out_h,
                first: true,
            })
        }
    }

    pub fn input(&self, i: usize) -> &ID3D11Texture2D {
        &self.bufs[i].d11
    }
    pub fn fwd(&self) -> &ID3D11Texture2D {
        &self.bufs[2].d11
    }
    pub fn bwd(&self) -> &ID3D11Texture2D {
        &self.bufs[3].d11
    }
    pub fn fwd_cost(&self) -> Option<&ID3D11Texture2D> {
        self.bufs.get(4).map(|b| &b.d11)
    }
    pub fn bwd_cost(&self) -> Option<&ID3D11Texture2D> {
        self.bufs.get(5).map(|b| &b.d11)
    }

    /// Flow between input(1-cur) (reference/previous) and input(cur) (current).
    /// fwd: per cell, displacement from current to previous (≈ -motion).
    /// bwd: per cell, displacement from previous to current (≈ +motion).
    /// Units: S10.5 fixed point (divide by 32 for pixels).
    /// All D3D11 work queued after this call sees the finished flow.
    pub fn execute(&mut self, cur: usize) -> Result<()> {
        unsafe {
            self.fence_value += 1;
            let ready = self.fence_value;
            self.ctx4.Signal(&self.fence11, ready)?;
            self.ctx4.Flush();
            self.fence_value += 1;
            let done = self.fence_value;

            let wait = [FencePoint { fence: self.fence12.as_raw(), value: ready }];
            let signal = FencePoint { fence: self.fence12.as_raw(), value: done };
            let ex: PExecute = std::mem::transmute(self.api.execute.unwrap());
            let null = std::ptr::null_mut();
            let pin = ExecIn {
                inputFrame: self.bufs[cur].reg,
                referenceFrame: self.bufs[1 - cur].reg,
                externalHints: null,
                disableTemporalHints: if self.first || std::env::var("GLIDE_NOHINTS").is_ok() { 1 } else { 0 },
                padding: 0,
                hPrivData: null,
                padding2: 0,
                numRois: 0,
                roiData: null,
                padding3: 0,
                numFencePoints: 1,
                fencePoint: wait.as_ptr(),
            };
            let mut pout = ExecOut {
                outputBuffer: self.bufs[2].reg,
                outputCostBuffer: self.bufs.get(4).map_or(null, |b| b.reg),
                hPrivData: null,
                bwdOutputBuffer: self.bufs[3].reg,
                bwdOutputCostBuffer: self.bufs.get(5).map_or(null, |b| b.reg),
                globalFlowBuffer: null,
                padding: [0; 2],
                fencePoint: &signal,
            };
            st("Execute", ex(self.handle, &pin, &mut pout), &self.api, self.handle)?;
            self.ctx4.Wait(&self.fence11, done)?;
            self.first = false;
            Ok(())
        }
    }
}

// No Drop on purpose. Measured on RTX 3050 / driver 621.47 / SDK 5.0.7:
//  - nvOFDestroy after unregistering crashes the process,
//  - releasing the D3D12 resources while the session lives hangs the GPU (TDR),
//  - a second live session hangs the GPU (TDR).
// So exactly one Flow exists per process and it is never freed: see `Flow::create_once`.
static CREATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl Flow {
    /// Create the one and only flow session for this process. Errors on a second call.
    pub fn create_once(device: &ID3D11Device, ctx: &ID3D11DeviceContext, s: &Settings) -> Result<&'static mut Flow> {
        if CREATED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return Err(Error::new(E_FAIL, "only one NvOF session per process is safe on this driver"));
        }
        Ok(Box::leak(Box::new(Flow::new(device, ctx, s)?)))
    }
}
