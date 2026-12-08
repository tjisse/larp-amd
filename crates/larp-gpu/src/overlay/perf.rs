//! The performance panel, in the output's top left corner
//! ([`super::show_in_corner`]): first the PC and the card (the processor's
//! name with the process's memory and the frame time, the memory installed
//! with the share of it in use, the card's name with how busy it is and its
//! memory in use) and the time since the start; then the title's frame rate and frame time over
//! the last second (with the rate frame generation presents at, while it
//! runs, in brackets after the title's) and a graph of the last frames'
//! times, the same pair
//! for the slowest hundredth and thousandth of the last minute's frames and
//! for its longest frame, how busy the card is and what a frame copies, the
//! process's and the card's memory (the card's as use / the limit of the
//! kept textures / budget), what of the card's memory each of the layer's
//! pools holds (`crate::hostmem`), whether the host ray-traces for the
//! title, the upscaler with its mode and its render and output size, frame
//! generation, and the host pipelines made and being made. Anti-Lag 2 has
//! no row: the layer does not use it. Toggled with F9 (`larp_hle`'s
//! gameinput), shown from the start with `LARP_PERF_OVERLAY=1`. The
//! settings menu, in the middle, shows beside it.
//!
//! Hidden, a present reads one atomic here. Shown, each of the title's
//! frames at the host's present notes its time ([`frame`]), and four times a
//! second the panel is made anew from counts kept elsewhere: atomics, the
//! frame line's per-second figures ([`second`]) and the system's memory
//! queries; no lock of the submission path is taken.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Toggles of the panel so far, odd while it shows; [`UNREAD`] until the
/// environment was read.
static TOGGLES: AtomicU32 = AtomicU32::new(UNREAD);
const UNREAD: u32 = u32::MAX;

/// [`TOGGLES`], read from the environment the first time.
fn toggles() -> u32 {
    let t = TOGGLES.load(Ordering::Acquire);
    if t != UNREAD {
        return t;
    }
    let on = std::env::var("LARP_PERF_OVERLAY").is_ok_and(|v| !matches!(v.trim(), "" | "0"));
    let _ = TOGGLES.compare_exchange(UNREAD, u32::from(on), Ordering::AcqRel, Ordering::Acquire);
    TOGGLES.load(Ordering::Acquire)
}

/// Shows the panel if it is hidden, hides it if it shows.
pub fn toggle() {
    toggles();
    // Under the sampler's lock, so that a panel being made as it is hidden
    // is not shown after.
    let _sampler = sampler::lock();
    if TOGGLES.fetch_add(1, Ordering::AcqRel).wrapping_add(1) % 2 == 0 {
        super::hide_corner();
    }
}

/// Swap chain presents so far, on either path (the title's frames, and
/// frame generation's own with them).
static PRESENTS: AtomicU64 = AtomicU64::new(0);

/// A swap chain present was made.
pub(crate) fn presented() {
    PRESENTS.fetch_add(1, Ordering::Relaxed);
}

/// The frame line's figures of its last second, as f32 bits (NaN before
/// the first): the card's busy share in percent, and the megabytes of title
/// memory a frame copied.
static BUSY: AtomicU32 = AtomicU32::new(u32::MAX);
static COPIED: AtomicU32 = AtomicU32::new(u32::MAX);

/// The frame line's figures of the second just counted (`host`'s meter).
pub(crate) fn second(busy_percent: f64, copied_mb: f64) {
    BUSY.store((busy_percent as f32).to_bits(), Ordering::Relaxed);
    COPIED.store((copied_mb as f32).to_bits(), Ordering::Relaxed);
}

pub(crate) use sampler::frame;

mod sampler {
    use std::collections::VecDeque;
    use std::sync::{Mutex, MutexGuard, OnceLock};
    use std::time::{Duration, Instant};

    use super::super::{Band, Panel, Row, Span, Tone};
    use crate::hostmem::{Place, Pool};
    use super::{BUSY, COPIED, Ordering, PRESENTS, TOGGLES, toggles};

    /// The panel's width in characters, enough for "resolution" and a
    /// render and output size of 4K. The graph has a bar for each three
    /// pixels of it before scaling ([`GRAPH`] frames).
    const COLUMNS: u16 = 36;
    const GRAPH: usize = COLUMNS as usize * 4;
    /// How often the panel is made anew.
    const REFRESH: Duration = Duration::from_millis(250);
    /// The frames the rate and the time are of: the last second's.
    const RATE_OVER_MS: f32 = 1000.0;
    /// The frames the lows and the longest frame are of: the last minute's.
    const LOWS_OVER_MS: f32 = 60_000.0;
    /// The lows have a figure from this many frames on.
    const LOWS_LEAST: usize = 100;
    /// The samples of the presents' count the presented rate is over (the
    /// last second's, at [`REFRESH`]).
    const PRESENT_SAMPLES: usize = 5;
    /// How long after its count last moved ray tracing or the layer's
    /// upscaler counts as running.
    const LIVE: Duration = Duration::from_secs(1);

    /// A count kept elsewhere that grows while something runs, and when
    /// the panel last saw it move.
    struct Seen {
        count: u64,
        moved: Option<Instant>,
    }

    impl Seen {
        /// From the count as it stands: what moved before the panel showed
        /// does not count.
        fn new(count: u64) -> Self {
            Seen { count, moved: None }
        }

        /// Whether the count moved in the last [`LIVE`].
        fn live(&mut self, count: u64, now: Instant) -> bool {
            if count != self.count {
                (self.count, self.moved) = (count, Some(now));
            }
            self.moved.is_some_and(|at| now.duration_since(at) < LIVE)
        }
    }

    #[derive(Clone, Copy)]
    enum PresentCount {
        Host(u64),
        AmdProxy { host: u64, generated: u64 },
    }

    impl PresentCount {
        fn since(self, earlier: Self) -> Option<u64> {
            match (self, earlier) {
                (Self::Host(now), Self::Host(before)) => now.checked_sub(before),
                (
                    Self::AmdProxy {
                        host: now_host,
                        generated: now_generated,
                    },
                    Self::AmdProxy {
                        host: before_host,
                        generated: before_generated,
                    },
                ) => now_host
                    .checked_sub(before_host)?
                    .checked_add(now_generated.checked_sub(before_generated)?),
                _ => None,
            }
        }
    }

    #[test]
    fn amd_proxy_counts_host_and_generated_presents_without_mixing_sources() {
        assert_eq!(
            PresentCount::AmdProxy { host: 130, generated: 14 }
                .since(PresentCount::AmdProxy { host: 100, generated: 0 }),
            Some(44)
        );
        assert_eq!(
            PresentCount::AmdProxy { host: 130, generated: 0 }
                .since(PresentCount::AmdProxy { host: 100, generated: 0 }),
            Some(30)
        );
        assert_eq!(PresentCount::Host(130).since(PresentCount::Host(100)), Some(30));
        assert_eq!(
            PresentCount::AmdProxy { host: 130, generated: 14 }.since(PresentCount::Host(130)),
            None
        );
    }

    /// What the panel is made from, kept while it shows.
    pub(super) struct Sampler {
        /// The [`TOGGLES`] it was started at: shown again, it starts anew.
        toggles: u32,
        last: Instant,
        /// The last frames' times, milliseconds, oldest first.
        times: VecDeque<f32>,
        /// The times of the last [`LOWS_OVER_MS`] of frames, oldest first,
        /// and their sum.
        minute: VecDeque<f32>,
        minute_ms: f32,
        refreshed: Option<Instant>,
        /// The presents' count at the last refreshes, oldest first.
        presents: VecDeque<(Instant, PresentCount)>,
        /// The host's builds of the title's ray-tracing structures, and
        /// the dispatches of the layer's upscaler.
        rt: Seen,
        upscales: Seen,
    }

    static SAMPLER: Mutex<Option<Sampler>> = Mutex::new(None);

    pub(super) fn lock() -> MutexGuard<'static, Option<Sampler>> {
        SAMPLER.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One of the title's frames reached the host's present (on either
    /// path).
    pub(crate) fn frame() {
        if toggles() % 2 == 0 {
            return;
        }
        let mut held = lock();
        let t = TOGGLES.load(Ordering::Acquire);
        if t % 2 == 0 {
            return;
        }
        let now = Instant::now();
        if held.as_ref().is_none_or(|s| s.toggles != t) {
            *held = Some(Sampler {
                toggles: t,
                last: now,
                times: VecDeque::with_capacity(GRAPH + 1),
                minute: VecDeque::new(),
                minute_ms: 0.0,
                refreshed: None,
                presents: VecDeque::with_capacity(PRESENT_SAMPLES + 1),
                rt: Seen::new(crate::rt::activity().0),
                upscales: Seen::new(crate::dlss::last_upscale().0),
            });
        }
        let s = held.as_mut().expect("made above");
        if s.refreshed.is_some() {
            let ms = now.duration_since(s.last).as_secs_f32() * 1000.0;
            s.times.push_back(ms);
            if s.times.len() > GRAPH {
                s.times.pop_front();
            }
            s.minute.push_back(ms);
            s.minute_ms += ms;
            while s.minute.len() > 1 && s.minute_ms - s.minute[0] >= LOWS_OVER_MS {
                s.minute_ms -= s.minute.pop_front().unwrap_or(0.0);
            }
        }
        s.last = now;
        if s.refreshed.is_some_and(|at| now.duration_since(at) < REFRESH) {
            return;
        }
        s.refreshed = Some(now);
        let amd_proxy = crate::fsrfg::proxy() && crate::dlssfg::running() == Some(crate::dlssfg::Generator::Fsr);
        let count = if amd_proxy {
            PresentCount::AmdProxy {
                host: PRESENTS.load(Ordering::Relaxed),
                generated: crate::fsrfg::proxy_generated_callback_count(),
            }
        } else {
            PresentCount::Host(PRESENTS.load(Ordering::Relaxed))
        };
        if s.presents.back().is_some_and(|&(_, earlier)| count.since(earlier).is_none()) {
            s.presents.clear();
        }
        s.presents.push_back((now, count));
        if s.presents.len() > PRESENT_SAMPLES {
            s.presents.pop_front();
        }
        let panel = s.panel(now);
        super::super::show_in_corner(panel);
    }

    fn span(column: u16, text: impl Into<String>, tone: Tone) -> Span {
        Span {
            column,
            text: text.into(),
            tone,
        }
    }

    /// A span that ends at the panel's right edge.
    fn right(text: impl Into<String>, tone: Tone) -> Span {
        let text = text.into();
        span(COLUMNS.saturating_sub(larp_core::i18n::display_width(&text) as u16), text, tone)
    }

    /// `text` cut to `width` columns.
    fn fit(text: &str, width: usize) -> String {
        let mut used = 0;
        text.chars()
            .take_while(|&c| {
                used += larp_core::i18n::char_width(c);
                used <= width
            })
            .collect()
    }

    /// A row of a name at the left and a value at the right, the name cut
    /// where it would run into the value.
    fn pair(name: &str, name_tone: Tone, value: impl Into<String>, tone: Tone) -> Row {
        let value = value.into();
        let room = usize::from(COLUMNS).saturating_sub(larp_core::i18n::display_width(&value) + 1);
        Row {
            band: Band::Plain,
            spans: vec![span(0, fit(name, room), name_tone), right(value, tone)],
        }
    }

    /// A row of a label at the left and its value at the right.
    fn line(label: &str, value: impl Into<String>, tone: Tone) -> Row {
        pair(label, Tone::Dim, value, tone)
    }

    /// A row of a processor's or a card's name and its figures: without
    /// its maker's name where the whole does not fit.
    fn device(name: &str, value: String) -> Row {
        let room = usize::from(COLUMNS).saturating_sub(larp_core::i18n::display_width(&value) + 1);
        let name = match name.split_once(' ') {
            Some((maker, rest)) if larp_core::i18n::display_width(name) > room && matches!(maker, "AMD" | "Intel" | "NVIDIA") => rest,
            _ => name,
        };
        pair(name, Tone::Text, value, Tone::Value)
    }

    /// A name as a processor's brand string or a card's driver gives it,
    /// without the trademark marks, the clock, the core count, the
    /// generation, the integrated graphics and words that say nothing.
    fn bare(name: &str) -> String {
        let name = name.replace("(R)", "").replace("(TM)", "").replace("(tm)", "");
        let name = [" @", " w/", " with "].iter().fold(name.as_str(), |n, &cut| n.split(cut).next().unwrap_or(n));
        // "13th" of "13th Gen Intel Core i7-13700K".
        let ordinal = |w: &str| {
            ["st", "nd", "rd", "th"]
                .iter()
                .any(|s| w.strip_suffix(s).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
        };
        name.split_whitespace()
            .filter(|w| !w.ends_with("-Core") && !matches!(*w, "Processor" | "CPU" | "Gen") && !ordinal(w))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The processor's name, from its brand string (CPUID).
    fn cpu_name() -> &'static str {
        static NAME: OnceLock<String> = OnceLock::new();
        NAME.get_or_init(|| {
            use std::arch::x86_64::__cpuid;
            // SAFETY: (where the intrinsic is unsafe) CPUID is there on
            // every x86-64 processor, and its leaves past the highest it
            // names give no fault, only figures of no meaning.
            #[allow(unused_unsafe)]
            let cpuid = |leaf: u32| unsafe { __cpuid(leaf) };
            if cpuid(0x8000_0000).eax < 0x8000_0004 {
                return "CPU".to_owned();
            }
            let raw: Vec<u8> = (0x8000_0002u32..=0x8000_0004)
                .flat_map(|leaf| {
                    let r = cpuid(leaf);
                    [r.eax, r.ebx, r.ecx, r.edx].into_iter().flat_map(u32::to_le_bytes)
                })
                .take_while(|&b| b != 0)
                .collect();
            let name = bare(&String::from_utf8_lossy(&raw));
            if name.is_empty() { "CPU".to_owned() } else { name }
        })
    }

    /// The card's name as its driver gives it, without its maker's name;
    /// `None` until the host's device is made.
    fn gpu_name() -> Option<&'static str> {
        static NAME: OnceLock<String> = OnceLock::new();
        if let Some(name) = NAME.get() {
            return Some(name);
        }
        let name = bare(&crate::host::host()?.adapter_name());
        let name = name.strip_prefix("AMD ").or_else(|| name.strip_prefix("NVIDIA ")).unwrap_or(&name);
        Some(NAME.get_or_init(|| if name.is_empty() { "GPU".to_owned() } else { name.to_owned() }))
    }

    /// The PC's memory: the share in use (percent, as the system gives it),
    /// the bytes in use, and the memory installed (the system can use a
    /// little less of it).
    fn ram() -> Option<(u32, u64, u64)> {
        use windows_sys::Win32::System::SystemInformation::{
            GetPhysicallyInstalledSystemMemory, GlobalMemoryStatusEx, MEMORYSTATUSEX,
        };
        // SAFETY: plain data the call fills in.
        let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: a sized structure.
        if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
            return None;
        }
        static INSTALLED: OnceLock<u64> = OnceLock::new();
        let installed = *INSTALLED.get_or_init(|| {
            let mut kb = 0u64;
            // SAFETY: a valid out pointer.
            if unsafe { GetPhysicallyInstalledSystemMemory(&mut kb) } != 0 { kb << 10 } else { 0 }
        });
        let installed = if installed > 0 { installed } else { m.ullTotalPhys };
        Some((m.dwMemoryLoad, m.ullTotalPhys.saturating_sub(m.ullAvailPhys), installed))
    }

    /// The time since the process started, as h:mm:ss.
    fn session() -> Option<String> {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        static STARTED: OnceLock<Option<u64>> = OnceLock::new();
        let started = (*STARTED.get_or_init(|| {
            let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
            let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
            // SAFETY: our own process and four valid out pointers.
            let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) } != 0;
            ok.then(|| ticks(created))
        }))?;
        let mut now = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        // SAFETY: a valid out pointer.
        unsafe { GetSystemTimePreciseAsFileTime(&mut now) };
        let s = ticks(now).saturating_sub(started) / 10_000_000;
        Some(format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60))
    }

    /// FSR with the version AMD's runtime names, after its major version:
    /// "FSR 4 (4.0.2)".
    fn fsr(version: Option<String>) -> String {
        let Some(v) = version else { return "FSR".to_owned() };
        match v.split('.').next().filter(|m| !m.is_empty() && m.bytes().all(|b| b.is_ascii_digit())) {
            Some(major) => format!("FSR {major} ({v})"),
            None => format!("FSR ({v})"),
        }
    }

    /// The settings' upscaler modes (`larp_game`'s `upscaler_mode`): the
    /// part of the output's side the title renders, and the key of each's
    /// name.
    const MODES: [(f64, &str); 5] = [
        (1.0, "menu.choice.native"),
        (2.0 / 3.0, "menu.choice.quality"),
        (0.58, "menu.choice.balanced"),
        (0.5, "menu.choice.performance"),
        (1.0 / 3.0, "menu.choice.ultra_performance"),
    ];
    /// How many pixels of the output's width the render width may lie from
    /// its mode's: half the 16 of the grid it is put on (`crate::dlss`),
    /// and a little.
    const MODE_NEAR_PIXELS: f64 = 8.5;

    /// The key of the name of the settings' mode a render width is of for
    /// an output width; `None` for another part (one asked for in the
    /// environment, or the full size).
    fn mode_key(render: u32, output: u32) -> Option<&'static str> {
        let part = f64::from(render) / f64::from(output.max(1));
        let near = MODE_NEAR_PIXELS / f64::from(output.max(1));
        MODES.iter().find(|m| (m.0 - part).abs() <= near).map(|m| m.1)
    }

    /// A frame time as the rate it makes and itself, in the columns every
    /// such row shares: "<rate> fps  <time> ms", the time with a decimal
    /// under 100 ms.
    fn rate_and_time(ms: f32) -> String {
        let time = if ms < 99.95 { format!("{ms:.1}") } else { format!("{ms:.0}") };
        format!("{:>3.0} fps {time:>6} ms", 1000.0 / ms.max(0.001))
    }

    fn gb(bytes: u64) -> f64 {
        bytes as f64 / f64::from(1u32 << 30)
    }

    /// A size as the pools' rows give it: GB with a decimal from 1 GB on,
    /// else MB.
    fn size(bytes: u64) -> String {
        if bytes >= 1 << 30 { format!("{:.1} GB", gb(bytes)) } else { format!("{} MB", bytes >> 20) }
    }

    /// A pool's colour, distinct from the others' on the panel's dark
    /// ground.
    fn colour(pool: Pool) -> [u8; 3] {
        match pool {
            Pool::Streamed => [86, 156, 255],
            Pool::Textures => [255, 146, 72],
            Pool::Copies => [96, 206, 124],
            Pool::FedHeap => [236, 206, 76],
            Pool::Geometry => [184, 124, 255],
            Pool::RayTracing => [255, 98, 124],
            Pool::Bind => [80, 214, 214],
            Pool::FrameGen => [244, 124, 206],
            Pool::Sharpen => [140, 232, 176],
            Pool::Upload => [168, 196, 92],
            Pool::ReadBack => [204, 164, 126],
            Pool::Diagnostics => [164, 164, 196],
            Pool::AliasPool => [226, 232, 120],
        }
    }

    /// The rate frame generation presents at, in the head; and ray tracing,
    /// the layer's upscaler and frame generation while they run.
    const GENERATED: [u8; 3] = [132, 204, 148];

    /// The free space of the layer's heaps, what is under [`ROW_LEAST`]
    /// together, and the card's memory no pool names.
    const FREE: [u8; 3] = [112, 132, 162];
    const OTHER: [u8; 3] = [136, 140, 150];
    const UNNAMED: [u8; 3] = [84, 92, 110];

    /// A pool with less than this on the card has no row of its own.
    const ROW_LEAST: u64 = 64 << 20;

    /// The card's memory by the layer's pools, under the `VRAM` row: a bar
    /// of the pools and the free space of the layer's heaps stacked,
    /// largest first, and the memory no pool names after them, on a scale
    /// whose whole width is the larger of `budget` and `used` (or of what
    /// the pools hold), with a mark at the budget; then, largest first, a
    /// row for each of these of [`ROW_LEAST`] or more, its name in its
    /// colour and its size, with a bar of its share of the same scale
    /// under it; the smaller ones, whatever they are, in one row.
    fn memory(rows: &mut Vec<Row>, budget: u64, used: u64) {
        let a = crate::hostmem::now();
        let mut parts: Vec<(&str, u64, [u8; 3])> =
            a.largest(Place::Card).into_iter().map(|(p, bytes)| (p.name(), bytes, colour(p))).collect();
        if a.free[Place::Card as usize] > 0 {
            parts.push((larp_core::i18n::text("perf.heaps_free"), a.free[Place::Card as usize], FREE));
        }
        parts.sort_by_key(|&(_, bytes, _)| std::cmp::Reverse(bytes));
        let named = a.total(Place::Card);
        let unnamed = used.saturating_sub(named);
        let scale = budget.max(used).max(named).max(1);
        let share = |bytes: u64| (u128::from(bytes) * u128::from(u16::MAX) / u128::from(scale)) as u16;
        let meter = |parts: Vec<(u16, [u8; 3])>, mark: Option<u16>, thick: u8| Row {
            band: Band::Meter { parts, mark, thick },
            spans: Vec::new(),
        };
        let stacked = parts.iter().map(|&(_, bytes, c)| (share(bytes), c)).chain([(share(unnamed), UNNAMED)]).collect();
        rows.push(meter(stacked, Some(share(budget)), 4));
        if unnamed > 0 {
            let at = parts.iter().position(|p| p.1 < unnamed).unwrap_or(parts.len());
            parts.insert(at, (larp_core::i18n::text("perf.unnamed_vram"), unnamed, UNNAMED));
        }
        let small: u64 = parts.iter().filter(|p| p.1 < ROW_LEAST).map(|p| p.1).sum();
        parts.retain(|p| p.1 >= ROW_LEAST);
        if small > 0 {
            parts.push((larp_core::i18n::text("perf.smaller_pools"), small, OTHER));
        }
        for (name, bytes, c) in parts {
            // The remainder's name in the panel's dim tone: its colour is
            // dimmer, as its bar's place is.
            let tone = if c == UNNAMED { Tone::Dim } else { Tone::Rgb(c) };
            let spans = vec![span(0, name, tone), right(size(bytes), Tone::Text)];
            rows.push(Row { band: Band::Plain, spans });
            rows.push(meter(vec![(share(bytes), c)], None, 2));
        }
    }

    impl Sampler {
        fn panel(&mut self, now: Instant) -> Panel {
            // The title's frames: the last second's rate, large, and its
            // frame time; in brackets, the frame generation output rate.
            // For AMD's swap chain this combines host Presents and generated callbacks.
            let each = crate::dlssfg::generated_each();
            // Intel's swap chain (`crate::xefg`) shows this many pictures for each the layer presents.
            let xess = crate::xefg::status().map(|(_, shown_each)| shown_each);
            let shown = match (self.presents.front(), self.presents.back()) {
                (Some(&(t0, c0)), Some(&(t1, c1))) if (each > 0 || xess.is_some()) && t1 > t0 => {
                    let multiplier = match c1 {
                        PresentCount::Host(_) => xess.unwrap_or(1),
                        PresentCount::AmdProxy { .. } => 1,
                    };
                    c1.since(c0).map(|pictures| {
                        pictures as f64 * f64::from(multiplier) / t1.duration_since(t0).as_secs_f64()
                    })
                }
                _ => None,
            };
            let (mut n, mut sum) = (0u32, 0.0f32);
            for &ms in self.times.iter().rev() {
                if sum >= RATE_OVER_MS {
                    break;
                }
                (n, sum) = (n + 1, sum + ms);
            }
            let longest = self.times.iter().copied().fold(0.0f32, f32::max);
            let mut head = Vec::new();
            if n > 0 {
                let rate = format!("{:.0}", n as f32 * 1000.0 / sum);
                let mut after = rate.chars().count() as u16 * 2 + 1;
                head.push(span(0, rate, Tone::Heading));
                if let Some(shown) = shown {
                    let shown = format!("({shown:.0})");
                    let width = shown.chars().count() as u16;
                    head.push(span(after, shown, Tone::Rgb(GENERATED)));
                    after += width + 1;
                }
                head.push(span(after, "fps", Tone::Dim));
                head.push(right(format!("{:.1} ms", sum / n as f32), Tone::Value));
            } else {
                head.push(span(0, "-", Tone::Dim));
                head.push(span(3, "fps", Tone::Dim));
            }
            // The PC and the card: the processor with the process's private
            // memory in the PC's physical memory and the frame time; the
            // memory installed with the share of it in use and its use; the
            // card with how busy it was in the frame line's last second and
            // its own memory in use; and the time since the start.
            let mut rows = Vec::new();
            let groups = crate::host::host().and_then(|h| h.video_memory_groups());
            let [busy, copied] = [&BUSY, &COPIED].map(|v| f32::from_bits(v.load(Ordering::Relaxed)));
            let frame_time = if n > 0 { format!("{:.1} ms", sum / n as f32) } else { "-".to_owned() };
            rows.push(device(cpu_name(), format!("{:.1} GB  {frame_time}", gb(crate::host::private_resident()))));
            if let Some((load, used, installed)) = ram() {
                let total = format!("{:.0} GB RAM", gb(installed));
                rows.push(pair(&total, Tone::Text, format!("{load}%  {:.1} GB", gb(used)), Tone::Value));
            }
            if let Some(name) = gpu_name() {
                let figures = [
                    (!busy.is_nan()).then(|| format!("{busy:.0}%")),
                    groups.map(|g| format!("{:.1} GB", gb(g[0][1]))),
                ];
                rows.push(device(name, figures.into_iter().flatten().collect::<Vec<_>>().join("  ")));
            }
            // The build the panel is drawn by, embedded by `build.rs`: a bug
            // report can name the version the player saw (issue #427).
            rows.push(line(
                larp_core::i18n::text("perf.version"),
                option_env!("LARP_VERSION").unwrap_or("source"),
                Tone::Dim,
            ));
            if let Some(session) = session() {
                rows.push(line(larp_core::i18n::text("perf.session"), session, Tone::Value));
            }
            rows.push(Row { band: Band::Head, spans: head });
            // The frames' times, a bar each, the top of the graph the
            // longest (at least 33.3 ms, a frame at 30 fps); one more than
            // half again as long as the median is a hitch.
            let mut sorted: Vec<f32> = self.times.iter().copied().collect();
            sorted.sort_by(f32::total_cmp);
            let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
            let top = longest.max(1000.0 / 30.0);
            let bars = self
                .times
                .iter()
                .map(|&ms| {
                    let tone = if ms > 1.5 * median { Tone::Fixed } else { Tone::Value };
                    ((ms / top * 255.0).clamp(0.0, 255.0) as u8, tone)
                })
                .collect();
            rows.push(Row {
                band: Band::Bars(bars),
                spans: Vec::new(),
            });
            // The last minute's frames: the slowest hundredth and the
            // slowest thousandth of them, each as the mean of those
            // frames' times (at least one frame), and the longest.
            let mut slowest: Vec<f32> = self.minute.iter().copied().collect();
            slowest.sort_by(|a, b| b.total_cmp(a));
            let low = |share: f32| {
                let k = ((slowest.len() as f32 * share).ceil() as usize).max(1);
                slowest[..k].iter().sum::<f32>() / k as f32
            };
            if slowest.len() >= LOWS_LEAST {
                rows.push(line(larp_core::i18n::text("perf.1pct_low"), rate_and_time(low(0.01)), Tone::Value));
                rows.push(line(larp_core::i18n::text("perf.01pct_low"), rate_and_time(low(0.001)), Tone::Value));
                rows.push(line(larp_core::i18n::text("perf.longest"), rate_and_time(slowest[0]), Tone::Dim));
            } else {
                for key in ["perf.1pct_low", "perf.01pct_low", "perf.longest"] {
                    rows.push(line(larp_core::i18n::text(key), "-", Tone::Dim));
                }
            }
            // The card's last second, from the frame line.
            if !busy.is_nan() {
                rows.push(line("GPU", format!("{busy:.0}%  {copied:.0} MB/frame"), Tone::Value));
            }
            // Memory: the process's private memory in the PC's physical
            // memory (`crate::host::private_resident`); the card's own memory in
            // use, the target the layer aims to stay under
            // (`crate::cardmem`) and the budget, then that memory by the
            // layer's pools ([`memory`]); and the PC's memory shared with
            // the card once it is used.
            rows.push(line("RAM", format!("{:.1} GB", gb(crate::host::private_resident())), Tone::Value));
            if let Some(g) = groups {
                let over = |group: [u64; 4]| if group[1] > group[0] { Tone::Fixed } else { Tone::Value };
                let target = crate::cardmem::figures().map_or(g[0][0], |f| f.target());
                rows.push(line("VRAM", format!("{:.1} / {:.1} / {:.1} GB", gb(g[0][1]), gb(target), gb(g[0][0])), over(g[0])));
                memory(&mut rows, g[0][0], g[0][1]);
                if g[1][1] >= 1 << 29 {
                    rows.push(line(
                        larp_core::i18n::text("perf.shared"),
                        format!("{:.1} / {:.1} GB", gb(g[1][1]), gb(g[1][0])),
                        over(g[1]),
                    ));
                }
            }
            // Ray tracing: on while the host builds the title's structures
            // (the title builds its top level every frame while it traces),
            // idle while host ray tracing is set up but built nothing in the
            // last second, off without it.
            let (builds, host_rt) = crate::rt::activity();
            let (rt, rt_tone) = match (self.rt.live(builds, now), host_rt) {
                (true, _) => ("menu.choice.on", Tone::Rgb(GENERATED)),
                (false, true) => ("perf.rt_idle", Tone::Dim),
                (false, false) => ("menu.choice.off", Tone::Dim),
            };
            rows.push(line("RT", larp_core::i18n::text(rt), rt_tone));
            // The upscaler: while the title's upscaler dispatches reached
            // the layer in the last second, the one of the last (FSR with
            // the version AMD's runtime runs), its mode and its render and
            // output size; else the title's own, or, dim, the one the title
            // was last told (it upscales nothing now).
            let (dispatches, kind, [rw, rh, ow, oh]) = crate::dlss::last_upscale();
            let upscaling = self.upscales.live(dispatches, now);
            let named = |kind: u32| match kind {
                crate::dlss::DLSS => "DLSS".to_owned(),
                crate::dlss::FSR => fsr(crate::fsr::version()),
                _ => larp_core::i18n::text("perf.title_own").to_owned(),
            };
            let told = crate::dlss::told();
            let (upscaler, upscaler_tone) = match told {
                _ if upscaling => (named(kind), Tone::Rgb(GENERATED)),
                crate::dlss::OWN => (named(told), Tone::Value),
                _ => (named(told), Tone::Dim),
            };
            rows.push(line(larp_core::i18n::text("perf.upscaler"), upscaler, upscaler_tone));
            if upscaling && rw > 0 && ow > 0 {
                let ratio = f64::from(ow) / f64::from(rw);
                let mode = match mode_key(rw, ow) {
                    Some(key) => format!("{} {ratio:.2}x", larp_core::i18n::text(key)),
                    None => format!("{ratio:.2}x"),
                };
                rows.push(line(larp_core::i18n::text("perf.mode"), mode, Tone::Value));
                rows.push(line(larp_core::i18n::text("perf.resolution"), format!("{rw}x{rh} > {ow}x{oh}"), Tone::Value));
            }
            // Frame generation: the generator that generates now, its
            // version (FSR's as AMD's runtime named it for the context it
            // made) and the frames shown for each of the title's.
            let (fg, fg_tone) = match crate::dlssfg::running() {
                // Intel's XeSS frame generation (`crate::xefg`): its version and the frames shown to each of the title's.
                _ if crate::xefg::status().is_some() => {
                    let (v, shown) = crate::xefg::status().unwrap_or_default();
                    (format!("XeSS {v} {shown}x"), Tone::Rgb(GENERATED))
                }
                _ if crate::xefg::presents() => ("XeSS (waiting)".to_owned(), Tone::Dim),
                Some(crate::dlssfg::Generator::Dlss) if each > 0 => (format!("DLSS {}x", each + 1), Tone::Rgb(GENERATED)),
                Some(crate::dlssfg::Generator::Fsr) if each > 0 => {
                    (format!("{} {}x", fsr(crate::dlssfg::fsr_version_made()), each + 1), Tone::Rgb(GENERATED))
                }
                _ => (larp_core::i18n::text("menu.choice.off").to_owned(), Tone::Dim),
            };
            rows.push(line(larp_core::i18n::text("perf.frame_gen"), fg, fg_tone));
            // AMD Anti-Lag 2: on with the frames it paced, paused while frame generation runs.
            {
                use crate::antilag::State;
                match crate::antilag::status() {
                    Some((State::On, paced)) => {
                        rows.push(line("ANTI-LAG 2", format!("{} ({paced})", larp_core::i18n::text("menu.choice.on")), Tone::Value))
                    }
                    Some((State::Paused, _)) => rows.push(line("ANTI-LAG 2", "paused (frame gen)", Tone::Dim)),
                    Some((State::Unavailable, _)) => rows.push(line("ANTI-LAG 2", "not available (driver)", Tone::Dim)),
                    Some((State::Waiting, _)) => rows.push(line("ANTI-LAG 2", "waiting", Tone::Dim)),
                    None => rows.push(line("ANTI-LAG 2", larp_core::i18n::text("menu.choice.off"), Tone::Dim)),
                }
            }
            // Host pipelines made and loaded so far; and, while any is being
            // made, those being made now and those queued behind them (the
            // queue's count holds both).
            let [made, loaded, making, waiting] = crate::pipeline::host_counts();
            rows.push(line(larp_core::i18n::text("perf.pipelines"), format!("{}", made + loaded), Tone::Value));
            if waiting > 0 {
                let queued = waiting.saturating_sub(making);
                rows.push(line(
                    larp_core::i18n::text("perf.compiling"),
                    larp_core::i18n::format("perf.compiling_detail", &[&making, &queued]),
                    Tone::Fixed,
                ));
            }
            Panel { columns: COLUMNS, rows }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{bare, fit, fsr, mode_key};

        #[test]
        fn names_lose_marks_clock_cores_and_graphics() {
            assert_eq!(bare("AMD Ryzen 5 7600 6-Core Processor          "), "AMD Ryzen 5 7600");
            assert_eq!(bare("13th Gen Intel(R) Core(TM) i7-13700K"), "Intel Core i7-13700K");
            assert_eq!(bare("Intel(R) Core(TM) i7-9700K CPU @ 3.60GHz"), "Intel Core i7-9700K");
            assert_eq!(bare("AMD Ryzen 7 5700G with Radeon Graphics"), "AMD Ryzen 7 5700G");
            assert_eq!(bare("AMD Radeon RX 7800 XT"), "AMD Radeon RX 7800 XT");
        }

        #[test]
        fn fsr_names_its_major_version() {
            assert_eq!(fsr(Some("4.0.2".to_owned())), "FSR 4 (4.0.2)");
            assert_eq!(fsr(Some("3.1.6".to_owned())), "FSR 3 (3.1.6)");
            assert_eq!(fsr(Some("unknown".to_owned())), "FSR (unknown)");
            assert_eq!(fsr(None), "FSR");
        }

        #[test]
        fn modes_by_the_render_width_on_the_grid() {
            // Render widths as `crate::dlss::render_size` makes them.
            assert_eq!(mode_key(1280, 1920), Some("menu.choice.quality"));
            assert_eq!(mode_key(1120, 1920), Some("menu.choice.balanced"));
            assert_eq!(mode_key(960, 1920), Some("menu.choice.performance"));
            assert_eq!(mode_key(640, 1920), Some("menu.choice.ultra_performance"));
            assert_eq!(mode_key(1488, 2560), Some("menu.choice.balanced"));
            assert_eq!(mode_key(848, 2560), Some("menu.choice.ultra_performance"));
            assert_eq!(mode_key(2224, 3840), Some("menu.choice.balanced"));
            assert_eq!(mode_key(736, 1280), Some("menu.choice.balanced"));
            assert_eq!(mode_key(432, 1280), Some("menu.choice.ultra_performance"));
            // 0.6 is none of the settings' modes; the full size is native.
            assert_eq!(mode_key(1152, 1920), None);
            assert_eq!(mode_key(1920, 1920), Some("menu.choice.native"));
        }

        #[test]
        fn fit_counts_wide_characters_twice() {
            assert_eq!(fit("resolution", 3), "res");
            assert_eq!(fit("分辨率", 3), "分");
            assert_eq!(fit("RT", 10), "RT");
        }
    }
}
