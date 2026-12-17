//! `wgpu` GPU backend (Fase 0).
//!
//! Only `RoundedRect` commands draw, as instanced quads shaded by
//! `shader.wgsl`. `TextRun`, `Image`, and clip commands are Fase 0
//! no-ops in the GPU path: the pipeline has no text/image/clip support
//! yet, so clip commands are ignored rather than applied.

use crate::{DisplayCommand, DisplayList, FrameStatus, PaintError};

/// Uniform viewport data uploaded each frame (16 bytes).
///
/// Layout mirrors the `Globals` struct in `shader.wgsl`: two `vec2`
/// fields side by side. Alignment is 4 (`f32` arrays); `_padding`
/// rounds the block up to the 16 bytes the WGSL uniform layout and
/// the host struct agree on.
#[repr(C)]
#[derive(bytemuck::Pod, bytemuck::Zeroable, Clone, Copy, Debug)]
pub struct Globals {
    viewport_size: [f32; 2],
    _padding: [f32; 2],
}

/// One instanced rounded rectangle (48 bytes).
///
/// Offsets match the vertex attribute layout in `Self::new`:
/// `rect` at 0, `radii` at 16, `color` at 32. Alignment is 4
/// (`f32` arrays), with each 16-byte field starting at a 16-byte
/// offset, as the shader's `vec4` attributes expect.
#[repr(C)]
#[derive(bytemuck::Pod, bytemuck::Zeroable, Clone, Copy, Debug)]
pub struct QuadInstance {
    rect: [f32; 4],
    radii: [f32; 4],
    color: [f32; 4],
}

const _: [(); 16] = [(); core::mem::size_of::<Globals>()];
const _: [(); 48] = [(); core::mem::size_of::<QuadInstance>()];

/// `wgpu` renderer presenting rounded rectangles to a surface.
pub struct GpuRenderer {
    _instance: wgpu::Instance,
    surface: wgpu::Surface<'static>,
    _device: wgpu::Device,
    _queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    globals_buffer: wgpu::Buffer,
    globals_bind_group: wgpu::BindGroup,
    quads_buffer: Option<wgpu::Buffer>,
    quads_capacity: usize,
    width: u32,
    height: u32,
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
        if width == 0 || height == 0 {
            return Err(PaintError::InvalidSize { width, height });
        }

        let power_preference = if high_perf {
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
        for preferred in [
            wgpu::CompositeAlphaMode::PreMultiplied,
            wgpu::CompositeAlphaMode::PostMultiplied,
            wgpu::CompositeAlphaMode::Auto,
        ] {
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

        let config = wgpu::SurfaceConfiguration {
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
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("browser-paint rounded-rect shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });

        // Premultiplied blending: src * 1 + dst * (1 - src_alpha),
        // for both colour and alpha.
        let premultiplied = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        };

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("browser-paint rounded-rect pipeline"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: 48,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &[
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
                    ],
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
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: Some(wgpu::BlendState {
                        color: premultiplied,
                        alpha: premultiplied,
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        let globals_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("browser-paint globals"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let globals_layout = pipeline.get_bind_group_layout(0);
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

        Ok(Self {
            _instance: instance.clone(),
            surface,
            _device: device,
            _queue: queue,
            config,
            pipeline,
            globals_buffer,
            globals_bind_group,
            quads_buffer: None,
            quads_capacity: 0,
            width,
            height,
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
        FrameStatus::Reconfigured
    }

    /// Renders `list` to the surface.
    ///
    /// # Errors
    ///
    /// Returns [`PaintError::Rendering`] when the surface reports a
    /// validation error. Transient surface states are reported through
    /// [`FrameStatus`] instead: timeout/occluded frames are
    /// [`FrameStatus::Skipped`], and lost/outdated surfaces are
    /// reconfigured and reported as [`FrameStatus::Reconfigured`]
    /// without drawing that frame.
    // Wildcard arm kept deliberately: `DisplayCommand` is
    // `#[non_exhaustive]`, so future variants land in `_`.
    #[allow(unreachable_patterns, clippy::single_match)]
    pub fn render(&mut self, list: &DisplayList) -> Result<FrameStatus, PaintError> {
        if self.width == 0 || self.height == 0 {
            return Ok(FrameStatus::Skipped);
        }

        let mut instances: Vec<QuadInstance> = Vec::new();
        for command in list.commands() {
            match command {
                DisplayCommand::RoundedRect {
                    rect,
                    radius,
                    color,
                } => {
                    if rect.is_empty()
                        || !rect.x.is_finite()
                        || !rect.y.is_finite()
                        || !rect.width.is_finite()
                        || !rect.height.is_finite()
                        || !radius.is_finite()
                    {
                        continue;
                    }
                    instances.push(QuadInstance {
                        rect: [rect.x, rect.y, rect.width, rect.height],
                        radii: [*radius; 4],
                        color: [
                            f32::from(color.r) / 255.0,
                            f32::from(color.g) / 255.0,
                            f32::from(color.b) / 255.0,
                            f32::from(color.a) / 255.0,
                        ],
                    });
                }
                // Fase 0 no-ops: TextRun, Image, and clip commands are
                // ignored by the GPU path. The wildcard arm is required
                // because DisplayCommand is #[non_exhaustive].
                _ => {}
            }
        }

        let needed = instances.len().max(1).next_power_of_two();
        if self.quads_capacity < needed {
            let byte_size = (needed as u64).saturating_mul(48);
            let buffer = self._device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("browser-paint quad instances"),
                size: byte_size,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.quads_buffer = Some(buffer);
            self.quads_capacity = needed;
        }

        let globals = Globals {
            viewport_size: [self.width as f32, self.height as f32],
            _padding: [0.0, 0.0],
        };
        self._queue
            .write_buffer(&self.globals_buffer, 0, bytemuck::cast_slice(&[globals]));
        if !instances.is_empty() {
            if let Some(buffer) = &self.quads_buffer {
                self._queue
                    .write_buffer(buffer, 0, bytemuck::cast_slice(&instances));
            }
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

        let mut encoder = self
            ._device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("browser-paint command encoder"),
            });

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("browser-paint render pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.0,
                            g: 0.0,
                            b: 0.0,
                            a: 0.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                ..Default::default()
            });

            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.globals_bind_group, &[]);
            if !instances.is_empty() {
                if let Some(buffer) = &self.quads_buffer {
                    pass.set_vertex_buffer(0, buffer.slice(..));
                    pass.draw(0..4, 0..instances.len() as u32);
                }
            }
        }

        self._queue.submit(std::iter::once(encoder.finish()));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniform_and_instance_sizes() {
        assert_eq!(core::mem::size_of::<Globals>(), 16);
        assert_eq!(core::mem::size_of::<QuadInstance>(), 48);
    }
}
