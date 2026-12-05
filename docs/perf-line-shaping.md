# Line shaping: performance impact

Each grid line is now shaped in runs (neighbouring cells, split at blanks and
where the face changes) instead of one cell at a time, so ligatures join.
Shaped runs are cached by their text, per face; runs are mostly words, so the
cache keeps hitting even while output scrolls.

## Method

`cargo test --release --features profiling bench_render -- --ignored --nocapture --test-threads=1`

- `bench_render`: 200 frames of a static screen.
- `bench_render_scrolling` (new): 300 frames, 8 new lines fed before each,
  so most rows are text the renderer has not drawn yet.
- New `code` workload, dense in `->`, `!=`, `::`, `<=`, `//`; drawn both in the
  default face (Cascadia Mono) and in Cascadia Code, which has ligatures.

Three rounds of each build, alternated (baseline = `a21f24b`). Numbers are the
median across rounds of each round's mean CPU frame time (building the frame
and submitting it, without waiting on the GPU). NVIDIA GTX 1060 6GB, Vulkan,
Windows 10.

## Results

| bench | scenario | grid | before | after | change |
|---|---|---|---:|---:|---:|
| static | 720p 38px | 58×17 | 0.42 ms | 0.41 ms | −4% |
| static | 1440p 16px build log | 284×81 | 4.70 ms | 4.94 ms | +5% |
| static | 1440p 16px truecolor | 284×81 | 5.13 ms | 5.20 ms | +1% |
| static | 1440p 16px unicode | 284×81 | 4.64 ms | 4.95 ms | +7% |
| static | 1440p 16px selected | 284×81 | 5.55 ms | 5.72 ms | +3% |
| static | 1440p 16px 4 panes | 284×81 | 6.45 ms | 6.37 ms | −1% |
| static | 4k 14px | 480×140 | 12.53 ms | 13.22 ms | +6% |
| static | 1440p 16px code | 284×81 | 5.44 ms | 5.04 ms | −7% |
| static | 1440p 16px code, Cascadia Code | 284×81 | 5.08 ms | 5.13 ms | +1% |
| scrolling | 1440p 16px build log | 284×81 | 4.68 ms | 5.05 ms | +8% |
| scrolling | 1440p 16px unicode | 284×81 | 4.53 ms | 4.90 ms | +8% |
| scrolling | 1440p 16px code | 284×81 | 4.97 ms | 5.18 ms | +4% |
| scrolling | 1440p 16px code, Cascadia Code | 284×81 | 5.05 ms | 5.17 ms | +2% |

Round-to-round spread is about ±3% (the first round of each build ran
noticeably slower), so changes under that are noise.

## Reading it

- Frames cost **0–8% more CPU**, roughly 0.1–0.4 ms at 1440p and 0.7 ms at
  4K. The largest increases are on scrolling plain text.
- Shaping itself is small: an uncached run takes 2–8 µs on average, and
  scrolling 8 lines a frame at 1440p shapes about 9 runs per frame,
  under 1% of frame time (`glyph.shape_run` probe). Static screens shape
  nothing after the first frame.
- The rest is per-cell bookkeeping: appending each cell to a run and a hash
  lookup per word, where plain ASCII used to go straight to the charmap.
- Cold first frames (every word shaped, every glyph rasterized) cost more:
  medians of the last two rounds, which skip the slow first round, went
  from 8.9 to 9.9 ms (1440p build log), 20.4 to 22.4 ms (4K), and 9.7 to
  12.2 ms with Cascadia Code, where ligatures also bring in extra glyphs.
  This is paid once per screen of new text and after a font or size change.
- `render.build_cells` remains about 80% of a frame; it was the hot spot before
  this change too, and still is.

## `ligatures = false`

Turning ligatures off draws each cell on its own and sends single
characters straight to the charmap, as before. It is a matter of taste, not
speed. Scrolling bench, mean CPU frame time over three runs (the first run
of each is slower across the board):

| scenario | ligatures on | ligatures off |
|---|---|---|
| build log, Cascadia Mono | 5.57 / 4.45 / 4.20 ms | 5.21 / 4.28 / 4.29 ms |
| code, Cascadia Code | 5.33 / 4.46 / 4.46 ms | 5.60 / 4.48 / 4.52 ms |

With ligatures on, the cached words save about as much as shaping and the
cache lookups cost.
