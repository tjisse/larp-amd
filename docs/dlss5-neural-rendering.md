# DLSS 5 Neural Rendering on AMD

Larp can optionally enhance the scene with RedDukeDev's
[DLSS 5 NR runtime 1.4.1](https://github.com/RedDukeDev/dlss5-nr-amd-custom/releases/tag/1.4.1).
It runs at Larp's PC FidelityFX Super Resolution dispatch. Larp still uses
AMD FSR for super resolution and can use AMD FSR for frame generation.

## Enable it

1. Install the HIP SDK required by the runtime. Copy the complete
   `OptiScaler/dlss5nr` directory from the runtime package to `Larp/bin/dlss5nr`
   beside `larp.exe`. Keep its `kernels`, `zluda`, cache and DLLs together.
2. Select AMD FSR as the upscaler in **F10**. The packaged
   `bin/launch.ps1` clears inherited `LARP_*` environment variables, so put
   these lines **after** that reset and before `Start-Process`:

   ```powershell
   $env:LARP_DLSS5 = '0.25'
   $env:LARP_DLSS5_STAGE = 'pre'
   $env:LARP_DLSS5_MODE = 'async'
   $env:LARP_DLSS5_PRESET = '2'
   ```

   Use `series-x.cmd` as usual. For direct runs of `larp.exe run`, set those
   variables in the same shell before starting the process.
3. Check `logs/play.log` after closing Larp, or `logs/play.log.err` while it
   is running. Look for `DLSS 5 NR: configured`, followed by
   `network running` and `DLSS 5 NR: first result`. The runtime logs the GPU
   it selected, so you can verify that the RX 7900 XTX is used. If these info
   messages are hidden by a log filter, set `LARP_LOG=info` the same way.

Larp matches the renderer's D3D12 adapter to HIP by its Windows adapter LUID.
If using a manual `HIP_VISIBLE_DEVICES` filter, its first visible GPU must be
the one running Larp's renderer.

The runtime is also searched under `OptiScaler/dlss5nr` beside `larp.exe`.
Set `LARP_DLSS5_DIR` to use another directory. Set `LARP_DLSS5=0` to disable NR.
Changes to the environment take effect at the next launch.

## Settings

| Setting | Environment variable | Values |
| --- | --- | --- |
| Network resolution | `LARP_DLSS5` | `0` off (default), `0.25`–`1.0` |
| Before the upscaler | `LARP_DLSS5_STAGE` | `pre` (default), `post` where the FSR output format supports it |
| Asynchronous Mode | `LARP_DLSS5_MODE` | `async` (default), `sync` |
| Network | `LARP_DLSS5_PRESET` | `0` Library default, `1` Preset 1 (larger), `2` Preset 2 (smaller, faster) |
| Style | `LARP_DLSS5_STYLE` | `0` Default, `1` Natural, `2` Cinematic |
| Intensity | `LARP_DLSS5_INTENSITY` | `0`–`1`, default `1` |
| Local tone | `LARP_DLSS5_LOCAL_TONE` | `0`–`2`, default `1` |
| Local structure | `LARP_DLSS5_LOCAL_STRUCTURE` | `0`–`2`, default `1` |
| Skin structure | `LARP_DLSS5_SKIN_STRUCTURE` | `auto` (default), or `0`–`2` |
| Passes | `LARP_DLSS5_PASSES` | `1`–`8`, default `1` |
| Keep local tone | `LARP_DLSS5_KEEP_LOCAL_TONE` | `1` (default), `0` |
| Detail | `LARP_DLSS5_STRENGTH` | `0`–`2`, default `1` |
| Colour | `LARP_DLSS5_COLOUR_STRENGTH` | `0`–`4`, default `1` |
| Max ratio | `LARP_DLSS5_MAX_RATIO` | `1`–`8`, default `2` |
| Blend frames | `LARP_DLSS5_BLEND_FRAMES` | `0`–`8`, default `4` |
| Follow motion | `LARP_DLSS5_FOLLOW_MOTION` | `1` (default), `0` |
| Network history | `LARP_DLSS5_HISTORY` | `0` (default), `1` |
| Max age | `LARP_DLSS5_MAX_AGE` | `1`–`60` frames, default `8` |
| Show tracking | `LARP_DLSS5_SHOW_TRACKING` | `0` (default), `1` |
| Input | `LARP_DLSS5_INPUT` | `auto`, `linear`, `display` |
| Exposure | `LARP_DLSS5_EXPOSURE_MODE` | `auto`, `game`, `fixed` |
| Exposure scale | `LARP_DLSS5_EXPOSURE` | `0.05`–`20`, default `1` |

Async overlaps inference with later frames. It reprojects earlier results with
motion vectors. Sync uses same-frame results and can reduce trailing at the cost
of longer frames. Blend frames, Follow motion, Network history, Max age and
Show tracking govern asynchronous processing. Start with one pass on RDNA3.

## D3D12 integration

- Before FSR, Larp uses the active render rectangle for color and depth. After FSR,
  it uses the active output rectangle for color. Motion vector dimensions follow the
  FSR context flags. Supported typeless depth-stencil textures supply depth
  from plane zero. Game exposure is optional and Auto is the default.
- The pass executes on the FSR command list's actual D3D12 queue, with Larp's
  cross-queue ordering. The runtime binds to the first FSR queue for the session.
  Enhanced barriers hand inputs off at COMMON and restore
  their layouts after the runtime's legacy barriers. The NR worker owns its C ABI
  calls, keeps in-flight resources alive behind a fence, and copies back only the
  active color region.
- The stock title upscaler and other PC upscalers continue through their own paths.
  Packed RGB9E5 FSR output falls back to pre-upscale NR and logs the format.
  The NR command pool grows on demand up to eight in-flight submissions on the
  same queue. Saturation skips the pass and reports it in the log. Jittered vectors
  and incompatible inputs also skip the pass. A missing runtime or adapter mismatch
  leaves AMD FSR available.

For flicker diagnostics use `LARP_LOG=info,larp_gpu::neural=trace` on a direct run.
The log reports why temporal history reset, the async result age and latency,
and the number of skipped passes caused by command pool saturation.

For a gameplay check, start in SDR with FSR frame generation off. Verify the
selected adapter and first NR result, then compare the same scene with NR off,
Async, and Sync. Retest with frame generation and inspect frame-time percentiles
before comparing performance.
