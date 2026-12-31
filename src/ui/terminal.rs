use crate::Pyonji;
use crate::profiling::Stamp;
use crate::renderer::{Pane as RendererPane, *};
use crate::terminal::{Divider, PaneGeometry, PanePathStep, SessionId, SplitDirection};

use gpui::*;
use gpui_base::ElementExt;
use gpui_wgpu::{WgpuContextHandle, WgpuRenderTarget};

mod input;
use input::TerminalInput;

pub struct Terminal {
    pyonji: WeakEntity<Pyonji>,

    pub context: Option<WgpuContextHandle>,
    target: Option<WgpuRenderTarget>,
    pub renderer: Option<Renderer>,

    //metrics
    pub scale: f32,
    bounds: Bounds<Pixels>,
    pub rows: u16,
    pub cols: u16,

    input: TerminalInput,
    input_session: Option<SessionId>,
    pub resize_mode_held: bool,
    pub divider_drag: Option<DividerDrag>,
    /// A dialog is open over the terminal, so the grid is drawn darkened.
    dimmed: bool,
    /// When the last frame was drawn, for the profiler's frame interval.
    /// Zero-sized without `profiling`.
    last_frame: Stamp,
}

impl Terminal {
    pub const CONTEXT: &str = "terminal";

    pub fn new(pyonji: WeakEntity<Pyonji>, _cx: &mut Context<Self>) -> Self {
        Self {
            pyonji,

            context: None,
            target: None,
            renderer: None,

            scale: 0.0,
            bounds: Bounds::default(),
            rows: 20,
            cols: 80,

            input: TerminalInput::default(),
            input_session: None,
            resize_mode_held: false,
            divider_drag: None,
            dimmed: false,
            last_frame: Stamp::now(),
        }
    }

    /// Until the first frame `rows` and `cols` are a guess, which sessions
    /// that are already running must not be resized to.
    pub fn is_measured(&self) -> bool {
        self.scale > 0.0
    }

    pub fn pt_to_term(&self, position: Point<Pixels>) -> (f32, f32) {
        let bounds = self.bounds;
        (
            f32::from(position.x - bounds.origin.x),
            f32::from(position.y - bounds.origin.y),
        )
    }

    pub fn clear_ime(&mut self, cx: &mut Context<Self>) {
        self.input.clear();
        cx.notify();
    }

    /// One column's width in device pixels: measured by the renderer from the
    /// grid's font, or half the font size until the renderer exists.
    fn cell_width(&self, font_size: f32) -> f32 {
        self.renderer
            .as_ref()
            .map_or(font_size / 2.0, Renderer::cell_width)
    }

    pub fn cell_metrics(&self, font_size: f32, line_height: f32) -> Option<(f32, f32)> {
        let scale = self.scale.max(f32::EPSILON);
        let cell_width = self.cell_width(font_size) / scale;
        let line_height = line_height / scale;
        (cell_width > 0.0 && line_height > 0.0).then_some((cell_width, line_height))
    }

    pub fn mouse_to_cell(&self, position: Point<Pixels>, pyonji: &Pyonji) -> Option<(u16, u16)> {
        let font_size = pyonji.font_size;
        let line_height = pyonji.line_height * font_size;

        let (cell_width, line_height) = self.cell_metrics(font_size, line_height)?;
        let (dx, dy) = self.pt_to_term(position);
        let col = ((dx.max(0.0) / cell_width).floor() as i32 + 1)
            .clamp(1, i32::from(self.cols.max(1))) as u16;
        let row = ((dy.max(0.0) / line_height).floor() as i32 + 1)
            .clamp(1, i32::from(self.rows.max(1))) as u16;
        Some((col, row))
    }

    pub fn divider_hit_test(&self, x: f32, y: f32, pyonji: &Pyonji) -> Option<Divider> {
        let font_size = pyonji.font_size;
        let line_height = pyonji.line_height * font_size;

        let (cell_width, line_height) = self.cell_metrics(font_size, line_height)?;
        hit_divider(
            &pyonji.tab_dividers(self.rows, self.cols),
            x,
            y,
            cell_width,
            line_height,
        )
    }

    pub fn cursor_to_grid_position(
        &self,
        x: f32,
        y: f32,
        pyonji: &mut Pyonji,
    ) -> Option<(f32, f32)> {
        let font_size = pyonji.font_size;
        let line_height = pyonji.line_height * font_size;
        let (cell_width, line_height) = self.cell_metrics(font_size, line_height)?;
        let col = (x.max(0.0) / cell_width).clamp(0.0, f32::from(self.cols));
        let row = (y.max(0.0) / line_height).clamp(0.0, f32::from(self.rows));
        Some((col, row))
    }

    pub fn resize_dragged_divider(
        &self,
        drag: &DividerDrag,
        x: f32,
        y: f32,
        pyonji: &mut Pyonji,
    ) -> bool {
        let Some((col, row)) = self.cursor_to_grid_position(x, y, pyonji) else {
            return false;
        };
        let position = match drag.direction {
            SplitDirection::Vertical => col,
            SplitDirection::Horizontal => row,
        };
        let Some(tab) = pyonji.current_tab else {
            return false;
        };
        let area = PaneGeometry {
            x: 0,
            y: 0,
            cols: self.cols,
            rows: self.rows,
        };
        let Some(tab) = pyonji.tabs[tab].as_mut() else {
            return false;
        };
        tab.resize_split_by_position(area, &drag.path, drag.direction, position)
    }

    pub fn pane_at(&self, col: u16, row: u16, py: &Pyonji) -> Option<(SessionId, u16, u16)> {
        for (session_id, geometry) in py.tab_layouts(self.rows, self.cols) {
            if !geometry.contains_global_cell(col, row) {
                continue;
            }
            let (col, row) = geometry.local_cell(col, row);
            return Some((session_id, col, row));
        }
        None
    }

    fn on_prepaint(&mut self, bounds: Bounds<Pixels>, _: &mut Window, cx: &mut Context<Self>) {
        if self.bounds != bounds {
            self.bounds = bounds;
            cx.notify();
        }
    }

    fn on_paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pyonji) = self.pyonji.upgrade() else {
            return;
        };
        window.handle_input(
            &pyonji.read(cx).focus_handle,
            ElementInputHandler::new(bounds, cx.entity()),
            cx,
        );
    }

    fn clear_gpu_resources(&mut self) {
        self.context = None;
        self.target = None;
        self.renderer = None;
    }

    fn ensure_context(&mut self, window: &mut Window) -> Option<WgpuContextHandle> {
        let context = WgpuContextHandle::from_window(window)?;
        if self
            .context
            .as_ref()
            .is_some_and(|previous| !context.is_same_device(previous))
        {
            self.clear_gpu_resources();
        }
        if context.device_lost() {
            self.clear_gpu_resources();
            return None;
        }
        self.context = Some(context.clone());
        Some(context)
    }

    fn sync_surface(
        &mut self,
        content_size: Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        profile_scope!("ui.terminal.sync_surface");
        let Some(context) = self.ensure_context(window) else {
            return;
        };
        let scale_factor = window.scale_factor();
        let first = !self.is_measured();
        self.scale = scale_factor;
        let target_size = size(
            DevicePixels((f32::from(content_size.width) * scale_factor).round() as i32),
            DevicePixels((f32::from(content_size.height) * scale_factor).round() as i32),
        );
        let target_size = size(
            target_size.width.max(gpui::DevicePixels(1)),
            target_size.height.max(gpui::DevicePixels(1)),
        );

        match self.target.as_mut() {
            Some(target) => target.resize(&context, target_size),
            None => {
                self.target = Some(WgpuRenderTarget::new(&context, target_size));
            }
        }

        let Some(target) = self.target.as_ref() else {
            return;
        };

        let Some(pyonji) = self.pyonji.upgrade() else {
            return;
        };

        if self.renderer.is_none()
            && let Some(text_family) = pyonji.read(cx).text_family.as_ref()
        {
            let pyonji = pyonji.read(cx);
            let queue = context.queue().clone();
            let device = context.device().clone();
            self.renderer = Renderer::new(
                queue,
                device,
                target.format(),
                &text_family.installed,
                pyonji.font_size,
                pyonji.font_size * pyonji.line_height,
            )
            .ok()
            .map(|mut renderer| {
                renderer.set_ligatures(pyonji.ligatures);
                renderer
            });
        }

        let font_size = pyonji.read(cx).font_size;
        let cols = ((target_size.width.0 as f32 / self.cell_width(font_size)) as u16).max(1);
        let rows = ((target_size.height.0 as f32 / (font_size * pyonji.read(cx).line_height))
            as u16)
            .max(1);
        if first || cols != self.cols || rows != self.rows {
            self.cols = cols;
            self.rows = rows;
            pyonji.update(cx, |this, _| {
                for (id, geometry) in this.tab_layouts(rows, cols) {
                    this.session_manager.resize_session(
                        id,
                        geometry.rows.max(1),
                        geometry.cols.max(1),
                        true,
                    );
                }
            });
        }
    }

    fn paint(&mut self, cx: &mut Context<Self>) {
        profile_scope!("ui.terminal.paint");
        let Some(pyonji) = self.pyonji.upgrade() else {
            println!("failed to upgrade py");
            return;
        };
        let pyonji = pyonji.read(cx);
        let active = pyonji.active_session();
        if self.input_session != active {
            self.input.clear();
            self.input_session = active;
        }
        let Some(target) = self.target.as_ref() else {
            println!("target is none");
            return;
        };
        let panes = pyonji.tab_layouts(self.rows, self.cols);
        let active = pyonji.active_session();
        let dividers = pyonji.tab_dividers(self.rows, self.cols);
        let ime_preedit = self.ime_preedit(pyonji);

        let mut pane_data = Vec::with_capacity(panes.len());
        for (session_id, geometry) in panes {
            let Some(session) = pyonji.session_manager.session(session_id) else {
                continue;
            };
            if let Some(stamp) = session.input_stamp.take() {
                stamp.record_since("input.key_to_frame");
            }
            pane_data.push(RendererPane {
                screen: session.vt.screen(),
                geometry,
                is_active: Some(session_id) == active,
                selection: session.selection.as_ref(),
            });
        }
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        let target_size = target.size();
        let size = [target_size.width.0 as u32, target_size.height.0 as u32];
        let theme = crate::Theme::global(cx);
        let active_dividers = pane_data
            .iter()
            .find(|pane| pane.is_active)
            .map(|pane| bordering_dividers(&dividers, pane.geometry))
            .unwrap_or_default();
        let chrome = Chrome {
            divider: rgba_bytes(theme.split_divider),
            divider_active: rgba_bytes(theme.split_divider_active),
            colors: pyonji.terminal_colors,
            active_dividers: &active_dividers,
            dim: if self.dimmed {
                theme.overlay_backdrop.alpha
            } else {
                0.0
            },
        };
        self.last_frame.lap("frame.interval");
        profile_count!("frame.count");
        _ = renderer.render(
            target.view(),
            &pane_data,
            &dividers,
            ime_preedit.as_ref(),
            chrome,
            size,
        );
    }

    fn ime_preedit(&self, pyonji: &Pyonji) -> Option<ImePreedit> {
        let text = self.input.preedit.clone()?;
        let active_session = pyonji.active_session()?;
        let session = pyonji.session_manager.session(active_session)?;
        let (_, geometry) = pyonji
            .tab_layouts(self.rows, self.cols)
            .into_iter()
            .find(|(session_id, _)| *session_id == active_session)?;
        let (row, col) = session.vt.screen().cursor_position();

        Some(ImePreedit {
            text,
            geometry,
            row,
            col,
        })
    }
}

impl Render for Terminal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        profile_count!("ui.terminal.render");
        container_query(cx.processor(|this, size: Size<Pixels>, window, cx| {
            profile_scope!("ui.terminal.frame");
            this.sync_surface(size, window, cx);
            // The dialog's own backdrop can't cover the GPU surface, so the
            // grid darkens itself while one is open.
            this.dimmed = gpui_component::WindowExt::has_active_dialog(window, cx);
            this.paint(cx);
            div()
                .on_prepaint(cx.processor(Self::on_prepaint))
                .on_paint(cx.processor(Self::on_paint))
                .id("terminal-output")
                .role(Role::Terminal)
                .size_full()
                .relative()
                .children(this.target.as_ref().map(|target| {
                    target
                        .surface()
                        .object_fit(gpui::ObjectFit::Fill)
                        .size_full()
                }))
        }))
        .size_full()
    }
}

fn rgba_bytes(color: Rgba) -> [u8; 4] {
    let color = color.into_format::<u8, u8>();
    [color.red, color.green, color.blue, color.alpha]
}

/// The stretches of divider that run along an edge of `pane`, clipped to the
/// pane so a long divider shared with other panes only lights up beside it.
fn bordering_dividers(dividers: &[Divider], pane: PaneGeometry) -> Vec<Divider> {
    let clip = |start: u16, len: u16, other: u16, other_len: u16| {
        let from = start.max(other);
        let to = (start + len).min(other + other_len);
        (from < to).then_some((from, to - from))
    };
    dividers
        .iter()
        .filter_map(|divider| match divider.direction {
            SplitDirection::Vertical => {
                if pane.x + pane.cols != divider.x && pane.x != divider.x + 1 {
                    return None;
                }
                let (y, rows) = clip(pane.y, pane.rows, divider.y, divider.rows)?;
                Some(Divider {
                    y,
                    rows,
                    ..divider.clone()
                })
            }
            SplitDirection::Horizontal => {
                if pane.y + pane.rows != divider.y && pane.y != divider.y + 1 {
                    return None;
                }
                let (x, cols) = clip(pane.x, pane.cols, divider.x, divider.cols)?;
                Some(Divider {
                    x,
                    cols,
                    ..divider.clone()
                })
            }
        })
        .collect()
}

pub fn hit_divider(
    dividers: &[Divider],
    x: f32,
    y: f32,
    cell_width: f32,
    line_height: f32,
) -> Option<Divider> {
    const HIT_SLOP: f32 = 6.0;
    for divider in dividers {
        match divider.direction {
            SplitDirection::Vertical => {
                let line_x = cell_width * (f32::from(divider.x) + 0.5);
                let min_y = line_height * f32::from(divider.y);
                let max_y = line_height * f32::from(divider.y + divider.rows);
                if (x - line_x).abs() <= HIT_SLOP && y >= min_y - HIT_SLOP && y <= max_y + HIT_SLOP
                {
                    return Some(divider.clone());
                }
            }
            SplitDirection::Horizontal => {
                let line_y = line_height * (f32::from(divider.y) + 0.5);
                let min_x = cell_width * f32::from(divider.x);
                let max_x = cell_width * f32::from(divider.x + divider.cols);
                if (y - line_y).abs() <= HIT_SLOP && x >= min_x - HIT_SLOP && x <= max_x + HIT_SLOP
                {
                    return Some(divider.clone());
                }
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct DividerDrag {
    pub path: Vec<PanePathStep>,
    pub direction: SplitDirection,
}

trait PyElementExt: ElementExt {
    fn on_paint(self, f: impl Fn(Bounds<Pixels>, &mut Window, &mut App) + 'static) -> Self {
        self.child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, cx| f(bounds, window, cx),
            )
            .absolute()
            .size_full(),
        )
    }
}

impl<T: ElementExt> PyElementExt for T {}
