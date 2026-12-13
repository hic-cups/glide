// Frame interpolation pass (D3D11 pixel shader) on top of hardware optical flow.
//
// For an output pixel x at time t (0 = previous frame P, 1 = current frame C):
//   mP: motion (P->C) of the P pixel that lands on x at time t, found by
//       fixed-point iteration m = Bwd(x - t*m)
//   mC: motion (P->C) of the C pixel that lands on x, n = -Fwd(x + (1-t)*n)
// Each candidate is scored by how well it converged and by forward/backward
// consistency of its source pixel (large error = occluded or bad flow).
// Colours from both candidates are blended by time distance and confidence,
// so disocclusions take the colour from the frame where the pixel is visible.

#![allow(dead_code)]

use windows::core::*;
use windows::Win32::Graphics::Direct3D::Fxc::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

const HLSL: &str = r#"
Texture2D<float4> Prev : register(t0);
Texture2D<float4> Cur  : register(t1);
Texture2D<int2>   Fwd  : register(t2); // on Cur grid: displacement Cur -> Prev (S10.5)
Texture2D<int2>   Bwd  : register(t3); // on Prev grid: displacement Prev -> Cur (S10.5)
Texture2D<uint>   SplP : register(t4); // per cell at time t: best P cell landing here (cost<<20 | index)
Texture2D<uint>   SplC : register(t5); // per cell at time t: best C cell landing here
Texture2D<float2> RefF : register(t6); // Fwd after edge-aware refinement, screen px, 2 px per texel
Texture2D<float2> RefB : register(t7); // Bwd after edge-aware refinement
RWTexture2D<uint> OutP : register(u0);
RWTexture2D<uint> OutC : register(u1);
SamplerState Lin : register(s0);

cbuffer K : register(b0) {
    float2 texInv;   // 1 / input texture size
    float2 content;  // content size in pixels
    float  t;        // time of the generated frame, 0..1
    float  grid;     // flow grid size in pixels
    float2 flowMax;  // last valid flow cell index
    float  tau;      // error (px) at which a candidate's confidence halves
    float  mode;     // 0 interpolate, 1 show current, 2 show previous, 3 debug flow
    float  scale;    // screen pixels per flow-input pixel (1 or 2)
    float  pad;
};

float2 flowAt(Texture2D<int2> F, float2 px) {
    float2 g = px / (grid * scale) - 0.5;
    float2 g0 = floor(g);
    float2 f = g - g0;
    int2 a = (int2)clamp(g0, 0, flowMax);
    int2 b = (int2)clamp(g0 + 1, 0, flowMax);
    float2 v00 = (float2)F.Load(int3(a.x, a.y, 0));
    float2 v10 = (float2)F.Load(int3(b.x, a.y, 0));
    float2 v01 = (float2)F.Load(int3(a.x, b.y, 0));
    float2 v11 = (float2)F.Load(int3(b.x, b.y, 0));
    return lerp(lerp(v00, v10, f.x), lerp(v01, v11, f.x), f.y) * (scale / 32.0);
}

// ---------- per-pixel vector refinement ----------
// The flow engine gives one vector per 4x4 screen block and puts motion edges a block or
// two off the real object edges; blocks right at an edge often carry the other side's
// motion. Each refined texel (2x2 screen px) takes a weighted mix of the 5x5 nearest
// block vectors, weighted by distance and by whether the vector works for this pixel:
// follow it into the other frame O and compare colours (a wrong vector lands on the
// wrong colour). Hidden pixels match nothing and fall back to the distance mix.
// (A colour-similarity weight on top, as in joint bilateral upsampling, measured worse.)
// With refinement on, Rust rewrites every flowAt(Bwd|Fwd, ..) below into flowR(RefB|RefF, ..).
static const float REF_PX = 2.0;            // screen px per refined texel
static const float SIG_S = SIG_S_VALUE;     // spatial sigma, in blocks
static const float SIG_M = SIG_M_VALUE;     // match sigma (0..1 RGB distance)

float2 refine(Texture2D<float4> G, Texture2D<float4> O, Texture2D<int2> F, float2 pos) {
    float2 x = pos * REF_PX;
    float3 g = G.SampleLevel(Lin, x * texInv, 0).rgb;
    float cellPx = grid * scale;
    int2 c0 = (int2)floor(x / cellPx);
    float2 acc = 0;
    float wsum = 0;
    [unroll] for (int dy = -2; dy <= 2; dy++) {
        [unroll] for (int dx = -2; dx <= 2; dx++) {
            int2 c = clamp(c0 + int2(dx, dy), int2(0, 0), (int2)flowMax);
            float2 cc = ((float2)c + 0.5) * cellPx;
            float2 v = (float2)F.Load(int3(c, 0)) * (scale / 32.0);
            float3 dm = g - O.SampleLevel(Lin, (x + v) * texInv, 0).rgb;
            float2 dd = (x - cc) / cellPx;
            float w = exp(-dot(dd, dd) / (2 * SIG_S * SIG_S))
                    * (exp(-dot(dm, dm) / (2 * SIG_M * SIG_M)) + 1e-4);
            acc += w * v;
            wsum += w;
        }
    }
    return acc / wsum;
}
float2 ps_refB(float4 pos : SV_Position) : SV_Target { return refine(Prev, Cur, Bwd, pos.xy); }
float2 ps_refF(float4 pos : SV_Position) : SV_Target { return refine(Cur, Prev, Fwd, pos.xy); }

// Bilinear read of a refined field at screen pixel px.
float2 flowR(Texture2D<float2> R, float2 px) {
    float2 g = px / REF_PX - 0.5;
    float2 g0 = floor(g);
    float2 f = g - g0;
    int2 mx = (int2)((flowMax + 1) * (grid * scale / REF_PX)) - 1;
    int2 a = clamp((int2)g0, 0, mx);
    int2 b = clamp((int2)g0 + 1, 0, mx);
    float2 v00 = R.Load(int3(a.x, a.y, 0));
    float2 v10 = R.Load(int3(b.x, a.y, 0));
    float2 v01 = R.Load(int3(a.x, b.y, 0));
    float2 v11 = R.Load(int3(b.x, b.y, 0));
    return lerp(lerp(v00, v10, f.x), lerp(v01, v11, f.x), f.y);
}

// 2x2 box downscale for the flow input: output pixel i covers source pixels 2i, 2i+1;
// one bilinear tap at their shared corner averages all four.
float4 ps_down(float4 pos : SV_Position) : SV_Target {
    return float4(Prev.SampleLevel(Lin, pos.xy * 2 * texInv, 0).rgb, 1);
}

float4 tex(Texture2D<float4> T, float2 px) {
    px = clamp(px, 0.5, content - 0.5);
    return T.SampleLevel(Lin, px * texInv, 0);
}

float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}

// Raw vector of the flow cell containing screen pixel px (no blending across cells).
float2 cellAt(Texture2D<int2> F, int2 cell) {
    cell = clamp(cell, int2(0, 0), (int2)flowMax);
    return (float2)F.Load(int3(cell, 0)) * (scale / 32.0);
}

float luma3(float3 c) { return dot(c, float3(0.299, 0.587, 0.114)); }

// Candidate-selection interpolation.
// Each candidate v is a motion P->C. For the output pixel x at time t it implies
//   source in P: p = x - t v,   source in C: c = x + (1-t) v.
// Evidence:
//   d  = colour difference P(p) vs C(c)            (both frames agree?)
//   vp = |Bwd(p) - v|  the P pixel really moves by v (it is visible in P with this motion)
//   vc = |-Fwd(c) - v| the C pixel really moved by v (visible in C with this motion)
// Two-sided cost  = d + k*(vp + vc)    -> blend P and C
// One-sided costs = k*vp + penalty      -> P only (area being covered)
//                   k*vc + penalty      -> C only (area being uncovered)
float3 selectInterp(float2 x) {
    float cellPx = grid * scale;

    // smooth fixed-point estimates (best in smoothly varying motion)
    float2 m = flowAt(Bwd, x);
    [unroll] for (int i = 0; i < 3; i++) m = flowAt(Bwd, x - t * m);
    float2 n = -flowAt(Fwd, x);
    [unroll] for (int j = 0; j < 3; j++) n = -flowAt(Fwd, x + (1 - t) * n);

    float2 cand[18];
    cand[0] = m;
    cand[1] = n;
    int2 cx  = (int2)floor(x / cellPx - 0.5);
    int2 cpP = (int2)floor((x - t * m) / cellPx - 0.5);
    int2 ccC = (int2)floor((x + (1 - t) * n) / cellPx - 0.5);
    [unroll] for (int k = 0; k < 4; k++) {
        int2 o = int2(k & 1, k >> 1);
        cand[2 + k]  = cellAt(Bwd, cx + o);
        cand[6 + k]  = cellAt(Bwd, cpP + o);
        cand[10 + k] = -cellAt(Fwd, cx + o);
        cand[14 + k] = -cellAt(Fwd, ccC + o);
    }

    const float K = 0.02;       // colour units per pixel of motion disagreement
    const float PEN = 0.06;     // extra cost for trusting only one frame
    float best2 = 1e9, bestP = 1e9, bestC = 1e9;
    float3 col2 = 0, colP = 0, colC = 0;
    [loop] for (int q = 0; q < 18; q++) {
        float2 v = cand[q];
        float2 p = x - t * v;
        float2 c = x + (1 - t) * v;
        float3 a = tex(Prev, p).rgb;
        float3 b = tex(Cur, c).rgb;
        float vp = length(flowAt(Bwd, p) - v);
        float vc = length(-flowAt(Fwd, c) - v);
        float d = abs(luma3(a) - luma3(b)) + 0.5 * dot(abs(a - b), 1.0 / 3.0);
        float c2 = d + K * (vp + vc);
        if (c2 < best2) { best2 = c2; col2 = lerp(a, b, t); }
        float cp = K * vp + PEN;
        if (cp < bestP) { bestP = cp; colP = a; }
        float cc = K * vc + PEN;
        if (cc < bestC) { bestC = cc; colC = b; }
    }
    // Soft choice between the three outcomes.
    float s = tau * 0.01 + 1e-4;   // tau 1.5 -> 0.015
    float lo = min(best2, min(bestP, bestC));
    float w2 = exp(-(best2 - lo) / s);
    float wP = exp(-(bestP - lo) / s) * (1 - t) * 2;
    float wC = exp(-(bestC - lo) / s) * t * 2;
    return (w2 * col2 + wP * colP + wC * colC) / (w2 + wP + wC);
}

// ---------- splatting (visibility at time t) ----------
static const uint EMPTY = 0xFFFFFFFF;
static const float SPLAT_EDGE = SPLAT_EDGE_VALUE;

float patchDiff(Texture2D<float4> A, float2 pa, Texture2D<float4> B, float2 pb) {
    float d = 0;
    [unroll] for (int k = 0; k < 5; k++) {
        float2 o = k == 0 ? float2(0, 0) : k == 1 ? float2(2, 0) : k == 2 ? float2(-2, 0) : k == 3 ? float2(0, 2) : float2(0, -2);
        d += abs(luma3(tex(A, pa + o).rgb) - luma3(tex(B, pb + o).rgb));
    }
    return d / 5;
}

uint makeKey(float cost, uint idx) { return (min((uint)(cost * 16380.0), 4095u) << 20) | idx; }

// Writes to the nearest cell, plus a neighbour only when the landing point is
// close to the boundary with it (keeps real gaps open, closes rounding cracks).
void splatTo(RWTexture2D<uint> T, float2 pos, uint key) {
    float cellPx = grid * scale;
    float2 g = pos / cellPx - 0.5;
    int2 g0 = (int2)round(g);
    float2 r = g - g0;                     // -0.5..0.5 from the nearest cell centre
    int2 side = int2(r.x >= 0 ? 1 : -1, r.y >= 0 ? 1 : -1);
    bool2 near = abs(r) > SPLAT_EDGE;
    [unroll] for (int k = 0; k < 4; k++) {
        int2 o = int2(k & 1, k >> 1);
        if ((o.x && !near.x) || (o.y && !near.y)) continue;
        int2 c = g0 + o * side;
        if (all(c >= 0) && all(c <= (int2)flowMax)) InterlockedMin(T[c], key);
    }
}

// One thread per flow cell: move the P cell forward by t*v and the C cell back
// by (1-t)*u. Where several land on one spot the one that best matches the
// other frame wins (it is the one still visible).
[numthreads(8, 8, 1)]
void cs_splat(uint3 id : SV_DispatchThreadID) {
    if (any(id.xy > (uint2)flowMax)) return;
    float cellPx = grid * scale;
    float2 ctr = (id.xy + 0.5) * cellPx;
    if (any(ctr > content + cellPx)) return;
    uint idx = id.y * ((uint)flowMax.x + 1) + id.x;

    float2 v = cellAt(Bwd, (int2)id.xy);           // P cell motion P->C
    splatTo(OutP, ctr + t * v, makeKey(patchDiff(Prev, ctr, Cur, ctr + v), idx));

    float2 u = -cellAt(Fwd, (int2)id.xy);          // C cell motion P->C
    splatTo(OutC, ctr - (1 - t) * u, makeKey(patchDiff(Cur, ctr, Prev, ctr - u), idx));
}

int2 cellOf(uint key) {
    uint i = key & 0xFFFFF;
    uint w = (uint)flowMax.x + 1;
    return int2(i % w, i / w);
}

float3 splatInterp(float2 x) {
    float cellPx = grid * scale;
    float2 g = x / cellPx - 0.5;
    int2 g0 = (int2)floor(g);
    float2 f = g - g0;

    // smooth fixed-point estimates as extra candidates
    float2 m = flowAt(Bwd, x);
    [unroll] for (int i = 0; i < 3; i++) m = flowAt(Bwd, x - t * m);
    float2 n = -flowAt(Fwd, x);
    [unroll] for (int j = 0; j < 3; j++) n = -flowAt(Fwd, x + (1 - t) * n);

    float2 cand[10];
    float covP = 0, covC = 0;
    uint bestKP = EMPTY, bestKC = EMPTY;
    float2 vSP = m, vSC = n;
    [unroll] for (int k = 0; k < 4; k++) {
        int2 o = int2(k & 1, k >> 1);
        float wgt = (o.x ? f.x : 1 - f.x) * (o.y ? f.y : 1 - f.y);
        int2 c = clamp(g0 + o, int2(0, 0), (int2)flowMax);
        uint kp = SplP.Load(int3(c, 0));
        uint kc = SplC.Load(int3(c, 0));
        cand[k] = m;
        cand[4 + k] = n;
        if (kp != EMPTY) {
            covP += wgt;
            cand[k] = cellAt(Bwd, cellOf(kp));
            if (kp < bestKP) { bestKP = kp; vSP = cand[k]; }
        }
        if (kc != EMPTY) {
            covC += wgt;
            cand[4 + k] = -cellAt(Fwd, cellOf(kc));
            if (kc < bestKC) { bestKC = kc; vSC = cand[4 + k]; }
        }
    }
    cand[8] = m;
    cand[9] = n;

    // Two-sided: the candidate under which both frames agree best.
    const float K = 0.02;
    float best2 = 1e9;
    float3 col2 = 0;
    [unroll] for (int q = 0; q < 10; q++) {
        float2 v = cand[q];
        float2 p = x - t * v;
        float2 c = x + (1 - t) * v;
        float3 a = tex(Prev, p).rgb;
        float3 b = tex(Cur, c).rgb;
        float vp = length(flowAt(Bwd, p) - v);
        float vc = length(-flowAt(Fwd, c) - v);
        float d = abs(luma3(a) - luma3(b)) + 0.5 * dot(abs(a - b), 1.0 / 3.0);
        float c2 = d + K * (vp + vc);
        if (c2 < best2) { best2 = c2; col2 = lerp(a, b, t); }
    }

    // Visibility: nothing from P lands here -> newly uncovered, only C has it;
    // nothing from C comes from here -> being covered, only P has it.
    float wUnc = saturate(1 - covP);
    float wCov = saturate(1 - covC);
    float w2 = saturate(1 - wUnc - wCov);
    float3 colC = tex(Cur, x + (1 - t) * vSC).rgb;
    float3 colP = tex(Prev, x - t * vSP).rgb;
    float wsum = w2 + wUnc + wCov;
    if (wsum < 1e-4) return col2;
    return (w2 * col2 + wUnc * colC + wCov * colP) / wsum;
}

float4 ps(float4 pos : SV_Position) : SV_Target {
    float2 x = pos.xy;
    if (mode == 1) return float4(tex(Cur, x).rgb, 1);
    if (mode == 2) return float4(tex(Prev, x).rgb, 1);
    if (mode == 3) { float2 v = flowAt(Bwd, x); return float4(0.5 + v.x / 64, 0.5 + v.y / 64, 0.5, 1); }
    if (mode == 0) return float4(splatInterp(x), 1);
    if (mode == 5) return float4(selectInterp(x), 1);
    if (mode == 6) { // debug: red = only C visible (uncovered), green = only P visible (covered)
        float2 g = x / (grid * scale) - 0.5; int2 c = clamp((int2)round(g), int2(0, 0), (int2)flowMax);
        return float4(SplP.Load(int3(c, 0)) == EMPTY, SplC.Load(int3(c, 0)) == EMPTY, 0, 1) * 0.6 + float4(tex(Cur, x).rgb, 1) * 0.4;
    }

    // mode 4: original smooth-field method (kept for comparison)
    float2 m = flowAt(Bwd, x);
    [unroll] for (int i = 0; i < 4; i++) m = flowAt(Bwd, x - t * m);
    float rP = length(flowAt(Bwd, x - t * m) - m);

    float2 n = -flowAt(Fwd, x);
    [unroll] for (int j = 0; j < 4; j++) n = -flowAt(Fwd, x + (1 - t) * n);
    float rC = length(-flowAt(Fwd, x + (1 - t) * n) - n);

    float2 p = x - t * m;          // source pixel in Prev
    float2 c = x + (1 - t) * n;    // source pixel in Cur
    float eP = length(m + flowAt(Fwd, p + m));   // Prev pixel goes to Cur and back?
    float eC = length(n - flowAt(Bwd, c - n));   // Cur pixel came from Prev consistently?

    float errP = (eP + rP) / tau;
    float errC = (eC + rC) / tau;
    float wP = (1 - t) / (1 + errP * errP);
    float wC = t / (1 + errC * errC);
    float w = wP + wC;
    float3 col;
    if (w < 1e-4)
        col = lerp(tex(Prev, x).rgb, tex(Cur, x).rgb, t);
    else
        col = (wP * tex(Prev, p).rgb + wC * tex(Cur, c).rgb) / w;
    return float4(col, 1);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Params {
    pub tex_inv: [f32; 2],
    pub content: [f32; 2],
    pub t: f32,
    pub grid: f32,
    pub flow_max: [f32; 2],
    pub tau: f32,
    pub mode: f32,
    pub scale: f32,
    pub pad: f32,
}

pub struct Interp {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    ps_down: ID3D11PixelShader,
    cs_splat: ID3D11ComputeShader,
    cb: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    // visibility at time t, one uint per flow cell: [P, C]
    splat_uav: Vec<ID3D11UnorderedAccessView>,
    splat_srv: Vec<ID3D11ShaderResourceView>,
    // edge-aware refined flow, 2 screen px per texel: [Fwd, Bwd]; None when GLIDE_REFINE=0
    refine: Option<Refine>,
    cells: (u32, u32),
}

struct Refine {
    ps_b: ID3D11PixelShader,
    ps_f: ID3D11PixelShader,
    rtv: [ID3D11RenderTargetView; 2],
    srv: [ID3D11ShaderResourceView; 2],
    size: (u32, u32),
}

/// Edge-aware flow refinement on unless GLIDE_REFINE=0.
fn refine_enabled() -> bool {
    std::env::var("GLIDE_REFINE").map(|v| v != "0").unwrap_or(true)
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let edge = std::env::var("GLIDE_SPLAT_EDGE").ok().and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0); // 0 = always 2x2 footprint (measured best: 43.08 dB vs 42.9-43.05)
    // refinement sigmas (tuning overrides; defaults are the measured best)
    let env_f = |k: &str, d: f32| std::env::var(k).ok().and_then(|v| v.parse::<f32>().ok()).unwrap_or(d);
    let (sig_s, sig_m) = (env_f("GLIDE_SIG_S", 1.5), env_f("GLIDE_SIG_M", 0.05));
    let mut src = HLSL
        .replace("SPLAT_EDGE_VALUE", &format!("{edge:.3}"))
        .replace("SIG_S_VALUE", &format!("{sig_s:.4}"))
        .replace("SIG_M_VALUE", &format!("{sig_m:.4}"));
    if refine_enabled() {
        src = src.replace("flowAt(Bwd,", "flowR(RefB,").replace("flowAt(Fwd,", "flowR(RefF,");
    }
    unsafe {
        let mut code = None;
        let mut errs = None;
        let r = D3DCompile(
            src.as_ptr() as _,
            src.len(),
            s!("interp.hlsl"),
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errs),
        );
        if let Err(e) = r {
            let msg = errs
                .map(|b: ID3DBlob| String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())).to_string())
                .unwrap_or_default();
            return Err(Error::new(e.code(), format!("shader compile failed: {msg}")));
        }
        Ok(code.unwrap())
    }
}

fn bytes(b: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()) }
}

pub fn srv(device: &ID3D11Device, t: &ID3D11Texture2D, format: DXGI_FORMAT) -> Result<ID3D11ShaderResourceView> {
    unsafe {
        let d = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 } },
        };
        let mut v = None;
        device.CreateShaderResourceView(t, Some(&d), Some(&mut v))?;
        Ok(v.unwrap())
    }
}

impl Interp {
    /// `cells` = size of the flow vector grid (flow.out_w, flow.out_h).
    pub fn new(device: &ID3D11Device, cells: (u32, u32)) -> Result<Interp> {
        unsafe {
            let vsb = compile(s!("vs"), s!("vs_5_0"))?;
            let psb = compile(s!("ps"), s!("ps_5_0"))?;
            let mut vs = None;
            device.CreateVertexShader(bytes(&vsb), None, Some(&mut vs))?;
            let mut ps = None;
            device.CreatePixelShader(bytes(&psb), None, Some(&mut ps))?;
            let pdb = compile(s!("ps_down"), s!("ps_5_0"))?;
            let mut ps_down = None;
            device.CreatePixelShader(bytes(&pdb), None, Some(&mut ps_down))?;
            let bd = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<Params>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut cb = None;
            device.CreateBuffer(&bd, None, Some(&mut cb))?;
            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler = None;
            device.CreateSamplerState(&sd, Some(&mut sampler))?;
            let csb = compile(s!("cs_splat"), s!("cs_5_0"))?;
            let mut cs_splat = None;
            device.CreateComputeShader(bytes(&csb), None, Some(&mut cs_splat))?;
            let td = D3D11_TEXTURE2D_DESC {
                Width: cells.0,
                Height: cells.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R32_UINT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_UNORDERED_ACCESS.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut splat_uav = vec![];
            let mut splat_srv = vec![];
            for _ in 0..2 {
                let mut t = None;
                device.CreateTexture2D(&td, None, Some(&mut t))?;
                let t: ID3D11Texture2D = t.unwrap();
                let mut u = None;
                device.CreateUnorderedAccessView(&t, None, Some(&mut u))?;
                splat_uav.push(u.unwrap());
                splat_srv.push(srv(device, &t, DXGI_FORMAT_R32_UINT)?);
            }
            let refine = if refine_enabled() {
                // one flow cell is always 4x4 screen px, so 2 px per texel = 2 texels per cell
                let size = (cells.0 * 2, cells.1 * 2);
                let rd = D3D11_TEXTURE2D_DESC {
                    Width: size.0,
                    Height: size.1,
                    Format: DXGI_FORMAT_R16G16_FLOAT,
                    BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                    ..td
                };
                let mk = || -> Result<(ID3D11RenderTargetView, ID3D11ShaderResourceView)> {
                    let mut t = None;
                    device.CreateTexture2D(&rd, None, Some(&mut t))?;
                    let t: ID3D11Texture2D = t.unwrap();
                    let mut v = None;
                    device.CreateRenderTargetView(&t, None, Some(&mut v))?;
                    Ok((v.unwrap(), srv(device, &t, DXGI_FORMAT_R16G16_FLOAT)?))
                };
                let (rf, sf) = mk()?;
                let (rb, sb) = mk()?;
                let bb = compile(s!("ps_refB"), s!("ps_5_0"))?;
                let fb = compile(s!("ps_refF"), s!("ps_5_0"))?;
                let mut ps_b = None;
                device.CreatePixelShader(bytes(&bb), None, Some(&mut ps_b))?;
                let mut ps_f = None;
                device.CreatePixelShader(bytes(&fb), None, Some(&mut ps_f))?;
                Some(Refine { ps_b: ps_b.unwrap(), ps_f: ps_f.unwrap(), rtv: [rf, rb], srv: [sf, sb], size })
            } else {
                None
            };
            Ok(Interp {
                vs: vs.unwrap(),
                ps: ps.unwrap(),
                ps_down: ps_down.unwrap(),
                cs_splat: cs_splat.unwrap(),
                cb: cb.unwrap(),
                sampler: sampler.unwrap(),
                splat_uav,
                splat_srv,
                refine,
                cells,
            })
        }
    }

    /// Draw into `rtv` (size = content). srvs = [prev, cur, fwd, bwd].
    pub fn draw(&self, ctx: &ID3D11DeviceContext, rtv: &ID3D11RenderTargetView, srvs: [&ID3D11ShaderResourceView; 4], p: &Params) -> Result<()> {
        unsafe {
            // 0) edge-aware refinement of both flow fields (run() uploads its own params,
            //    so this goes before the main upload)
            if let Some(r) = &self.refine {
                let rp = Params { content: [r.size.0 as f32, r.size.1 as f32], ..*p };
                self.run(ctx, &r.rtv[0], &r.ps_f, &srvs, &rp)?;
                self.run(ctx, &r.rtv[1], &r.ps_b, &srvs, &rp)?;
            }
            self.upload(ctx, p)?;
            // 1) splat: visibility at time t
            for u in &self.splat_uav {
                ctx.ClearUnorderedAccessViewUint(u, &[u32::MAX; 4]);
            }
            ctx.CSSetShader(&self.cs_splat, None);
            ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.CSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.CSSetShaderResources(0, Some(&srvs.map(|s| Some(s.clone()))));
            let uavs = [Some(self.splat_uav[0].clone()), Some(self.splat_uav[1].clone())];
            ctx.CSSetUnorderedAccessViews(0, 2, Some(uavs.as_ptr()), None);
            ctx.Dispatch(self.cells.0.div_ceil(8), self.cells.1.div_ceil(8), 1);
            ctx.CSSetUnorderedAccessViews(0, 2, Some([None, None].as_ptr()), None);
            ctx.CSSetShaderResources(0, Some(&[None, None, None, None]));
        }
        // 2) per-pixel interpolation
        if let Some(r) = &self.refine {
            let all = [srvs[0], srvs[1], srvs[2], srvs[3], &self.splat_srv[0], &self.splat_srv[1], &r.srv[0], &r.srv[1]];
            self.run(ctx, rtv, &self.ps, &all, p)
        } else {
            let all = [srvs[0], srvs[1], srvs[2], srvs[3], &self.splat_srv[0], &self.splat_srv[1]];
            self.run(ctx, rtv, &self.ps, &all, p)
        }
    }

    fn upload(&self, ctx: &ID3D11DeviceContext, p: &Params) -> Result<()> {
        unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&self.cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
            std::ptr::copy_nonoverlapping(p as *const Params as *const u8, m.pData as *mut u8, std::mem::size_of::<Params>());
            ctx.Unmap(&self.cb, 0);
            Ok(())
        }
    }

    /// Half-size copy of `src` into `rtv` (w x h = half the content) for the flow input.
    /// `src_tex_inv` = 1 / size of the source texture.
    pub fn downscale(&self, ctx: &ID3D11DeviceContext, rtv: &ID3D11RenderTargetView, src: &ID3D11ShaderResourceView, w: u32, h: u32, src_tex_inv: [f32; 2]) -> Result<()> {
        let p = Params { tex_inv: src_tex_inv, content: [w as f32, h as f32], scale: 1.0, ..Default::default() };
        self.run(ctx, rtv, &self.ps_down, &[src], &p)
    }

    fn run(&self, ctx: &ID3D11DeviceContext, rtv: &ID3D11RenderTargetView, ps: &ID3D11PixelShader, srvs: &[&ID3D11ShaderResourceView], p: &Params) -> Result<()> {
        unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&self.cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
            std::ptr::copy_nonoverlapping(p as *const Params as *const u8, m.pData as *mut u8, std::mem::size_of::<Params>());
            ctx.Unmap(&self.cb, 0);

            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: p.content[0],
                Height: p.content[1],
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(ps, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            let views: Vec<Option<ID3D11ShaderResourceView>> = srvs.iter().map(|s| Some((*s).clone())).collect();
            ctx.PSSetShaderResources(0, Some(&views));
            ctx.Draw(3, 0);
            // Unbind so the inputs can be written again without hazards.
            ctx.PSSetShaderResources(0, Some(&[None, None, None, None, None, None, None, None]));
            ctx.OMSetRenderTargets(None, None);
            Ok(())
        }
    }
}
