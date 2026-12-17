// browser-paint Fase 0 GPU shader: instanced rounded rectangles.
//
// Input layout (vertex buffer slot 0, step mode Instance, stride 48):
//   location 0: rect   vec4<f32>  xy = top-left in pixels, zw = size in pixels
//   location 1: radii  vec4<f32>  corner radii in pixels, order
//               [top-left, top-right, bottom-right, bottom-left]
//   location 2: color  vec4<f32>  straight (non-premultiplied) RGBA, 0.0..=1.0
//
// Uniform binding 0 (16 bytes): Globals { viewport_size, padding }.
//
// TextRun and Image commands are staged (not drawn by this pipeline
// yet); the GPU backend ignores them safely. Clip rectangles are
// enforced by the fixed-function scissor test in wgpu, not by this
// SDF shader, so PushClip/PopClip need no shader changes.

struct Globals {
    viewport_size: vec2<f32>,
    padding: vec2<f32>,
};

@group(0) @binding(0) var<uniform> globals: Globals;

struct VertexInput {
    @location(0) rect: vec4<f32>,
    @location(1) radii: vec4<f32>,
    @location(2) color: vec4<f32>,
    @builtin(vertex_index) vertex_index: u32,
};

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) pixel: vec2<f32>,
    @location(1) rect: vec4<f32>,
    @location(2) radii: vec4<f32>,
    @location(3) color: vec4<f32>,
};

@vertex
fn vs_main(input: VertexInput) -> VertexOutput {
    // TriangleStrip corners, vertex_index 0..4:
    // (0, 0), (1, 0), (0, 1), (1, 1).
    let corner = vec2<f32>(
        f32(input.vertex_index & 1u),
        f32((input.vertex_index >> 1u) & 1u),
    );

    // Pixel position (y down, matching the display list coordinate space).
    let pixel = input.rect.xy + corner * input.rect.zw;

    // Map pixels to NDC: x right, y up, origin at the viewport centre.
    let viewport = globals.viewport_size;
    let ndc = vec2<f32>(
        (pixel.x / viewport.x) * 2.0 - 1.0,
        1.0 - (pixel.y / viewport.y) * 2.0,
    );

    var output: VertexOutput;
    output.position = vec4<f32>(ndc, 0.0, 1.0);
    output.pixel = pixel;
    output.rect = input.rect;
    output.radii = input.radii;
    output.color = input.color;
    return output;
}

struct FragmentInput {
    @location(0) pixel: vec2<f32>,
    @location(1) rect: vec4<f32>,
    @location(2) radii: vec4<f32>,
    @location(3) color: vec4<f32>,
};

@fragment
fn fs_main(input: FragmentInput) -> @location(0) vec4<f32> {
    let half_size = input.rect.zw * 0.5;
    let center = input.rect.xy + half_size;
    let p = input.pixel - center;

    // Per-corner radius selection. Local y grows downward (pixel space),
    // so p.y < 0 is the top edge pair. radii order:
    // x = top-left, y = top-right, z = bottom-right, w = bottom-left.
    var radius: f32;
    if (p.x < 0.0 && p.y < 0.0) {
        radius = input.radii.x;
    } else if (p.y < 0.0) {
        radius = input.radii.y;
    } else if (p.x >= 0.0) {
        radius = input.radii.z;
    } else {
        radius = input.radii.w;
    }
    // Clamp to a valid rounded box: no negative radius, and no radius
    // larger than half the smaller side.
    let max_radius = min(half_size.x, half_size.y);
    radius = clamp(radius, 0.0, max_radius);

    // Signed distance to the rounded box (negative inside).
    let q = abs(p) - half_size + vec2<f32>(radius);
    let sd = length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - radius;

    // One-pixel anti-aliased edge coverage from the SDF derivative.
    let aa = fwidth(sd);
    let coverage = 1.0 - smoothstep(-aa, aa, sd);
    if (coverage <= 0.0) {
        return vec4<f32>(0.0);
    }

    // Premultiplied output: alpha carries the edge coverage, RGB is
    // premultiplied by that same alpha.
    let a = coverage * input.color.a;
    return vec4<f32>(input.color.rgb * a, a);
}
