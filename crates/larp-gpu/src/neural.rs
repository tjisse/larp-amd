//! Optional DLSS 5 Neural Rendering around Larp's native AMD FSR dispatch.
//! Uses the C ABI of RedDukeDev/dlss5-nr-amd-custom tag 1.4.1.
//!
//! One thread owns all C API calls and submits NR between the game's lists.
//! Async overlaps neural evaluation with later frames. Sync orders the current
//! result before the next game list, with a CPU fallback on some systems.
//! The fence-protected command pool grows on demand under submission pressure.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{
    AtomicBool,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use crate::dlss5_runtime::{self, LogFn};

// The runtime's C interface (`runtime/include/dlss5nr.h`).
#[repr(C)]
struct CreateInfo {
    struct_size: u32,
    device: *mut c_void,
    runtime_dir: *const u16,
    snippet_path: *const u16,
    data_dir: *const u16,
    log: Option<LogFn>,
    log_user: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Settings {
    struct_size: u32,
    enabled: i32,
    resolution_scale: f32,
    style: i32,
    intensity: f32,
    local_tone: f32,
    local_structure: f32,
    skin_structure: f32,
    detail_strength: f32,
    max_ratio: f32,
    max_age: i32,
    encoding: i32,
    colour_strength: f32,
    exposure_mode: i32,
    exposure: f32,
    composition: i32,
    follow_motion: i32,
    network_history: i32,
    show_tracking: i32,
    passes: i32,
    keep_local_tone: i32,
    blend_frames: i32,
    network_preset: i32,
}

#[repr(C)]
struct Frame {
    struct_size: u32,
    command_list: *mut c_void,
    input: *mut c_void,
    input_state: u32,
    output: *mut c_void,
    output_state: u32,
    width: u32,
    height: u32,
    depth: *mut c_void,
    depth_state: u32,
    motion: *mut c_void,
    motion_state: u32,
    depth_width: u32,
    depth_height: u32,
    motion_width: u32,
    motion_height: u32,
    motion_scale_x: f32,
    motion_scale_y: f32,
    depth_inverted: i32,
    exposure: *mut c_void,
    exposure_state: u32,
    pre_exposure: f32,
    hdr: i32,
    reset: i32,
}

#[repr(C)]
struct Status {
    struct_size: u32,
    state: i32,
    message: [u8; 256],
    network_width: u32,
    network_height: u32,
    evaluation_ms: f32,
    evaluations_per_second: f32,
    result_age: u32,
    native_kernels: u32,
    results: u32,
    result_latency: u32,
}

type CreateFn = unsafe extern "C" fn(*const CreateInfo, *mut *mut c_void) -> i32;
type DefaultsFn = unsafe extern "C" fn(*mut Settings);
type SetFn = unsafe extern "C" fn(*mut c_void, *const Settings);
type ProcessFn = unsafe extern "C" fn(*mut c_void, *const Frame) -> i32;
type ProcessQueueFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *const Frame) -> i32;
type DestroyFn = unsafe extern "C" fn(*mut c_void);
type PresentFn = unsafe extern "C" fn(*mut c_void, *mut c_void);
type StatusFn = unsafe extern "C" fn(*mut c_void, *mut Status);

struct Api {
    create: CreateFn,
    defaults: DefaultsFn,
    set: SetFn,
    process: ProcessFn,
    process_queue: Option<ProcessQueueFn>,
    destroy: DestroyFn,
    present: PresentFn,
    status: StatusFn,
}

/// DLSS 5 Neural Rendering settings. The execution mode is fixed at startup.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Config {
    /// Network resolution scale (`0.0` = off, `0.25..=1.0`).
    pub scale: f32,
    /// Enhance the FSR output instead of its render-resolution input.
    pub post_upscale: bool,
    /// Run the network in order for the same frame. Requires a game restart.
    pub sync_mode: bool,
    /// `0` Default, `1` Natural, `2` Cinematic.
    pub style: i32,
    /// Detail strength (`0.0..=2.0`, default `1.0`).
    pub detail_strength: f32,
    /// Follow scene motion vectors in async mode.
    pub follow_motion: bool,
    /// Network preset (`0` Default, `1` Large, `2` Small/Fast).
    pub network_preset: i32,
    /// Async cross-fade blend frames (`0..=8`, default `4`).
    pub blend_frames: i32,
    pub intensity: f32,
    pub local_tone: f32,
    pub local_structure: f32,
    /// None lets the network follow Local structure for skin.
    pub skin_structure: Option<f32>,
    pub passes: i32,
    pub keep_local_tone: bool,
    pub colour_strength: f32,
    pub max_ratio: f32,
    pub network_history: bool,
    pub max_age: i32,
    pub show_tracking: bool,
    /// Runtime input encoding: 0 Auto, 1 Linear (HDR), 2 Display encoded.
    pub encoding: i32,
    /// Runtime exposure source: 0 Auto, 1 Game, 2 Fixed.
    pub exposure_mode: i32,
    pub exposure: f32,
}

/// Scene guides for in-frame pre- or post-upscale neural rendering.
#[derive(Clone)]
pub(crate) struct InFrameInputs {
    pub context_id: u64,
    pub upscale_size: [u32; 2],
    pub color: (ID3D12Resource, u32),
    pub size: [u32; 2],
    pub depth: Option<(ID3D12Resource, u32, [u32; 2])>,
    pub motion: Option<(ID3D12Resource, u32, [u32; 2])>,
    pub motion_scale: [f32; 2],
    pub depth_inverted: bool,
    pub exposure: Option<(ID3D12Resource, u32)>,
    pub pre_exposure: f32,
    pub hdr: bool,
    pub reset: bool,
}

static REFUSED: AtomicBool = AtomicBool::new(false);
static CONFIG: OnceLock<Config> = OnceLock::new();

macro_rules! once {
    ($level:ident, $($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::$level!($($arg)*));
    }};
}

fn parse_style(s: &str) -> Option<i32> {
    match s.trim().to_ascii_lowercase().as_str() {
        "0" | "default" => Some(0),
        "1" | "natural" => Some(1),
        "2" | "cinematic" => Some(2),
        _ => None,
    }
}

fn parse_scale(s: &str) -> Option<f32> {
    let v = finite_float(s)?;
    Some(if v <= 0.0 { 0.0 } else { v.clamp(0.25, 1.0) })
}

pub(crate) fn parse_sync_mode(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "async" => Some(false),
        "sync" | "linear" => Some(true),
        _ => None,
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            scale: 0.0,
            post_upscale: false,
            sync_mode: false,
            style: 0,
            detail_strength: 1.0,
            follow_motion: true,
            network_preset: 0,
            blend_frames: 4,
            intensity: 1.0,
            local_tone: 1.0,
            local_structure: 1.0,
            skin_structure: None,
            passes: 1,
            keep_local_tone: true,
            colour_strength: 1.0,
            max_ratio: 2.0,
            network_history: false,
            max_age: 8,
            show_tracking: false,
            encoding: 0,
            exposure_mode: 0,
            exposure: 1.0,
        }
    }
}

fn bounded(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        fallback
    }
}

fn finite_float(value: &str) -> Option<f32> {
    value.trim().parse::<f32>().ok().filter(|v| v.is_finite())
}

fn integer(value: &str) -> Option<i32> {
    value.trim().parse().ok()
}

fn boolean(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "true" => Some(true),
        "off" | "false" => Some(false),
        value => integer(value).map(|v| v != 0),
    }
}

fn input_encoding(value: &str) -> Option<i32> {
    match value.trim().to_ascii_lowercase().as_str() {
        "0" | "auto" => Some(0),
        "1" | "linear" | "hdr" | "linear (hdr)" => Some(1),
        "2" | "display" | "display encoded" => Some(2),
        _ => None,
    }
}

fn exposure_source(value: &str) -> Option<i32> {
    match value.trim().to_ascii_lowercase().as_str() {
        "0" | "auto" => Some(0),
        "1" | "game" => Some(1),
        "2" | "fixed" => Some(2),
        _ => None,
    }
}

fn skin_strength(value: &str) -> Option<Option<f32>> {
    if value.trim().eq_ignore_ascii_case("auto") {
        return Some(None);
    }
    finite_float(value).map(|v| (v >= 0.0).then_some(v))
}

impl Config {
    fn normalized(mut self) -> Self {
        let defaults = Self::default();
        self.scale = if self.scale > 0.0 {
            bounded(self.scale, 0.25, 1.0, defaults.scale)
        } else {
            0.0
        };
        self.style = self.style.clamp(0, 2);
        self.detail_strength = bounded(self.detail_strength, 0.0, 2.0, defaults.detail_strength);
        self.network_preset = self.network_preset.clamp(0, 2);
        self.blend_frames = self.blend_frames.clamp(0, 8);
        self.intensity = bounded(self.intensity, 0.0, 1.0, defaults.intensity);
        self.local_tone = bounded(self.local_tone, 0.0, 2.0, defaults.local_tone);
        self.local_structure = bounded(self.local_structure, 0.0, 2.0, defaults.local_structure);
        self.skin_structure = self
            .skin_structure
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v.min(2.0));
        self.passes = self.passes.clamp(1, 8);
        self.colour_strength = bounded(self.colour_strength, 0.0, 4.0, defaults.colour_strength);
        self.max_ratio = bounded(self.max_ratio, 1.0, 8.0, defaults.max_ratio);
        self.max_age = self.max_age.clamp(1, 60);
        self.encoding = self.encoding.clamp(0, 2);
        self.exposure_mode = self.exposure_mode.clamp(0, 2);
        self.exposure = bounded(self.exposure, 0.05, 20.0, defaults.exposure);
        self
    }

    fn from_env(env: impl Fn(&str) -> Option<String>) -> Self {
        let default = Self::default();
        macro_rules! read {
            ($field:ident, $env:literal, $parse:expr) => {
                env($env)
                    .as_deref()
                    .and_then($parse)
                    .unwrap_or(default.$field)
            };
        }
        Self {
            scale: read!(scale, "LARP_DLSS5", parse_scale),
            post_upscale: env("LARP_DLSS5_STAGE")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("post")),
            sync_mode: read!(sync_mode, "LARP_DLSS5_MODE", parse_sync_mode),
            style: read!(style, "LARP_DLSS5_STYLE", parse_style),
            detail_strength: read!(detail_strength, "LARP_DLSS5_STRENGTH", finite_float),
            follow_motion: read!(follow_motion, "LARP_DLSS5_FOLLOW_MOTION", boolean),
            network_preset: read!(network_preset, "LARP_DLSS5_PRESET", integer),
            blend_frames: read!(blend_frames, "LARP_DLSS5_BLEND_FRAMES", integer),
            intensity: read!(intensity, "LARP_DLSS5_INTENSITY", finite_float),
            local_tone: read!(local_tone, "LARP_DLSS5_LOCAL_TONE", finite_float),
            local_structure: read!(local_structure, "LARP_DLSS5_LOCAL_STRUCTURE", finite_float),
            skin_structure: read!(skin_structure, "LARP_DLSS5_SKIN_STRUCTURE", skin_strength),
            passes: read!(passes, "LARP_DLSS5_PASSES", integer),
            keep_local_tone: read!(keep_local_tone, "LARP_DLSS5_KEEP_LOCAL_TONE", boolean),
            colour_strength: read!(colour_strength, "LARP_DLSS5_COLOUR_STRENGTH", finite_float),
            max_ratio: read!(max_ratio, "LARP_DLSS5_MAX_RATIO", finite_float),
            network_history: read!(network_history, "LARP_DLSS5_HISTORY", boolean),
            max_age: read!(max_age, "LARP_DLSS5_MAX_AGE", integer),
            // A diagnostic overlay belongs to this run only.
            show_tracking: env("LARP_DLSS5_SHOW_TRACKING")
                .as_deref()
                .and_then(boolean)
                .unwrap_or_default(),
            encoding: read!(encoding, "LARP_DLSS5_INPUT", input_encoding),
            exposure_mode: read!(exposure_mode, "LARP_DLSS5_EXPOSURE_MODE", exposure_source),
            exposure: read!(exposure, "LARP_DLSS5_EXPOSURE", finite_float),
        }
        .normalized()
    }
}

/// Read the startup configuration once. A disabled path never loads the runtime.
/// Reports whether the launcher actually enabled NR for this process.
pub fn log_configuration() {
    let cfg = CONFIG.get_or_init(|| Config::from_env(|name| std::env::var(name).ok()));
    if cfg.scale > 0.0 {
        tracing::info!(
            stage = if cfg.post_upscale { "post" } else { "pre" },
            mode = if cfg.sync_mode { "sync" } else { "async" },
            scale = cfg.scale,
            preset = cfg.network_preset,
            "DLSS 5 NR: configured; waiting for a compatible FSR dispatch"
        );
    } else {
        tracing::info!("DLSS 5 NR: disabled (LARP_DLSS5 is unset or zero)");
    }
}

pub(crate) fn active_config() -> Option<Config> {
    if refused() {
        return None;
    }
    let cfg = *CONFIG.get_or_init(|| Config::from_env(|name| std::env::var(name).ok()));
    (cfg.scale > 0.0).then_some(cfg)
}

fn refused() -> bool {
    REFUSED.load(Relaxed)
}

static API: OnceLock<Option<Api>> = OnceLock::new();

fn api() -> Option<&'static Api> {
    API.get_or_init(|| {
        // SAFETY: exported signatures match `runtime/include/dlss5nr.h`.
        unsafe {
            Some(Api {
                create: dlss5_runtime::symbol(c"dlss5nr_create")?,
                defaults: dlss5_runtime::symbol(c"dlss5nr_default_settings")?,
                set: dlss5_runtime::symbol(c"dlss5nr_set_settings")?,
                process: dlss5_runtime::symbol(c"dlss5nr_process")?,
                process_queue: dlss5_runtime::symbol(c"dlss5nr_process_queue"),
                destroy: dlss5_runtime::symbol(c"dlss5nr_destroy")?,
                present: dlss5_runtime::symbol(c"dlss5nr_present")?,
                status: dlss5_runtime::symbol(c"dlss5nr_get_status")?,
            })
        }
    })
    .as_ref()
}

fn build_settings(base: Settings, cfg: Config) -> Settings {
    let async_mode = !cfg.sync_mode;
    Settings {
        struct_size: size_of::<Settings>() as u32,
        enabled: i32::from(cfg.scale > 0.0),
        resolution_scale: if cfg.scale > 0.0 {
            cfg.scale
        } else {
            base.resolution_scale
        },
        style: cfg.style,
        intensity: cfg.intensity,
        local_tone: cfg.local_tone,
        local_structure: cfg.local_structure,
        skin_structure: cfg.skin_structure.unwrap_or(-1.0),
        detail_strength: cfg.detail_strength,
        max_ratio: cfg.max_ratio,
        max_age: cfg.max_age,
        encoding: cfg.encoding,
        colour_strength: cfg.colour_strength,
        exposure_mode: cfg.exposure_mode,
        exposure: cfg.exposure,
        follow_motion: i32::from(async_mode && cfg.follow_motion),
        network_history: i32::from(async_mode && cfg.network_history),
        show_tracking: i32::from(async_mode && cfg.show_tracking),
        passes: cfg.passes,
        keep_local_tone: i32::from(cfg.keep_local_tone),
        blend_frames: if async_mode { cfg.blend_frames } else { 0 },
        network_preset: cfg.network_preset,
        ..base
    }
}

struct Job {
    queue: ID3D12CommandQueue,
    inputs: InFrameInputs,
    cfg: Config,
    frame: u64,
    done: mpsc::SyncSender<()>,
}

pub(crate) type QueueHook = Box<dyn FnOnce(&ID3D12CommandQueue) + Send>;

/// Runs between the producer and consumer lists on the same host DIRECT queue.
/// Larp enters COMMON with enhanced barriers before the legacy runtime uses it.
pub(crate) fn prepare_hook(inputs: InFrameInputs, cfg: Config) -> Option<QueueHook> {
    if cfg.scale <= 0.0 || refused() {
        return None;
    }
    // Reject incompatible frames before cutting the title's command list.
    let desc = unsafe { inputs.color.0.GetDesc() };
    if !valid_inputs(&inputs, &desc) || !supports_output(desc.Format) {
        say_unsupported(&desc);
        return None;
    }
    let worker = match THREAD.get() {
        Some(worker) => worker.as_ref()?,
        None => worker_thread(crate::host::host()?.device.clone(), cfg.sync_mode)?,
    };
    if !READY.load(Acquire) {
        return None;
    }
    Some(Box::new(move |queue| {
        // A list may have been recorded before the runtime failed.
        if refused() {
            return;
        }
        let (done, received) = mpsc::sync_channel(0);
        if worker
            .sender
            .send(Message::Frame(Job {
                queue: queue.clone(),
                inputs,
                cfg,
                // Sample the upcoming present when the FSR pass is submitted.
                frame: crate::queue::presented().saturating_add(1),
                done,
            }))
            .is_ok()
        {
            // Preserve submission order with the next FSR/HUD/FG list.
            // Linear mode can wait in the runtime if it cannot share a GPU fence.
            let _ = received.recv();
        }
    }))
}

#[allow(
    clippy::large_enum_variant,
    reason = "The bounded worker queue keeps each frame inline to avoid a per-frame allocation."
)]
enum Message {
    Frame(Job),
    Stop,
}

struct WorkerThread {
    sender: mpsc::SyncSender<Message>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

static THREAD: OnceLock<Option<WorkerThread>> = OnceLock::new();
static READY: AtomicBool = AtomicBool::new(false);

fn worker_thread(device: ID3D12Device, sync_mode: bool) -> Option<&'static WorkerThread> {
    THREAD
        .get_or_init(|| {
            let (sender, receiver) = mpsc::sync_channel(1);
            let thread = std::thread::Builder::new()
                .name("larp-nr-record".into())
                .spawn(move || {
                    // The HIP adapter probe, loader and context may all be slow.
                    // Do them off the submission path, on the runtime's owner.
                    let Some(mut worker) = Worker::new(device, sync_mode) else {
                        REFUSED.store(true, Relaxed);
                        return;
                    };
                    READY.store(true, Release);
                    while !refused() {
                        match receiver.recv_timeout(Duration::from_secs(1)) {
                            Ok(Message::Frame(job)) => {
                                if !refused() {
                                    worker.run(&job);
                                }
                                let _ = job.done.send(());
                                if !refused() {
                                    worker.poll();
                                }
                            }
                            Ok(Message::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => worker.poll(),
                        }
                        // A failed context must stop before its watchdog can
                        // mistake the end of NR submissions for a game stall.
                    }
                    // Release any racing submission hook before the fence wait.
                    drop(receiver);
                    worker.stop();
                })
                .map_err(|error| {
                    tracing::warn!(%error, "DLSS 5 NR: could not start the recording thread");
                })
                .ok()?;
            Some(WorkerThread {
                sender,
                thread: Mutex::new(Some(thread)),
            })
        })
        .as_ref()
}

/// Call only after title work has stopped and host submissions are drained.
/// Destruction runs on the same thread that owns every other runtime call.
pub fn shutdown() {
    REFUSED.store(true, Relaxed);
    let Some(Some(worker)) = THREAD.get() else {
        return;
    };
    let thread = worker
        .thread
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(thread) = thread {
        let _ = worker.sender.send(Message::Stop);
        let _ = thread.join();
    }
}

struct Slot {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    /// Resource references and the allocator stay alive until this fence.
    pins: Option<(InFrameInputs, ID3D12Resource)>,
    fence: u64,
}

impl Slot {
    fn new(device: &ID3D12Device) -> windows::core::Result<Self> {
        // SAFETY: fresh DIRECT allocator/list, never previously submitted.
        unsafe {
            let allocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            list.Close()?;
            Ok(Self {
                allocator,
                list,
                pins: None,
                fence: 0,
            })
        }
    }
}

const MAX_IN_FLIGHT: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
struct SceneSignature {
    context_id: u64,
    upscale_size: [u32; 2],
    post_upscale: bool,
    color_format: DXGI_FORMAT,
}

struct Worker {
    api: &'static Api,
    context: *mut c_void,
    defaults: Settings,
    applied: Option<Config>,
    signature: Option<SceneSignature>,
    last_frame: Option<u64>,
    pending_reset: bool,
    device: ID3D12Device,
    queue: Option<ID3D12CommandQueue>,
    fence: ID3D12Fence,
    next: u64,
    slots: Vec<Slot>,
    /// Capacity grows as needed on the bound queue. Replaced textures stay
    /// pinned in their submitted slots until the queue is done with them.
    output: Option<(ID3D12Resource, [u32; 2], DXGI_FORMAT)>,
    skipped_busy: u64,
    last_poll: Instant,
    logged_running: bool,
    logged_result: bool,
    poisoned: bool,
}

impl Worker {
    fn new(device: ID3D12Device, sync_mode: bool) -> Option<Self> {
        let directory = dlss5_runtime::checked_dir()?;
        if let Err(error) = crate::neural_adapter::select(&device) {
            tracing::warn!(%error, "DLSS 5 NR adapter verification failed");
            return None;
        }
        let api = api()?;
        if sync_mode && api.process_queue.is_none() {
            tracing::warn!("DLSS 5 NR: Sync requires dlss5nr_process_queue from runtime 1.4.1");
            return None;
        }
        let directory_w = dlss5_runtime::wide(directory);
        let info = CreateInfo {
            struct_size: size_of::<CreateInfo>() as u32,
            device: device.as_raw(),
            runtime_dir: directory_w.as_ptr(),
            snippet_path: null(),
            data_dir: null(),
            log: Some(dlss5_runtime::log_nr),
            log_user: null_mut(),
        };
        // Create the ring before the context, so a failed allocation cannot leak a context.
        let slots = vec![Slot::new(&device).ok()?];
        let fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
        let mut context = null_mut();
        // SAFETY: ABI audited against tag 1.4.1; all calls remain on this thread.
        if unsafe { (api.create)(&info, &mut context) } != 0 || context.is_null() {
            return None;
        }
        let mut defaults: Settings = unsafe { std::mem::zeroed() };
        defaults.struct_size = size_of::<Settings>() as u32;
        unsafe { (api.defaults)(&mut defaults) };
        tracing::info!(dir = %directory.display(), mode = if sync_mode { "Sync" } else { "Async" }, "DLSS 5 NR: runtime started");
        Some(Self {
            api,
            context,
            defaults,
            applied: None,
            signature: None,
            last_frame: None,
            pending_reset: true,
            device,
            queue: None,
            fence,
            next: 0,
            slots,
            output: None,
            skipped_busy: 0,
            last_poll: Instant::now() - Duration::from_secs(2),
            logged_running: false,
            logged_result: false,
            poisoned: false,
        })
    }

    fn run(&mut self, job: &Job) {
        if self.poisoned {
            return;
        }
        let queue = self.queue.get_or_insert_with(|| job.queue.clone());
        if queue.as_raw() != job.queue.as_raw() {
            once!(
                warn,
                "DLSS 5 NR: skipping a dispatch on a different D3D12 queue"
            );
            self.pending_reset = true;
            return;
        }
        // A dropped/disabled NR job leaves the original image for FSR.
        let desc = unsafe { job.inputs.color.0.GetDesc() };
        if !valid_inputs(&job.inputs, &desc) {
            say_unsupported(&desc);
            self.pending_reset = true;
            return;
        }
        // Never reset an allocator, replace output, or drop input pins while in flight.
        let completed = unsafe { self.fence.GetCompletedValue() };
        if completed == u64::MAX {
            REFUSED.store(true, Relaxed);
            self.poisoned = true;
            return;
        }
        for slot in &mut self.slots {
            if slot.fence <= completed {
                slot.pins = None;
            }
        }
        let index = if let Some(index) = self.slots.iter().position(|slot| slot.fence <= completed)
        {
            index
        } else if self.slots.len() < MAX_IN_FLIGHT
            && let Ok(slot) = Slot::new(&self.device)
        {
            let index = self.slots.len();
            self.slots.push(slot);
            index
        } else {
            self.skipped_busy += 1;
            once!(
                warn,
                "DLSS 5 NR: no command slot available; skipping a render pass"
            );
            self.pending_reset = true;
            return;
        };
        let slot = &mut self.slots[index];
        let format = desc.Format;
        // The ABI takes an active rectangle for both textures. A smaller
        // frame only touches that rectangle in the existing allocation.
        let output_size = self
            .output
            .as_ref()
            .filter(|(_, _, old_format)| *old_format == format)
            .map_or(job.inputs.size, |(_, capacity, _)| {
                [capacity[0].max(job.inputs.size[0]), capacity[1].max(job.inputs.size[1])]
            });
        if self
            .output
            .as_ref()
            .is_none_or(|(_, size, f)| *size != output_size || *f != format)
        {
            let Some(output) = make_output(&self.device, output_size, format) else {
                once!(warn, ?output_size, format = format.0, "DLSS 5 NR: could not allocate output scratch");
                self.pending_reset = true;
                return;
            };
            self.output = Some((output, output_size, format));
        }
        let changed = self.applied != Some(job.cfg);
        let input_changed = self.applied.is_none_or(|cfg| {
            cfg.scale != job.cfg.scale
                || cfg.encoding != job.cfg.encoding
                || cfg.exposure_mode != job.cfg.exposure_mode
                || cfg.exposure != job.cfg.exposure
        });
        if changed {
            let settings = build_settings(self.defaults, job.cfg);
            unsafe { (self.api.set)(self.context, &settings) };
            self.applied = Some(job.cfg);
        }
        // The runtime resamples the current render rectangle and manages
        // its own network-size transitions. Only changes to the scene's
        // upscaler, output geometry, stage or color format break that history.
        let signature = SceneSignature {
            context_id: job.inputs.context_id,
            upscale_size: job.inputs.upscale_size,
            post_upscale: job.cfg.post_upscale,
            color_format: format,
        };
        let scene_changed = self.signature != Some(signature);
        // A second dispatch before the same title Present can carry motion
        // vectors from the same previous scene frame. Avoid applying them
        // again to the history from the first dispatch.
        let gap = self.last_frame.and_then(|frame| frame.checked_add(1)) != Some(job.frame);
        let reset = gap
            || self.pending_reset
            || input_changed
            || scene_changed
            || job.inputs.reset;
        if reset {
            tracing::trace!(frame = job.frame, previous = ?self.last_frame, gap,
                pending = self.pending_reset, input_changed, scene_changed, title_reset = job.inputs.reset,
                "DLSS 5 NR: temporal history reset");
        }
        // SAFETY: selected slot fence completed, so allocator and list are idle.
        if unsafe {
            slot.allocator
                .Reset()
                .and_then(|()| slot.list.Reset(&slot.allocator, None))
        }
        .is_err()
        {
            self.pending_reset = true;
            return;
        }
        let output = &self.output.as_ref().unwrap().0;
        let sync = job.cfg.sync_mode;
        let frame = make_frame(&job.inputs, (!sync).then_some(&slot.list), output, reset);
        if !sync {
            let code = unsafe { (self.api.process)(self.context, &frame) };
            if code != 0 {
                let _ = unsafe { slot.list.Close() };
                // Async only records into this list. It was never submitted, so
                // the worker's previous fence is enough before destroying NR.
                refuse_frame(code);
                return;
            }
        }
        copy_back(&slot.list, output, &job.inputs);
        // Close before calling process_queue. If our copy list fails to close,
        // the sync runtime has yet to submit any work for this frame.
        let commands =
            unsafe { slot.list.Close() }.and_then(|()| slot.list.cast::<ID3D12CommandList>());
        let Ok(commands) = commands else {
            refuse_frame(-1);
            return;
        };
        slot.pins = Some((job.inputs.clone(), output.clone()));
        let code = if sync {
            // Same owner thread and direct queue as the copy list. The runtime
            // enqueues its own capture, inference wait, and composition first.
            unsafe { (self.api.process_queue.unwrap())(self.context, queue.as_raw(), &frame) }
        } else {
            0
        };
        if code == 0 {
            unsafe { queue.ExecuteCommandLists(&[Some(commands)]) };
            // This marks the NR frame boundary and advances the runtime's frame
            // number. Sync also uses it to keep consecutive history coherent.
            unsafe { (self.api.present)(self.context, queue.as_raw()) };
        }
        // Protect inputs even on a sync error. The runtime owns the lists it
        // submits, so the fence must go after any work the call enqueued.
        self.next += 1;
        slot.fence = self.next;
        if unsafe { queue.Signal(&self.fence, self.next) }.is_err() {
            self.poisoned = true;
            REFUSED.store(true, Relaxed);
            return;
        }
        if code != 0 {
            refuse_frame(code);
            return;
        }
        self.signature = Some(signature);
        self.last_frame = Some(job.frame);
        self.pending_reset = false;
    }

    fn poll(&mut self) {
        if self.last_poll.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last_poll = Instant::now();
        let mut st: Status = unsafe { std::mem::zeroed() };
        st.struct_size = size_of::<Status>() as u32;
        unsafe { (self.api.status)(self.context, &mut st) };
        let length = st
            .message
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(st.message.len());
        let message = String::from_utf8_lossy(&st.message[..length]).into_owned();
        if st.state == 2 {
            tracing::warn!(reason = %message, "DLSS 5 NR: runtime failed; original image retained");
        }
        if st.state == 1 && !self.logged_running {
            self.logged_running = true;
            tracing::info!(
                width = st.network_width,
                height = st.network_height,
                native_kernels = st.native_kernels,
                "DLSS 5 NR: network running"
            );
        }
        if st.results > 0 && !self.logged_result {
            self.logged_result = true;
            tracing::info!(
                evaluation_ms = st.evaluation_ms,
                result_age = st.result_age,
                "DLSS 5 NR: first result"
            );
        }
        tracing::debug!(
            evaluation_ms = st.evaluation_ms,
            result_age = st.result_age,
            results = st.results,
            result_latency = st.result_latency,
            slots = self.slots.len(),
            skipped_busy = self.skipped_busy,
            "DLSS 5 NR: runtime status"
        );
        if st.state == 2 {
            REFUSED.store(true, Relaxed);
        }
    }

    fn stop(self) {
        if self.poisoned {
            // An un-signalled submission cannot be proven complete; retaining
            // these references until process exit is safer than releasing them.
            std::mem::forget(self);
            return;
        }
        // The submitting thread has already been released. Runtime destroy
        // joins its worker and watchdog after the GPU has finished with NR.
        if self.next > 0
            && unsafe {
                self.fence
                    .SetEventOnCompletion(self.next, windows::Win32::Foundation::HANDLE::default())
            }
            .is_err()
        {
            std::mem::forget(self);
            return;
        }
        unsafe { (self.api.destroy)(self.context) };
    }
}

fn refuse_frame(code: i32) {
    tracing::warn!(code, "DLSS 5 NR: frame refused; original image retained");
    REFUSED.store(true, Relaxed);
}

// The runtime restores the reported state after its UAV write. Keeping the
// private scratch in COPY_SOURCE avoids a transition in each direction per copy.
const OUTPUT_STATE: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_COPY_SOURCE;

fn say_unsupported(desc: &D3D12_RESOURCE_DESC) {
    once!(
        warn,
        format = desc.Format.0,
        width = desc.Width,
        height = desc.Height,
        "DLSS 5 NR: unsupported scene resource; original image retained"
    );
}

fn valid_inputs(inputs: &InFrameInputs, desc: &D3D12_RESOURCE_DESC) -> bool {
    let size = inputs.size;
    size[0] != 0
        && size[1] != 0
        && desc.Width >= u64::from(size[0])
        && desc.Height >= size[1]
        && desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && desc.DepthOrArraySize == 1
        && desc.SampleDesc.Count == 1
        && desc.MipLevels == 1
        && desc.Flags.0 & D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE.0 == 0
        && output_format(desc.Format).is_some()
        && inputs.motion_scale.iter().all(|v| v.is_finite())
}

fn output_format(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    Some(match format {
        DXGI_FORMAT_R16G16B16A16_TYPELESS => DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R8G8B8A8_TYPELESS => DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_R10G10B10A2_TYPELESS => DXGI_FORMAT_R10G10B10A2_UNORM,
        DXGI_FORMAT_R32G32B32A32_TYPELESS => DXGI_FORMAT_R32G32B32A32_FLOAT,
        DXGI_FORMAT_R16G16B16A16_FLOAT
        | DXGI_FORMAT_R16G16B16A16_UNORM
        | DXGI_FORMAT_R8G8B8A8_UNORM
        | DXGI_FORMAT_R10G10B10A2_UNORM
        | DXGI_FORMAT_R32G32B32A32_FLOAT
        | DXGI_FORMAT_R11G11B10_FLOAT => format,
        _ => return None,
    })
}

/// NR uses the host's single D3D12 device. Cache typed store support on that
/// device so a known incompatible format can fall back before list submission.
pub(crate) fn supports_output(format: DXGI_FORMAT) -> bool {
    static SUPPORT: Mutex<BTreeMap<i32, bool>> = Mutex::new(BTreeMap::new());
    let Some(format) = output_format(format) else { return false };
    let Some(host) = crate::host::host() else { return false };
    let mut support = SUPPORT.lock().unwrap_or_else(|e| e.into_inner());
    *support.entry(format.0).or_insert_with(|| supports_typed_store(&host.device, format))
}

fn supports_typed_store(device: &ID3D12Device, format: DXGI_FORMAT) -> bool {
    let mut support = D3D12_FEATURE_DATA_FORMAT_SUPPORT {
        Format: format,
        ..Default::default()
    };
    let status = unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_FORMAT_SUPPORT,
            (&raw mut support).cast(),
            size_of::<D3D12_FEATURE_DATA_FORMAT_SUPPORT>() as u32,
        )
    };
    status.is_ok() && support.Support2.0 & D3D12_FORMAT_SUPPORT2_UAV_TYPED_STORE.0 != 0
}

fn make_output(
    device: &ID3D12Device,
    size: [u32; 2],
    format: DXGI_FORMAT,
) -> Option<ID3D12Resource> {
    let format = output_format(format)?;
    if !supports_typed_store(device, format) {
        return None;
    }
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size[0]),
        Height: size[1],
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut resource = None;
    unsafe {
        device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            OUTPUT_STATE,
            None,
            &mut resource,
        )
    }
    .ok()?;
    resource
}

fn make_frame(
    inputs: &InFrameInputs,
    list: Option<&ID3D12GraphicsCommandList>,
    output: &ID3D12Resource,
    reset: bool,
) -> Frame {
    let guide = |value: &Option<(ID3D12Resource, u32, [u32; 2])>| {
        value
            .as_ref()
            .map_or((null_mut(), 0, [0; 2]), |(r, state, size)| {
                (r.as_raw(), *state, *size)
            })
    };
    let (depth, depth_state, [depth_width, depth_height]) = guide(&inputs.depth);
    let (motion, motion_state, [motion_width, motion_height]) = guide(&inputs.motion);
    let (exposure, exposure_state) = inputs
        .exposure
        .as_ref()
        .map_or((null_mut(), 0), |(r, state)| (r.as_raw(), *state));
    Frame {
        struct_size: size_of::<Frame>() as u32,
        command_list: list.map_or(null_mut(), Interface::as_raw),
        input: inputs.color.0.as_raw(),
        input_state: inputs.color.1,
        output: output.as_raw(),
        output_state: OUTPUT_STATE.0 as u32,
        width: inputs.size[0],
        height: inputs.size[1],
        depth,
        depth_state,
        motion,
        motion_state,
        depth_width,
        depth_height,
        motion_width,
        motion_height,
        motion_scale_x: inputs.motion_scale[0],
        motion_scale_y: inputs.motion_scale[1],
        depth_inverted: i32::from(inputs.depth_inverted),
        exposure,
        exposure_state,
        pre_exposure: if inputs.pre_exposure.is_finite() && inputs.pre_exposure > 0.0 {
            inputs.pre_exposure
        } else {
            1.0
        },
        hdr: i32::from(inputs.hdr),
        reset: i32::from(reset),
    }
}

fn transition(
    list: &ID3D12GraphicsCommandList,
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) {
    if before == after {
        return;
    }
    let mut barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: std::mem::ManuallyDrop::new(Some(resource.clone())),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
        ..Default::default()
    };
    unsafe {
        list.ResourceBarrier(std::slice::from_ref(&barrier));
        // Windows union bindings do not drop their ManuallyDrop COM references.
        std::mem::ManuallyDrop::drop(&mut (*barrier.Anonymous.Transition).pResource);
    }
}

fn copy_back(list: &ID3D12GraphicsCommandList, output: &ID3D12Resource, inputs: &InFrameInputs) {
    let state = D3D12_RESOURCE_STATES(inputs.color.1 as i32);
    transition(list, &inputs.color.0, state, D3D12_RESOURCE_STATE_COPY_DEST);
    let mut dst = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(inputs.color.0.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        ..Default::default()
    };
    let mut src = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(output.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        ..Default::default()
    };
    let region = D3D12_BOX {
        left: 0,
        top: 0,
        front: 0,
        right: inputs.size[0],
        bottom: inputs.size[1],
        back: 1,
    };
    unsafe {
        // Region copy supports dynamic render rectangles in larger allocations.
        list.CopyTextureRegion(&dst, 0, 0, 0, &src, Some(&region));
        std::mem::ManuallyDrop::drop(&mut dst.pResource);
        std::mem::ManuallyDrop::drop(&mut src.pResource);
    }
    transition(list, &inputs.color.0, D3D12_RESOURCE_STATE_COPY_DEST, state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn runtime_1_4_1_c_abi_on_windows_x64() {
        assert_eq!(size_of::<CreateInfo>(), 56);
        assert_eq!(offset_of!(CreateInfo, device), 8);
        assert_eq!(offset_of!(CreateInfo, log_user), 48);
        assert_eq!(size_of::<Settings>(), 92);
        assert_eq!(offset_of!(Settings, follow_motion), 64);
        assert_eq!(offset_of!(Settings, network_preset), 88);
        assert_eq!(size_of::<Frame>(), 136);
        assert_eq!(offset_of!(Frame, input), 16);
        assert_eq!(offset_of!(Frame, output), 32);
        assert_eq!(offset_of!(Frame, depth), 56);
        assert_eq!(offset_of!(Frame, motion), 72);
        assert_eq!(offset_of!(Frame, exposure), 112);
        assert_eq!(offset_of!(Frame, reset), 132);
        assert_eq!(size_of::<Status>(), 296);
        assert_eq!(offset_of!(Status, network_width), 264);
        assert_eq!(offset_of!(Status, result_latency), 292);
    }

    #[test]
    fn environment_settings_are_validated() {
        let config = Config::from_env(|name| match name {
            "LARP_DLSS5" => Some("0.35".into()),
            "LARP_DLSS5_STAGE" => Some("post".into()),
            "LARP_DLSS5_MODE" => Some("sync".into()),
            "LARP_DLSS5_SKIN_STRUCTURE" => Some("auto".into()),
            "LARP_DLSS5_EXPOSURE_MODE" => Some("game".into()),
            "LARP_DLSS5_EXPOSURE" => Some("NaN".into()),
            "LARP_DLSS5_LOCAL_STRUCTURE" => Some("9".into()),
            "LARP_DLSS5_MAX_AGE" => Some("0".into()),
            "LARP_DLSS5_SHOW_TRACKING" => Some("1".into()),
            _ => None,
        });
        assert_eq!(Config::from_env(|_| None), Config::default());
        assert_eq!(config.scale, 0.35);
        assert!(config.post_upscale && config.sync_mode && config.show_tracking);
        assert!(config.skin_structure.is_none());
        assert_eq!(config.exposure_mode, 1);
        assert_eq!(config.exposure, 1.0);
        assert_eq!(config.local_structure, 2.0);
        assert_eq!(config.max_age, 1);
    }

    #[test]
    fn composition_settings_map_to_the_abi_and_keep_sync_history_separate() {
        // SAFETY: this repr(C) struct contains only numeric fields.
        let base: Settings = unsafe { std::mem::zeroed() };
        let config = Config {
            scale: 0.75,
            style: 2,
            intensity: 0.75,
            local_tone: 0.5,
            local_structure: 1.5,
            skin_structure: None,
            detail_strength: 1.75,
            colour_strength: 3.0,
            max_ratio: 5.0,
            max_age: 12,
            network_history: true,
            show_tracking: true,
            passes: 2,
            keep_local_tone: false,
            encoding: 1,
            exposure_mode: 2,
            exposure: 0.75,
            ..Config::default()
        };
        let asynchronous = build_settings(base, config);
        assert_eq!(asynchronous.enabled, 1);
        assert_eq!(asynchronous.resolution_scale, config.scale);
        assert_eq!(asynchronous.style, config.style);
        assert_eq!(asynchronous.intensity, config.intensity);
        assert_eq!(asynchronous.local_tone, config.local_tone);
        assert_eq!(asynchronous.local_structure, config.local_structure);
        assert_eq!(asynchronous.skin_structure, -1.0);
        assert_eq!(asynchronous.detail_strength, config.detail_strength);
        assert_eq!(asynchronous.colour_strength, config.colour_strength);
        assert_eq!(asynchronous.max_ratio, config.max_ratio);
        assert_eq!(asynchronous.max_age, config.max_age);
        assert_eq!(asynchronous.network_history, 1);
        assert_eq!(asynchronous.show_tracking, 1);
        assert_eq!(asynchronous.follow_motion, 1);
        assert_eq!(asynchronous.blend_frames, 4);
        assert_eq!(asynchronous.passes, config.passes);
        assert_eq!(asynchronous.keep_local_tone, 0);
        assert_eq!(asynchronous.encoding, config.encoding);
        assert_eq!(asynchronous.exposure_mode, config.exposure_mode);
        assert_eq!(asynchronous.exposure, config.exposure);

        let synchronous = build_settings(
            base,
            Config {
                sync_mode: true,
                skin_structure: Some(0.25),
                ..config
            },
        );
        assert_eq!(synchronous.blend_frames, 0);
        assert_eq!(synchronous.follow_motion, 0);
        assert_eq!(synchronous.network_history, 0);
        assert_eq!(synchronous.show_tracking, 0);
        assert_eq!(synchronous.skin_structure, 0.25);
        assert_eq!(synchronous.passes, asynchronous.passes);
        assert_eq!(synchronous.exposure_mode, asynchronous.exposure_mode);
    }

    #[test]
    fn scale_parser_rejects_nonfinite_and_clamps() {
        for bad in ["NaN", "inf", "-inf", "bad"] {
            assert_eq!(parse_scale(bad), None);
        }
        assert_eq!(parse_scale("0"), Some(0.0));
        assert_eq!(parse_scale(".1"), Some(0.25));
        assert_eq!(parse_scale(".35"), Some(0.35));
        assert_eq!(parse_scale("2"), Some(1.0));
    }
}

#[cfg(test)]
#[path = "neural_tests.rs"]
mod gpu_tests;
