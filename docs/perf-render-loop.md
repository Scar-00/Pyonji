# Render loop: skipping what draws nothing

Most of a terminal screen is empty cells in the default colours, yet the cell
loop did full work for every one: colour conversion and fades, a background
quad, a cell lookup. Four changes:

1. **No quads for the default background.** The pass already clears to
   `DEFAULT_BACKGROUND`, faded by the same `dim`, so those quads were
   invisible. At 1440p that was 23,004 quads (about 1 MB of vertex data
   uploaded) per frame.
2. **Blank cells skipped early.** A cell with no text, the default
   background, not inverse and not selected only ends the current shaping
   run. The second half of a wide character is not blank: emoji sequences
   such as 👩‍💻 and 👍🏽 span it and must stay in one run.
3. **Rows read once.** `Screen::cell(row, col)` found its row through
   `visible_rows().nth(row)`, a flattened iterator chain, for every cell:
   0.65 ms a frame at 1440p. The vt100 fork now indexes the row directly and
   adds `Screen::row_cells(row) -> Option<&[Cell]>`, which the loop walks.
4. **Selection per row.** `Selection::columns(screen, row)` gives the
   selected column range once per row instead of `contains` per cell
   (0.75 ms a frame).

Frames are pixel-identical to before: five scenes (plain, unicode with a
selection, truecolor dimmed with an inactive pane, a TUI with a selection
across two panes, code; each with inverse text and a coloured background)
were rendered with both loops and read back from the GPU.

## Results

Same benchmarks and hardware as [line shaping](perf-line-shaping.md): GTX
1060, Vulkan, Windows 10, Cascadia Mono. Three alternating rounds of each;
median of each round's mean CPU frame time.

| bench | scenario | before | after | change |
|---|---|---:|---:|---:|
| static | 720p 38px | 0.42 ms | 0.30 ms | −28% |
| static | 1440p 16px build log | 5.04 ms | 1.21 ms | −76% |
| static | 1440p 16px truecolor | 5.42 ms | 1.77 ms | −67% |
| static | 1440p 16px unicode | 4.91 ms | 1.09 ms | −78% |
| static | 1440p 16px all selected | 5.13 ms | 3.32 ms | −35% |
| static | 1440p 16px 4 panes | 6.37 ms | 2.35 ms | −63% |
| static | 4k 14px | 12.34 ms | 2.25 ms | −82% |
| static | 1440p 16px code | 4.36 ms | 1.44 ms | −67% |
| static | 1440p 16px code, Cascadia Code | 4.36 ms | 1.41 ms | −68% |
| scrolling | 1440p 16px build log | 4.23 ms | 1.08 ms | −75% |
| scrolling | 1440p 16px unicode | 4.09 ms | 0.99 ms | −76% |
| scrolling | 1440p 16px code | 5.09 ms | 1.48 ms | −71% |
| scrolling | 1440p 16px code, Cascadia Code | 5.02 ms | 1.44 ms | −71% |

`render.build_cells` at 1440p fell from 4.5 ms to 1.0 ms, and
`render.encode_submit` from 0.53 ms to 0.21 ms, with no background quads to
upload.

## What's left

- A fully selected screen still draws a quad for every cell (3.3 ms):
  merging neighbouring cells of the same background into one quad would fix
  it, and help full-screen apps with coloured panels.
- `build_cells` is still about 60% of a frame, now spent on cells that do
  draw. Rebuilding only the rows that changed since the last frame would
  make unchanged frames nearly free.

## Parallel row building

Rows are split into about one block per thread across all panes and built
with rayon. Each block reads the glyph caches through `GlyphCaches`, a
read-only view without GPU objects; what the caches lack (unshaped runs,
glyphs not in the atlas) is recorded where it fell and drawn on the render
thread when the block is merged, so blending order is unchanged. Grids under
4096 cells stay on one thread.

Building into fresh `Vec`s cost 140–320 extra heap allocations a frame, so
blocks build into arenas instead: one `bumpalo::Bump` per block plus one for
the frame, all reset after submit. Blocks hand back plain slices, which can
cross threads. Once the arenas have grown to a frame's size, frames
allocate no more than before.

Pixel-identical to the single-threaded loop on the first three frames of
each test scene (cold caches, warm caches, after an arena reset).

Ryzen 5 1600X (12 threads), GTX 1060. Median over three alternating rounds;
`allocs` is heap allocations per frame, counted by a global allocator in the
bench. The 65 left are wgpu's (encoder, pass, submit) and the profiler's.

| bench | scenario | single-threaded | parallel, `Vec`s | parallel, arenas | allocs (single / `Vec`s / arenas) |
|---|---|---:|---:|---:|---|
| static | 720p 38px (one thread) | 0.28 ms | 0.28 ms | 0.27 ms | 65 / 85 / 65 |
| static | 1440p 16px build log | 1.13 ms | 0.51 ms | 0.42 ms | 65 / 235 / 65 |
| static | 1440p 16px truecolor | 1.61 ms | 0.63 ms | 0.58 ms | 65 / 217 / 65 |
| static | 1440p 16px unicode | 1.00 ms | 0.46 ms | 0.36 ms | 65 / 207 / 65 |
| static | 1440p 16px all selected | 3.16 ms | 1.65 ms | 1.32 ms | 79 / 389 / 79 |
| static | 1440p 16px 4 panes | 2.15 ms | 0.84 ms | 0.78 ms | 72 / 284 / 72 |
| static | 4k 14px | 1.96 ms | 0.79 ms | 0.70 ms | 65 / 271 / 65 |
| static | 1440p 16px code, Cascadia Code | 1.07 ms | 0.58 ms | 0.45 ms | 65 / 227 / 65 |
| scrolling | 1440p 16px build log | 0.91 ms | 0.54 ms | 0.47 ms | 106 / 319 / 107 |
| scrolling | 1440p 16px code, Cascadia Code | 1.29 ms | 0.56 ms | 0.48 ms | 73 / 249 / 74 |

Parallel building with arenas takes 50–65% off a 1440p or 4K frame. The
fractional allocation left over (0.1–0.2 a frame) is an arena growing in
the first frames.
