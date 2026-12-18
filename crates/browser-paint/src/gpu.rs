//! `wgpu` GPU backend (Fase 4, atlas support added in Fase 8).
//!
//! The backend draws rounded rectangles (per-corner radii), per-side
//! borders, light box shadows, and atlas-textured glyph/image quads.
//! `PushClip`/`PopClip` apply through the fixed-function scissor
//! rectangle, clamped to the surface: pending instances are flushed in
//! command order whenever the clip changes, so draws stay ordered back
//! to front.
//!
//! Two fixed-size RGBA8 atlases hold textures: a glyph atlas
//! ([`GLYPH_ATLAS_SIZE`]) and an image atlas ([`IMAGE_ATLAS_SIZE`]).
//! Both use a deterministic shelf allocator; uploads past the fixed
//! budget fail with [`PaintError::Resource`] instead of growing
//! without bound. Vertex buffers grow to the next power of two and are
//! reused across frames, bounded by `MAX_INSTANCE_BYTES`.
//!
//! Per-frame staging vectors are reused across frames, instance
//! segments batch by effective scissor rectangle, and an unchanged
//! instance payload skips its upload. The viewport/scroll uniform is
//! only re-uploaded when it actually changes, so scrolling does not
//! touch instance buffers.
//!
//! Text staging needs a font. When the crate is built with
//! `backend-cpu` (the default) `fontdue` is available, so
//! [`GpuRenderer::set_font`]/[`GpuRenderer::load_system_font`] rasterize
//! glyphs into the atlas on demand. Without that feature `TextRun`
//! commands are ignored safely, like before.

use crate::{
    DisplayCommand, DisplayList, FrameStatus, GlyphBitmap, GlyphHandle, ImageHandle, PaintError,
    TextureRegistry,
};
use browser_core::{DecodedImage, Rect, ResourceId};
use std::collections::BTreeMap;

/// Width and height in pixels of the glyph atlas texture (RGBA8).
pub const GLYPH_ATLAS_SIZE: u32 = 1024;
/// Width and height in pixels of the image atlas texture (RGBA8).
pub const IMAGE_ATLAS_SIZE: u32 = 2048;
/// Hard ceiling for combined atlas storage in bytes.
pub const ATLAS_BUDGET_BYTES: usize = 32 * 1024 * 1024;

const GLYPH_ATLAS_BYTES: usize = GLYPH_ATLAS_SIZE as usize * GLYPH_ATLAS_SIZE as usize * 4;
const IMAGE_ATLAS_BYTES: usize = IMAGE_ATLAS_SIZE as usize * IMAGE_ATLAS_SIZE as usize * 4;

/// Maximum bytes of per-frame instance data (all vertex buffers).
const MAX_INSTANCE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of live regions in one atlas.
const MAX_ATLAS_ENTRIES: usize = 65_536;
/// Maximum number of cached glyphs for text staging.
#[cfg(feature = "backend-cpu")]
const MAX_GLYPH_CACHE_ENTRIES: usize = 4_096;
/// Largest font size rasterized for GPU text (mirrors the CPU backend).
#[cfg(feature = "backend-cpu")]
const MAX_GPU_FONT_SIZE: f32 = 512.0;

const QUAD_STRIDE: u64 = 48;
const BORDER_STRIDE: u64 = 112;
const TEXTURE_STRIDE: u64 = 48;

/// Uniform viewport data uploaded when the viewport or scroll changes
/// (16 bytes).
///
/// Layout mirrors the `Globals` struct in `shader.wgsl`: two `vec2`
/// fields side by side. `scroll_offset` is subtracted from every
/// instance position in the vertex stage, so scrolling re-uploads only
/// this uniform instead of the instance buffers.
#[repr(C)]
#[derive(bytemuck::Pod, bytemuck::Zeroable, Clone, Copy, Debug)]
pub struct Globals {
    viewport_size: [f32; 2],
    scroll_offset: [f32; 2],
}

/// One instanced rounded rectangle (48 bytes).
///
/// Offsets match the vertex attribute layout: `rect` at 0, `radii` at
/// 16, `color` at 32. For `BoxShadow` instances `radii` carries
/// `[radius, blur, 0, 0]` and the shadow pipeline expands the quad.
#[repr(C)]
#[derive(bytemuck::Pod, bytemuck::Zeroable, Clone, Copy, Debug)]
pub struct QuadInstance {
    rect: [f32; 4],
    radii: [f32; 4],
    color: [f32; 4],
}

/// One instanced border box (112 bytes).
///
/// `rect` at 0, `widths` at 16, `radii` at 32, then four colors at
/// 48/64/80/96 in `[top, right, bottom, left]` order.
#[repr(C)]
#[derive(bytemuck::Pod, bytemuck::Zeroable, Clone, Copy, Debug)]
struct BorderInstance {
    rect: [f32; 4],
    widths: [f32; 4],
    radii: [f32; 4],
    colors: [[f32; 4]; 4],
}

/// One instanced atlas-textured quad (48 bytes).
///
/// `rect` at 0, `uv` (min u, min v, max u, max v) at 16, `color` at 32.
#[repr(C)]
#[derive(bytemuck::Pod, bytemuck::Zeroable, Clone, Copy, Debug)]
struct TextureInstance {
    rect: [f32; 4],
    uv: [f32; 4],
    color: [f32; 4],
}

const _: [(); 16] = [(); core::mem::size_of::<Globals>()];
const _: [(); 48] = [(); core::mem::size_of::<QuadInstance>()];
const _: [(); 112] = [(); core::mem::size_of::<BorderInstance>()];
const _: [(); 48] = [(); core::mem::size_of::<TextureInstance>()];

/// Configuration for [`GpuRenderer::new_with_config`].
#[derive(Clone, Copy, Debug)]
pub struct GpuConfig {
    /// Request a `HighPerformance` adapter instead of `LowPower`.
    pub high_perf: bool,
    /// Prefer a premultiplied-alpha surface when the surface supports
    /// it. When false, opaque `Auto` compositing is preferred instead.
    pub transparent_surface: bool,
}

impl Default for GpuConfig {
    fn default() -> Self {
        Self {
            high_perf: false,
            transparent_surface: true,
        }
    }
}

/// One rectangular region inside an atlas.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AtlasRegion {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// One shelf row in the atlas.
#[derive(Clone, Copy, Debug)]
struct Shelf {
    y: u32,
    height: u32,
    x: u32,
}

/// Deterministic shelf allocator with a free list for released regions.
///
/// Allocation is first-fit in shelf order (best-fit area for the free
/// list); no randomness, so identical command streams produce
/// identical layouts.
#[derive(Clone, Debug)]
struct ShelfAllocator {
    width: u32,
    height: u32,
    shelves: Vec<Shelf>,
    next_y: u32,
    free: Vec<AtlasRegion>,
    used_bytes: usize,
    capacity_bytes: usize,
}

impl ShelfAllocator {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            shelves: Vec::new(),
            next_y: 0,
            free: Vec::new(),
            used_bytes: 0,
            capacity_bytes: (width as usize)
                .saturating_mul(height as usize)
                .saturating_mul(4),
        }
    }

    fn capacity_bytes(&self) -> usize {
        self.capacity_bytes
    }

    fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    fn allocate(&mut self, width: u32, height: u32) -> Option<AtlasRegion> {
        if width == 0 || height == 0 || width > self.width || height > self.height {
            return None;
        }
        // Best-fit from released regions (smallest area that fits).
        let mut best: Option<usize> = None;
        let mut best_area = u64::MAX;
        for (index, region) in self.free.iter().enumerate() {
            if region.width >= width && region.height >= height {
                let area = u64::from(region.width) * u64::from(region.height);
                if area < best_area {
                    best_area = area;
                    best = Some(index);
                }
            }
        }
        if let Some(index) = best {
            let region = self.free.swap_remove(index);
            let allocated = AtlasRegion {
                x: region.x,
                y: region.y,
                width,
                height,
            };
            let rest_w = region.width - width;
            let rest_h = region.height - height;
            if rest_w > 0 {
                self.free.push(AtlasRegion {
                    x: region.x + width,
                    y: region.y,
                    width: rest_w,
                    height: region.height,
                });
            }
            if rest_h > 0 {
                self.free.push(AtlasRegion {
                    x: region.x,
                    y: region.y + height,
                    width,
                    height: rest_h,
                });
            }
            self.used_bytes = self.used_bytes.saturating_add(region_bytes(allocated));
            return Some(allocated);
        }
        // First existing shelf with room.
        let atlas_width = self.width;
        for shelf in &mut self.shelves {
            if shelf.height >= height && atlas_width.saturating_sub(shelf.x) >= width {
                let region = AtlasRegion {
                    x: shelf.x,
                    y: shelf.y,
                    width,
                    height,
                };
                shelf.x = shelf.x.saturating_add(width);
                self.used_bytes = self.used_bytes.saturating_add(region_bytes(region));
                return Some(region);
            }
        }
        // New shelf.
        let bottom = self.next_y.checked_add(height)?;
        if bottom > self.height {
            return None;
        }
        let region = AtlasRegion {
            x: 0,
            y: self.next_y,
            width,
            height,
        };
        self.shelves.push(Shelf {
            y: self.next_y,
            height,
            x: width,
        });
        self.next_y = bottom;
        self.used_bytes = self.used_bytes.saturating_add(region_bytes(region));
        Some(region)
    }

    fn release(&mut self, region: AtlasRegion) {
        if region.width == 0 || region.height == 0 {
            return;
        }
        self.used_bytes = self.used_bytes.saturating_sub(region_bytes(region));
        self.free.push(region);
    }
}

fn region_bytes(region: AtlasRegion) -> usize {
    (region.width as usize)
        .saturating_mul(region.height as usize)
        .saturating_mul(4)
}

/// One fixed-size RGBA8 atlas texture plus its allocator and handles.
struct Atlas {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    allocator: ShelfAllocator,
    entries: BTreeMap<u64, AtlasRegion>,
    next_handle: u64,
}

impl Atlas {
    fn new(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        size: u32,
        label: &str,
    ) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: size,
                height: size,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });
        Self {
            texture,
            bind_group,
            allocator: ShelfAllocator::new(size, size),
            entries: BTreeMap::new(),
            next_handle: 0,
        }
    }

    fn upload(
        &mut self,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<u64, PaintError> {
        if width == 0 || height == 0 {
            return Err(PaintError::Resource(
                "atlas upload has a zero dimension".to_string(),
            ));
        }
        if width > self.allocator.width || height > self.allocator.height {
            return Err(PaintError::Resource(format!(
                "atlas upload {width}x{height} exceeds {}x{}",
                self.allocator.width, self.allocator.height
            )));
        }
        let bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| PaintError::Resource("atlas upload size overflow".to_string()))?;
        if bytes != rgba.len() {
            return Err(PaintError::Resource(format!(
                "atlas upload buffer is {} bytes, expected {bytes}",
                rgba.len()
            )));
        }
        if self.entries.len() >= MAX_ATLAS_ENTRIES {
            return Err(PaintError::Resource(format!(
                "atlas entry budget exceeded: {MAX_ATLAS_ENTRIES}"
            )));
        }
        let capacity = self.allocator.capacity_bytes();
        let used = self.allocator.used_bytes();
        if used.saturating_add(bytes) > capacity {
            return Err(PaintError::Resource(format!(
                "atlas byte budget exceeded: {used} + {bytes} > {capacity}"
            )));
        }
        let Some(bytes_per_row) = width.checked_mul(4) else {
            return Err(PaintError::Resource("atlas row size overflow".to_string()));
        };
        let region = self.allocator.allocate(width, height).ok_or_else(|| {
            PaintError::Resource(format!("atlas is full for a {width}x{height} upload"))
        })?;
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: region.x,
                    y: region.y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bytes_per_row),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        let handle = self.next_handle;
        let Some(next) = self.next_handle.checked_add(1) else {
            self.allocator.release(region);
            return Err(PaintError::Resource(
                "atlas handle space exhausted".to_string(),
            ));
        };
        self.next_handle = next;
        self.entries.insert(handle, region);
        Ok(handle)
    }

    fn release(&mut self, handle: u64) {
        if let Some(region) = self.entries.remove(&handle) {
            self.allocator.release(region);
        }
    }

    fn region(&self, handle: u64) -> Option<AtlasRegion> {
        self.entries.get(&handle).copied()
    }
}

/// One rasterized glyph cached for text staging.
#[cfg(feature = "backend-cpu")]
#[derive(Clone, Copy, Debug)]
struct CachedGlyph {
    handle: Option<GlyphHandle>,
    xmin: i32,
    ymin: i32,
    width: u32,
    height: u32,
    advance_width: f32,
}

/// Draw kind of one contiguous instance segment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SegmentKind {
    Rect,
    Shadow,
    Border,
    Glyph,
    Image,
}

/// Effective scissor rectangle as `[x, y, width, height]`.
type ScissorRect = [u32; 4];

/// One contiguous run of instances drawn with one pipeline and one
/// effective scissor rectangle.
///
/// Segments key on the *clamped* scissor rather than the raw clip rect:
/// two different clips that clamp to the same surface rectangle are
/// visually identical and batch into one draw call.
#[derive(Clone, Copy, Debug)]
struct Segment {
    kind: SegmentKind,
    scissor: ScissorRect,
    start: usize,
    count: usize,
}

/// Finishes the pending segment, keeping only non-empty runs.
fn flush_segment(pending: &mut Option<Segment>, segments: &mut Vec<Segment>) {
    if let Some(segment) = pending.take() {
        if segment.count > 0 {
            segments.push(segment);
        }
    }
}

/// Starts or extends the pending segment for one new instance.
fn push_segment_instance(
    segments: &mut Vec<Segment>,
    pending: &mut Option<Segment>,
    kind: SegmentKind,
    scissor: ScissorRect,
    start: usize,
) {
    let same = pending
        .as_ref()
        .is_some_and(|segment| segment.kind == kind && segment.scissor == scissor);
    if !same {
        flush_segment(pending, segments);
        *pending = Some(Segment {
            kind,
            scissor,
            start,
            count: 0,
        });
    }
    if let Some(segment) = pending.as_mut() {
        segment.count += 1;
    }
}

/// Pipeline family used by one segment kind.
///
/// Glyph and image segments share the atlas pipeline; only their bind
/// group differs, so pipeline switches are skipped when alternating
/// between them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PipelineKind {
    Rect,
    Shadow,
    Border,
    Texture,
}

fn pipeline_kind(kind: SegmentKind) -> PipelineKind {
    match kind {
        SegmentKind::Rect => PipelineKind::Rect,
        SegmentKind::Shadow => PipelineKind::Shadow,
        SegmentKind::Border => PipelineKind::Border,
        SegmentKind::Glyph | SegmentKind::Image => PipelineKind::Texture,
    }
}

/// Atlas bind group selected by a textured segment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AtlasKind {
    Glyph,
    Image,
}

fn atlas_kind(kind: SegmentKind) -> Option<AtlasKind> {
    match kind {
        SegmentKind::Glyph => Some(AtlasKind::Glyph),
        SegmentKind::Image => Some(AtlasKind::Image),
        SegmentKind::Rect | SegmentKind::Shadow | SegmentKind::Border => None,
    }
}

/// Folds a clip stack into a single intersection rectangle.
///
/// Returns `None` for an empty stack (no clipping).
fn current_clip(stack: &[browser_core::Rect]) -> Option<browser_core::Rect> {
    let mut iter = stack.iter().copied();
    let first = iter.next()?;
    Some(iter.fold(first, |accumulated, rect| accumulated.intersect(&rect)))
}

/// Clamps `clip` to the surface, producing the render pass scissor.
///
/// `None` selects the full surface. A clip with any non-finite
/// coordinate selects an empty (zero-size) scissor, which draws
/// nothing. Coordinates are clamped to the surface; a fractional
/// origin truncates toward zero through the `u32` cast.
fn scissor_rect(clip: Option<browser_core::Rect>, surface_w: u32, surface_h: u32) -> ScissorRect {
    let Some(rect) = clip else {
        return [0, 0, surface_w, surface_h];
    };
    if !rect.x.is_finite()
        || !rect.y.is_finite()
        || !rect.width.is_finite()
        || !rect.height.is_finite()
    {
        return [0, 0, 0, 0];
    }
    let surface_wf = surface_w as f32;
    let surface_hf = surface_h as f32;
    let x0 = rect.x.clamp(0.0, surface_wf) as u32;
    let y0 = rect.y.clamp(0.0, surface_hf) as u32;
    let x1 = rect.right().clamp(0.0, surface_wf) as u32;
    let y1 = rect.bottom().clamp(0.0, surface_hf) as u32;
    [x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0)]
}

/// Applies an already clamped scissor rectangle to the render pass.
fn apply_scissor(pass: &mut wgpu::RenderPass<'_>, scissor: ScissorRect) {
    pass.set_scissor_rect(scissor[0], scissor[1], scissor[2], scissor[3]);
}

/// True for a positive, finite rectangle.
fn valid_rect(rect: &Rect) -> bool {
    !rect.is_empty()
        && rect.x.is_finite()
        && rect.y.is_finite()
        && rect.width.is_finite()
        && rect.height.is_finite()
}

/// Straight RGBA color as 0.0..=1.0 floats.
fn color_float(color: &browser_core::Color) -> [f32; 4] {
    [
        f32::from(color.r) / 255.0,
        f32::from(color.g) / 255.0,
        f32::from(color.b) / 255.0,
        f32::from(color.a) / 255.0,
    ]
}

/// Normalizes per-corner radii like CSS: clamp negatives, scale
/// overlapping pairs, then cap at half the smaller side. The shader
/// applies the same final cap.
fn normalize_radii(rect: &Rect, radii: [f32; 4]) -> [f32; 4] {
    let mut result = [0.0_f32; 4];
    for (slot, value) in result.iter_mut().zip(radii) {
        *slot = if value.is_finite() {
            value.max(0.0)
        } else {
            0.0
        };
    }
    let pair_limit = |a: f32, b: f32, side: f32| -> f32 {
        let sum = a + b;
        if sum > side && sum > 0.0 {
            side / sum
        } else {
            1.0
        }
    };
    let factor = pair_limit(result[0], result[1], rect.width)
        .min(pair_limit(result[1], result[2], rect.height))
        .min(pair_limit(result[2], result[3], rect.width))
        .min(pair_limit(result[3], result[0], rect.height));
    let factor = if factor.is_finite() { factor } else { 0.0 };
    let max_radius = rect.width.min(rect.height) * 0.5;
    for value in &mut result {
        *value = (*value * factor).min(max_radius);
    }
    result
}

/// Normalized UV rectangle for an atlas region.
fn uv_rect(region: AtlasRegion, atlas_size: u32) -> [f32; 4] {
    let size = atlas_size as f32;
    [
        region.x as f32 / size,
        region.y as f32 / size,
        (region.x + region.width) as f32 / size,
        (region.y + region.height) as f32 / size,
    ]
}

/// Creates one render pipeline with the shared primitive/blend state.
#[allow(clippy::too_many_arguments)]
fn create_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    label: &str,
    vertex_entry: &str,
    fragment_entry: &str,
    stride: u64,
    attributes: &[wgpu::VertexAttribute],
    format: wgpu::TextureFormat,
    premultiplied: wgpu::BlendComponent,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some(vertex_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: stride,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes,
            })],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleStrip,
            strip_index_format: None,
            front_face: wgpu::FrontFace::Ccw,
            cull_mode: None,
            unclipped_depth: false,
            polygon_mode: wgpu::PolygonMode::Fill,
            conservative: false,
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fragment_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState {
                    color: premultiplied,
                    alpha: premultiplied,
                }),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

/// Power-of-two instance capacity for `needed` instances.
///
/// Returns the current capacity unchanged when it already covers the
/// request (buffers never shrink), and `None` only when rounding
/// overflows `usize`.
fn instance_capacity(current: usize, needed: usize) -> Option<usize> {
    if needed == 0 || current >= needed {
        return Some(current);
    }
    needed.checked_next_power_of_two()
}

/// Grows `buffer` to a power-of-two instance capacity when needed.
fn ensure_buffer(
    device: &wgpu::Device,
    buffer: &mut Option<wgpu::Buffer>,
    capacity: &mut usize,
    needed: usize,
    stride: u64,
    label: &str,
) -> Result<(), PaintError> {
    let Some(rounded) = instance_capacity(*capacity, needed) else {
        return Err(PaintError::Resource(format!("{label} capacity overflow")));
    };
    if rounded == *capacity {
        return Ok(());
    }
    let byte_size = u64::try_from(rounded)
        .ok()
        .and_then(|instances| instances.checked_mul(stride))
        .ok_or_else(|| PaintError::Resource(format!("{label} byte size overflow")))?;
    *buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: byte_size,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    }));
    *capacity = rounded;
    Ok(())
}

/// Upload bookkeeping for one instance buffer.
///
/// A frame whose instance payload is byte-identical to the previous
/// upload (for example when only the scissor/viewport changed) skips
/// `write_buffer` entirely. Capacity changes invalidate the state
/// because the destination buffer was recreated.
#[derive(Clone, Copy, Debug, Default)]
struct UploadState {
    digest: u64,
    len: usize,
    valid: bool,
}

impl UploadState {
    fn needs_upload(&self, digest: u64, len: usize) -> bool {
        !self.valid || self.len != len || self.digest != digest
    }

    fn record(&mut self, digest: u64, len: usize) {
        self.digest = digest;
        self.len = len;
        self.valid = true;
    }

    fn invalidate(&mut self) {
        self.valid = false;
    }
}

/// Deterministic FNV-1a digest over an instance slice.
fn instance_digest<T: bytemuck::Pod>(items: &[T]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for &byte in bytemuck::cast_slice::<T, u8>(items) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Uploads `items` only when their digest or length changed.
fn upload_if_changed<T: bytemuck::Pod>(
    queue: &wgpu::Queue,
    buffer: Option<&wgpu::Buffer>,
    state: &mut UploadState,
    items: &[T],
) {
    if items.is_empty() {
        return;
    }
    let digest = instance_digest(items);
    if !state.needs_upload(digest, items.len()) {
        return;
    }
    let Some(buffer) = buffer else {
        return;
    };
    queue.write_buffer(buffer, 0, bytemuck::cast_slice(items));
    state.record(digest, items.len());
}

/// Per-frame staging vectors kept between frames.
///
/// `begin` clears the lengths but keeps the heap capacity, so steady
/// frames reuse the same allocations instead of growing new ones.
#[derive(Default)]
struct FrameScratch {
    quads: Vec<QuadInstance>,
    borders: Vec<BorderInstance>,
    textures: Vec<TextureInstance>,
    segments: Vec<Segment>,
    clip_stack: Vec<Rect>,
    pending: Option<Segment>,
}

impl FrameScratch {
    fn begin(&mut self) {
        self.quads.clear();
        self.borders.clear();
        self.textures.clear();
        self.segments.clear();
        self.clip_stack.clear();
        self.pending = None;
    }
}

/// `wgpu` renderer presenting to a surface.
pub struct GpuRenderer {
    surface: wgpu::Surface<'static>,
    _instance: wgpu::Instance,
    _device: wgpu::Device,
    _queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    rect_pipeline: wgpu::RenderPipeline,
    shadow_pipeline: wgpu::RenderPipeline,
    border_pipeline: wgpu::RenderPipeline,
    texture_pipeline: wgpu::RenderPipeline,
    globals_buffer: wgpu::Buffer,
    globals_bind_group: wgpu::BindGroup,
    quads_buffer: Option<wgpu::Buffer>,
    quads_capacity: usize,
    borders_buffer: Option<wgpu::Buffer>,
    borders_capacity: usize,
    textures_buffer: Option<wgpu::Buffer>,
    textures_capacity: usize,
    quads_upload: UploadState,
    borders_upload: UploadState,
    textures_upload: UploadState,
    scratch: FrameScratch,
    glyph_atlas: Atlas,
    image_atlas: Atlas,
    images: BTreeMap<ResourceId, ImageHandle>,
    #[cfg(feature = "backend-cpu")]
    font: Option<fontdue::Font>,
    #[cfg(feature = "backend-cpu")]
    glyph_cache: BTreeMap<(u32, u32), CachedGlyph>,
    width: u32,
    height: u32,
    scroll_offset: [f32; 2],
}

impl GpuRenderer {
    /// Creates a renderer for `surface` at `width` x `height`.
    ///
    /// `instance` must be the instance that created `surface` (adapter
    /// and surface pairing is instance-bound in `wgpu`). The instance
    /// is kept alive for the renderer's lifetime. Backends are chosen
    /// by the caller when creating `instance` (`Backends::PRIMARY` is
    /// the intended configuration).
    ///
    /// # Errors
    ///
    /// Returns [`PaintError::InvalidSize`] for a zero dimension and
    /// [`PaintError::Initialization`] when no suitable adapter/device
    /// is available or the surface reports no usable format.
    pub async fn new(
        instance: &wgpu::Instance,
        surface: wgpu::Surface<'static>,
        width: u32,
        height: u32,
        high_perf: bool,
    ) -> Result<Self, PaintError> {
        Self::new_with_config(
            instance,
            surface,
            width,
            height,
            GpuConfig {
                high_perf,
                transparent_surface: true,
            },
        )
        .await
    }

    /// Creates a renderer for `surface` at `width` x `height` with an
    /// explicit [`GpuConfig`].
    ///
    /// `config.transparent_surface` selects the preferred composite
    /// alpha chain: premultiplied modes first when true, `Auto` first
    /// when false. `config.high_perf` selects the adapter power
    /// preference (`LowPower` stays the default).
    ///
    /// # Errors
    ///
    /// Returns [`PaintError::InvalidSize`] for a zero dimension and
    /// [`PaintError::Initialization`] when no suitable adapter/device
    /// is available or the surface reports no usable format.
    pub async fn new_with_config(
        instance: &wgpu::Instance,
        surface: wgpu::Surface<'static>,
        width: u32,
        height: u32,
        config: GpuConfig,
    ) -> Result<Self, PaintError> {
        if width == 0 || height == 0 {
            return Err(PaintError::InvalidSize { width, height });
        }

        let power_preference = if config.high_perf {
            wgpu::PowerPreference::HighPerformance
        } else {
            wgpu::PowerPreference::LowPower
        };
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference,
                force_fallback_adapter: false,
                compatible_surface: Some(&surface),
                apply_limit_buckets: false,
            })
            .await
            .map_err(|e| PaintError::Initialization(format!("failed to request adapter: {e}")))?;

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: None,
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                ..Default::default()
            })
            .await
            .map_err(|e| PaintError::Initialization(format!("failed to request device: {e}")))?;

        let caps = surface.get_capabilities(&adapter);
        let Some(surface_format) = caps.formats.first().copied() else {
            return Err(PaintError::Initialization(
                "surface capabilities contain no formats".to_string(),
            ));
        };

        let mut alpha_mode = wgpu::CompositeAlphaMode::Auto;
        let preferred_alpha_modes: [wgpu::CompositeAlphaMode; 3] = if config.transparent_surface {
            [
                wgpu::CompositeAlphaMode::PreMultiplied,
                wgpu::CompositeAlphaMode::PostMultiplied,
                wgpu::CompositeAlphaMode::Auto,
            ]
        } else {
            [
                wgpu::CompositeAlphaMode::Auto,
                wgpu::CompositeAlphaMode::PreMultiplied,
                wgpu::CompositeAlphaMode::PostMultiplied,
            ]
        };
        for preferred in preferred_alpha_modes {
            if caps.alpha_modes.contains(&preferred) {
                alpha_mode = preferred;
                break;
            }
        }

        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::AutoVsync) {
            wgpu::PresentMode::AutoVsync
        } else {
            wgpu::PresentMode::Fifo
        };

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width,
            height,
            present_mode,
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: Vec::new(),
        };
        surface.configure(&device, &surface_config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("browser-paint shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });

        // Premultiplied blending: src * 1 + dst * (1 - src_alpha),
        // for both colour and alpha.
        let premultiplied = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        };

        let quad_attributes = [
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 0,
                shader_location: 0,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 16,
                shader_location: 1,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 32,
                shader_location: 2,
            },
        ];
        let border_attributes = [
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 0,
                shader_location: 0,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 16,
                shader_location: 1,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 32,
                shader_location: 2,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 48,
                shader_location: 3,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 64,
                shader_location: 4,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 80,
                shader_location: 5,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 96,
                shader_location: 6,
            },
        ];
        let texture_attributes = [
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 0,
                shader_location: 0,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 16,
                shader_location: 1,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 32,
                shader_location: 2,
            },
        ];

        // Explicit shared layouts: pipelines created with
        // `layout: None` each get a private auto layout, and a bind
        // group built for one is rejected by the others at draw time.
        let globals_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("browser-paint globals layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let atlas_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("browser-paint atlas layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let quad_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("browser-paint quad layout"),
            immediate_size: 0,
            bind_group_layouts: &[Some(&globals_layout)],
        });
        let texture_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("browser-paint texture layout"),
            immediate_size: 0,
            bind_group_layouts: &[Some(&globals_layout), Some(&atlas_layout)],
        });

        let rect_pipeline = create_pipeline(
            &device,
            &shader,
            &quad_layout,
            "browser-paint rounded-rect pipeline",
            "vs_main",
            "fs_main",
            QUAD_STRIDE,
            &quad_attributes,
            surface_format,
            premultiplied,
        );
        let shadow_pipeline = create_pipeline(
            &device,
            &shader,
            &quad_layout,
            "browser-paint box-shadow pipeline",
            "vs_shadow",
            "fs_shadow",
            QUAD_STRIDE,
            &quad_attributes,
            surface_format,
            premultiplied,
        );
        let border_pipeline = create_pipeline(
            &device,
            &shader,
            &quad_layout,
            "browser-paint border pipeline",
            "vs_border",
            "fs_border",
            BORDER_STRIDE,
            &border_attributes,
            surface_format,
            premultiplied,
        );
        let texture_pipeline = create_pipeline(
            &device,
            &shader,
            &texture_layout,
            "browser-paint atlas pipeline",
            "vs_texture",
            "fs_texture",
            TEXTURE_STRIDE,
            &texture_attributes,
            surface_format,
            premultiplied,
        );

        let globals_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("browser-paint globals"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        // Viewport size only changes on resize, so it is uploaded here
        // and in `resize` instead of every frame.
        let globals = Globals {
            viewport_size: [width as f32, height as f32],
            scroll_offset: [0.0, 0.0],
        };
        queue.write_buffer(&globals_buffer, 0, bytemuck::cast_slice(&[globals]));

        let globals_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("browser-paint globals bind group"),
            layout: &globals_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &globals_buffer,
                    offset: 0,
                    size: None,
                }),
            }],
        });

        if GLYPH_ATLAS_BYTES.saturating_add(IMAGE_ATLAS_BYTES) > ATLAS_BUDGET_BYTES {
            return Err(PaintError::Resource(format!(
                "atlas budget {} exceeds configured {ATLAS_BUDGET_BYTES}",
                GLYPH_ATLAS_BYTES.saturating_add(IMAGE_ATLAS_BYTES)
            )));
        }

        // Nearest sampling keeps glyph coverage and image texels exact
        // (matching the CPU backend's nearest-neighbor image path).
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("browser-paint atlas sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let glyph_atlas = Atlas::new(
            &device,
            &atlas_layout,
            &sampler,
            GLYPH_ATLAS_SIZE,
            "browser-paint glyph atlas",
        );
        let image_atlas = Atlas::new(
            &device,
            &atlas_layout,
            &sampler,
            IMAGE_ATLAS_SIZE,
            "browser-paint image atlas",
        );

        Ok(Self {
            _instance: instance.clone(),
            surface,
            _device: device,
            _queue: queue,
            config: surface_config,
            rect_pipeline,
            shadow_pipeline,
            border_pipeline,
            texture_pipeline,
            globals_buffer,
            globals_bind_group,
            quads_buffer: None,
            quads_capacity: 0,
            borders_buffer: None,
            borders_capacity: 0,
            textures_buffer: None,
            textures_capacity: 0,
            quads_upload: UploadState::default(),
            borders_upload: UploadState::default(),
            textures_upload: UploadState::default(),
            scratch: FrameScratch::default(),
            glyph_atlas,
            image_atlas,
            images: BTreeMap::new(),
            #[cfg(feature = "backend-cpu")]
            font: None,
            #[cfg(feature = "backend-cpu")]
            glyph_cache: BTreeMap::new(),
            width,
            height,
            scroll_offset: [0.0, 0.0],
        })
    }

    /// Renderer surface width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Renderer surface height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Sets the content scroll offset applied in the vertex shader.
    ///
    /// Positive values move content left/up, matching a scroll position.
    /// Because the offset lives in the globals uniform, a scroll-only frame
    /// skips instance-buffer uploads entirely. Non-finite values are
    /// ignored, and an unchanged offset is a no-op.
    pub fn set_scroll_offset(&mut self, x: f32, y: f32) {
        if !x.is_finite() || !y.is_finite() || self.scroll_offset == [x, y] {
            return;
        }
        self.scroll_offset = [x, y];
        self.upload_globals();
    }

    /// Current content scroll offset.
    #[must_use]
    pub fn scroll_offset(&self) -> [f32; 2] {
        self.scroll_offset
    }

    /// Uploads the small viewport/scroll uniform.
    fn upload_globals(&self) {
        let globals = Globals {
            viewport_size: [self.width as f32, self.height as f32],
            scroll_offset: self.scroll_offset,
        };
        self._queue
            .write_buffer(&self.globals_buffer, 0, bytemuck::cast_slice(&[globals]));
    }

    /// Resizes the surface configuration.
    ///
    /// A zero dimension or an unchanged size leaves state untouched and
    /// returns [`FrameStatus::Skipped`]; otherwise the surface is
    /// reconfigured and [`FrameStatus::Reconfigured`] is returned.
    pub fn resize(&mut self, width: u32, height: u32) -> FrameStatus {
        if width == 0 || height == 0 || (width == self.width && height == self.height) {
            return FrameStatus::Skipped;
        }
        self.width = width;
        self.height = height;
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self._device, &self.config);
        self.upload_globals();
        FrameStatus::Reconfigured
    }

    /// Uploads an image into the image atlas and binds it to `resource`
    /// for later `Image` commands.
    ///
    /// # Errors
    ///
    /// Returns [`PaintError::Resource`] when the image is invalid or
    /// does not fit the fixed atlas budget.
    pub fn register_image(
        &mut self,
        resource: ResourceId,
        image: DecodedImage,
    ) -> Result<(), PaintError> {
        let handle = self.upload_image(&image)?;
        self.images.insert(resource, handle);
        Ok(())
    }

    /// Releases the atlas texture bound to `resource`, if any.
    pub fn unregister_image(&mut self, resource: ResourceId) {
        if let Some(handle) = self.images.remove(&resource) {
            self.release_image(handle);
        }
    }

    /// Whether `resource` already has an atlas texture bound.
    #[must_use]
    pub fn has_image(&self, resource: ResourceId) -> bool {
        self.images.contains_key(&resource)
    }

    /// Number of image resources bound for drawing.
    #[must_use]
    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    /// Installs the font used for GPU text staging.
    #[cfg(feature = "backend-cpu")]
    pub fn set_font(&mut self, font: fontdue::Font) {
        self.font = Some(font);
    }

    /// Loads the first readable system font from the shared candidate
    /// list. Returns false and keeps any existing font when none works.
    #[cfg(feature = "backend-cpu")]
    #[must_use]
    pub fn load_system_font(&mut self) -> bool {
        for path in crate::cpu::FONT_CANDIDATES {
            let Ok(bytes) = std::fs::read(path) else {
                continue;
            };
            if let Ok(font) = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()) {
                self.font = Some(font);
                return true;
            }
        }
        false
    }

    /// Rasterizes one text run into glyph atlas quads.
    #[cfg(feature = "backend-cpu")]
    #[allow(clippy::too_many_arguments)]
    fn stage_text_run(
        &mut self,
        x: f32,
        y: f32,
        text: &str,
        color: &browser_core::Color,
        font_size: f32,
        scissor: ScissorRect,
        textures: &mut Vec<TextureInstance>,
        max_textures: usize,
        segments: &mut Vec<Segment>,
        pending: &mut Option<Segment>,
    ) {
        if !x.is_finite() || !y.is_finite() || !font_size.is_finite() || font_size <= 0.0 {
            return;
        }
        let font_size = font_size.min(MAX_GPU_FONT_SIZE);
        let color = color_float(color);
        let Self {
            font,
            glyph_atlas,
            glyph_cache,
            _queue,
            ..
        } = self;
        let Some(font) = font.as_ref() else {
            return;
        };
        let mut cursor_x = x;
        let mut baseline_y = y;
        for character in text.chars() {
            if character == '\n' {
                cursor_x = x;
                baseline_y += font_size * 1.25;
                continue;
            }
            if character == '\r' {
                continue;
            }
            let key = (character as u32, font_size.to_bits());
            let cached = if let Some(entry) = glyph_cache.get(&key) {
                Some(*entry)
            } else {
                let (metrics, coverage) = font.rasterize(character, font_size);
                let width = u32::try_from(metrics.width).unwrap_or(0);
                let height = u32::try_from(metrics.height).unwrap_or(0);
                let handle = if width == 0 || height == 0 {
                    None
                } else {
                    let mut rgba = Vec::with_capacity(coverage.len().saturating_mul(4));
                    for value in &coverage {
                        rgba.extend_from_slice(&[255, 255, 255, *value]);
                    }
                    let bitmap = GlyphBitmap {
                        width,
                        height,
                        rgba,
                    };
                    match glyph_atlas.upload(&*_queue, width, height, &bitmap.rgba) {
                        Ok(handle) => Some(GlyphHandle::new(handle)),
                        Err(_) => None,
                    }
                };
                let entry = CachedGlyph {
                    handle,
                    xmin: metrics.xmin,
                    ymin: metrics.ymin,
                    width,
                    height,
                    advance_width: metrics.advance_width,
                };
                if glyph_cache.len() < MAX_GLYPH_CACHE_ENTRIES {
                    glyph_cache.insert(key, entry);
                }
                Some(entry)
            };
            let Some(entry) = cached else {
                continue;
            };
            if let Some(handle) = entry.handle {
                if let Some(region) = glyph_atlas.region(handle.get()) {
                    if textures.len() >= max_textures {
                        return;
                    }
                    let left = (cursor_x + entry.xmin as f32).round();
                    let top = (baseline_y - entry.ymin as f32 - entry.height as f32).round();
                    let start = textures.len();
                    textures.push(TextureInstance {
                        rect: [left, top, entry.width as f32, entry.height as f32],
                        uv: uv_rect(region, GLYPH_ATLAS_SIZE),
                        color,
                    });
                    push_segment_instance(segments, pending, SegmentKind::Glyph, scissor, start);
                }
            }
            if entry.advance_width.is_finite() {
                cursor_x += entry.advance_width;
            }
        }
    }

    /// Renders `list` to the surface.
    ///
    /// # Errors
    ///
    /// Returns [`PaintError::Rendering`] when the surface reports a
    /// validation error, and [`PaintError::Resource`] when instance data
    /// exceeds the fixed GPU budget. Transient surface states are
    /// reported through [`FrameStatus`] instead: timeout/occluded frames
    /// are [`FrameStatus::Skipped`], and lost/outdated surfaces are
    /// reconfigured and reported as [`FrameStatus::Reconfigured`]
    /// without drawing that frame.
    // Wildcard arm kept deliberately: `DisplayCommand` is
    // `#[non_exhaustive]`, so future variants land in `_`.
    #[allow(unreachable_patterns)]
    pub fn render(&mut self, list: &DisplayList) -> Result<FrameStatus, PaintError> {
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.begin();
        let result = self.render_frame(list, &mut scratch);
        self.scratch = scratch;
        result
    }

    /// Draws one frame using caller-owned staging vectors.
    #[allow(unreachable_patterns)]
    fn render_frame(
        &mut self,
        list: &DisplayList,
        scratch: &mut FrameScratch,
    ) -> Result<FrameStatus, PaintError> {
        if self.width == 0 || self.height == 0 {
            return Ok(FrameStatus::Skipped);
        }

        // wgpu 31 returns CurrentSurfaceTexture from get_current_texture
        // (there is no Result/SurfaceError pair in this version).
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame)
            | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(FrameStatus::Skipped);
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self._device, &self.config);
                return Ok(FrameStatus::Reconfigured);
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err(PaintError::Rendering(
                    "surface texture validation error".to_string(),
                ));
            }
        };

        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        // Build all instance lists and clip segments first, so one buffer
        // upload per list and per-segment slices stay consistent within
        // the single submit below. The vectors are reused across frames.
        for command in list.commands() {
            if staged_instance_bytes(scratch) >= MAX_INSTANCE_BYTES {
                return Ok(FrameStatus::Skipped);
            }
            let clip = current_clip(&scratch.clip_stack);
            let scissor = scissor_rect(clip, self.width, self.height);
            match command {
                DisplayCommand::RoundedRect {
                    rect,
                    radius,
                    color,
                } => {
                    if !valid_rect(rect) || !radius.is_finite() {
                        continue;
                    }
                    let start = scratch.quads.len();
                    scratch.quads.push(QuadInstance {
                        rect: [rect.x, rect.y, rect.width, rect.height],
                        radii: normalize_radii(rect, [*radius; 4]),
                        color: color_float(color),
                    });
                    push_segment_instance(
                        &mut scratch.segments,
                        &mut scratch.pending,
                        SegmentKind::Rect,
                        scissor,
                        start,
                    );
                }
                DisplayCommand::RoundedRectRadii { rect, radii, color } => {
                    if !valid_rect(rect) {
                        continue;
                    }
                    let start = scratch.quads.len();
                    scratch.quads.push(QuadInstance {
                        rect: [rect.x, rect.y, rect.width, rect.height],
                        radii: normalize_radii(rect, *radii),
                        color: color_float(color),
                    });
                    push_segment_instance(
                        &mut scratch.segments,
                        &mut scratch.pending,
                        SegmentKind::Rect,
                        scissor,
                        start,
                    );
                }
                DisplayCommand::BorderSides {
                    rect,
                    widths,
                    colors,
                    radii,
                } => {
                    if !valid_rect(rect)
                        || widths.iter().any(|w| !w.is_finite() || *w < 0.0)
                        || radii.iter().any(|r| !r.is_finite())
                        || widths.iter().all(|w| *w <= 0.0)
                    {
                        continue;
                    }
                    let start = scratch.borders.len();
                    scratch.borders.push(BorderInstance {
                        rect: [rect.x, rect.y, rect.width, rect.height],
                        widths: *widths,
                        radii: normalize_radii(rect, *radii),
                        colors: (*colors).map(|color| color_float(&color)),
                    });
                    push_segment_instance(
                        &mut scratch.segments,
                        &mut scratch.pending,
                        SegmentKind::Border,
                        scissor,
                        start,
                    );
                }
                DisplayCommand::BoxShadow {
                    rect,
                    radius,
                    blur,
                    color,
                } => {
                    if !valid_rect(rect) || !radius.is_finite() || !blur.is_finite() || *blur < 0.0
                    {
                        continue;
                    }
                    let start = scratch.quads.len();
                    scratch.quads.push(QuadInstance {
                        rect: [rect.x, rect.y, rect.width, rect.height],
                        radii: [*radius, (*blur).min(512.0), 0.0, 0.0],
                        color: color_float(color),
                    });
                    push_segment_instance(
                        &mut scratch.segments,
                        &mut scratch.pending,
                        SegmentKind::Shadow,
                        scissor,
                        start,
                    );
                }
                DisplayCommand::TextRun {
                    x,
                    y,
                    text,
                    color,
                    font_size,
                } => {
                    #[cfg(feature = "backend-cpu")]
                    {
                        let remaining =
                            MAX_INSTANCE_BYTES.saturating_sub(staged_instance_bytes(scratch));
                        self.stage_text_run(
                            *x,
                            *y,
                            text,
                            color,
                            *font_size,
                            scissor,
                            &mut scratch.textures,
                            remaining / TEXTURE_STRIDE as usize,
                            &mut scratch.segments,
                            &mut scratch.pending,
                        );
                    }
                    #[cfg(not(feature = "backend-cpu"))]
                    {
                        let _ = (x, y, text, color, font_size, clip);
                    }
                }
                DisplayCommand::Image {
                    dest,
                    resource,
                    opacity,
                } => {
                    if !valid_rect(dest) || !opacity.is_finite() {
                        continue;
                    }
                    let opacity = (*opacity).clamp(0.0, 1.0);
                    if opacity <= 0.0 {
                        continue;
                    }
                    let Some(handle) = self.images.get(resource).copied() else {
                        continue;
                    };
                    let Some(region) = self.image_atlas.region(handle.get()) else {
                        continue;
                    };
                    let start = scratch.textures.len();
                    scratch.textures.push(TextureInstance {
                        rect: [dest.x, dest.y, dest.width, dest.height],
                        uv: uv_rect(region, IMAGE_ATLAS_SIZE),
                        color: [1.0, 1.0, 1.0, opacity],
                    });
                    push_segment_instance(
                        &mut scratch.segments,
                        &mut scratch.pending,
                        SegmentKind::Image,
                        scissor,
                        start,
                    );
                }
                DisplayCommand::PushClip { rect } => {
                    // No segment flush: the next instance records the new
                    // effective scissor, and segments merge when it did
                    // not actually change.
                    scratch.clip_stack.push(*rect);
                }
                DisplayCommand::PopClip => {
                    scratch.clip_stack.pop();
                }
                _ => {}
            }
        }
        flush_segment(&mut scratch.pending, &mut scratch.segments);

        let vertex_bytes = staged_instance_bytes(scratch);
        if vertex_bytes > MAX_INSTANCE_BYTES {
            // Page-controlled content must not turn a GPU budget miss into
            // a fatal browser exit.
            return Ok(FrameStatus::Skipped);
        }

        let mut encoder = self
            ._device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("browser-paint command encoder"),
            });

        let previous = self.quads_capacity;
        ensure_buffer(
            &self._device,
            &mut self.quads_buffer,
            &mut self.quads_capacity,
            scratch.quads.len(),
            QUAD_STRIDE,
            "browser-paint quad instances",
        )?;
        if self.quads_capacity != previous {
            self.quads_upload.invalidate();
        }
        let previous = self.borders_capacity;
        ensure_buffer(
            &self._device,
            &mut self.borders_buffer,
            &mut self.borders_capacity,
            scratch.borders.len(),
            BORDER_STRIDE,
            "browser-paint border instances",
        )?;
        if self.borders_capacity != previous {
            self.borders_upload.invalidate();
        }
        let previous = self.textures_capacity;
        ensure_buffer(
            &self._device,
            &mut self.textures_buffer,
            &mut self.textures_capacity,
            scratch.textures.len(),
            TEXTURE_STRIDE,
            "browser-paint texture instances",
        )?;
        if self.textures_capacity != previous {
            self.textures_upload.invalidate();
        }
        upload_if_changed(
            &self._queue,
            self.quads_buffer.as_ref(),
            &mut self.quads_upload,
            &scratch.quads,
        );
        upload_if_changed(
            &self._queue,
            self.borders_buffer.as_ref(),
            &mut self.borders_upload,
            &scratch.borders,
        );
        upload_if_changed(
            &self._queue,
            self.textures_buffer.as_ref(),
            &mut self.textures_upload,
            &scratch.textures,
        );

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("browser-paint render pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        // Opaque white canvas (browser default); chrome
                        // and page commands paint over it.
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 1.0,
                            g: 1.0,
                            b: 1.0,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                ..Default::default()
            });

            pass.set_bind_group(0, &self.globals_bind_group, &[]);
            let mut bound_pipeline: Option<PipelineKind> = None;
            let mut bound_atlas: Option<AtlasKind> = None;
            let mut bound_scissor: Option<ScissorRect> = None;
            for segment in &scratch.segments {
                if bound_scissor != Some(segment.scissor) {
                    apply_scissor(&mut pass, segment.scissor);
                    bound_scissor = Some(segment.scissor);
                }
                let pipeline = pipeline_kind(segment.kind);
                if bound_pipeline != Some(pipeline) {
                    match pipeline {
                        PipelineKind::Rect => pass.set_pipeline(&self.rect_pipeline),
                        PipelineKind::Shadow => pass.set_pipeline(&self.shadow_pipeline),
                        PipelineKind::Border => pass.set_pipeline(&self.border_pipeline),
                        PipelineKind::Texture => pass.set_pipeline(&self.texture_pipeline),
                    }
                    bound_pipeline = Some(pipeline);
                    // A pipeline change may invalidate the atlas binding.
                    bound_atlas = None;
                }
                if let Some(atlas) = atlas_kind(segment.kind) {
                    if bound_atlas != Some(atlas) {
                        match atlas {
                            AtlasKind::Glyph => {
                                pass.set_bind_group(1, &self.glyph_atlas.bind_group, &[]);
                            }
                            AtlasKind::Image => {
                                pass.set_bind_group(1, &self.image_atlas.bind_group, &[]);
                            }
                        }
                        bound_atlas = Some(atlas);
                    }
                }
                let Ok(count) = u32::try_from(segment.count) else {
                    continue;
                };
                match segment.kind {
                    SegmentKind::Rect | SegmentKind::Shadow => {
                        if let Some(buffer) = &self.quads_buffer {
                            let start = (segment.start as u64).saturating_mul(QUAD_STRIDE);
                            let end = ((segment.start + segment.count) as u64)
                                .saturating_mul(QUAD_STRIDE);
                            pass.set_vertex_buffer(0, buffer.slice(start..end));
                            pass.draw(0..4, 0..count);
                        }
                    }
                    SegmentKind::Border => {
                        if let Some(buffer) = &self.borders_buffer {
                            let start = (segment.start as u64).saturating_mul(BORDER_STRIDE);
                            let end = ((segment.start + segment.count) as u64)
                                .saturating_mul(BORDER_STRIDE);
                            pass.set_vertex_buffer(0, buffer.slice(start..end));
                            pass.draw(0..4, 0..count);
                        }
                    }
                    SegmentKind::Glyph | SegmentKind::Image => {
                        if let Some(buffer) = &self.textures_buffer {
                            let start = (segment.start as u64).saturating_mul(TEXTURE_STRIDE);
                            let end = ((segment.start + segment.count) as u64)
                                .saturating_mul(TEXTURE_STRIDE);
                            pass.set_vertex_buffer(0, buffer.slice(start..end));
                            pass.draw(0..4, 0..count);
                        }
                    }
                }
            }
        }

        self._queue.submit(std::iter::once(encoder.finish()));
        self._queue.present(frame);
        Ok(FrameStatus::Presented)
    }

    /// Creates a surface directly from raw display and window handles.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that:
    ///
    /// - `display` and `window` are valid handles for the platform
    ///   backends enabled on `instance`.
    /// - The underlying display and window remain valid until the
    ///   returned surface is dropped.
    /// - If a display handle was also supplied in the instance's
    ///   `InstanceDescriptor::display`, it is identical to `display`.
    ///
    /// # Errors
    ///
    /// Returns [`PaintError::Initialization`] when surface creation
    /// fails for the given handles.
    pub unsafe fn create_surface_from_raw(
        instance: &wgpu::Instance,
        display: raw_window_handle::RawDisplayHandle,
        window: raw_window_handle::RawWindowHandle,
    ) -> Result<wgpu::Surface<'static>, PaintError> {
        instance
            .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                raw_display_handle: Some(display),
                raw_window_handle: window,
            })
            .map_err(|e| PaintError::Initialization(format!("failed to create surface: {e}")))
    }
}

/// Byte size of `count` instances with `stride`, or None on overflow.
fn instance_bytes(count: usize, stride: u64) -> Option<usize> {
    usize::try_from(stride).ok()?.checked_mul(count)
}

fn staged_instance_bytes(scratch: &FrameScratch) -> usize {
    let quads = instance_bytes(scratch.quads.len(), QUAD_STRIDE).unwrap_or(usize::MAX);
    let borders = instance_bytes(scratch.borders.len(), BORDER_STRIDE).unwrap_or(usize::MAX);
    let textures = instance_bytes(scratch.textures.len(), TEXTURE_STRIDE).unwrap_or(usize::MAX);
    quads.saturating_add(borders).saturating_add(textures)
}

impl TextureRegistry for GpuRenderer {
    fn upload_image(&mut self, image: &DecodedImage) -> Result<ImageHandle, PaintError> {
        if image.width == 0 || image.height == 0 {
            return Err(PaintError::Resource(
                "image has a zero dimension".to_string(),
            ));
        }
        let wanted = (image.width as usize)
            .checked_mul(image.height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| PaintError::Resource("image size overflow".to_string()))?;
        if wanted != image.rgba.len() {
            return Err(PaintError::Resource(format!(
                "image buffer is {} bytes, expected {wanted}",
                image.rgba.len()
            )));
        }
        let queue = &self._queue;
        let handle = self
            .image_atlas
            .upload(queue, image.width, image.height, &image.rgba)?;
        Ok(ImageHandle::new(handle))
    }

    fn release_image(&mut self, handle: ImageHandle) {
        self.image_atlas.release(handle.get());
    }

    fn upload_glyph(&mut self, glyph: &GlyphBitmap) -> Result<GlyphHandle, PaintError> {
        if glyph.width == 0 || glyph.height == 0 {
            return Err(PaintError::Resource(
                "glyph has a zero dimension".to_string(),
            ));
        }
        let wanted = (glyph.width as usize)
            .checked_mul(glyph.height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| PaintError::Resource("glyph size overflow".to_string()))?;
        if wanted != glyph.rgba.len() {
            return Err(PaintError::Resource(format!(
                "glyph buffer is {} bytes, expected {wanted}",
                glyph.rgba.len()
            )));
        }
        let queue = &self._queue;
        let handle = self
            .glyph_atlas
            .upload(queue, glyph.width, glyph.height, &glyph.rgba)?;
        Ok(GlyphHandle::new(handle))
    }

    fn release_glyph(&mut self, handle: GlyphHandle) {
        self.glyph_atlas.release(handle.get());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniform_and_instance_sizes() {
        assert_eq!(core::mem::size_of::<Globals>(), 16);
        assert_eq!(core::mem::size_of::<QuadInstance>(), 48);
        assert_eq!(core::mem::size_of::<BorderInstance>(), 112);
        assert_eq!(core::mem::size_of::<TextureInstance>(), 48);
    }

    #[test]
    fn globals_layout_matches_shader_field_order() {
        let globals = Globals {
            viewport_size: [10.0, 20.0],
            scroll_offset: [3.0, 4.0],
        };
        let words: &[f32] = bytemuck::cast_slice(std::slice::from_ref(&globals));
        assert_eq!(words, [10.0, 20.0, 3.0, 4.0]);
    }

    #[test]
    fn atlas_allocator_is_bounded_and_reuses_regions() {
        let mut allocator = ShelfAllocator::new(16, 16);
        let first = allocator.allocate(8, 8);
        assert!(first.is_some());
        assert!(allocator.allocate(8, 8).is_some());
        assert!(allocator.allocate(8, 8).is_some());
        assert!(allocator.allocate(8, 8).is_some());
        assert!(allocator.allocate(1, 1).is_none());
        assert_eq!(allocator.used_bytes(), 4 * 8 * 8 * 4);
        assert!(allocator.allocate(17, 1).is_none());
        assert!(allocator.allocate(0, 1).is_none());
        if let Some(region) = first {
            allocator.release(region);
            assert_eq!(allocator.used_bytes(), 3 * 8 * 8 * 4);
            assert!(allocator.allocate(8, 8).is_some());
        }
    }

    #[test]
    fn normalize_radii_scales_overlapping_corners() {
        let rect = Rect::new(0.0, 0.0, 10.0, 10.0);
        let scaled = normalize_radii(&rect, [8.0; 4]);
        assert!(scaled.iter().all(|value| (*value - 5.0).abs() < 0.001));
        let single = normalize_radii(&rect, [4.0, 0.0, 0.0, 0.0]);
        assert_eq!(single, [4.0, 0.0, 0.0, 0.0]);
        let invalid = normalize_radii(&rect, [f32::NAN, -2.0, 1.0, 1.0]);
        assert_eq!(invalid[0], 0.0);
        assert_eq!(invalid[1], 0.0);
    }

    #[test]
    fn atlas_budget_covers_fixed_textures() {
        const _: () = assert!(GLYPH_ATLAS_BYTES + IMAGE_ATLAS_BYTES <= ATLAS_BUDGET_BYTES);
    }

    #[test]
    fn shader_declares_all_entry_points() {
        let source = include_str!("shader.wgsl");
        for entry in [
            "vs_main",
            "fs_main",
            "vs_shadow",
            "fs_shadow",
            "vs_border",
            "fs_border",
            "vs_texture",
            "fs_texture",
        ] {
            assert!(source.contains(entry), "missing shader entry {entry}");
        }
    }

    fn quad(marker: f32) -> QuadInstance {
        QuadInstance {
            rect: [marker, 0.0, 1.0, 1.0],
            radii: [0.0; 4],
            color: [0.0; 4],
        }
    }

    #[test]
    fn instance_capacity_grows_by_powers_of_two_only_when_needed() {
        assert_eq!(instance_capacity(0, 0), Some(0));
        assert_eq!(instance_capacity(0, 1), Some(1));
        assert_eq!(instance_capacity(8, 5), Some(8));
        assert_eq!(instance_capacity(8, 8), Some(8));
        assert_eq!(instance_capacity(8, 9), Some(16));
        assert_eq!(instance_capacity(16, 17), Some(32));
        assert_eq!(instance_capacity(1, usize::MAX), None);
    }

    #[test]
    fn frame_scratch_reuses_capacity_between_frames() {
        let mut scratch = FrameScratch::default();
        scratch.begin();
        for _ in 0..32 {
            scratch.quads.push(quad(1.0));
            scratch.borders.push(BorderInstance {
                rect: [0.0; 4],
                widths: [0.0; 4],
                radii: [0.0; 4],
                colors: [[0.0; 4]; 4],
            });
            scratch.textures.push(TextureInstance {
                rect: [0.0; 4],
                uv: [0.0; 4],
                color: [0.0; 4],
            });
            scratch.segments.push(Segment {
                kind: SegmentKind::Rect,
                scissor: [0, 0, 1, 1],
                start: 0,
                count: 1,
            });
            scratch.clip_stack.push(Rect::new(0.0, 0.0, 1.0, 1.0));
        }
        scratch.pending = Some(Segment {
            kind: SegmentKind::Rect,
            scissor: [0, 0, 1, 1],
            start: 0,
            count: 1,
        });
        let quad_capacity = scratch.quads.capacity();
        let border_capacity = scratch.borders.capacity();
        let texture_capacity = scratch.textures.capacity();
        let segment_capacity = scratch.segments.capacity();
        let clip_capacity = scratch.clip_stack.capacity();

        scratch.begin();
        assert!(scratch.quads.is_empty());
        assert!(scratch.borders.is_empty());
        assert!(scratch.textures.is_empty());
        assert!(scratch.segments.is_empty());
        assert!(scratch.clip_stack.is_empty());
        assert!(scratch.pending.is_none());

        for _ in 0..16 {
            scratch.quads.push(quad(2.0));
        }
        assert_eq!(scratch.quads.capacity(), quad_capacity);
        assert_eq!(scratch.borders.capacity(), border_capacity);
        assert_eq!(scratch.textures.capacity(), texture_capacity);
        assert_eq!(scratch.segments.capacity(), segment_capacity);
        assert_eq!(scratch.clip_stack.capacity(), clip_capacity);
    }

    #[test]
    fn segments_batch_by_effective_scissor() {
        let mut segments = Vec::new();
        let mut pending = None;
        let full = scissor_rect(None, 100, 100);
        let wide = scissor_rect(Some(Rect::new(0.0, 0.0, 200.0, 200.0)), 100, 100);
        assert_eq!(full, wide);

        // Different raw clips, same clamped scissor: one draw call.
        push_segment_instance(&mut segments, &mut pending, SegmentKind::Rect, full, 0);
        push_segment_instance(&mut segments, &mut pending, SegmentKind::Rect, wide, 1);
        flush_segment(&mut pending, &mut segments);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].count, 2);

        // A different pipeline, atlas bind group, or scissor splits.
        push_segment_instance(&mut segments, &mut pending, SegmentKind::Shadow, full, 0);
        push_segment_instance(&mut segments, &mut pending, SegmentKind::Glyph, full, 0);
        push_segment_instance(&mut segments, &mut pending, SegmentKind::Image, full, 1);
        push_segment_instance(
            &mut segments,
            &mut pending,
            SegmentKind::Glyph,
            [0, 0, 50, 50],
            2,
        );
        flush_segment(&mut pending, &mut segments);
        assert_eq!(segments.len(), 5);
    }

    #[test]
    fn scissor_rect_clamps_to_surface() {
        assert_eq!(scissor_rect(None, 10, 20), [0, 0, 10, 20]);
        assert_eq!(
            scissor_rect(Some(Rect::new(-5.0, -5.0, 20.0, 30.0)), 10, 20),
            [0, 0, 10, 20]
        );
        assert_eq!(
            scissor_rect(Some(Rect::new(f32::NAN, 0.0, 1.0, 1.0)), 10, 20),
            [0, 0, 0, 0]
        );
        assert_eq!(
            scissor_rect(Some(Rect::new(2.9, 3.9, 1.0, 1.0)), 10, 20),
            [2, 3, 1, 1]
        );
        assert_eq!(
            scissor_rect(Some(Rect::new(8.0, 8.0, 10.0, 10.0)), 10, 20),
            [8, 8, 2, 10]
        );
    }

    #[test]
    fn upload_state_skips_unchanged_payloads() {
        let first = [quad(1.0)];
        let second = [quad(2.0)];
        let first_digest = instance_digest(&first);
        assert_eq!(first_digest, instance_digest(&first));
        assert_ne!(first_digest, instance_digest(&second));

        let mut state = UploadState::default();
        assert!(state.needs_upload(first_digest, 1));
        state.record(first_digest, 1);
        assert!(!state.needs_upload(first_digest, 1));
        assert!(state.needs_upload(first_digest, 2));
        assert!(state.needs_upload(instance_digest(&second), 1));
        state.invalidate();
        assert!(state.needs_upload(first_digest, 1));
    }

    #[test]
    fn pipeline_and_atlas_mapping_batches_textured_kinds() {
        assert_eq!(pipeline_kind(SegmentKind::Glyph), PipelineKind::Texture);
        assert_eq!(pipeline_kind(SegmentKind::Image), PipelineKind::Texture);
        assert_eq!(atlas_kind(SegmentKind::Glyph), Some(AtlasKind::Glyph));
        assert_eq!(atlas_kind(SegmentKind::Image), Some(AtlasKind::Image));
        assert_eq!(atlas_kind(SegmentKind::Rect), None);
        assert_ne!(
            pipeline_kind(SegmentKind::Rect),
            pipeline_kind(SegmentKind::Shadow)
        );
    }
}
