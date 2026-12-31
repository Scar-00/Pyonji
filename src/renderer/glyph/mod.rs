mod system;

pub use system::{prewarm as prewarm_system_fonts, resolve_family, DEFAULT_FAMILIES};

use std::{borrow::Cow, mem, sync::Arc};

use ahash::AHashMap;

use bytemuck::{Pod, Zeroable};
use etagere::{AtlasAllocator, BucketedAtlasAllocator};
use swash::{
    scale::{
        image::{Content, Image},
        Render, ScaleContext, Source, StrikeWith,
    },
    shape::{Direction, ShapeContext},
    zeno::{Format, Placement, Vector},
    CacheKey, Charmap, FontRef,
};
use wgpu::{
    AddressMode, BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayoutDescriptor,
    BindGroupLayoutEntry, BindingResource, BindingType, BlendState, Buffer, BufferAddress,
    BufferUsages, ColorTargetState, ColorWrites, Device, Extent3d, FilterMode, FragmentState,
    IndexFormat, MipmapFilterMode, MultisampleState, Origin3d, PipelineCompilationOptions,
    PipelineLayoutDescriptor, PrimitiveState, Queue, RenderPass, RenderPipeline,
    RenderPipelineDescriptor, SamplerBindingType, SamplerDescriptor, ShaderModule,
    ShaderModuleDescriptor, ShaderSource, ShaderStages, TexelCopyBufferLayout,
    TexelCopyTextureInfo, Texture, TextureAspect, TextureDescriptor, TextureDimension,
    TextureFormat, TextureSampleType, TextureUsages, TextureViewDescriptor, TextureViewDimension,
    VertexAttribute, VertexBufferLayout, VertexState, VertexStepMode,
};

use bumpalo::{
    collections::{String as BumpString, Vec as BumpVec},
    Bump,
};

use super::background::push_quad_indices;
use crate::renderer::Color;

pub trait VertexData: Sized {
    const VERTEX_ATTRIBUTES: &[VertexAttribute];

    fn descriptor() -> VertexBufferLayout<'static> {
        VertexBufferLayout {
            array_stride: std::mem::size_of::<Self>() as BufferAddress,
            step_mode: VertexStepMode::Vertex,
            attributes: Self::VERTEX_ATTRIBUTES,
        }
    }
}

const SHADER_SRC: &str = r"
struct VertexInput {
    @location(0) pos: vec2<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) color: vec4<u32>,
    @location(3) variant: u32,
};

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<u32>,
    @location(2) variant: u32,
};

@group(0) @binding(0)
var glyph_tex: texture_2d<f32>;
@group(0) @binding(1)
var glyph_samp: sampler;
@group(0) @binding(2)
var image_tex: texture_2d<f32>;
@group(0) @binding(3)
var image_samp: sampler;

// NOTE: GPUI composites in pass-through sRGB (see background.rs): glyph
// colors arrive as sRGB-encoded bytes, so just normalize them instead of
// converting to linear (which would darken all text).
@vertex
fn vs_main(in: VertexInput) -> VertexOutput {
    var out: VertexOutput;
    out.position = vec4<f32>(in.pos, 0.0, 1.0);
    out.uv = in.uv;
    out.color = in.color;
    out.variant = in.variant;
    return out;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    switch in.variant {
        case 0u: {
            let tex = textureSample(glyph_tex, glyph_samp, vec2<f32>(in.uv));
            var alpha = pow(tex.r, 1.43);
            let color = vec4<f32>(in.color) / 255.0;
            return vec4<f32>(color.xyz, alpha);
        }
        case 1u: {
            return textureSample(image_tex, image_samp, vec2<f32>(in.uv));
        }
        default: {
            return vec4<f32>(1.0);
        }
    }
}
";

const GLYPH_VARIANT_GLYPH: u32 = 0;
const GLYPH_VARIANT_IMAGE: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Vertex {
    pos: [f32; 2],
    uv: [f32; 2],
    color: [u8; 4],
    variant: u32,
}

impl VertexData for Vertex {
    const VERTEX_ATTRIBUTES: &[VertexAttribute] =
        &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Uint8x4, 3 => Uint32];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FontVariant {
    Normal,
    Bold,
    Ime,
    Icon,
    Emoji,
}

impl FontVariant {
    const COUNT: usize = 5;
}

/// Every variant, in declaration order, so `VARIANTS[v as usize] == v`.
const VARIANTS: [FontVariant; FontVariant::COUNT] = [
    FontVariant::Normal,
    FontVariant::Bold,
    FontVariant::Ime,
    FontVariant::Icon,
    FontVariant::Emoji,
];

type FontData = Arc<dyn AsRef<[u8]> + Send + Sync>;

/// A face's bytes, whether embedded, mapped from an installed file, or
/// shared with fontdb. None of them are copied.
pub struct Font {
    data: FontData,
    offset: u32,
    key: CacheKey,
}

impl Font {
    fn from_data(data: impl AsRef<[u8]> + Send + Sync + 'static, index: usize) -> Option<Self> {
        Self::from_shared(Arc::new(data), index)
    }

    fn from_shared(data: FontData, index: usize) -> Option<Self> {
        let font = FontRef::from_index((*data).as_ref(), index)?;
        let (offset, key) = (font.offset, font.key);
        Some(Self { data, offset, key })
    }

    pub fn charmap(&self) -> Charmap<'_> {
        self.as_ref().charmap()
    }

    pub fn as_ref(&self) -> FontRef<'_> {
        FontRef {
            data: (*self.data).as_ref(),
            offset: self.offset,
            key: self.key,
        }
    }

    fn size_for_width(&self, width: f32) -> f32 {
        let metrics = self.as_ref().metrics(&[]);
        width * f32::from(metrics.units_per_em) / metrics.max_width
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Glyph {
    uv_min: [f32; 2],
    uv_max: [f32; 2],
    placement: Placement,
    content: Content,
}

/// What the glyph maps remember about a glyph id.
#[derive(Debug, Clone, Copy, Default)]
enum CachedGlyph {
    /// Not rasterized yet.
    #[default]
    Unknown,
    /// Rasterizes to nothing (a space, a zero-width mark): draw no quad.
    Blank,
    Ready(Glyph),
}

/// One glyph of a shaped run.
#[derive(Debug, Clone, Copy)]
struct ShapedGlyph {
    /// Where in the run's text the glyph's cluster starts, which picks the
    /// cell it is drawn from.
    offset: u32,
    id: u16,
    /// Offset from that cell's origin.
    x: f32,
    y: f32,
}

/// A cell queued into the run being built.
#[derive(Debug, Clone, Copy)]
struct RunCell {
    /// Where the cell's text starts in the run's text.
    offset: u32,
    x: f32,
    color: Color,
}

/// Neighbouring cells of a line, in one face, waiting to be shaped together
/// so the font's ligatures and contextual alternates can join them.
struct LineRun<'a> {
    variant: Option<FontVariant>,
    y: f32,
    text: BumpString<'a>,
    cells: BumpVec<'a, RunCell>,
}

pub struct TerminalRenderer {
    font_size: f32,
    /// One column's width in pixels; see [`TerminalRenderer::measure_cell_width`].
    cell_width: f32,
    /// The installed family the normal and bold faces come from, so
    /// reloading an unchanged config doesn't load them again.
    font_family: String,
    /// Whether neighbouring cells are shaped together; see
    /// [`TerminalRenderer::set_ligatures`].
    ligatures: bool,

    _shader: ShaderModule,
    pipeline: RenderPipeline,
    vertex_buffer: Buffer,
    index_buffer: Buffer,
    vertices: Vec<Vertex>,
    indices: Vec<u32>,
    glyph_atlas_texture: Texture,
    image_atlas_texture: Texture,

    uniform_bind_group: BindGroup,

    normal_font: Font,
    bold_font: Font,
    /// `None` when no CJK family is installed.
    ime_font: Option<Font>,
    icon_font: Font,
    emoji_font: Font,
    scale_context: ScaleContext,
    shape_context: ShapeContext,
    normal_glyph_map: Vec<CachedGlyph>,
    bold_glyph_map: Vec<CachedGlyph>,
    ime_glyph_map: Vec<CachedGlyph>,
    icon_glyph_map: Vec<CachedGlyph>,
    emoji_glyph_map: Vec<CachedGlyph>,
    /// Shaped runs by their text, one map per [`FontVariant`]. Offsets
    /// depend on the font size, so this is cleared with the glyph maps and on
    /// size changes.
    shaped_runs: [AHashMap<Box<str>, Arc<[ShapedGlyph]>>; FontVariant::COUNT],
    glyph_atlas: BucketedAtlasAllocator,
    image_atlas: AtlasAllocator,
    atlas_size: [f32; 2],
}

impl TerminalRenderer {
    /// Nerd Font icons, which no platform ships. Also draws text when no
    /// monospaced font is installed.
    pub(crate) const ICON_FONT: &[u8] =
        include_bytes!("../../../resources/fonts/JetBrainsMonoNerdFontMono-Regular.ttf");
    const EMOJI_FONT: &[u8] = include_bytes!("../../../resources/fonts/NotoEmoji.ttf");
    const DEFAULT_BUFFER_SIZE: u64 = (1024 * 16) * 32;
    const MAX_ATLAS_DIMENSION: u32 = 2048;
    /// Distinct runs kept shaped per face before its cache starts over.
    /// Runs are words, so a screen holds far fewer than this.
    const MAX_SHAPED_RUNS: usize = 8192;

    fn load_glyph(&mut self, variant: FontVariant, id: u16) -> Option<Image> {
        let font = match variant {
            FontVariant::Normal => &self.normal_font,
            FontVariant::Bold => &self.bold_font,
            FontVariant::Ime => self.ime_font.as_ref().unwrap_or(&self.normal_font),
            FontVariant::Icon => &self.icon_font,
            FontVariant::Emoji => &self.emoji_font,
        };
        let font_size = self.font_size_for_variant(variant);
        let mut scaler = self
            .scale_context
            .builder(font.as_ref())
            .size(font_size)
            .hint(true)
            .build();

        let offset = Vector::new(0.0, 0.0);
        Render::new(&[
            Source::ColorOutline(0),
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Outline,
        ])
        .format(Format::Alpha)
        .offset(offset)
        .transform(None)
        .embolden(0.0)
        .render(&mut scaler, id)
    }

    fn get_or_create_glyph_id(
        &mut self,
        queue: &Queue,
        variant: FontVariant,
        glyph_id: u16,
    ) -> Option<Glyph> {
        match self.glyph_map(variant).get(glyph_id as usize) {
            Some(CachedGlyph::Ready(glyph)) => return Some(*glyph),
            Some(CachedGlyph::Blank) => return None,
            Some(CachedGlyph::Unknown) | None => {}
        }
        profile_scope!("glyph.rasterize_upload");
        profile_count!("glyph.cache_miss");

        // Remember glyphs with no pixels too: the atlas can't allocate an
        // empty rectangle, so without this every space was rasterized again
        // on every frame.
        let image = self
            .load_glyph(variant, glyph_id)
            .filter(|image| image.placement.width > 0 && image.placement.height > 0);
        let Some(image) = image else {
            self.cache_glyph(variant, glyph_id, CachedGlyph::Blank);
            return None;
        };
        let size = etagere::size2(
            image.placement.width.cast_signed(),
            image.placement.height.cast_signed(),
        );
        let alloc = if image.content == Content::Mask {
            let alloc = self.glyph_atlas.allocate(size)?;

            queue.write_texture(
                TexelCopyTextureInfo {
                    texture: &self.glyph_atlas_texture,
                    mip_level: 0,
                    origin: Origin3d {
                        x: alloc.rectangle.min.x.cast_unsigned(),
                        y: alloc.rectangle.min.y.cast_unsigned(),
                        z: 0,
                    },
                    aspect: TextureAspect::All,
                },
                &image.data,
                TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(image.placement.width),
                    rows_per_image: Some(image.placement.height),
                },
                Extent3d {
                    width: image.placement.width,
                    height: image.placement.height,
                    depth_or_array_layers: 1,
                },
            );
            alloc
        } else {
            let alloc = self.image_atlas.allocate(size)?;

            queue.write_texture(
                TexelCopyTextureInfo {
                    texture: &self.image_atlas_texture,
                    mip_level: 0,
                    origin: Origin3d {
                        x: alloc.rectangle.min.x.cast_unsigned(),
                        y: alloc.rectangle.min.y.cast_unsigned(),
                        z: 0,
                    },
                    aspect: TextureAspect::All,
                },
                &image.data,
                TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(4 * image.placement.width),
                    rows_per_image: Some(image.placement.height),
                },
                Extent3d {
                    width: image.placement.width,
                    height: image.placement.height,
                    depth_or_array_layers: 1,
                },
            );
            alloc
        };

        let rect = alloc.rectangle;

        let uv_min_x = (rect.min.x as f32) / self.atlas_size[0];
        let uv_min_y = (rect.min.y as f32) / self.atlas_size[1];
        let uv_max_x = (rect.min.x as f32 + image.placement.width as f32) / self.atlas_size[0];
        let uv_max_y = (rect.min.y as f32 + image.placement.height as f32) / self.atlas_size[1];
        let glyph = Glyph {
            uv_min: [uv_min_x, uv_min_y],
            uv_max: [uv_max_x, uv_max_y],
            placement: image.placement,
            content: image.content,
        };
        self.cache_glyph(variant, glyph_id, CachedGlyph::Ready(glyph));
        Some(glyph)
    }

    fn cache_glyph(&mut self, variant: FontVariant, glyph_id: u16, entry: CachedGlyph) {
        let glyph_map = self.glyph_map_mut(variant);
        if glyph_id as usize >= glyph_map.len() {
            glyph_map.resize(glyph_id as usize + 1, CachedGlyph::Unknown);
        }
        glyph_map[glyph_id as usize] = entry;
    }

    fn font(&self, variant: FontVariant) -> &Font {
        match variant {
            FontVariant::Normal => &self.normal_font,
            FontVariant::Bold => &self.bold_font,
            // Without a CJK family, nothing is routed here: the normal face
            // was already tried first.
            FontVariant::Ime => self.ime_font.as_ref().unwrap_or(&self.normal_font),
            FontVariant::Icon => &self.icon_font,
            FontVariant::Emoji => &self.emoji_font,
        }
    }

    fn font_size_for_variant(&self, variant: FontVariant) -> f32 {
        if variant == FontVariant::Emoji {
            // Noto Emoji's advance is wider than one em, so fit its outlines
            // to the two terminal cells an emoji spans.
            self.emoji_font.size_for_width(2.0 * self.cell_width)
        } else {
            self.font_size
        }
    }

    fn glyph_map(&self, variant: FontVariant) -> &Vec<CachedGlyph> {
        match variant {
            FontVariant::Normal => &self.normal_glyph_map,
            FontVariant::Bold => &self.bold_glyph_map,
            FontVariant::Ime => &self.ime_glyph_map,
            FontVariant::Icon => &self.icon_glyph_map,
            FontVariant::Emoji => &self.emoji_glyph_map,
        }
    }

    fn glyph_map_mut(&mut self, variant: FontVariant) -> &mut Vec<CachedGlyph> {
        match variant {
            FontVariant::Normal => &mut self.normal_glyph_map,
            FontVariant::Bold => &mut self.bold_glyph_map,
            FontVariant::Ime => &mut self.ime_glyph_map,
            FontVariant::Icon => &mut self.icon_glyph_map,
            FontVariant::Emoji => &mut self.emoji_glyph_map,
        }
    }

    fn font_variant_for_cluster(cluster: &str, fonts: &[(FontVariant, &Font)]) -> FontVariant {
        fonts
            .iter()
            .find_map(|(variant, font)| {
                Self::font_supports_cluster(font, cluster).then_some(*variant)
            })
            .unwrap_or(FontVariant::Icon)
    }

    fn font_supports_cluster(font: &Font, cluster: &str) -> bool {
        cluster.chars().all(|ch| {
            matches!(
                ch as u32,
                0x200C | 0x200D | 0xFE00..=0xFE0F | 0xE0100..=0xE01EF
            ) || font.charmap().map(ch) != 0
        })
    }

    pub fn new(device: &Device, font_family: &str, font_size: f32, format: TextureFormat) -> Self {
        // GPU limits describe supported dimensions, not a useful atlas size.
        // Bound allocations and full-atlas uploads when reloading the config.
        let atlas_dimension = device
            .limits()
            .max_texture_dimension_2d
            .min(Self::MAX_ATLAS_DIMENSION);

        let glyph_atlas_allocator = BucketedAtlasAllocator::new(etagere::size2(
            atlas_dimension.cast_signed(),
            atlas_dimension.cast_signed(),
        ));

        let image_atlas_allocator = AtlasAllocator::new(etagere::size2(
            atlas_dimension.cast_signed(),
            atlas_dimension.cast_signed(),
        ));

        let shader = device.create_shader_module(ShaderModuleDescriptor {
            label: Some("selection shader"),
            source: ShaderSource::Wgsl(Cow::Borrowed(SHADER_SRC)),
        });

        let glyph_texture = device.create_texture(&TextureDescriptor {
            label: Some("font-atlas-texture"),
            size: Extent3d {
                width: atlas_dimension,
                height: atlas_dimension,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::R8Unorm,
            usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
            view_formats: &[],
        });

        let glyph_view = glyph_texture.create_view(&TextureViewDescriptor::default());

        let glyph_sampler = device.create_sampler(&SamplerDescriptor {
            label: Some("font-atlas-texture-sampler"),
            address_mode_u: AddressMode::ClampToEdge,
            address_mode_v: AddressMode::ClampToEdge,
            address_mode_w: AddressMode::ClampToEdge,
            mag_filter: FilterMode::Nearest,
            min_filter: FilterMode::Nearest,
            mipmap_filter: MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let image_texture = device.create_texture(&TextureDescriptor {
            label: Some("font-atlas-texture"),
            size: Extent3d {
                width: atlas_dimension,
                height: atlas_dimension,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            // NOTE: must stay non-sRGB. An Srgb format would make sampling
            // decode to linear, darkening color glyphs on GPUI's
            // pass-through (Bgra8Unorm, no conversions) pipeline.
            format: TextureFormat::Rgba8Unorm,
            usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
            view_formats: &[],
        });

        let image_view = image_texture.create_view(&TextureViewDescriptor::default());

        let image_sampler = device.create_sampler(&SamplerDescriptor {
            label: Some("font-atlas-texture-sampler"),
            address_mode_u: AddressMode::ClampToEdge,
            address_mode_v: AddressMode::ClampToEdge,
            address_mode_w: AddressMode::ClampToEdge,
            mag_filter: FilterMode::Linear,
            min_filter: FilterMode::Linear,
            mipmap_filter: MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let uniform_bind_group_layout =
            device.create_bind_group_layout(&BindGroupLayoutDescriptor {
                label: Some("uniform-bind-group-layout"),
                entries: &[
                    BindGroupLayoutEntry {
                        binding: 0,
                        visibility: ShaderStages::FRAGMENT,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable: true },
                            view_dimension: TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 1,
                        visibility: ShaderStages::FRAGMENT,
                        ty: BindingType::Sampler(SamplerBindingType::Filtering),
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 2,
                        visibility: ShaderStages::FRAGMENT,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable: true },
                            view_dimension: TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 3,
                        visibility: ShaderStages::FRAGMENT,
                        ty: BindingType::Sampler(SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });

        let uniform_bind_group = device.create_bind_group(&BindGroupDescriptor {
            label: Some("uniform-bind-group"),
            layout: &uniform_bind_group_layout,
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(&glyph_view),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Sampler(&glyph_sampler),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: BindingResource::TextureView(&image_view),
                },
                BindGroupEntry {
                    binding: 3,
                    resource: BindingResource::Sampler(&image_sampler),
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("selection pipeline layout"),
            bind_group_layouts: &[Some(&uniform_bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("selection pipeline"),
            layout: Some(&pipeline_layout),
            vertex: VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: PipelineCompilationOptions::default(),
                buffers: &[Vertex::descriptor()],
            },
            primitive: PrimitiveState::default(),
            depth_stencil: None,
            multisample: MultisampleState::default(),
            fragment: Some(FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: PipelineCompilationOptions::default(),
                targets: &[Some(ColorTargetState {
                    format,
                    blend: Some(BlendState::ALPHA_BLENDING),
                    write_mask: ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        let vertex_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glyph vertices"),
            size: Self::DEFAULT_BUFFER_SIZE,
            usage: BufferUsages::VERTEX | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let index_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glyph indices"),
            size: Self::DEFAULT_BUFFER_SIZE,
            usage: BufferUsages::INDEX | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let (normal_font, bold_font) = Self::text_faces(font_family);
        let icon_font = Font::from_data(Self::ICON_FONT, 0).unwrap();
        let emoji_font = Font::from_data(Self::EMOJI_FONT, 0).unwrap();

        Self {
            font_size,
            cell_width: Self::measure_cell_width(&normal_font, font_size),
            font_family: font_family.to_owned(),
            ligatures: true,

            _shader: shader,
            pipeline,
            vertex_buffer,
            index_buffer,
            vertices: Vec::new(),
            indices: Vec::new(),
            uniform_bind_group,
            glyph_atlas_texture: glyph_texture,
            image_atlas_texture: image_texture,

            normal_glyph_map: Vec::new(),
            bold_glyph_map: Vec::new(),
            ime_glyph_map: Vec::new(),
            icon_glyph_map: Vec::new(),
            emoji_glyph_map: Vec::new(),
            shaped_runs: Default::default(),
            scale_context: ScaleContext::new(),
            shape_context: ShapeContext::new(),
            normal_font,
            bold_font,
            ime_font: system::cjk_face(),
            icon_font,
            emoji_font,
            glyph_atlas: glyph_atlas_allocator,
            image_atlas: image_atlas_allocator,
            atlas_size: [atlas_dimension as f32, atlas_dimension as f32],
        }
    }

    pub fn evict_glyphs(&mut self) {
        // New glyph uploads overwrite reused regions before they are rendered.
        self.glyph_atlas.clear();
        self.image_atlas.clear();
        self.normal_glyph_map.clear();
        self.bold_glyph_map.clear();
        self.ime_glyph_map.clear();
        self.icon_glyph_map.clear();
        self.emoji_glyph_map.clear();
        self.clear_shaped_runs();
    }

    fn clear_shaped_runs(&mut self) {
        for map in &mut self.shaped_runs {
            map.clear();
        }
    }

    pub fn set_font_size(&mut self, font_size: f32) {
        self.font_size = font_size;
        self.clear_shaped_runs();
        self.cell_width = Self::measure_cell_width(&self.normal_font, font_size);
    }

    /// With ligatures off, every cell is drawn on its own, and a cell holding
    /// a single character skips shaping, as before lines were shaped.
    pub fn set_ligatures(&mut self, ligatures: bool) {
        self.ligatures = ligatures;
    }

    pub fn cell_width(&self) -> f32 {
        self.cell_width
    }

    /// The regular face's advance at `font_size`, rounded so columns start on
    /// whole pixels. Monospaced faces differ in width (Iosevka is half an em,
    /// Cascadia Mono nearly 0.6), so a fixed fraction of the font size would
    /// overlap or space out their glyphs.
    fn measure_cell_width(font: &Font, font_size: f32) -> f32 {
        let font = font.as_ref();
        let advance = font
            .glyph_metrics(&[])
            .scale(font_size)
            .advance_width(font.charmap().map('0'));
        advance.round().max(1.0)
    }

    /// Draws the grid in an installed `font_family`, as resolved by
    /// [`resolve_family`].
    pub fn set_font_family(&mut self, font_family: &str) {
        if self.font_family == font_family {
            return;
        }
        (self.normal_font, self.bold_font) = Self::text_faces(font_family);
        self.cell_width = Self::measure_cell_width(&self.normal_font, self.font_size);
        self.font_family = font_family.to_owned();
        self.evict_glyphs();
    }

    /// The regular and bold faces of `font_family`, or the bundled icon
    /// font's when it can't be loaded.
    fn text_faces(font_family: &str) -> (Font, Font) {
        system::text_faces(font_family).unwrap_or_else(|| {
            let bundled = || Font::from_data(Self::ICON_FONT, 0).unwrap();
            (bundled(), bundled())
        })
    }

    fn finalize(&mut self, device: &Device, queue: &Queue) {
        self.maybe_grow_buffer(device);
        queue.write_buffer(&self.vertex_buffer, 0, bytemuck::cast_slice(&self.vertices));
        queue.write_buffer(&self.index_buffer, 0, bytemuck::cast_slice(&self.indices));
    }

    fn maybe_grow_buffer(&mut self, device: &Device) {
        if self.vertices.len() * mem::size_of::<Vertex>() >= self.vertex_buffer.size() as usize {
            self.vertex_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("glyph vertices"),
                size: (self.vertices.len() * mem::size_of::<Vertex>()) as u64,
                usage: BufferUsages::VERTEX | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
        }
        let index_size = self.indices.len() * mem::size_of::<u32>();
        if index_size >= self.index_buffer.size() as usize {
            self.index_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("glyph indices"),
                size: index_size as u64,
                usage: BufferUsages::INDEX | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
        }
    }

    /// Glyphs queued for the next [`Self::render`].
    #[allow(dead_code)]
    pub fn quad_count(&self) -> usize {
        self.vertices.len() / 4
    }

    pub fn render(&mut self, device: &Device, queue: &Queue, pass: &mut RenderPass) {
        self.finalize(device, queue);
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.uniform_bind_group, &[]);
        pass.set_vertex_buffer(0, self.vertex_buffer.slice(..));
        pass.set_index_buffer(self.index_buffer.slice(..), IndexFormat::Uint32);
        pass.draw_indexed(0..self.indices.len() as u32, 0, 0..1);
        self.vertices.clear();
        self.indices.clear();
    }

    /// Draws glyph `id`, rasterizing and uploading it first if it isn't in
    /// the atlas yet.
    fn add_glyph_id(
        &mut self,
        queue: &Queue,
        pos: [f32; 2],
        screen_size: [f32; 2],
        id: u16,
        variant: FontVariant,
        color: Color,
    ) {
        let Some(glyph) = self.get_or_create_glyph_id(queue, variant, id) else {
            return;
        };
        push_glyph_quad(
            &mut self.vertices,
            &glyph,
            pos,
            screen_size,
            self.font_size,
            color,
        );
    }

    /// What [`RowBuilder`]s read: the faces and caches, without the GPU
    /// objects, so any number of threads can share them.
    pub fn caches(&self) -> GlyphCaches<'_> {
        let font = |variant| self.font(variant);
        let map = |variant| self.glyph_map(variant).as_slice();
        GlyphCaches {
            fonts: VARIANTS.map(font),
            glyph_maps: VARIANTS.map(map),
            shaped_runs: &self.shaped_runs,
            font_size: self.font_size,
            ligatures: self.ligatures,
        }
    }

    /// Queues a builder's glyphs for the next [`Self::render`], shaping,
    /// rasterizing and uploading what it found missing from the caches.
    /// Missing glyphs are drawn where they fell among the others, so glyphs
    /// that overlap blend in the same order as if nothing had been missing.
    pub fn append(&mut self, queue: &Queue, chunk: &GlyphChunk<'_>) {
        profile_count!("glyph.shape_cache_hit", chunk.cache_hits);
        let GlyphChunk {
            vertices,
            pending,
            screen_size,
            ..
        } = *chunk;
        let mut copied = 0;
        for &pending in pending {
            let at = pending.at();
            self.vertices.extend_from_slice(&vertices[copied..at]);
            copied = at;
            match pending {
                Pending::Glyph {
                    pos,
                    id,
                    variant,
                    color,
                    ..
                } => self.add_glyph_id(queue, pos, screen_size, id, variant, color),
                Pending::Run {
                    variant,
                    y,
                    text,
                    cells,
                    ..
                } => self.draw_run(queue, variant, y, text, cells, screen_size),
            }
        }
        self.vertices.extend_from_slice(&vertices[copied..]);
        let first = self.indices.len() / 6 * 4;
        push_quad_indices(&mut self.indices, first, self.vertices.len());
    }

    /// Shapes a run, through the cache, and draws each glyph from the cell
    /// its cluster starts in.
    fn draw_run(
        &mut self,
        queue: &Queue,
        variant: FontVariant,
        y: f32,
        text: &str,
        cells: &[RunCell],
        screen_size: [f32; 2],
    ) {
        let glyphs = self.shaped_run(variant, text);
        for glyph in glyphs.iter() {
            let cell = cell_for(cells, glyph);
            self.add_glyph_id(
                queue,
                [cell.x + glyph.x, y + glyph.y],
                screen_size,
                glyph.id,
                variant,
                cell.color,
            );
        }
    }

    fn shaped_run(&mut self, variant: FontVariant, text: &str) -> Arc<[ShapedGlyph]> {
        if let Some(glyphs) = self.shaped_runs[variant as usize].get(text) {
            return glyphs.clone();
        }
        let glyphs: Arc<[ShapedGlyph]> = self.shape_run(variant, text).into();
        let cache = &mut self.shaped_runs[variant as usize];
        if cache.len() >= Self::MAX_SHAPED_RUNS {
            cache.clear();
        }
        cache.insert(text.into(), glyphs.clone());
        glyphs
    }

    fn shape_run(&mut self, variant: FontVariant, text: &str) -> Vec<ShapedGlyph> {
        profile_scope!("glyph.shape_run");
        let font_size = self.font_size_for_variant(variant);
        // Field by field rather than `self.font()`, so the shape context can
        // be borrowed mutably alongside.
        let font = match variant {
            FontVariant::Normal => &self.normal_font,
            FontVariant::Bold => &self.bold_font,
            FontVariant::Ime => self.ime_font.as_ref().unwrap_or(&self.normal_font),
            FontVariant::Icon => &self.icon_font,
            FontVariant::Emoji => &self.emoji_font,
        };
        shape(&mut self.shape_context, font, font_size, text)
    }
}

/// The cell of a run a shaped glyph is drawn from: the one its cluster
/// starts in.
fn cell_for(cells: &[RunCell], glyph: &ShapedGlyph) -> RunCell {
    cells[cells
        .partition_point(|cell| cell.offset <= glyph.offset)
        .saturating_sub(1)]
}

/// A glyph's four vertices, `pos` being its pen position (a cell's bottom
/// left plus its shaped offset). Indices are added when the vertices reach
/// the renderer.
fn push_glyph_quad(
    vertices: &mut impl Extend<Vertex>,
    glyph: &Glyph,
    pos: [f32; 2],
    screen_size: [f32; 2],
    font_size: f32,
    color: Color,
) {
    let color = color.inner();
    let variant = match glyph.content {
        Content::Color => GLYPH_VARIANT_IMAGE,
        _ => GLYPH_VARIANT_GLYPH,
    };
    let ydt = font_size / 4.0;

    let x0 = (pos[0] + glyph.placement.left as f32).round();
    let y0 = ((pos[1] - ydt) - glyph.placement.top as f32).round();
    let x1 = x0 + glyph.placement.width as f32;
    let y1 = y0 + glyph.placement.height as f32;

    let to_ndc = |x: f32, y: f32| -> [f32; 2] {
        [
            (x / screen_size[0]) * 2.0 - 1.0,
            1.0 - (y / screen_size[1]) * 2.0,
        ]
    };
    let [u0, v0] = glyph.uv_min;
    let [u1, v1] = glyph.uv_max;
    vertices.extend([
        Vertex {
            pos: to_ndc(x0, y0),
            uv: [u0, v0],
            color,
            variant,
        },
        Vertex {
            pos: to_ndc(x1, y0),
            uv: [u1, v0],
            color,
            variant,
        },
        Vertex {
            pos: to_ndc(x0, y1),
            uv: [u0, v1],
            color,
            variant,
        },
        Vertex {
            pos: to_ndc(x1, y1),
            uv: [u1, v1],
            color,
            variant,
        },
    ]);
}

/// Something a [`RowBuilder`] couldn't draw from the caches, drawn by
/// [`TerminalRenderer::append`] instead.
#[derive(Clone, Copy)]
enum Pending<'a> {
    /// A single character, with ligatures off, not in the atlas yet.
    Glyph {
        /// How many of the chunk's vertices come before it.
        at: usize,
        pos: [f32; 2],
        id: u16,
        variant: FontVariant,
        color: Color,
    },
    /// A run not shaped yet, or with a glyph not in the atlas yet.
    Run {
        at: usize,
        variant: FontVariant,
        y: f32,
        text: &'a str,
        cells: &'a [RunCell],
    },
}

impl Pending<'_> {
    fn at(&self) -> usize {
        match self {
            Self::Glyph { at, .. } | Self::Run { at, .. } => *at,
        }
    }
}

/// A [`RowBuilder`]'s output, for [`TerminalRenderer::append`]. It lives in
/// the builder's arena, as plain slices, so it can leave the worker thread
/// that built it.
#[derive(Clone, Copy)]
pub struct GlyphChunk<'a> {
    vertices: &'a [Vertex],
    pending: &'a [Pending<'a>],
    screen_size: [f32; 2],
    /// Runs that needed no shaping, for the profiler.
    #[cfg_attr(not(feature = "profiling"), expect(dead_code))]
    cache_hits: usize,
}

/// A read-only view of a [`TerminalRenderer`]'s faces and caches; see
/// [`TerminalRenderer::caches`].
#[derive(Clone, Copy)]
pub struct GlyphCaches<'a> {
    fonts: [&'a Font; FontVariant::COUNT],
    glyph_maps: [&'a [CachedGlyph]; FontVariant::COUNT],
    shaped_runs: &'a [AHashMap<Box<str>, Arc<[ShapedGlyph]>>; FontVariant::COUNT],
    font_size: f32,
    ligatures: bool,
}

impl<'a> GlyphCaches<'a> {
    /// Starts collecting cells for [`TerminalRenderer::append`], building
    /// everything in `arena`.
    pub fn row_builder<'b>(self, screen_size: [f32; 2], arena: &'b Bump) -> RowBuilder<'a, 'b> {
        RowBuilder {
            caches: self,
            screen_size,
            arena,
            run: LineRun {
                variant: None,
                y: 0.0,
                text: BumpString::new_in(arena),
                cells: BumpVec::new_in(arena),
            },
            vertices: BumpVec::new_in(arena),
            pending: BumpVec::new_in(arena),
            cache_hits: 0,
        }
    }

    fn font(&self, variant: FontVariant) -> &'a Font {
        self.fonts[variant as usize]
    }

    /// A glyph as the atlas has it, without rasterizing it: `Unknown` when
    /// it hasn't been.
    fn glyph(&self, variant: FontVariant, id: u16) -> CachedGlyph {
        self.glyph_maps[variant as usize]
            .get(usize::from(id))
            .copied()
            .unwrap_or_default()
    }

    fn text_font_variant_for_cluster(&self, cluster: &str, bold: bool) -> FontVariant {
        let text = if bold {
            FontVariant::Bold
        } else {
            FontVariant::Normal
        };
        TerminalRenderer::font_variant_for_cluster(
            cluster,
            &[
                (text, self.font(text)),
                (FontVariant::Ime, self.font(FontVariant::Ime)),
                (FontVariant::Icon, self.font(FontVariant::Icon)),
                (FontVariant::Emoji, self.font(FontVariant::Emoji)),
            ],
        )
    }
}

/// Collects rows' text into glyph quads, reading the caches without
/// changing them; what they don't hold yet is left for
/// [`TerminalRenderer::append`]. One per block of rows, so blocks can be
/// built in parallel.
pub struct RowBuilder<'a, 'b> {
    caches: GlyphCaches<'a>,
    screen_size: [f32; 2],
    /// Where the builder's buffers and its output live, until the frame is
    /// drawn and the arena reset.
    arena: &'b Bump,
    run: LineRun<'b>,
    vertices: BumpVec<'b, Vertex>,
    pending: BumpVec<'b, Pending<'b>>,
    cache_hits: usize,
}

impl<'b> RowBuilder<'_, 'b> {
    /// Queues one cell's text, drawn from `pos` (the cell's bottom left).
    ///
    /// Neighbouring cells in the same face are shaped together, so a font's
    /// ligatures and contextual alternates join them. A run ends at a blank
    /// cell, where the face changes, and at [`Self::end_line`], which must
    /// follow the last cell of every line. Each glyph is drawn from the cell
    /// its cluster starts in, keeping the grid even where the font's advance
    /// is not a whole number of pixels.
    pub fn push_cell(&mut self, pos: [f32; 2], text: &str, color: Color, bold: bool) {
        // Ligatures don't span spaces, and splitting there makes runs words,
        // which recur from frame to frame and line to line.
        if text.is_empty() || text == " " {
            self.end_line();
            return;
        }
        let caches = self.caches;
        let variant = caches.text_font_variant_for_cluster(text, bold);
        if !caches.ligatures {
            self.end_line();
            let mut chars = text.chars();
            if let (Some(ch), None) = (chars.next(), chars.next()) {
                let id = caches.font(variant).charmap().map(ch);
                self.glyph(pos, id, variant, color);
                return;
            }
        }
        if self.run.variant != Some(variant) || self.run.y != pos[1] {
            self.end_line();
            self.run.variant = Some(variant);
            self.run.y = pos[1];
        }
        self.run.cells.push(RunCell {
            offset: self.run.text.len() as u32,
            x: pos[0],
            color,
        });
        self.run.text.push_str(text);
    }

    /// Draws the cells queued since the last run ended.
    pub fn end_line(&mut self) {
        let Some(variant) = self.run.variant.take() else {
            return;
        };
        let caches = self.caches;
        let shaped = caches.shaped_runs[variant as usize]
            .get(self.run.text.as_str())
            // The atlas can't grow here: every glyph must be in it already.
            .filter(|glyphs| {
                glyphs
                    .iter()
                    .all(|glyph| !matches!(caches.glyph(variant, glyph.id), CachedGlyph::Unknown))
            });
        let Some(glyphs) = shaped else {
            self.pending.push(Pending::Run {
                at: self.vertices.len(),
                variant,
                y: self.run.y,
                text: self.arena.alloc_str(&self.run.text),
                cells: self.arena.alloc_slice_copy(&self.run.cells),
            });
            self.run.text.clear();
            self.run.cells.clear();
            return;
        };
        self.cache_hits += 1;
        for glyph in glyphs.iter() {
            if let CachedGlyph::Ready(ready) = caches.glyph(variant, glyph.id) {
                let cell = cell_for(&self.run.cells, glyph);
                push_glyph_quad(
                    &mut self.vertices,
                    &ready,
                    [cell.x + glyph.x, self.run.y + glyph.y],
                    self.screen_size,
                    caches.font_size,
                    cell.color,
                );
            }
        }
        self.run.text.clear();
        self.run.cells.clear();
    }

    fn glyph(&mut self, pos: [f32; 2], id: u16, variant: FontVariant, color: Color) {
        let caches = self.caches;
        match caches.glyph(variant, id) {
            CachedGlyph::Ready(glyph) => push_glyph_quad(
                &mut self.vertices,
                &glyph,
                pos,
                self.screen_size,
                caches.font_size,
                color,
            ),
            CachedGlyph::Blank => {}
            CachedGlyph::Unknown => self.pending.push(Pending::Glyph {
                at: self.vertices.len(),
                pos,
                id,
                variant,
                color,
            }),
        }
    }

    /// Ends the last run and hands the result over.
    pub fn finish(mut self) -> GlyphChunk<'b> {
        self.end_line();
        GlyphChunk {
            vertices: self.vertices.into_bump_slice(),
            pending: self.pending.into_bump_slice(),
            screen_size: self.screen_size,
            cache_hits: self.cache_hits,
        }
    }
}

/// Shapes `text` in `font`, with each glyph's offset measured from the start
/// of its cluster rather than of the text: glyphs are drawn from the cell the
/// cluster starts in.
fn shape(context: &mut ShapeContext, font: &Font, font_size: f32, text: &str) -> Vec<ShapedGlyph> {
    let mut shaper = context
        .builder(font.as_ref())
        .direction(Direction::LeftToRight)
        .size(font_size)
        .build();
    shaper.add_str(text);

    let mut glyphs = Vec::new();
    shaper.shape_with(|cluster| {
        let mut pen = 0.0;
        for glyph in cluster.glyphs {
            glyphs.push(ShapedGlyph {
                offset: cluster.source.start,
                id: glyph.id,
                x: pen + glyph.x,
                y: glyph.y,
            });
            pen += glyph.advance;
        }
    });
    glyphs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_fallbacks_cover_emoji_and_preserve_text() {
        // The bundled icon face stands in for the installed text face, so the
        // test doesn't depend on the fonts of the machine running it.
        let text = Font::from_data(TerminalRenderer::ICON_FONT, 0).unwrap();
        let icon = Font::from_data(TerminalRenderer::ICON_FONT, 0).unwrap();
        let emoji = Font::from_data(TerminalRenderer::EMOJI_FONT, 0).unwrap();

        for text_variant in [FontVariant::Normal, FontVariant::Bold] {
            let fonts = [
                (text_variant, &text),
                // No CJK family installed: the text face is tried again.
                (FontVariant::Ime, &text),
                (FontVariant::Icon, &icon),
                (FontVariant::Emoji, &emoji),
            ];
            for (cluster, expected) in [
                ("A", text_variant),
                ("\u{f015}", text_variant),
                // Covered by nothing: the icon face draws its missing glyph.
                ("한", FontVariant::Icon),
                ("📦", FontVariant::Emoji),
                ("📦\u{fe0f}", FontVariant::Emoji),
                ("👩\u{200d}💻", FontVariant::Emoji),
                ("👍🏽", FontVariant::Emoji),
                ("🇩🇪", FontVariant::Emoji),
            ] {
                assert_eq!(
                    TerminalRenderer::font_variant_for_cluster(cluster, &fonts),
                    expected,
                    "{cluster}"
                );
            }
        }
    }

    #[test]
    fn runs_shape_ligatures_and_keep_one_cluster_per_cell() {
        // The bundled JetBrains Mono joins `->` and `!=` with contextual
        // alternates: each character keeps its own cell, drawn differently
        // beside its neighbour than alone.
        let font = Font::from_data(TerminalRenderer::ICON_FONT, 0).unwrap();
        let mut context = ShapeContext::new();
        let mut shape = |text: &str| shape(&mut context, &font, 24.0, text);
        for (pair, first, second) in [("->", "-", ">"), ("!=", "!", "=")] {
            let joined = shape(pair);
            let alone = [shape(first)[0].id, shape(second)[0].id];
            assert_eq!(
                joined.iter().map(|glyph| glyph.offset).collect::<Vec<_>>(),
                [0, 1],
                "{pair} must map back to its two cells"
            );
            assert_ne!(
                [joined[0].id, joined[1].id],
                alone,
                "{pair} should be drawn as a ligature"
            );
        }
        // A cluster of several characters starts where its first one does.
        let offsets: Vec<u32> = shape("ae\u{301}x")
            .iter()
            .map(|glyph| glyph.offset)
            .collect();
        assert_eq!(offsets.first(), Some(&0));
        assert_eq!(offsets.last(), Some(&4));
        assert!(!offsets.contains(&2), "{offsets:?}");
    }

    #[test]
    fn cells_are_as_wide_as_the_text_face_advance() {
        // JetBrains Mono advances 600 of its 1000 units per em.
        let font = Font::from_data(TerminalRenderer::ICON_FONT, 0).unwrap();
        assert_eq!(TerminalRenderer::measure_cell_width(&font, 24.0), 14.0);
        assert_eq!(TerminalRenderer::measure_cell_width(&font, 38.0), 23.0);
    }

    #[test]
    fn bundled_emoji_shape_and_rasterize_as_monochrome_masks() {
        let font = Font::from_data(TerminalRenderer::EMOJI_FONT, 0).unwrap();
        let cell_span = 38.0;
        let font_size = font.size_for_width(cell_span);
        let mut shape_context = ShapeContext::new();
        let mut scale_context = ScaleContext::new();
        for cluster in ["📦", "📦\u{fe0f}", "👩\u{200d}💻", "👍🏽", "🇩🇪"] {
            let mut shaper = shape_context
                .builder(font.as_ref())
                .direction(Direction::LeftToRight)
                .size(font_size)
                .build();
            shaper.add_str(cluster);
            let mut glyph_ids = Vec::new();
            shaper.shape_with(|cluster| {
                glyph_ids.extend(cluster.glyphs.iter().map(|glyph| glyph.id))
            });
            assert_eq!(glyph_ids.len(), 1, "{cluster} should shape as one emoji");
            let id = glyph_ids[0];
            assert_ne!(id, 0, "{cluster} must not use the missing glyph");
            let mut scaler = scale_context
                .builder(font.as_ref())
                .size(font_size)
                .hint(true)
                .build();
            let image = Render::new(&[
                Source::ColorOutline(0),
                Source::ColorBitmap(StrikeWith::BestFit),
                Source::Outline,
            ])
            .format(Format::Alpha)
            .render(&mut scaler, id)
            .unwrap();
            assert_eq!(image.content, Content::Mask, "{cluster}");
            assert!(image.placement.left >= 0, "{cluster}");
            assert!(
                image.placement.left as f32 + image.placement.width as f32 <= cell_span,
                "{cluster} must fit two terminal cells"
            );
            assert_eq!(
                image.data.len(),
                (image.placement.width * image.placement.height) as usize
            );
            assert!(image.data.iter().any(|&alpha| alpha != 0), "{cluster}");
        }
    }
}
