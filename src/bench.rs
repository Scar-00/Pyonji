//! Headless benchmarks of Pyonji's hot paths, without opening a window.
//!
//! Compiled only with `--features profiling` and ignored by default. Run with:
//!
//! ```text
//! cargo test --release --features profiling bench_ -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Each benchmark feeds deterministic, synthetic terminal output through the
//! same code the app runs (vt100 parsing, the cursor-style scan, the wgpu
//! renderer on an offscreen texture), prints its own summary, and then dumps
//! the profiler table the probes gathered, which breaks frames down further.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    fmt::{self, Write as _},
    hint::black_box,
    num::NonZero,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use futures::executor::block_on;
use wgpu::{
    Device, DeviceDescriptor, Extent3d, Instance, InstanceDescriptor, PollType, PowerPreference,
    Queue, RequestAdapterOptions, TextureDescriptor, TextureDimension, TextureFormat,
    TextureUsages, TextureView, TextureViewDescriptor,
};

use crate::{
    profiling,
    renderer::{Chrome, Pane, Renderer, TerminalColors, resolve_family},
    terminal::{CursorState, PaneGeometry, Selection, cursor_style_in},
};

/// Counts heap allocations on every thread, so benchmarks can report how
/// many a frame makes. Profiler probes allocate too, now and then.
struct CountingAllocator;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);

// SAFETY: forwards every call to the system allocator unchanged.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn allocations() -> u64 {
    ALLOCATIONS.load(Ordering::Relaxed)
}

/// What a PTY reader hands the UI thread at most at once.
const CHUNK: usize = 8192;
/// Rough size of each workload.
const TARGET_BYTES: usize = 4 << 20;
const SCROLLBACK: usize = 2000;

struct Workload {
    name: &'static str,
    bytes: Vec<u8>,
}

/// Small deterministic PRNG so workloads are identical across runs.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn workloads() -> Vec<Workload> {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut out = Vec::new();

    // `tail -f` of a plain log.
    let mut bytes = Vec::new();
    let mut i = 0u64;
    while bytes.len() < TARGET_BYTES {
        let _ = write!(
            StrBuf(&mut bytes),
            "2026-12-03T10:{:02}:{:02}.{:03}Z INFO  server::http request id={} path=/api/v1/items/{} status=200 dur={}.{:02}ms\r\n",
            (i / 60) % 60,
            i % 60,
            i % 1000,
            rng.below(1_000_000),
            rng.below(10_000),
            rng.below(50),
            rng.below(100)
        );
        i += 1;
    }
    out.push(Workload {
        name: "ascii_log",
        bytes,
    });

    // Compiler output: 16-colour SGR runs between plain text.
    let mut bytes = Vec::new();
    while bytes.len() < TARGET_BYTES {
        let n = rng.below(500);
        match rng.below(3) {
            0 => {
                let _ = write!(
                    StrBuf(&mut bytes),
                    "\x1b[1m\x1b[32m   Compiling\x1b[0m crate-{n} v0.{n}.0 (C:\\dev\\crate-{n})\r\n"
                );
            }
            1 => {
                let _ = write!(
                    StrBuf(&mut bytes),
                    "\x1b[1m\x1b[33mwarning\x1b[0m\x1b[1m: unused variable: `value_{n}`\x1b[0m\r\n \x1b[1m\x1b[34m-->\x1b[0m src/module_{n}.rs:{n}:9\r\n"
                );
            }
            _ => {
                let _ = write!(
                    StrBuf(&mut bytes),
                    "\x1b[1m\x1b[34m{n:>4} |\x1b[0m     let value_{n} = compute(input, {n});\r\n"
                );
            }
        }
    }
    out.push(Workload {
        name: "sgr16_build",
        bytes,
    });

    // Syntax highlighting / gradients: a truecolor SGR on most characters.
    let mut bytes = Vec::new();
    let text = b"fn render(&mut self, view: &TextureView) -> Result<()> { todo!() }";
    while bytes.len() < TARGET_BYTES {
        for (j, ch) in text.iter().enumerate() {
            let r = (j * 4 % 256) as u8;
            let g = rng.below(256) as u8;
            let _ = write!(StrBuf(&mut bytes), "\x1b[38;2;{r};{g};200m");
            bytes.push(*ch);
        }
        bytes.extend_from_slice(b"\x1b[0m\r\n");
    }
    out.push(Workload {
        name: "truecolor",
        bytes,
    });

    // Wide and multi-codepoint text.
    let mut bytes = Vec::new();
    let pieces = [
        "日本語のテキスト ",
        "한국어 문장 ",
        "中文字符 ",
        "📦 ",
        "👩\u{200d}💻 ",
        "👍🏽 ",
        "│ ├── ",
        "café naïve ",
        "\u{f015} ",
    ];
    while bytes.len() < TARGET_BYTES {
        for _ in 0..6 {
            bytes.extend_from_slice(pieces[rng.below(pieces.len() as u64) as usize].as_bytes());
        }
        bytes.extend_from_slice(b"\r\n");
    }
    out.push(Workload {
        name: "unicode",
        bytes,
    });

    // Full-screen TUI (htop, vim): absolute positioning, colour per span,
    // whole-screen repaints, no scrolling.
    let mut bytes = Vec::new();
    while bytes.len() < TARGET_BYTES {
        bytes.extend_from_slice(b"\x1b[?2026h\x1b[H");
        for row in 1..=50 {
            let _ = write!(StrBuf(&mut bytes), "\x1b[{row};1H");
            for span in 0..10 {
                let color = 16 + rng.below(216);
                let _ = write!(
                    StrBuf(&mut bytes),
                    "\x1b[38;5;{color}m{:<19}",
                    format!("cpu{span} {:>5}%", rng.below(100_000) as f32 / 1000.0)
                );
            }
            bytes.extend_from_slice(b"\x1b[0m");
        }
        bytes.extend_from_slice(b"\x1b[?2026l");
    }
    out.push(Workload {
        name: "tui_redraw",
        bytes,
    });

    // Source code dense in sequences that fonts with programming ligatures
    // join: arrows, comparisons, paths, comments.
    let mut bytes = Vec::new();
    let lines = [
        "    if a != b && c >= d || e <= f { return x->y; }",
        "    let f = |x| x => x == 0 ? none : some(x); // check ===",
        "    std::collections::HashMap::<K, V>::new() |> map(|v| v ++ w)",
        "    while (i <= n && !done) { i += 1; j -= 1; k *= 2; } /* ... */",
        "fn main() -> Result<(), Box<dyn Error>> { www::run()?; Ok(()) }",
        "    <!-- html --> <=> ::: <<= >>= ..= ... ### !!",
    ];
    while bytes.len() < TARGET_BYTES {
        let line = lines[rng.below(lines.len() as u64) as usize];
        let _ = write!(StrBuf(&mut bytes), "{line} {}\r\n", rng.below(1000));
    }
    out.push(Workload {
        name: "code",
        bytes,
    });

    out
}

/// `fmt::Write` into a byte buffer.
struct StrBuf<'a>(&'a mut Vec<u8>);

impl fmt::Write for StrBuf<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

fn nz(n: u16) -> NonZero<u16> {
    NonZero::new(n).unwrap()
}

fn parser(rows: u16, cols: u16) -> vt100::Parser {
    vt100::Parser::new(nz(rows), nz(cols), SCROLLBACK)
}

fn mb_per_s(bytes: usize, elapsed: Duration) -> f64 {
    bytes as f64 / (1024.0 * 1024.0) / elapsed.as_secs_f64()
}

struct Stats {
    mean: Duration,
    p50: Duration,
    p99: Duration,
    max: Duration,
}

fn stats(samples: &mut [Duration]) -> Stats {
    samples.sort();
    let n = samples.len().max(1);
    let total: Duration = samples.iter().sum();
    let pick = |p: f64| samples[((n as f64 * p).ceil() as usize).clamp(1, n) - 1];
    Stats {
        mean: total / n as u32,
        p50: pick(0.50),
        p99: pick(0.99),
        max: samples[n - 1],
    }
}

fn dump_profile(title: &str) {
    let (mut entries, wall) = profiling::take_window();
    if !entries.is_empty() {
        println!("\n[{title}] profiler probes:");
        print!("{}", profiling::format_report(&mut entries, wall));
    }
}

/// vt100 throughput per workload, against the cursor-style scan that
/// `SessionManager::update_session` runs on every chunk before it.
#[test]
#[ignore = "benchmark: run with --ignored --features profiling"]
fn bench_vt_process() {
    let _ = profiling::take_window();
    println!(
        "\n{:<12} {:>9} {:>12} {:>12} {:>12} {:>9}",
        "workload", "MB", "vt MB/s", "scan MB/s", "both MB/s", "scan %"
    );
    for workload in workloads() {
        let chunks: Vec<&[u8]> = workload.bytes.chunks(CHUNK).collect();
        let len = workload.bytes.len();

        let mut vt = parser(50, 200);
        let start = Instant::now();
        for chunk in &chunks {
            vt.process(chunk);
        }
        let vt_time = start.elapsed();
        black_box(vt.screen().cursor_position());

        let start = Instant::now();
        let mut style = None;
        for chunk in &chunks {
            if let Some(s) = cursor_style_in(chunk) {
                style = Some(s);
            }
        }
        let scan_time = start.elapsed();
        black_box(matches!(style, Some(CursorState::Block)));

        let both = vt_time + scan_time;
        println!(
            "{:<12} {:>9.1} {:>12.1} {:>12.1} {:>12.1} {:>8.0}%",
            workload.name,
            len as f64 / (1024.0 * 1024.0),
            mb_per_s(len, vt_time),
            mb_per_s(len, scan_time),
            mb_per_s(len, both),
            scan_time.as_secs_f64() / both.as_secs_f64() * 100.0,
        );
    }
}

/// Copying a selection clones the whole screen, scrollback included.
#[test]
#[ignore = "benchmark: run with --ignored --features profiling"]
fn bench_selection_text() {
    let _ = profiling::take_window();
    let workload = &workloads()[1];
    let mut vt = parser(50, 200);
    vt.process(&workload.bytes);
    let screen = vt.screen();
    let mut one_line = Selection::new(screen, 10, 0);
    one_line.extend(screen, 10, 40);
    let mut full = Selection::new(screen, 0, 0);
    full.extend(screen, 49, 199);

    for (name, selection) in [("one line", &one_line), ("full screen", &full)] {
        let mut samples: Vec<Duration> = (0..50)
            .map(|_| {
                let start = Instant::now();
                black_box(selection.text(screen));
                start.elapsed()
            })
            .collect();
        let s = stats(&mut samples);
        println!(
            "selection.text {name:<12} mean {:>10.2?} p50 {:>10.2?} p99 {:>10.2?}",
            s.mean, s.p50, s.p99
        );
    }
}

fn headless_device() -> Option<(Device, Queue, String)> {
    let instance =
        Instance::new(InstanceDescriptor::new_without_display_handle_from_env());
    let adapter = block_on(instance.request_adapter(
        &RequestAdapterOptions {
            power_preference: PowerPreference::HighPerformance,
            ..Default::default()
        },
    ))
    .ok()?;
    let info = adapter.get_info();
    let (device, queue) =
        block_on(adapter.request_device(&DeviceDescriptor::default()))
            .ok()?;
    Some((device, queue, format!("{} ({:?})", info.name, info.backend)))
}

/// Installed with Windows Terminal; joins `->`, `!=`, `::` and the like
/// through contextual alternates.
const LIGATURE_FAMILY: &str = "Cascadia Code";

const CHROME: Chrome<'static> = Chrome {
    divider: [80, 80, 80, 255],
    divider_active: [160, 160, 160, 255],
    colors: TerminalColors::DEFAULT,
    active_dividers: &[],
    dim: 0.0,
};

fn render_target(device: &Device, size: [u32; 2], format: TextureFormat) -> TextureView {
    device
        .create_texture(&TextureDescriptor {
            label: Some("bench target"),
            size: Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format,
            usage: TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
        .create_view(&TextureViewDescriptor::default())
}

struct Scenario {
    name: &'static str,
    /// The installed family to draw in, or the platform default.
    font: Option<&'static str>,
    size: [u32; 2],
    font_size: f32,
    panes: u16,
    select_all: bool,
    workload: usize,
}

/// Full frames through the wgpu renderer into an offscreen texture.
#[test]
#[ignore = "benchmark: run with --ignored --features profiling"]
fn bench_render() {
    let Some((device, queue, adapter)) = headless_device() else {
        println!("no GPU adapter available, skipping");
        return;
    };
    println!("\nadapter: {adapter}");
    println!("font: {}", resolve_family(None));
    let workloads = workloads();
    let format = TextureFormat::Bgra8Unorm;
    const FRAMES: usize = 200;

    let scenarios = [
        Scenario {
            font: None,
            name:"720p 38px (default)",
            size: [1280, 720],
            font_size: 38.0,
            panes: 1,
            select_all: false,
            workload: 1,
        },
        Scenario {
            font: None,
            name:"1440p 16px",
            size: [2560, 1440],
            font_size: 16.0,
            panes: 1,
            select_all: false,
            workload: 1,
        },
        Scenario {
            font: None,
            name:"1440p 16px truecolor",
            size: [2560, 1440],
            font_size: 16.0,
            panes: 1,
            select_all: false,
            workload: 2,
        },
        Scenario {
            font: None,
            name:"1440p 16px unicode",
            size: [2560, 1440],
            font_size: 16.0,
            panes: 1,
            select_all: false,
            workload: 3,
        },
        Scenario {
            font: None,
            name:"1440p 16px selected",
            size: [2560, 1440],
            font_size: 16.0,
            panes: 1,
            select_all: true,
            workload: 1,
        },
        Scenario {
            font: None,
            name:"1440p 16px 4 panes",
            size: [2560, 1440],
            font_size: 16.0,
            panes: 4,
            select_all: false,
            workload: 1,
        },
        Scenario {
            font: None,
            name:"4k 14px",
            size: [3840, 2160],
            font_size: 14.0,
            panes: 1,
            select_all: false,
            workload: 1,
        },
        Scenario {
            font: None,
            name: "1440p 16px code",
            size: [2560, 1440],
            font_size: 16.0,
            panes: 1,
            select_all: false,
            workload: 5,
        },
        Scenario {
            font: Some(LIGATURE_FAMILY),
            name: "1440p 16px code lig",
            size: [2560, 1440],
            font_size: 16.0,
            panes: 1,
            select_all: false,
            workload: 5,
        },
    ];

    println!(
        "\n{:<22} {:>9} {:>7} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10} {:>8}",
        "scenario", "grid", "cells", "cold", "cpu mean", "cpu p50", "cpu p99", "+gpu mean", "+gpu p99", "allocs"
    );
    for scenario in &scenarios {
        let _ = profiling::take_window();
        let line_height = scenario.font_size * 1.1;
        let mut renderer =
            Renderer::new(queue.clone(), device.clone(), format, &resolve_family(scenario.font), scenario.font_size, line_height)
                .expect("renderer");
        let cell_width = renderer.cell_width();
        let total_cols = ((scenario.size[0] as f32 / cell_width) as u16).max(1);
        let total_rows = ((scenario.size[1] as f32 / line_height) as u16).max(1);

        // Same layout rule as the app: split panes leave one gutter cell.
        let geometries: Vec<PaneGeometry> = if scenario.panes == 4 {
            let half_c = total_cols / 2;
            let half_r = total_rows / 2;
            vec![
                PaneGeometry { x: 0, y: 0, cols: half_c, rows: half_r },
                PaneGeometry { x: half_c + 1, y: 0, cols: total_cols - half_c - 1, rows: half_r },
                PaneGeometry { x: 0, y: half_r + 1, cols: half_c, rows: total_rows - half_r - 1 },
                PaneGeometry {
                    x: half_c + 1,
                    y: half_r + 1,
                    cols: total_cols - half_c - 1,
                    rows: total_rows - half_r - 1,
                },
            ]
        } else {
            vec![PaneGeometry { x: 0, y: 0, cols: total_cols, rows: total_rows }]
        };

        let parsers: Vec<vt100::Parser> = geometries
            .iter()
            .map(|g| {
                let mut vt = parser(g.rows.max(1), g.cols.max(1));
                vt.process(&workloads[scenario.workload].bytes);
                vt
            })
            .collect();
        let selections: Vec<Option<Selection>> = parsers
            .iter()
            .zip(&geometries)
            .map(|(vt, g)| {
                scenario.select_all.then(|| {
                    let mut s = Selection::new(vt.screen(), 0, 0);
                    s.extend(vt.screen(), g.rows - 1, g.cols - 1);
                    s
                })
            })
            .collect();
        let cursor = CursorState::Block;
        let panes: Vec<Pane<'_>> = parsers
            .iter()
            .zip(&geometries)
            .zip(&selections)
            .enumerate()
            .map(|(i, ((vt, g), sel))| Pane {
                screen: vt.screen(),
                cursor_style: &cursor,
                geometry: *g,
                is_active: i == 0,
                selection: sel.as_ref(),
            })
            .collect();

        let view = render_target(&device, scenario.size, format);
        let chrome = CHROME;
        let wait = || {
            let _ = device.poll(PollType::wait_indefinitely());
        };

        // First frame rasterizes and uploads every glyph on screen.
        let start = Instant::now();
        renderer
            .render(&view, &panes, &[], None, chrome, scenario.size)
            .unwrap();
        wait();
        let cold = start.elapsed();

        let mut cpu = Vec::with_capacity(FRAMES);
        let mut with_gpu = Vec::with_capacity(FRAMES);
        let mut allocs = 0;
        for _ in 0..FRAMES {
            let before = allocations();
            let start = Instant::now();
            renderer
                .render(&view, &panes, &[], None, chrome, scenario.size)
                .unwrap();
            cpu.push(start.elapsed());
            allocs += allocations() - before;
            wait();
            with_gpu.push(start.elapsed());
        }
        let cpu = stats(&mut cpu);
        let gpu = stats(&mut with_gpu);
        let cells: usize = geometries
            .iter()
            .map(|g| usize::from(g.rows) * usize::from(g.cols))
            .sum();
        println!(
            "{:<22} {:>9} {:>7} {:>10.2?} {:>10.2?} {:>10.2?} {:>10.2?} {:>10.2?} {:>10.2?} {:>8.1}",
            scenario.name,
            format!("{total_cols}x{total_rows}"),
            cells,
            cold,
            cpu.mean,
            cpu.p50,
            cpu.p99,
            gpu.mean,
            gpu.p99,
            allocs as f64 / FRAMES as f64,
        );
        let _ = cpu.max;
        dump_profile(scenario.name);
    }
}

/// Frames while output scrolls: `LINES_PER_FRAME` new lines arrive before
/// each one, so most rows on screen are text the renderer has not drawn
/// before and nothing it caches per line can be reused for them.
#[test]
#[ignore = "benchmark: run with --ignored --features profiling"]
fn bench_render_scrolling() {
    const LINES_PER_FRAME: usize = 8;
    const FRAMES: usize = 300;
    let Some((device, queue, adapter)) = headless_device() else {
        println!("no GPU adapter available, skipping");
        return;
    };
    println!("\nadapter: {adapter}");
    let size = [2560, 1440];
    let font_size = 16.0;
    let line_height = font_size * 1.1;
    let format = TextureFormat::Bgra8Unorm;
    let view = render_target(&device, size, format);
    let workloads = workloads();
    let cursor = CursorState::Block;

    println!(
        "\n{:<24} {:>9} {:>10} {:>10} {:>10} {:>10} {:>8}",
        "scrolling 8 lines/frame", "grid", "cpu mean", "cpu p50", "cpu p99", "cpu max", "allocs"
    );
    for (name, font, workload, ligatures) in [
        ("1440p 16px build", None, 1, true),
        ("1440p 16px build no lig", None, 1, false),
        ("1440p 16px unicode", None, 3, true),
        ("1440p 16px code", None, 5, true),
        ("1440p 16px code lig", Some(LIGATURE_FAMILY), 5, true),
        ("1440p 16px code lig off", Some(LIGATURE_FAMILY), 5, false),
    ] {
        let mut renderer = Renderer::new(
            queue.clone(),
            device.clone(),
            format,
            &resolve_family(font),
            font_size,
            line_height,
        )
        .expect("renderer");
        renderer.set_ligatures(ligatures);
        let cols = ((size[0] as f32 / renderer.cell_width()) as u16).max(1);
        let rows = ((size[1] as f32 / line_height) as u16).max(1);
        let geometry = PaneGeometry { x: 0, y: 0, cols, rows };
        let mut vt = parser(rows, cols);
        let mut lines = workloads[workload].bytes.split_inclusive(|&b| b == b'\n');
        let mut render = |vt: &vt100::Parser| {
            let pane = Pane {
                screen: vt.screen(),
                cursor_style: &cursor,
                geometry,
                is_active: true,
                selection: None,
            };
            renderer.render(&view, &[pane], &[], None, CHROME, size).unwrap();
        };

        // Fill the screen and warm the glyph atlas first, so the timed frames
        // measure new lines rather than first rasterization.
        for line in lines.by_ref().take(usize::from(rows)) {
            vt.process(line);
        }
        render(&vt);
        let _ = device.poll(PollType::wait_indefinitely());
        let _ = profiling::take_window();

        let mut cpu = Vec::with_capacity(FRAMES);
        let mut allocs = 0;
        for _ in 0..FRAMES {
            for line in lines.by_ref().take(LINES_PER_FRAME) {
                vt.process(line);
            }
            let before = allocations();
            let start = Instant::now();
            render(&vt);
            cpu.push(start.elapsed());
            allocs += allocations() - before;
            let _ = device.poll(PollType::wait_indefinitely());
        }
        let s = stats(&mut cpu);
        println!(
            "{:<24} {:>9} {:>10.2?} {:>10.2?} {:>10.2?} {:>10.2?} {:>8.1}",
            name,
            format!("{cols}x{rows}"),
            s.mean,
            s.p50,
            s.p99,
            s.max,
            allocs as f64 / FRAMES as f64,
        );
        dump_profile(name);
    }
}
