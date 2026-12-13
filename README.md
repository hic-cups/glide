# Glide (beta)

Frame generation for any window on Windows. Glide captures a window, measures motion
with the NVIDIA optical flow hardware, and shows interpolated frames in a click-through
overlay on top of it. 2×, 3× or 4×. Nothing is injected into the target app.

Built by hic-cups with Claude.

![Glide](docs/window.png)

## Tested on

RTX 3050 laptop GPU, 144 Hz display, Windows 11, 100% scaling. Other GPUs, multi-monitor,
HDR and other scaling haven't been tried.

## Results

30 fps source, Medium quality:

| Mode | Output | GPU per source frame | Added latency |
|---|---|---|---|
| 2× | 60 fps | 6.8 ms | ~24 ms |
| 3× | 90 fps | 8.3 ms | ~30 ms |
| 4× | 120 fps | 9.7 ms | ~33 ms |

Frame pacing stayed even, with no dropped frames. On a synthetic test scene the generated frames
score 44–46 dB PSNR against ground truth (a plain blend gets 31–33 dB). YouTube looked
smooth. It hasn't been tried in games yet.

![FPS counter](docs/counter.png)

## How it works

1. **Capture.** Windows Graphics Capture delivers each new frame of the target window.
2. **Motion.** The frame is downscaled to half size and passed to NVIDIA's optical flow
   engine (NVOFA, via the driver's D3D12 interface) together with the previous one. It
   returns forward and backward motion vectors, one per 4×4 pixel block on screen.
3. **Refine.** Block vectors are coarse at object edges. A shader pass gives every 2×2
   pixel group its own vector by weighing the nearby block vectors (5×5) on distance and
   on whether they land on a matching colour in the other frame.
4. **Interpolate.** A second shader builds each in-between frame at time t (1/2, or 1/3
   and 2/3, or 1/4 to 3/4). It warps both frames along the motion vectors and decides
   which pixels are visible at time t, so areas that get covered or uncovered come from
   the frame that can actually see them.
5. **Pace.** The first generated frame is shown as soon as it's ready. The rest, and then
   the real frame, follow at even steps over one source frame interval. That hold is
   where the added latency comes from: an in-between frame can't exist before the next
   real one does.

Motion is measured once per source frame, so 3× and 4× only add the cheap interpolation
pass. That's why they cost about 1.5 ms of GPU time per extra frame.

The UI is native Direct2D/DirectWrite, with no web view. The frame work runs in a second
`glide.exe --worker` process that the window controls over stdin/stdout.

## Requirements

- NVIDIA RTX GPU (optical flow hardware: RTX 20 series or newer, only RTX 30 tested)
- Windows 11 (Windows 10 untested)

## Usage

Download `glide.exe` from [Releases](../../releases) and run it. It's unsigned, so SmartScreen will warn.
Pick a window (or "Use the window I focus"), choose multiplier and quality, then press Start.

- **Ctrl+Alt+G**: start / stop
- **Ctrl+Alt+F**: frame generation on / off (A/B compare)

Counter: `source → shown fps · GPU time · added latency`.

## Known issues

- Exclusive fullscreen isn't supported. Use borderless or windowed.
- Some ghosting around fast-moving edges, a bit more near the left and right borders.
- If the source is too fast for the display, the multiplier drops (e.g. 60 fps on 144 Hz → 2×).
- Changing quality restarts the engine process, which shows up as a short blink. The NVOF session can only be created once per process on the tested driver.

## Build

Rust 1.85+:

```
cargo build --release
```

Also builds `source.exe` (test window at a set fps, e.g. `source.exe 30 20`) and
`interptest.exe` (offline quality test against ground truth).

## License

MIT
