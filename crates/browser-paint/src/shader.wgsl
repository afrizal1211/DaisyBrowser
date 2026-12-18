// browser-paint GPU shader: instanced rounded rectangles, borders,
// shadows, and atlas-textured quads.
//
// One module, several entry points:
//   vs_main / fs_main       rounded-rect fill with per-corner radii
//   vs_shadow / fs_shadow   box shadow (same 48-byte quad instance)
//   vs_border / fs_border   per-side border with corner radii
//   vs_texture / fs_texture glyph/image atlas quad
//
// Vertex buffer layouts (step mode Instance):
//   quad (48 bytes):
//     location 0: rect   vec4<f32>  xy = top-left px, zw = size px
//     location 1: radii  vec4<f32>  [top-left, top-right, bottom-right,
//                                  bottom-left] px, or [radius, blur,
//                                  0, 0] for shadows
//     location 2: color  vec4<f32>  straight RGBA, 0.0..=1.0
//   border (112 bytes):
//     location 0: rect    vec4<f32>
//     location 1: widths  vec4<f32>  [top, right, bottom, left]
//     location 2: radii   vec4<f32>
//     location 3..6: colors  [top, right, bottom, left]
//   texture (48 bytes):
//     location 0: rect   vec4<f32>
//     location 1: uv     vec4<f32>  min u, min v, max u, max v
//     location 2: color  vec4<f32>
//
// Uniform binding: group 0 binding 0 (16 bytes):
//   Globals { viewport_size: vec2<f32>, scroll_offset: vec2<f32> }
// Atlas bindings: group 1 binding 0 texture_2d<f32>, binding 1 sampler.
//
// Clip rectangles are enforced by the fixed-function scissor test in
// wgpu, not by these shaders, so PushClip/PopClip need no shader code.

struct Globals {
    viewport_size: vec2<f32>,
    scroll_offset: vec2<f32>,
};

@group(0) @binding(0) var<uniform> globals: Globals;
@group(1) @binding(0) var atlas_texture: texture_2d<f32>;
@group(1) @binding(1) var atlas_sampler: sampler;

fn corner_offset(vertex_index: u32) -> vec2<f32> {
    // TriangleStrip corners, vertex_index 0..4:
    // (0, 0), (1, 0), (0, 1), (1, 1).
    return vec2<f32>(
        f32(vertex_index & 1u),
        f32((vertex_index >> 1u) & 1u),
    );
}

fn to_ndc(pixel: vec2<f32>) -> vec4<f32> {
    // Map pixels to NDC: x right, y up, origin at the viewport centre.
    // The scroll offset is applied here so scrolling never touches the
    // instance buffers.
    let scrolled = pixel - globals.scroll_offset;
    let viewport = globals.viewport_size;
    let ndc = vec2<f32>(
        (scrolled.x / viewport.x) * 2.0 - 1.0,
        1.0 - (scrolled.y / viewport.y) * 2.0,
    );
    return vec4<f32>(ndc, 0.0, 1.0);
}

// Signed distance to a rounded box with per-corner radii (negative
// inside). Local y grows downward in pixel space, so local.y < 0 is
// the top edge pair; radii order is
// [top-left, top-right, bottom-right, bottom-left].
fn rounded_box_sdf(p: vec2<f32>, rect: vec4<f32>, radii: vec4<f32>) -> f32 {
    let half_size = rect.zw * 0.5;
    let center = rect.xy + half_size;
    let local = p - center;
    // Branchless corner selection: pick the left/right radius for each
    // row pair, then the top/bottom pair. Same mapping as the CSS order,
    // without per-fragment branching.
    let left = local.x < 0.0;
    let top = local.y < 0.0;
    let bottom_radius = select(radii.z, radii.w, left);
    let top_radius = select(radii.y, radii.x, left);
    var radius: f32 = select(bottom_radius, top_radius, top);
    radius = clamp(radius, 0.0, min(half_size.x, half_size.y));
    let q = abs(local) - half_size + vec2<f32>(radius);
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - radius;
}

// One-pixel anti-aliased coverage from a signed distance.
fn coverage_from_sd(sd: f32) -> f32 {
    let aa = max(fwidth(sd), 0.0001);
    return 1.0 - smoothstep(-aa, aa, sd);
}

// ---- rounded rectangle / shadow quads ----

struct QuadInput {
    @location(0) rect: vec4<f32>,
    @location(1) radii: vec4<f32>,
    @location(2) color: vec4<f32>,
    @builtin(vertex_index) vertex_index: u32,
};

struct QuadOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) pixel: vec2<f32>,
    @location(1) rect: vec4<f32>,
    @location(2) radii: vec4<f32>,
    @location(3) color: vec4<f32>,
};

@vertex
fn vs_main(input: QuadInput) -> QuadOutput {
    let pixel = input.rect.xy + corner_offset(input.vertex_index) * input.rect.zw;
    var output: QuadOutput;
    output.position = to_ndc(pixel);
    output.pixel = pixel;
    output.rect = input.rect;
    output.radii = input.radii;
    output.color = input.color;
    return output;
}

@vertex
fn vs_shadow(input: QuadInput) -> QuadOutput {
    // Expand the quad by the blur radius; the fragment shader keeps the
    // original box for the distance field.
    let blur = max(input.radii.y, 0.0);
    let expanded = vec4<f32>(
        input.rect.xy - vec2<f32>(blur),
        input.rect.zw + vec2<f32>(blur * 2.0),
    );
    let pixel = expanded.xy + corner_offset(input.vertex_index) * expanded.zw;
    var output: QuadOutput;
    output.position = to_ndc(pixel);
    output.pixel = pixel;
    output.rect = input.rect;
    output.radii = input.radii;
    output.color = input.color;
    return output;
}

@fragment
fn fs_main(input: QuadOutput) -> @location(0) vec4<f32> {
    let sd = rounded_box_sdf(input.pixel, input.rect, input.radii);
    let coverage = coverage_from_sd(sd);
    if (coverage <= 0.0) {
        return vec4<f32>(0.0);
    }
    // Premultiplied output: alpha carries edge coverage, RGB is
    // premultiplied by the same alpha.
    let a = coverage * input.color.a;
    return vec4<f32>(input.color.rgb * a, a);
}

@fragment
fn fs_shadow(input: QuadOutput) -> @location(0) vec4<f32> {
    let sd = rounded_box_sdf(input.pixel, input.rect, vec4<f32>(input.radii.x));
    let blur = max(input.radii.y, 0.0);
    let aa = max(fwidth(sd), 0.0001);
    let softness = max(blur, aa);
    let coverage = 1.0 - smoothstep(-softness * 0.5, softness * 0.5, sd);
    let a = coverage * input.color.a;
    return vec4<f32>(input.color.rgb * a, a);
}

// ---- borders ----

struct BorderInput {
    @location(0) rect: vec4<f32>,
    @location(1) widths: vec4<f32>,
    @location(2) radii: vec4<f32>,
    @location(3) color0: vec4<f32>,
    @location(4) color1: vec4<f32>,
    @location(5) color2: vec4<f32>,
    @location(6) color3: vec4<f32>,
    @builtin(vertex_index) vertex_index: u32,
};

struct BorderOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) pixel: vec2<f32>,
    @location(1) rect: vec4<f32>,
    @location(2) widths: vec4<f32>,
    @location(3) radii: vec4<f32>,
    @location(4) color0: vec4<f32>,
    @location(5) color1: vec4<f32>,
    @location(6) color2: vec4<f32>,
    @location(7) color3: vec4<f32>,
};

@vertex
fn vs_border(input: BorderInput) -> BorderOutput {
    let pixel = input.rect.xy + corner_offset(input.vertex_index) * input.rect.zw;
    var output: BorderOutput;
    output.position = to_ndc(pixel);
    output.pixel = pixel;
    output.rect = input.rect;
    output.widths = input.widths;
    output.radii = input.radii;
    output.color0 = input.color0;
    output.color1 = input.color1;
    output.color2 = input.color2;
    output.color3 = input.color3;
    return output;
}

@fragment
fn fs_border(input: BorderOutput) -> @location(0) vec4<f32> {
    // Inner rounded rect: the border box inset by the side widths.
    let inner_rect = vec4<f32>(
        input.rect.x + input.widths.w,
        input.rect.y + input.widths.x,
        max(input.rect.z - input.widths.y - input.widths.w, 0.0),
        max(input.rect.w - input.widths.x - input.widths.z, 0.0),
    );
    // Inner radii shrink by the larger adjacent width, mirroring the
    // CPU backend.
    let inner_radii = vec4<f32>(
        max(input.radii.x - max(input.widths.x, input.widths.w), 0.0),
        max(input.radii.y - max(input.widths.x, input.widths.y), 0.0),
        max(input.radii.z - max(input.widths.y, input.widths.z), 0.0),
        max(input.radii.w - max(input.widths.z, input.widths.w), 0.0),
    );
    let outer_sd = rounded_box_sdf(input.pixel, input.rect, input.radii);
    let inner_sd = rounded_box_sdf(input.pixel, inner_rect, inner_radii);
    let aa = max(max(fwidth(outer_sd), fwidth(inner_sd)), 0.0001);
    let outer_coverage = 1.0 - smoothstep(-aa, aa, outer_sd);
    let inner_coverage = 1.0 - smoothstep(-aa, aa, inner_sd);
    let ring = outer_coverage * (1.0 - inner_coverage);
    if (ring <= 0.0) {
        return vec4<f32>(0.0);
    }
    // Side ownership: the inner edge farthest outside the pixel wins
    // (CSS miter joints); ties go to top, right, bottom, left order.
    let distances = vec4<f32>(
        inner_rect.y - input.pixel.y,
        input.pixel.x - (inner_rect.x + inner_rect.z),
        input.pixel.y - (inner_rect.y + inner_rect.w),
        inner_rect.x - input.pixel.x,
    );
    var side = 0;
    var best = distances.x;
    if (distances.y > best) {
        best = distances.y;
        side = 1;
    }
    if (distances.z > best) {
        best = distances.z;
        side = 2;
    }
    if (distances.w > best) {
        best = distances.w;
        side = 3;
    }
    var color = input.color0;
    if (side == 1) {
        color = input.color1;
    } else if (side == 2) {
        color = input.color2;
    } else if (side == 3) {
        color = input.color3;
    }
    let a = ring * color.a;
    return vec4<f32>(color.rgb * a, a);
}

// ---- atlas-textured quads ----

struct TextureInput {
    @location(0) rect: vec4<f32>,
    @location(1) uv: vec4<f32>,
    @location(2) color: vec4<f32>,
    @builtin(vertex_index) vertex_index: u32,
};

struct TextureOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
};

@vertex
fn vs_texture(input: TextureInput) -> TextureOutput {
    let corner = corner_offset(input.vertex_index);
    let pixel = input.rect.xy + corner * input.rect.zw;
    var output: TextureOutput;
    output.position = to_ndc(pixel);
    output.uv = input.uv.xy + corner * (input.uv.zw - input.uv.xy);
    output.color = input.color;
    return output;
}

@fragment
fn fs_texture(input: TextureOutput) -> @location(0) vec4<f32> {
    let texel = textureSample(atlas_texture, atlas_sampler, input.uv);
    let a = texel.a * input.color.a;
    return vec4<f32>(texel.rgb * input.color.rgb * a, a);
}
