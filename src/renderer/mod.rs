mod background;
mod glyph;
pub use background::BackgroundRenderer;
pub use glyph::{prewarm_system_fonts, resolve_family, TerminalRenderer, DEFAULT_FAMILIES};

use std::{iter, ops::Range};

use bumpalo::{collections::Vec as BumpVec, Bump};

use background::{push_rect, Vertex as BgVertex};
use glyph::{GlyphCaches, GlyphChunk};
use rayon::prelude::*;

use anyhow::Result;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use vt100::Screen;
use wgpu::{
    CommandEncoderDescriptor, Device, LoadOp, Operations, Queue, RenderPassColorAttachment,
    RenderPassDescriptor, StoreOp, TextureFormat, TextureView,
};

use crate::terminal::{CursorState, Divider, PaneGeometry, SplitDirection};
use crate::profiling::Stamp;

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct Color([u8; 4]);

/// Text in the default color.
pub const DEFAULT_FOREGROUND: Color = Color([0xc6, 0xd0, 0xf5, 0xFF]);
/// Cells in the default color, and the window behind them.
pub const DEFAULT_BACKGROUND: Color = Color([0x18, 0x18, 0x18, 0xFF]);

#[allow(unused)]
impl Color {
    pub fn inner(self) -> [u8; 4] {
        self.0
    }

    pub fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self([r, g, b, 0xFF])
    }

    pub fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self([r, g, b, a])
    }

    pub fn u32(v: u32) -> Self {
        Color([
            ((v >> 24) & 0xFF) as u8,
            ((v >> 16) & 0xFF) as u8,
            ((v >> 8) & 0xFF) as u8,
            (v & 0xFF) as u8,
        ])
    }

    /// Convert to the float color used for clear values. Like the shaders,
    /// this passes sRGB-encoded bytes through unchanged (see background.rs):
    /// GPUI composites in pass-through sRGB, so converting to linear here
    /// would darken the output.
    pub fn to_wgpu(self) -> wgpu::Color {
        let [r, g, b, a] = self.0;
        wgpu::Color {
            r: f64::from(r) / 255.0,
            g: f64::from(g) / 255.0,
            b: f64::from(b) / 255.0,
            a: f64::from(a) / 255.0,
        }
    }
}

/// Mix `color` toward `toward` by `amount` (0 keeps `color`).
fn fade(color: Color, toward: Color, amount: f32) -> Color {
    let [r, g, b, a] = color.0;
    let [tr, tg, tb, _] = toward.0;
    let mix = |c: u8, t: u8| (f32::from(c) + (f32::from(t) - f32::from(c)) * amount).round() as u8;
    Color([mix(r, tr), mix(g, tg), mix(b, tb), a])
}

impl From<vt100::Color> for Color {
    fn from(value: vt100::Color) -> Self {
        match value {
            vt100::Color::Idx(idx) => ansi_index_to_rgb(idx),
            vt100::Color::Rgb(r, g, b) => Self([r, g, b, 0xFF]),
            vt100::Color::Default => DEFAULT_BACKGROUND,
        }
    }
}

pub struct Renderer {
    device: Device,
    queue: Queue,
    background_renderer: BackgroundRenderer,
    terminal_renderer: TerminalRenderer,
    divider_renderer: BackgroundRenderer,
    font_size: f32,
    line_height: f32,
    /// Scratch for one frame, reset once it is submitted: the row blocks,
    /// their results and the IME preedit's text.
    frame_arena: Bump,
    /// One arena per row block, so blocks build on separate threads without
    /// sharing an allocator. Reset with `frame_arena`; after a few frames
    /// each keeps a chunk large enough that frames stop allocating.
    block_arenas: Vec<Bump>,
}

#[derive(Debug)]
pub struct Pane<'a> {
    pub screen: &'a Screen,
    pub cursor_style: &'a CursorState,
    pub geometry: PaneGeometry,
    pub is_active: bool,
    pub selection: Option<&'a crate::terminal::Selection>,
}

/// Colours for what the renderer draws around the cells, taken from the theme.
#[derive(Debug, Clone, Copy)]
pub struct Chrome<'a> {
    pub divider: [u8; 4],
    pub divider_active: [u8; 4],
    pub cursor: [u8; 4],
    /// Divider segments bordering the focused pane.
    pub active_dividers: &'a [Divider],
    /// How far to darken the whole grid (0 leaves it alone), for when a
    /// dialog sits on top of it.
    pub dim: f32,
}

pub struct ImePreedit {
    pub text: String,
    pub geometry: PaneGeometry,
    pub row: u16,
    pub col: u16,
}

impl Renderer {
    pub fn new(
        queue: Queue,
        device: Device,
        format: TextureFormat,
        font_family: &str,
        font_size: f32,
        line_height: f32,
    ) -> Result<Self> {
        let background_renderer = BackgroundRenderer::new(&device, format);
        let terminal_renderer = TerminalRenderer::new(&device, font_family, font_size, format);
        let divider_renderer = BackgroundRenderer::new(&device, format);

        Ok(Renderer {
            device,
            queue,
            background_renderer,
            terminal_renderer,
            divider_renderer,
            font_size,
            line_height,
            frame_arena: Bump::new(),
            block_arenas: Vec::new(),
        })
    }

    fn ndc(&self, pos: [f32; 2], size: [u32; 2]) -> [f32; 2] {
        let [x, y] = pos;
        let nx = (x / size[0] as f32) * 2.0 - 1.0;
        let ny = 1.0 - (y / size[1] as f32) * 2.0;
        [nx, ny]
    }

    pub fn evict_glyphs(&mut self) {
        self.terminal_renderer.evict_glyphs();
    }

    pub fn set_font_metrics(&mut self, font_size: f32, line_height: f32) {
        self.font_size = font_size;
        self.line_height = line_height;
        self.terminal_renderer.set_font_size(font_size);
    }

    pub fn set_font_family(&mut self, font_family: &str) {
        self.terminal_renderer.set_font_family(font_family);
    }

    /// Whether the font's ligatures join neighbouring cells.
    pub fn set_ligatures(&mut self, ligatures: bool) {
        self.terminal_renderer.set_ligatures(ligatures);
    }

    /// One column's width in pixels, measured from the grid's font.
    pub fn cell_width(&self) -> f32 {
        self.terminal_renderer.cell_width()
    }

    pub fn render(
        &mut self,
        view: &TextureView,
        panes: &[Pane<'_>],
        dividers: &[Divider],
        ime_preedit: Option<&ImePreedit>,
        chrome: Chrome<'_>,
        size: [u32; 2],
    ) -> Result<()> {
        let screen_size = [size[0] as f32, size[1] as f32];
        // With more than one pane, fade the text of the unfocused ones so the
        // pane taking input stands out even when its cursor is hidden.
        let dim_inactive = panes.len() > 1;
        let divider_px = 1.0f32;
        let divider_width = (divider_px / size[0].max(1) as f32) * 2.0;
        let divider_height = (divider_px / size[1].max(1) as f32) * 2.0;

        let cell_width = self.cell_width();
        let [w, h] = [
            (cell_width * 2.0) / size[0] as f32,
            (self.line_height * 2.0) / size[1] as f32,
        ];
        let ctx = FrameCtx {
            cell_width,
            line_height: self.line_height,
            size,
            screen_size,
            cell_ndc: [w, h],
            chrome,
            dim_inactive,
        };
        let build_cells = Stamp::now();
        let cells: usize = panes
            .iter()
            .map(|pane| usize::from(pane.geometry.rows) * usize::from(pane.geometry.cols))
            .sum();
        {
            let threads = if cells < PARALLEL_MIN_CELLS {
                1
            } else {
                rayon::current_num_threads()
            };
            let blocks = row_blocks(panes, threads, &self.frame_arena);
            if self.block_arenas.len() < blocks.len() {
                self.block_arenas.resize_with(blocks.len(), Bump::new);
            }
            let arenas = &mut self.block_arenas[..blocks.len()];
            let mut chunks = BumpVec::from_iter_in(
                iter::repeat_with(|| None).take(blocks.len()),
                &self.frame_arena,
            );
            let caches = self.terminal_renderer.caches();
            if threads == 1 {
                for ((slot, block), arena) in chunks.iter_mut().zip(blocks.iter()).zip(arenas) {
                    build_into(slot, block, &ctx, caches, arena);
                }
            } else {
                chunks
                    .par_iter_mut()
                    .zip(blocks.par_iter())
                    .zip(arenas.par_iter_mut())
                    .for_each(|((slot, block), arena)| build_into(slot, block, &ctx, caches, arena));
            }
            // In row order, so overlapping glyphs blend as they did on one thread.
            for chunk in chunks.iter().flatten() {
                self.background_renderer.extend(chunk.backgrounds);
                self.terminal_renderer.append(&self.queue, &chunk.text);
            }
        }

        for pane in panes {
            if pane.geometry.cols == 0 || pane.geometry.rows == 0 {
                continue;
            }
            // Unfocused panes keep a hollow block where their cursor is, so
            // you can see where typing would go once you switch to them.
            if !pane.is_active && !pane.screen.hide_cursor() && pane.screen.scrollback() == 0 {
                let (row, col) = pane.screen.cursor_position();
                let left = cell_width * (f32::from(pane.geometry.x) + f32::from(col));
                let bottom = self.line_height * (f32::from(pane.geometry.y) + f32::from(row) + 1.0);
                let cell_w = cell_width;
                let [r, g, b, _] = chrome.cursor;
                let color = [r, g, b, 110];
                let line_w = (1.0 / size[0].max(1) as f32) * 2.0;
                let line_h = (1.0 / size[1].max(1) as f32) * 2.0;
                let span_w = (cell_w / size[0].max(1) as f32) * 2.0;
                let span_h = (self.line_height / size[1].max(1) as f32) * 2.0;
                for ([x, y], w, h) in [
                    ([left, bottom - self.line_height + 1.0], span_w, line_h),
                    ([left, bottom], span_w, line_h),
                    ([left, bottom], line_w, span_h),
                    ([left + cell_w - 1.0, bottom], line_w, span_h),
                ] {
                    let [x, y] = self.ndc([x, y], size);
                    self.background_renderer.add_rect(x, y, w, h, color);
                }
            }

            if pane.is_active && !pane.screen.hide_cursor() && pane.screen.scrollback() == 0 {
                let (row, col) = pane.screen.cursor_position();
                let x = cell_width * (f32::from(pane.geometry.x) + f32::from(col));
                let y = self.line_height * (f32::from(pane.geometry.y) + f32::from(row) + 1.0);
                let [x, y] = self.ndc([x, y], size);
                let [w, h] = match pane.cursor_style {
                    CursorState::Bar => [
                        (self.font_size * 0.18) / size[0] as f32,
                        (self.line_height * 2.0) / size[1] as f32,
                    ],
                    CursorState::Block => [
                        (cell_width * 2.0) / size[0] as f32,
                        (self.line_height * 2.0) / size[1] as f32,
                    ],
                    CursorState::Underline => [
                        (cell_width * 2.0) / size[0] as f32,
                        (self.line_height * 0.1) / size[1] as f32,
                    ],
                };
                let [r, g, b, _] = chrome.cursor;
                self.background_renderer
                    .add_rect(x, y, w, h, [r, g, b, 140]);
            }
        }

        build_cells.record_since("render.build_cells");
        profile_value!(
            "render.cells_per_frame",
            panes
                .iter()
                .map(|p| usize::from(p.geometry.rows) * usize::from(p.geometry.cols))
                .sum::<usize>()
        );

        let build_chrome = Stamp::now();
        if let Some(preedit) = ime_preedit {
            self.draw_ime_preedit(preedit, screen_size);
        }

        // Every divider in the theme's colour, then the stretches beside the
        // focused pane again on top in the active colour.
        let edges = dividers
            .iter()
            .map(|divider| (divider, chrome.divider))
            .chain(
                chrome
                    .active_dividers
                    .iter()
                    .map(|divider| (divider, chrome.divider_active)),
            );
        // A divider that ends at another one runs on to that one's centre
        // line, so the two meet in a clean T or corner instead of stopping
        // half a cell short. Ends on the window edge stay where they are.
        let total_cols = panes
            .iter()
            .map(|p| p.geometry.x + p.geometry.cols)
            .max()
            .unwrap_or(0);
        let total_rows = panes
            .iter()
            .map(|p| p.geometry.y + p.geometry.rows)
            .max()
            .unwrap_or(0);
        let reach = |inner: bool| if inner { 0.5 } else { 0.0 };
        for (divider, divider_color) in edges {
            match divider.direction {
                SplitDirection::Vertical => {
                    // Centred in the gutter column the layout leaves for it.
                    let top = reach(divider.y > 0);
                    let inner_bottom = divider.y + divider.rows < total_rows;
                    // Whole device pixels, so the line is one crisp pixel
                    // rather than two half-strength ones.
                    let x = (cell_width * (f32::from(divider.x) + 0.5)).round();
                    let top_px = if divider.y > 0 {
                        (self.line_height * (f32::from(divider.y) - top)).round()
                    } else {
                        0.0
                    };
                    // On the window's edge, run on to the surface's edge
                    // rather than stopping at the last whole row.
                    let bottom_px = if inner_bottom {
                        (self.line_height * (f32::from(divider.y + divider.rows) + 0.5)).round()
                    } else {
                        size[1] as f32
                    };
                    let y = bottom_px;
                    let height = ((bottom_px - top_px) / size[1].max(1) as f32) * 2.0;
                    let [x, y] = self.ndc([x, y], size);
                    self.divider_renderer
                        .add_rect(x, y, divider_width, height, divider_color);
                }
                SplitDirection::Horizontal => {
                    // Centred in the gutter row the layout leaves for it.
                    let left_px = if divider.x > 0 {
                        (cell_width * (f32::from(divider.x) - 0.5)).round()
                    } else {
                        0.0
                    };
                    let right_px = if divider.x + divider.cols < total_cols {
                        (cell_width * (f32::from(divider.x + divider.cols) + 0.5)).round()
                    } else {
                        size[0] as f32
                    };
                    let x = left_px;
                    let y = (self.line_height * (f32::from(divider.y) + 0.5)).round() + divider_px;
                    let width = ((right_px - left_px) / size[0].max(1) as f32) * 2.0;
                    let [x, y] = self.ndc([x, y], size);
                    self.divider_renderer
                        .add_rect(x, y, width, divider_height, divider_color);
                }
            }
        }
        build_chrome.record_since("render.build_chrome");
        profile_value!("render.background_quads", self.background_renderer.quad_count());
        profile_value!("render.glyph_quads", self.terminal_renderer.quad_count());

        profile_scope!("render.encode_submit");
        let mut encoder = self
            .device
            .create_command_encoder(&CommandEncoderDescriptor {
                label: Some("render encoder"),
            });

        {
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("main render pass"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    ops: Operations {
                        // The space past the last column dims with the cells.
                        load: LoadOp::Clear(
                            fade(DEFAULT_BACKGROUND, Color::rgb(0, 0, 0), chrome.dim).to_wgpu(),
                        ),
                        store: StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            self.background_renderer
                .render(&self.device, &self.queue, &mut pass);
            self.terminal_renderer
                .render(&self.device, &self.queue, &mut pass);
            self.divider_renderer
                .render(&self.device, &self.queue, &mut pass);
        }
        self.queue.submit(Some(encoder.finish()));
        self.frame_arena.reset();
        for arena in &mut self.block_arenas {
            arena.reset();
        }
        Ok(())
    }

    fn draw_ime_preedit(&mut self, preedit: &ImePreedit, screen_size: [f32; 2]) {
        let cell_width = self.cell_width();
        let size = [screen_size[0] as u32, screen_size[1] as u32];
        let x = cell_width * (f32::from(preedit.geometry.x) + f32::from(preedit.col));
        let y = self.line_height * (f32::from(preedit.geometry.y) + f32::from(preedit.row) + 1.0);
        // Wide characters (Hangul, kana, hanzi) take two columns, as they
        // will once committed to the grid.
        let widths: Vec<(&str, usize)> = preedit
            .text
            .graphemes(true)
            .map(|cluster| (cluster, UnicodeWidthStr::width(cluster).max(1)))
            .collect();
        let width_cols = widths.iter().map(|(_, width)| width).sum::<usize>().max(1);
        let width = (cell_width * width_cols as f32 / size[0].max(1) as f32) * 2.0;
        let height = (self.line_height * 2.0) / size[1].max(1) as f32;
        let [bg_x, bg_y] = self.ndc([x, y], size);

        self.background_renderer
            .add_rect(bg_x, bg_y, width, height, [129, 134, 153, 235]); //[0.22, 0.24, 0.32, 0.92]

        let mut text = self
            .terminal_renderer
            .caches()
            .row_builder(screen_size, &self.frame_arena);
        let mut col = 0;
        for (cluster, width) in widths {
            let pos = [x + cell_width * col as f32, y];
            col += width;
            text.push_cell(pos, cluster, Color::rgb(0xf0, 0xe7, 0xfa), false);
        }
        let text = text.finish();
        self.terminal_renderer.append(&self.queue, &text);
    }
}

/// What building any block of rows reads from the frame.
struct FrameCtx<'a> {
    cell_width: f32,
    line_height: f32,
    size: [u32; 2],
    screen_size: [f32; 2],
    /// One cell's width and height in NDC.
    cell_ndc: [f32; 2],
    chrome: Chrome<'a>,
    dim_inactive: bool,
}

/// Rows of one pane, built together on one thread.
struct RowBlock<'a, 'p> {
    pane: &'a Pane<'p>,
    rows: Range<u16>,
}

/// A [`RowBlock`]'s backgrounds and text, ready to queue.
struct Chunk<'a> {
    backgrounds: &'a [BgVertex],
    text: GlyphChunk<'a>,
}

/// Grids smaller than this are built on the calling thread: handing out
/// work costs more than it saves.
const PARALLEL_MIN_CELLS: usize = 4096;
/// Rows below which a block isn't worth a thread of its own.
const MIN_BLOCK_ROWS: usize = 8;

/// The panes' rows in blocks, about one per thread across all panes, so one
/// large pane is shared out as well as several small ones.
fn row_blocks<'a, 'p, 'b>(
    panes: &'a [Pane<'p>],
    threads: usize,
    arena: &'b Bump,
) -> BumpVec<'b, RowBlock<'a, 'p>> {
    let panes = panes
        .iter()
        .filter(|pane| pane.geometry.cols > 0 && pane.geometry.rows > 0);
    let total_rows: usize = panes.clone().map(|pane| usize::from(pane.screen.size().0.get())).sum();
    let block_rows = total_rows.div_ceil(threads.max(1)).max(MIN_BLOCK_ROWS) as u16;
    let blocks = panes.flat_map(|pane| {
        let rows = pane.screen.size().0.get();
        (0..rows).step_by(usize::from(block_rows)).map(move |start| RowBlock {
            pane,
            rows: start..rows.min(start.saturating_add(block_rows)),
        })
    });
    BumpVec::from_iter_in(blocks, arena)
}

/// Builds `block` into its own `arena`, leaving the result in `slot`.
fn build_into<'b>(
    slot: &mut Option<Chunk<'b>>,
    block: &RowBlock<'_, '_>,
    ctx: &FrameCtx<'_>,
    glyphs: GlyphCaches<'_>,
    arena: &'b mut Bump,
) {
    *slot = Some(build_block(block, ctx, glyphs, arena));
}

/// Backgrounds and text for a block of rows. Only reads `glyphs`, so blocks
/// build in parallel; what the caches lack is drawn when the chunk is
/// appended.
fn build_block<'b>(
    block: &RowBlock<'_, '_>,
    ctx: &FrameCtx<'_>,
    glyphs: GlyphCaches<'_>,
    arena: &'b Bump,
) -> Chunk<'b> {
    let pane = block.pane;
    let (_, cols) = pane.screen.size();
    let mut backgrounds = BumpVec::new_in(arena);
    let mut text = glyphs.row_builder(ctx.screen_size, arena);
    for row in block.rows.clone() {
        let Some(cells) = pane.screen.row_cells(row) else {
            continue;
        };
        let selected_cols = pane
            .selection
            .and_then(|selection| selection.columns(pane.screen, row));
        let y = ctx.line_height * (f32::from(pane.geometry.y) + f32::from(row) + 1.0);
        // A row scrolled back into view keeps the width it was
        // written at.
        for (col, cell) in (0..cols.get()).zip(cells) {
            let contents = cell.contents();
            // The second half of a wide character has no text of its
            // own, but isn't a gap: emoji sequences continue past it.
            let continuation = cell.is_wide_continuation();
            let blank = !continuation && (contents.is_empty() || contents == " ");
            let selected = selected_cols.as_ref().is_some_and(|cols| {
                // A wide character's second half goes with its first.
                let col = if cell.is_wide_continuation() {
                    col.saturating_sub(1)
                } else {
                    col
                };
                cols.contains(&col)
            });
            // Most of a screen is empty cells in the default colours,
            // which the clear behind the grid already draws.
            let default_colors =
                !selected && !cell.inverse() && cell.bgcolor() == vt100::Color::Default;
            if blank && default_colors {
                text.end_line();
                continue;
            }
            if continuation && default_colors {
                continue;
            }

            let (fg_color, bg_color) = if selected {
                (Color::rgb(24, 24, 24), Color::rgb(201, 167, 232))
            } else {
                let fg_color = match cell.fgcolor() {
                    vt100::Color::Default => DEFAULT_FOREGROUND,
                    x => Color::from(x),
                };
                let bg_color = Color::from(cell.bgcolor());
                if cell.inverse() {
                    (bg_color, fg_color)
                } else {
                    (fg_color, bg_color)
                }
            };
            let x = ctx.cell_width * (f32::from(pane.geometry.x) + f32::from(col));
            // The clear is the default background, faded the same way.
            if bg_color != DEFAULT_BACKGROUND {
                let [x, y] = ndc([x, y], ctx.size);
                let bg_color = fade(bg_color, Color::rgb(0, 0, 0), ctx.chrome.dim);
                let [w, h] = ctx.cell_ndc;
                push_rect(&mut backgrounds, x, y, w, h, bg_color.inner());
            }
            if blank {
                text.end_line();
                continue;
            }
            if continuation {
                continue;
            }
            let fg_color = if ctx.dim_inactive && !pane.is_active {
                // Toward the background, not the default foreground:
                // most text already is the default foreground, so
                // fading toward it would leave the pane unchanged.
                fade(fg_color, DEFAULT_BACKGROUND, 0.18)
            } else {
                fg_color
            };
            let fg_color = fade(fg_color, Color::rgb(0, 0, 0), ctx.chrome.dim);
            text.push_cell(
                [x, y],
                contents,
                fg_color,
                cell.bold(),
            );
        }
        text.end_line();
    }
    Chunk {
        backgrounds: backgrounds.into_bump_slice(),
        text: text.finish(),
    }
}

fn ndc(pos: [f32; 2], size: [u32; 2]) -> [f32; 2] {
    let [x, y] = pos;
    [
        (x / size[0] as f32) * 2.0 - 1.0,
        1.0 - (y / size[1] as f32) * 2.0,
    ]
}

fn ansi_index_to_rgb(idx: u8) -> Color {
    const BASE16: [(u8, u8, u8); 16] = [
        (0x36, 0x38, 0x4a),
        (0xd4, 0x6c, 0x8a),
        (0x82, 0xb8, 0x7e),
        (0xd9, 0xb8, 0x8a),
        (0x6c, 0x8c, 0xd8),
        (0xc8, 0x96, 0xc8),
        (0x72, 0xb4, 0xa8),
        (0x94, 0x9c, 0xb4),
        (0x48, 0x4b, 0x5e),
        (0xd4, 0x6c, 0x8a),
        (0x82, 0xb8, 0x7e),
        (0xd9, 0xb8, 0x8a),
        (0x6c, 0x8c, 0xd8),
        (0xc8, 0x96, 0xc8),
        (0x72, 0xb4, 0xa8),
        (0x88, 0x8f, 0xa8),
    ];

    if idx < 16 {
        let rgb = BASE16[idx as usize];
        return Color::rgb(rgb.0, rgb.1, rgb.2);
    }

    if (16..=231).contains(&idx) {
        let n = idx - 16;
        let r = n / 36;
        let g = (n % 36) / 6;
        let b = n % 6;
        let step = [0, 95, 135, 175, 215, 255];
        return Color::rgb(step[r as usize], step[g as usize], step[b as usize]);
    }

    let gray = 8u8.saturating_add((idx - 232).saturating_mul(10));
    Color::rgb(gray, gray, gray)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn u32_packs_rrggbbaa() {
        assert_eq!(Color::u32(0x11223344).inner(), [0x11, 0x22, 0x33, 0x44]);
        assert_eq!(Color::u32(0xFF000000).inner(), [0xFF, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn to_wgpu_passes_srgb_through() {
        // GPUI composites in pass-through sRGB: no gamma conversion.
        let c = Color::rgb(0x18, 0x18, 0x18).to_wgpu();
        let expected = 0x18 as f64 / 255.0;
        assert!((c.r - expected).abs() < 1e-9);
        assert!((c.g - expected).abs() < 1e-9);
        assert!((c.b - expected).abs() < 1e-9);
        assert!((c.a - 1.0).abs() < 1e-9);
    }

    #[test]
    fn ansi_palette_spot_checks() {
        // 6x6x6 cube corners.
        assert_eq!(ansi_index_to_rgb(16).inner(), [0, 0, 0, 0xFF]);
        assert_eq!(ansi_index_to_rgb(231).inner(), [255, 255, 255, 0xFF]);
        assert_eq!(ansi_index_to_rgb(196).inner(), [255, 0, 0, 0xFF]);
        // Grayscale ramp ends.
        assert_eq!(ansi_index_to_rgb(232).inner(), [8, 8, 8, 0xFF]);
        assert_eq!(ansi_index_to_rgb(255).inner(), [238, 238, 238, 0xFF]);
    }
}
