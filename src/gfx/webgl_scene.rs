// src/gfx/webgl_scene.rs — the browser's GPU frame (WebGL2, wasm only).
//
// The engine still projects and clips on the CPU; everything after that is here:
//
//   * CPU-drawn 2-D (`GfxState::buffer`) is a LAYER: pixels nobody drew are `CLEAR`
//     (fully see-through) and the blend functions in raster.rs / color.rs keep the
//     see-through amount (`THRU_MASK`, the top 7 bits; 0 = opaque, so plain colour
//     writes need no change). Only the rows that changed are uploaded.
//   * `flush` draws the depth queue into the scene framebuffer with hardware depth,
//     perspective and blending, over the layer drawn before it.
//   * `present` runs the tone ramp and colour grade (and FXAA / depth of field) as shaders, then lays the 2-D
//     drawn after `flush_post` and the UI layer on top at display resolution.

use super::depth::{DrawCall, DrawKind, TexData, TexShade};
use super::PixBuf;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use web_sys::{
    WebGl2RenderingContext as Gl, WebGlBuffer, WebGlFramebuffer, WebGlProgram, WebGlTexture,
    WebGlUniformLocation,
};

/// How see-through a layer pixel is, 0..127.
pub const THRU_MASK: u32 = 0xFE00_0000;
/// A layer pixel nothing has drawn.
pub const CLEAR: u32 = THRU_MASK;

const MAX_FAR: usize = 4;
const MAX_NEAR: usize = 16;
const MAX_RIPPLES: usize = 4;

const VERT: &str = r#"#version 300 es
precision highp float;
layout(location = 0) in vec3 aPos;   // screen x, y (pixels) and w (eye distance)
layout(location = 1) in vec2 aUv;
layout(location = 2) in vec3 aWorld;
layout(location = 3) in vec4 aTint;
layout(location = 4) in vec4 aFx;    // unlit, posterise bands, softness
uniform vec2 uSize;
uniform float uAmb;
uniform int uFarN;
uniform vec4 uFar[8];                // (x, y, z, intensity), (r, g, b, radius)
out vec2 vUv;
out vec3 vWorld;
out vec4 vTint;
out vec3 vLight;
out float vW;
flat out vec4 vFx;
void main() {
    float w = max(aPos.z, 0.05);
    vec2 ndc = vec2(aPos.x / uSize.x * 2.0 - 1.0, 1.0 - aPos.y / uSize.y * 2.0);
    // near 0.04, far 4096
    gl_Position = vec4(ndc * w, 1.0000195 * w - 0.0800008, w);
    vUv = aUv;
    vWorld = aWorld;
    vTint = aTint;
    vFx = aFx;
    vW = w;
    // lights whose radius dwarfs the scene (sun, moon, sky) barely change across a triangle
    vec3 l = vec3(uAmb);
    for (int k = 0; k < uFarN; k++) {
        vec4 a = uFar[2 * k], b = uFar[2 * k + 1];
        float f = max(0.0, 1.0 - distance(aWorld, a.xyz) / b.w);
        l += b.rgb * (f * f * a.w);
    }
    vLight = l;
}
"#;

const FRAG: &str = r#"#version 300 es
precision highp float;
in vec2 vUv;
in vec3 vWorld;
in vec4 vTint;
in vec3 vLight;
in float vW;
flat in vec4 vFx;
uniform sampler2D uTex;
uniform float uZd;
uniform vec4 uFog;                   // r, g, b, 1 = on
uniform vec2 uFogRange;
uniform bool uLit;
uniform int uNearN;
uniform vec4 uNear[32];
uniform int uRipN;
uniform vec4 uRip[8];                // (cx, cz, front, amplitude), (wavelength, width, -, -)
uniform int uPass;                   // 0 opaque, 1 solid part of a cut-out, 2 its soft part, 3 blended
out vec4 o;
// a height for the ground: hashed cells like the cipher terrain's own, smoothed, in three sizes
float cell(vec2 p) {
    uvec2 q = uvec2(ivec2(p)) * uvec2(1597334673u, 3812015801u);
    uint h = (q.x ^ q.y) * 1597334673u;
    return float((h ^ (h >> 16)) & 0xffffu) / 65535.0;
}
float smoothCell(vec2 p) {
    vec2 i = floor(p), f = p - i;
    f = f * f * (3.0 - 2.0 * f);
    return mix(mix(cell(i), cell(i + vec2(1, 0)), f.x), mix(cell(i + vec2(0, 1)), cell(i + vec2(1, 1)), f.x), f.y);
}
float relief(vec2 w) { return smoothCell(w * 0.9) * 0.55 + smoothCell(w * 2.7 + 17.0) * 0.28 + smoothCell(w * 8.0 + 5.0) * 0.12; }
void main() {
    vec2 uv = vUv;
    float bump = 1.0, glint = 0.0;
    if (vFx.w > 0.5) {
        // lit as if by a normal map: the slope towards the sun, plus the painted texture's own
        float near = clamp(1.0 - (vW - 14.0) / 40.0, 0.0, 1.0);
        if (near > 0.0) {
            vec2 e = vec2(0.10, 0.0);
            float h = relief(vWorld.xz);
            vec2 g = vec2(relief(vWorld.xz + e.xy) - h, relief(vWorld.xz + e.yx) - h) / e.x;
            vec2 px = vec2(0.75 / 512.0, 0.0);
            vec3 k = vec3(0.30, 0.59, 0.11);
            float t0 = dot(texture(uTex, uv).rgb, k);
            g += vec2(dot(texture(uTex, uv + px.xy).rgb, k) - t0, dot(texture(uTex, uv + px.yx).rgb, k) - t0) * 2.2;
            bump = clamp(1.0 - dot(g, vec2(0.62, 0.40)) * 0.17 * near, 0.84, 1.14);
        }
    }
    if (uRipN > 0) {
        vec2 g = vec2(0.0);
        float sl = 0.0;
        for (int i = 0; i < uRipN; i++) {
            vec4 a = uRip[2 * i], b = uRip[2 * i + 1];
            vec2 d = vWorld.xz - a.xy;
            float r = max(length(d), 1e-3), x = r - a.z;
            if (abs(x) < b.y * 3.0) {
                float env = a.w * exp(-(x / b.y) * (x / b.y)), ph = x * 6.2831853 / b.x, s = env * cos(ph);
                g += d / r * s;
                sl += s;
                glint += max(env * sin(ph), 0.0);
            }
        }
        uv += g * 0.035;
        bump = clamp(1.0 + sl * 0.55, 0.35, 1.9);
        glint = min(glint * glint * 90.0, 110.0) / 255.0;
    }
    vec4 t = texture(uTex, uv);
    float a = t.a * vTint.a;
    if (uPass == 1) { if (a < 0.97) discard; }
    else if (uPass == 2) { if (a >= 0.97 || a < 0.004) discard; }
    else if (uPass == 3) { if (a < 0.004) discard; }
    vec3 c = t.rgb * vTint.rgb * bump + glint;
    float lum = dot(c, vec3(0.299, 0.587, 0.114)), slope = fwidth(lum);
    if (vFx.y * 255.0 > 1.5) {
        float nb = floor(vFx.y * 255.0 + 0.5);
        if (lum > 1e-5) {
            // the step between two bands is one pixel wide, not a hard jump
            float x = lum * nb, e = floor(x + 0.5), band = e - 1.0 + clamp((x - e) / clamp(slope * nb, 1e-4, 1.0) + 0.5, 0.0, 1.0);
            float k = clamp((clamp(band, 0.0, nb - 1.0) + 0.5) / nb / lum, 0.0, 4.0);
            c = mix(min(c * k, 1.0), c, vFx.z);
        }
    }
    if (uLit) {
        vec3 l = vLight;
        for (int k = 0; k < uNearN; k++) {
            vec4 p = uNear[2 * k], q = uNear[2 * k + 1];
            float f = max(0.0, 1.0 - distance(vWorld, p.xyz) / q.w);
            l += q.rgb * (f * f * p.w);
        }
        c = min(c * l, 1.0);
    }
    if (uFog.a > 0.5) c = mix(c, uFog.rgb, clamp((vW - uZd - uFogRange.x) / (uFogRange.y - uFogRange.x), 0.0, 1.0));
    // opaque: alpha carries "goes through the tone ramp"; blended: premultiplied colour
    o = uPass < 2 ? vec4(c, vFx.x > 0.5 ? 0.0 : 1.0) : vec4(c * a, a);
}
"#;

/// Meshes kept on the GPU (`push_static`, `push_posed`): the camera's own projection,
/// hyperbolic warp included (Camera3D::hyper / project_unwarped), then FRAG as above.
const MESH_VERT: &str = r#"#version 300 es
precision highp float;
layout(location = 0) in vec3 aPos;
layout(location = 1) in vec2 aUv;
layout(location = 2) in vec4 aNormal;
layout(location = 3) in vec4 aTint;   // per instance
layout(location = 4) in vec4 aPlace;  // per instance: x, y, z, scale
layout(location = 5) in vec3 aTurn;   // per instance: cos yaw, sin yaw, flat shade amount
uniform vec2 uSize;
uniform float uAmb;
uniform int uFarN;
uniform vec4 uFar[8];
uniform vec4 uRotA;                   // cry, sry, crx, srx
uniform vec4 uRotB;                   // crz, srz, centre x, centre y
uniform vec2 uLens;                   // focal, zdist
uniform vec3 uEye;
uniform vec2 uHyp;                    // radius (0 = off), saddle
uniform vec3 uPivot;
out vec2 vUv;
out vec3 vWorld;
out vec4 vTint;
out vec3 vLight;
out float vW;
flat out vec4 vFx;
vec3 view(vec3 p) {
    p -= uEye;
    float z = p.x * uRotA.y + p.z * uRotA.x;
    return vec3(p.x * uRotA.x - p.z * uRotA.y, p.y * uRotA.z - z * uRotA.w, p.y * uRotA.w + z * uRotA.z);
}
vec3 hyper(vec3 p) {
    vec3 q = view(p);
    float eye = q.z + uLens.y, front = clamp((eye - 1.0) / 6.0, 0.0, 1.0);
    if (front <= 0.0) return p;
    float off = length(q.xy) / (max(eye, 0.1) * max(uRotB.z / max(uLens.x, 1.0), 0.05));
    float k = front * clamp((1.8 - off) / 0.6, 0.0, 1.0);
    if (k <= 0.0) return p;
    vec2 d = p.xz - uPivot.xz;
    float l = length(d);
    if (l > 1e-4) d *= uHyp.x * tanh(min(l / uHyp.x, 20.0)) / l;
    float u = d.x * uRotA.x - d.y * uRotA.y, v = d.x * uRotA.y + d.y * uRotA.x;
    float bend = 9.0 * tanh(clamp(uHyp.y * (v * v - u * u) / uHyp.x / 9.0, -20.0, 20.0));
    vec3 to = vec3(uPivot.x + d.x, p.y + bend * clamp((p.y - uPivot.y) / 12.0, -1.0, 1.0), uPivot.z + d.y);
    return mix(p, to, k);
}
vec3 turn(vec3 p) { return vec3(p.x * aTurn.x + p.z * aTurn.y, p.y, p.z * aTurn.x - p.x * aTurn.y); }
void main() {
    vec3 p = turn(aPos) * aPlace.w + aPlace.xyz;
    vec3 q = view(uHyp.x > 0.0 ? hyper(p) : p);
    q.xy = vec2(q.x * uRotB.x - q.y * uRotB.y, q.x * uRotB.y + q.y * uRotB.x);
    float w = q.z + uLens.y;
    vec2 s = uRotB.zw * w + uLens.x * q.xy;   // screen position times w
    gl_Position = vec4(s.x / uSize.x * 2.0 - w, w - s.y / uSize.y * 2.0, 1.0000195 * w - 0.0800008, w);
    vUv = aUv;
    vWorld = p;
    float k = 1.0 - aTurn.z * 0.6 * (1.0 - abs(dot(turn(aNormal.xyz), vec3(0.356235, -0.814251, -0.458016))));
    vTint = vec4(aTint.rgb * k, aTint.a);
    // a flat-shade amount of exactly 0.57 marks the ground (overworld.ling ow_render): FRAG gives it relief
    vFx = vec4(0.0, 0.0, 0.0, abs(aTurn.z - 0.57) < 0.004 ? 1.0 : 0.0);
    vW = w;
    vec3 l = vec3(uAmb);
    for (int i = 0; i < uFarN; i++) {
        vec4 a = uFar[2 * i], b = uFar[2 * i + 1];
        float f = max(0.0, 1.0 - distance(p, a.xyz) / b.w);
        l += b.rgb * (f * f * a.w);
    }
    vLight = l;
}
"#;

const QUAD: &str = r#"#version 300 es
precision highp float;
out vec2 vUv;
void main() {
    vec2 p = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2);
    vUv = vec2(p.x, 1.0 - p.y);
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}
"#;

/// A CPU layer: texel bytes are B, G, R, (see-through << 1 | unlit).
const LAYER: &str = r#"#version 300 es
precision highp float;
in vec2 vUv;
uniform sampler2D uTex;
out vec4 o;
void main() {
    vec4 t = texture(uTex, vUv);
    float f = floor(t.a * 255.0 + 0.5), unlit = mod(f, 2.0);
    o = vec4(t.bgr, 1.0 - (f - unlit) / 254.0);
}
"#;

/// Tone ramp (by luma, skipped where alpha says unlit), then the 64^3 grade.
const POST: &str = r#"#version 300 es
precision highp float;
in vec2 vUv;
uniform sampler2D uTex;
uniform highp sampler2D uRamp;
uniform sampler2D uLut;
uniform bool uRampOn;
uniform bool uGrade;
out vec4 o;
vec3 lut(int r, int g, int b) { int i = (r << 12) | (g << 6) | b; return texelFetch(uLut, ivec2(i & 511, i >> 9), 0).bgr; }
float luma(vec2 uv) { return dot(texture(uTex, uv).rgb, vec3(0.299, 0.587, 0.114)) * 255.0; }
float scale(float lum) { return texelFetch(uRamp, ivec2(clamp(int(lum * 8.0 + 0.5), 12, 2047), 0), 0).r; }
void main() {
    vec4 t = texture(uTex, vec2(vUv.x, 1.0 - vUv.y));
    vec3 c = t.rgb;
    float lum = dot(c, vec3(0.299, 0.587, 0.114)) * 255.0;
    if (uRampOn && t.a > 0.5 && lum >= 1.5) {
        // the band edges, anti-aliased: average the ramp over the range of brightness this pixel
        // covers. The gentler side on each axis, so an object's outline does not count as a slope.
        vec2 px = 1.0 / vec2(textureSize(uTex, 0)), uv = vec2(vUv.x, 1.0 - vUv.y);
        float l = luma(uv - vec2(px.x, 0.0)), r = luma(uv + vec2(px.x, 0.0)), d = luma(uv - vec2(0.0, px.y)), u = luma(uv + vec2(0.0, px.y));
        float w = min(min(abs(lum - l), abs(r - lum)) + min(abs(lum - d), abs(u - lum)), 40.0);
        float k = 0.0;
        for (int i = -2; i <= 2; i++) k += scale(lum + w * 0.3 * float(i));
        c = min(c * k * 0.2, 1.0);
    }
    if (uGrade && !(min(c.r, min(c.g, c.b)) >= 0.8627 || max(c.r, max(c.g, c.b)) >= 0.98)) {
        // between the table's 64 steps per channel, blend: nearest alone shows as banding
        vec3 p = clamp(c * 63.75 - 0.375, 0.0, 63.0), f = fract(p);
        ivec3 a = ivec3(p), b = min(a + 1, 63);
        c = mix(mix(mix(lut(a.r, a.g, a.b), lut(a.r, a.g, b.b), f.b), mix(lut(a.r, b.g, a.b), lut(a.r, b.g, b.b), f.b), f.g),
                mix(mix(lut(b.r, a.g, a.b), lut(b.r, a.g, b.b), f.b), mix(lut(b.r, b.g, a.b), lut(b.r, b.g, b.b), f.b), f.g), f.r);
    }
    o = vec4(c, 1.0);
}
"#;

/// Half-size box blur along one axis (`raster::depth_of_field`'s blurred plane).
const BLUR: &str = r#"#version 300 es
precision highp float;
in vec2 vUv;
uniform sampler2D uTex;
uniform vec2 uStep;
uniform int uRad;
out vec4 o;
void main() {
    vec2 p = vec2(vUv.x, 1.0 - vUv.y);
    vec3 c = vec3(0.0);
    for (int i = -uRad; i <= uRad; i++) c += textureLod(uTex, p + uStep * float(i), 0.0).rgb;
    o = vec4(c / float(2 * uRad + 1), 1.0);
}
"#;

/// The finished world image to the canvas: FXAA, then depth of field.
const LENS: &str = r#"#version 300 es
precision highp float;
in vec2 vUv;
uniform sampler2D uTex;
uniform sampler2D uBlur;
uniform highp sampler2D uDepth;
uniform vec2 uPx;                    // one scene pixel
uniform bool uFxaa;
uniform vec4 uDof;                   // focus (eye distance), range, oil, 1 = on
out vec4 o;
vec3 at(vec2 p) { return textureLod(uTex, p, 0.0).rgb; }
float luma(vec3 c) { return dot(c, vec3(0.299, 0.587, 0.114)); }
vec3 fxaa(vec2 p) {
    vec3 m = at(p);
    float lm = luma(m);
    float nw = luma(at(p + vec2(-0.5, -0.5) * uPx)), ne = luma(at(p + vec2(0.5, -0.5) * uPx));
    float sw = luma(at(p + vec2(-0.5, 0.5) * uPx)), se = luma(at(p + vec2(0.5, 0.5) * uPx));
    float lo = min(lm, min(min(nw, ne), min(sw, se))), hi = max(lm, max(max(nw, ne), max(sw, se)));
    if (hi - lo < max(0.04, hi * 0.125)) return m;
    vec2 d = vec2(sw + se - nw - ne, nw + sw - ne - se);
    float k = 1.0 / (min(abs(d.x), abs(d.y)) + max((nw + ne + sw + se) * 0.03125, 0.0078125));
    d = clamp(d * k, -8.0, 8.0) * uPx;
    vec3 a = 0.5 * (at(p - d / 6.0) + at(p + d / 6.0));
    vec3 b = a * 0.5 + 0.25 * (at(p - d * 0.5) + at(p + d * 0.5));
    float l = luma(b);
    return l < lo || l > hi ? a : b;
}
void main() {
    vec2 p = vec2(vUv.x, 1.0 - vUv.y);
    vec3 c = uFxaa ? fxaa(p) : at(p);
    if (uDof.w > 0.5) {
        float z = textureLod(uDepth, p, 0.0).r;
        // undo the projection's depth (near 0.04, far 4096); nothing drawn there: fully far
        float eye = 0.0800008 / max(1.0000195 - (z * 2.0 - 1.0), 1e-7);
        float k = z >= 1.0 ? 1.0 : clamp(abs(eye - uDof.x) / uDof.y, 0.0, 1.0);
        if (k > 0.003) {
            vec2 off = vec2(k * uDof.z * 3.0 * uPx.x, 0.0);
            vec3 b = textureLod(uBlur, p, 0.0).rgb;
            if (uDof.z > 0.0) b = vec3(textureLod(uBlur, p - off, 0.0).r, b.g, textureLod(uBlur, p + off, 0.0).b);
            c = mix(c, b, k);
            c = mix(c, c.brg, uDof.z * k * 0.22);
        }
    }
    o = vec4(c, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct Vtx {
    pos: [f32; 3],
    uv: [f32; 2],
    world: [f32; 3],
    tint: u32,
    fx: u32,
}
const STRIDE: i32 = std::mem::size_of::<Vtx>() as i32;

type Loc = Option<WebGlUniformLocation>;

struct SceneProg {
    p: WebGlProgram,
    size: Loc,
    amb: Loc,
    far_n: Loc,
    far: Loc,
    zd: Loc,
    fog: Loc,
    fog_range: Loc,
    lit: Loc,
    near_n: Loc,
    near: Loc,
    rip_n: Loc,
    rip: Loc,
    pass: Loc,
}

impl SceneProg {
    fn new(ctx: &Gl, vert: &str) -> Result<Self, String> {
        let p = program(ctx, vert, FRAG)?;
        let loc = |n: &str| ctx.get_uniform_location(&p, n);
        Ok(SceneProg {
            size: loc("uSize"),
            amb: loc("uAmb"),
            far_n: loc("uFarN"),
            far: loc("uFar"),
            zd: loc("uZd"),
            fog: loc("uFog"),
            fog_range: loc("uFogRange"),
            lit: loc("uLit"),
            near_n: loc("uNearN"),
            near: loc("uNear"),
            rip_n: loc("uRipN"),
            rip: loc("uRip"),
            pass: loc("uPass"),
            p: p.clone(),
        })
    }
}

struct Target {
    fbo: WebGlFramebuffer,
    tex: WebGlTexture,
    depth: WebGlTexture,
    w: usize,
    h: usize,
}

/// An image a post pass draws into.
struct Plate {
    fbo: WebGlFramebuffer,
    tex: WebGlTexture,
    w: i32,
    h: i32,
}

/// FXAA / depth of field: shaders and their images, made when first switched on.
struct Lens {
    blur: (WebGlProgram, Loc, Loc),
    /// program, uPx, uFxaa, uDof
    lens: (WebGlProgram, Loc, Loc, Loc),
    /// the finished world, then the half-size blur (across, down)
    plates: [Plate; 3],
}

impl Plate {
    fn new(ctx: &Gl) -> Option<Plate> {
        let p = Plate { fbo: ctx.create_framebuffer()?, tex: ctx.create_texture()?, w: 0, h: 0 };
        ctx.bind_texture(Gl::TEXTURE_2D, Some(&p.tex));
        smooth(ctx);
        Some(p)
    }

    /// Make it the draw target, `w` x `h`.
    fn target(&mut self, ctx: &Gl, w: i32, h: i32) {
        ctx.bind_framebuffer(Gl::FRAMEBUFFER, Some(&self.fbo));
        if (self.w, self.h) != (w, h) {
            (self.w, self.h) = (w, h);
            ctx.active_texture(Gl::TEXTURE0);
            ctx.bind_texture(Gl::TEXTURE_2D, Some(&self.tex));
            let _ = ctx.tex_image_2d_with_i32_and_i32_and_i32_and_format_and_type_and_opt_u8_array(
                Gl::TEXTURE_2D, 0, Gl::RGBA8 as i32, w, h, 0, Gl::RGBA, Gl::UNSIGNED_BYTE, None,
            );
            ctx.framebuffer_texture_2d(Gl::FRAMEBUFFER, Gl::COLOR_ATTACHMENT0, Gl::TEXTURE_2D, Some(&self.tex), 0);
        }
        ctx.viewport(0, 0, w, h);
    }
}

impl Lens {
    fn new(ctx: &Gl) -> Result<Lens, String> {
        let bp = program(ctx, QUAD, BLUR)?;
        let lp = program(ctx, QUAD, LENS)?;
        let loc = |p: &WebGlProgram, n: &str| ctx.get_uniform_location(p, n);
        ctx.use_program(Some(&lp));
        ctx.uniform1i(loc(&lp, "uBlur").as_ref(), 1);
        ctx.uniform1i(loc(&lp, "uDepth").as_ref(), 2);
        ctx.active_texture(Gl::TEXTURE0);
        let plate = || Plate::new(ctx).ok_or("create_texture failed");
        Ok(Lens {
            blur: (bp.clone(), loc(&bp, "uStep"), loc(&bp, "uRad")),
            lens: (lp.clone(), loc(&lp, "uPx"), loc(&lp, "uFxaa"), loc(&lp, "uDof")),
            plates: [plate()?, plate()?, plate()?],
        })
    }

    /// Plate 0 holds the finished world: put it on the `out`-sized canvas.
    fn draw(&mut self, ctx: &Gl, depth: &WebGlTexture, out: (u32, u32), fxaa: bool, dof: Option<Dof>) {
        let (w, h) = (self.plates[0].w, self.plates[0].h);
        ctx.active_texture(Gl::TEXTURE0);
        if let Some(d) = dof {
            let (hw, hh) = ((w + 1) / 2, (h + 1) / 2);
            ctx.use_program(Some(&self.blur.0));
            ctx.uniform1i(self.blur.2.as_ref(), d.radius.div_ceil(2).clamp(1, 32) as i32);
            for (i, step) in [(1, (1.0 / hw as f32, 0.0)), (2, (0.0, 1.0 / hh as f32))] {
                self.plates[i].target(ctx, hw, hh);
                ctx.bind_texture(Gl::TEXTURE_2D, Some(&self.plates[i - 1].tex));
                ctx.uniform2f(self.blur.1.as_ref(), step.0, step.1);
                ctx.draw_arrays(Gl::TRIANGLES, 0, 3);
            }
        }
        ctx.bind_framebuffer(Gl::FRAMEBUFFER, None);
        ctx.viewport(0, 0, out.0 as i32, out.1 as i32);
        for (unit, tex) in [(Gl::TEXTURE2, depth), (Gl::TEXTURE1, &self.plates[if dof.is_some() { 2 } else { 0 }].tex), (Gl::TEXTURE0, &self.plates[0].tex)] {
            ctx.active_texture(unit);
            ctx.bind_texture(Gl::TEXTURE_2D, Some(tex));
        }
        let (_, px, aa, df) = &self.lens;
        ctx.use_program(Some(&self.lens.0));
        ctx.uniform2f(px.as_ref(), 1.0 / w as f32, 1.0 / h as f32);
        ctx.uniform1i(aa.as_ref(), fxaa as i32);
        match dof {
            Some(d) => ctx.uniform4f(df.as_ref(), d.focus, d.range, d.oil, 1.0),
            None => ctx.uniform4f(df.as_ref(), 0.0, 1.0, 0.0, 0.0),
        }
        ctx.draw_arrays(Gl::TRIANGLES, 0, 3);
    }
}

#[derive(Clone, Copy)]
struct Dof {
    /// eye distance (the z-buffer's depth plus the camera's pull-back)
    focus: f32,
    range: f32,
    radius: usize,
    oil: f32,
}

/// `depth_blur`: blur this frame's world by depth when it is presented.
pub fn depth_blur(focus: f32, range: f32, radius: usize, oil: f32) {
    let zd = super::raster::persp_zd();
    let zd = if zd.is_finite() { zd } else { 0.0 };
    let d = Dof { focus: focus + zd, range: range.max(1e-3), radius, oil: oil.clamp(0.0, 1.0) };
    DOF.with(|o| o.set((radius > 0).then_some(d)));
}

/// A CPU layer's texture, updated in bands of rows.
struct LayerTex {
    tex: WebGlTexture,
    w: usize,
    h: usize,
    /// per band of rows, the columns that hold something from the last upload (empty: none)
    was: Vec<(usize, usize)>,
}

const BAND: usize = 32;
const STEP: usize = 64;

/// Is any of these pixels not `CLEAR`?
#[inline]
fn any_drawn(px: &[u32]) -> bool {
    #[cfg(target_feature = "simd128")]
    {
        use std::arch::wasm32::*;
        let clear = u32x4_splat(CLEAR);
        let mut it = px.chunks_exact(16);
        for c in &mut it {
            // Safety: 16 pixels are 64 readable bytes; v128 loads need no alignment.
            let v = |i: usize| unsafe { v128_xor(v128_load(c.as_ptr().add(i * 4) as *const v128), clear) };
            if v128_any_true(v128_or(v128_or(v(0), v(1)), v128_or(v(2), v(3)))) {
                return true;
            }
        }
        it.remainder().iter().any(|&p| p != CLEAR)
    }
    #[cfg(not(target_feature = "simd128"))]
    px.iter().any(|&p| p != CLEAR)
}

/// The columns of a band (rows of `w` pixels) something was drawn in, in `STEP`s.
fn drawn(band: &[u32], w: usize) -> (usize, usize) {
    let hit = |row: &[u32], x: usize| any_drawn(&row[x..(x + STEP).min(w)]);
    let (mut x0, mut x1) = (w, 0);
    for row in band.chunks(w) {
        let mut x = 0;
        while x < x0 {
            if hit(row, x) {
                x0 = x;
                break;
            }
            x += STEP;
        }
        let mut x = (w - 1) / STEP * STEP;
        while x >= x1 {
            if hit(row, x) {
                x1 = (x + STEP).min(w);
                break;
            }
            if x == 0 {
                break;
            }
            x -= STEP;
        }
    }
    if x0 < x1 { (x0, x1) } else { (0, 0) }
}

impl LayerTex {
    fn new(ctx: &Gl) -> Option<Self> {
        Some(LayerTex { tex: ctx.create_texture()?, w: 0, h: 0, was: vec![] })
    }

    /// Upload the bands something was drawn in (or that still show the last frame) and
    /// clear them in `buf`. Returns whether the layer shows anything.
    fn take(&mut self, ctx: &Gl, buf: &mut [u32], w: usize, h: usize) -> bool {
        if w == 0 || h == 0 || buf.len() < w * h {
            return false;
        }
        ctx.active_texture(Gl::TEXTURE0);
        ctx.bind_texture(Gl::TEXTURE_2D, Some(&self.tex));
        if self.w != w || self.h != h {
            nearest(ctx);
            let _ = ctx.tex_image_2d_with_i32_and_i32_and_i32_and_format_and_type_and_opt_u8_array(
                Gl::TEXTURE_2D, 0, Gl::RGBA as i32, w as i32, h as i32, 0, Gl::RGBA, Gl::UNSIGNED_BYTE, None,
            );
            (self.w, self.h) = (w, h);
            self.was = vec![(0, w); h.div_ceil(BAND)];
        }
        ctx.pixel_storei(Gl::UNPACK_ROW_LENGTH, w as i32);
        let mut any = false;
        for (k, band) in buf[..w * h].chunks_mut(w * BAND).enumerate() {
            let (a, b) = drawn(band, w);
            let (wa, wb) = self.was[k];
            let (x0, x1) = match (a < b, wa < wb) {
                (true, true) => (a.min(wa), b.max(wb)),
                (true, false) => (a, b),
                _ => (wa, wb),
            };
            let rows = band.len() / w;
            if x0 < x1 {
                let end = (rows - 1) * w + x1;
                let _ = ctx.tex_sub_image_2d_with_i32_and_i32_and_u32_and_type_and_opt_u8_array(
                    Gl::TEXTURE_2D, 0, x0 as i32, (k * BAND) as i32, (x1 - x0) as i32, rows as i32, Gl::RGBA, Gl::UNSIGNED_BYTE,
                    Some(bytes(&band[x0..end])),
                );
            }
            if a < b {
                any = true;
                for row in band.chunks_mut(w) {
                    row[a..b].fill(CLEAR);
                }
            }
            self.was[k] = (a, b);
        }
        ctx.pixel_storei(Gl::UNPACK_ROW_LENGTH, 0);
        any
    }
}

fn upload_rows(ctx: &Gl, px: &[u32], w: usize, y: usize, h: usize) {
    // Safety: a u32 slice seen as its bytes; the call copies it before returning.
    let bytes = unsafe { std::slice::from_raw_parts(px.as_ptr() as *const u8, px.len() * 4) };
    let _ = ctx.tex_sub_image_2d_with_i32_and_i32_and_u32_and_type_and_opt_u8_array(
        Gl::TEXTURE_2D, 0, 0, y as i32, w as i32, h as i32, Gl::RGBA, Gl::UNSIGNED_BYTE, Some(bytes),
    );
}

/// `nearest`, but filtered.
fn smooth(ctx: &Gl) {
    nearest(ctx);
    for k in [Gl::TEXTURE_MIN_FILTER, Gl::TEXTURE_MAG_FILTER] {
        ctx.tex_parameteri(Gl::TEXTURE_2D, k, Gl::LINEAR as i32);
    }
}

fn nearest(ctx: &Gl) {
    for (k, v) in [
        (Gl::TEXTURE_MIN_FILTER, Gl::NEAREST),
        (Gl::TEXTURE_MAG_FILTER, Gl::NEAREST),
        (Gl::TEXTURE_WRAP_S, Gl::CLAMP_TO_EDGE),
        (Gl::TEXTURE_WRAP_T, Gl::CLAMP_TO_EDGE),
    ] {
        ctx.tex_parameteri(Gl::TEXTURE_2D, k, v as i32);
    }
}

struct Gpu {
    scene: SceneProg,
    mesh: SceneProg,
    /// the mesh program's camera uniforms, in MESH_VERT's order
    cam: [Loc; 6],
    /// vertex buffer, its length in vertices, and the source's triangle count
    statics: HashMap<usize, (WebGlBuffer, i32, usize)>,
    /// uv buffer, index buffer, index count
    posed: HashMap<usize, (WebGlBuffer, WebGlBuffer, i32)>,
    inst: WebGlBuffer,
    layer: WebGlProgram,
    post: (WebGlProgram, Loc, Loc),
    vbo: WebGlBuffer,
    white: WebGlTexture,
    ramp_tex: WebGlTexture,
    ramp: Vec<f32>,
    lut_tex: WebGlTexture,
    lut: Option<Arc<Vec<u32>>>,
    target: Option<Target>,
    under: LayerTex,
    over: LayerTex,
    ui: LayerTex,
    textures: HashMap<usize, (Weak<TexData>, WebGlTexture)>,
    frames: u32,
    sky: u32,
    /// the scene target was cleared for this frame
    begun: bool,
    aniso: bool,
    lens: Option<Lens>,
    lens_failed: bool,
}

enum Init {
    Untried,
    Failed,
    Ready(Box<Gpu>),
}

thread_local! {
    static GPU: RefCell<Init> = const { RefCell::new(Init::Untried) };
    static ENABLED: Cell<bool> = const { Cell::new(true) };
    static OUTPUT: Cell<(u32, u32)> = const { Cell::new((0, 0)) };
    static SPLIT: Cell<bool> = const { Cell::new(false) };
    static DOF: Cell<Option<Dof>> = const { Cell::new(None) };
    /// the UI layer between `ui_begin` / `ui_end` pairs: pixels, width, height
    static UI: RefCell<(Vec<u32>, usize, usize)> = const { RefCell::new((Vec::new(), 0, 0)) };
    /// `ui_pixel_drawn`: the pixel under the pointer when the current UI layer opened
    static PROBE: Cell<(usize, u32)> = const { Cell::new((usize::MAX, 0)) };
}

fn log(msg: &str) {
    web_sys::console::log_1(&wasm_bindgen::JsValue::from_str(msg));
}

fn program(ctx: &Gl, vert: &str, frag: &str) -> Result<WebGlProgram, String> {
    let prog = ctx.create_program().ok_or("create_program failed")?;
    for (kind, src) in [(Gl::VERTEX_SHADER, vert), (Gl::FRAGMENT_SHADER, frag)] {
        let sh = ctx.create_shader(kind).ok_or("create_shader failed")?;
        ctx.shader_source(&sh, src);
        ctx.compile_shader(&sh);
        if !ctx.get_shader_parameter(&sh, Gl::COMPILE_STATUS).as_bool().unwrap_or(false) {
            return Err(ctx.get_shader_info_log(&sh).unwrap_or_default());
        }
        ctx.attach_shader(&prog, &sh);
    }
    ctx.link_program(&prog);
    if !ctx.get_program_parameter(&prog, Gl::LINK_STATUS).as_bool().unwrap_or(false) {
        return Err(ctx.get_program_info_log(&prog).unwrap_or_default());
    }
    Ok(prog)
}

impl Gpu {
    fn new(ctx: &Gl) -> Result<Gpu, String> {
        let scene = SceneProg::new(ctx, VERT)?;
        let mesh = SceneProg::new(ctx, MESH_VERT)?;
        let cam = ["uRotA", "uRotB", "uLens", "uEye", "uHyp", "uPivot"].map(|n| ctx.get_uniform_location(&mesh.p, n));
        let lp = program(ctx, QUAD, LAYER)?;
        let pp = program(ctx, QUAD, POST)?;
        ctx.use_program(Some(&pp));
        ctx.uniform1i(ctx.get_uniform_location(&pp, "uRamp").as_ref(), 1);
        ctx.uniform1i(ctx.get_uniform_location(&pp, "uLut").as_ref(), 2);
        let tex = || ctx.create_texture().ok_or("create_texture failed");
        let white = tex()?;
        ctx.bind_texture(Gl::TEXTURE_2D, Some(&white));
        nearest(ctx);
        let _ = ctx.tex_image_2d_with_i32_and_i32_and_i32_and_format_and_type_and_opt_u8_array(
            Gl::TEXTURE_2D, 0, Gl::RGBA as i32, 1, 1, 0, Gl::RGBA, Gl::UNSIGNED_BYTE, Some(&[255; 4]),
        );
        let (ramp_tex, lut_tex) = (tex()?, tex()?);
        for t in [&ramp_tex, &lut_tex] {
            ctx.bind_texture(Gl::TEXTURE_2D, Some(t));
            nearest(ctx);
        }
        let _ = ctx.tex_image_2d_with_i32_and_i32_and_i32_and_format_and_type_and_opt_u8_array(
            Gl::TEXTURE_2D, 0, Gl::RGBA as i32, 512, 512, 0, Gl::RGBA, Gl::UNSIGNED_BYTE, None,
        );
        Ok(Gpu {
            scene,
            mesh,
            cam,
            statics: HashMap::new(),
            posed: HashMap::new(),
            inst: ctx.create_buffer().ok_or("create_buffer failed")?,
            layer: lp,
            post: (pp.clone(), ctx.get_uniform_location(&pp, "uRampOn"), ctx.get_uniform_location(&pp, "uGrade")),
            vbo: ctx.create_buffer().ok_or("create_buffer failed")?,
            white,
            ramp_tex,
            ramp: vec![],
            lut_tex,
            lut: None,
            target: None,
            under: LayerTex::new(ctx).ok_or("create_texture failed")?,
            over: LayerTex::new(ctx).ok_or("create_texture failed")?,
            ui: LayerTex::new(ctx).ok_or("create_texture failed")?,
            textures: HashMap::new(),
            frames: 0,
            sky: 0,
            begun: false,
            aniso: ctx.get_extension("EXT_texture_filter_anisotropic").ok().flatten().is_some(),
            lens: None,
            lens_failed: false,
        })
    }

    /// Bind the scene target, cleared once a frame.
    fn bind_scene(&mut self, ctx: &Gl, w: usize, h: usize) -> bool {
        if self.target.as_ref().is_none_or(|t| t.w != w || t.h != h) {
            let old = self.target.take();
            let made = old
                .map(|t| (t.fbo, t.tex, t.depth))
                .or_else(|| Some((ctx.create_framebuffer()?, ctx.create_texture()?, ctx.create_texture()?)));
            let Some((fbo, tex, depth)) = made else { return false };
            ctx.active_texture(Gl::TEXTURE0);
            ctx.bind_texture(Gl::TEXTURE_2D, Some(&tex));
            smooth(ctx);
            let _ = ctx.tex_image_2d_with_i32_and_i32_and_i32_and_format_and_type_and_opt_u8_array(
                Gl::TEXTURE_2D, 0, Gl::RGBA8 as i32, w as i32, h as i32, 0, Gl::RGBA, Gl::UNSIGNED_BYTE, None,
            );
            // a texture, so depth of field can read it
            ctx.bind_texture(Gl::TEXTURE_2D, Some(&depth));
            nearest(ctx);
            let _ = ctx.tex_image_2d_with_i32_and_i32_and_i32_and_format_and_type_and_opt_u8_array(
                Gl::TEXTURE_2D, 0, Gl::DEPTH_COMPONENT24 as i32, w as i32, h as i32, 0, Gl::DEPTH_COMPONENT, Gl::UNSIGNED_INT, None,
            );
            ctx.bind_framebuffer(Gl::FRAMEBUFFER, Some(&fbo));
            ctx.framebuffer_texture_2d(Gl::FRAMEBUFFER, Gl::COLOR_ATTACHMENT0, Gl::TEXTURE_2D, Some(&tex), 0);
            ctx.framebuffer_texture_2d(Gl::FRAMEBUFFER, Gl::DEPTH_ATTACHMENT, Gl::TEXTURE_2D, Some(&depth), 0);
            self.target = Some(Target { fbo, tex, depth, w, h });
            self.begun = false;
        }
        ctx.bind_framebuffer(Gl::FRAMEBUFFER, self.target.as_ref().map(|t| &t.fbo));
        ctx.viewport(0, 0, w as i32, h as i32);
        if !self.begun {
            ctx.depth_mask(true);
            let c = |k: u32| ((self.sky >> k) & 255) as f32 / 255.0;
            ctx.clear_color(c(16), c(8), c(0), 1.0);
            ctx.clear(Gl::COLOR_BUFFER_BIT | Gl::DEPTH_BUFFER_BIT);
        }
        true
    }

    /// Lay the 2-D drawn so far into the scene.
    fn under_layer(&mut self, ctx: &Gl, buf: &mut PixBuf, w: usize, h: usize) {
        if !self.bind_scene(ctx, w, h) {
            return;
        }
        self.begun = true;
        if std::mem::take(&mut buf.touched) && self.under.take(ctx, &mut buf.px, w, h) {
            ctx.disable(Gl::DEPTH_TEST);
            self.draw_layer(ctx, 0);
        }
    }

    /// `which`: 0 into the scene, 1 over it, 2 the UI.
    fn draw_layer(&self, ctx: &Gl, which: u8) {
        let t = match which {
            0 => &self.under,
            1 => &self.over,
            _ => &self.ui,
        };
        ctx.use_program(Some(&self.layer));
        ctx.active_texture(Gl::TEXTURE0);
        ctx.bind_texture(Gl::TEXTURE_2D, Some(&t.tex));
        ctx.enable(Gl::BLEND);
        ctx.blend_equation(Gl::FUNC_ADD);
        // the scene's alpha means "goes through the tone ramp"; 2-D is mostly exact colour
        let (a, b) = if which == 0 { (Gl::ZERO, Gl::ONE_MINUS_SRC_ALPHA) } else { (Gl::ONE, Gl::ONE_MINUS_SRC_ALPHA) };
        ctx.blend_func_separate(Gl::ONE, Gl::ONE_MINUS_SRC_ALPHA, a, b);
        ctx.draw_arrays(Gl::TRIANGLES, 0, 3);
    }

    fn texture(&mut self, ctx: &Gl, t: &Arc<TexData>) -> usize {
        let id = Arc::as_ptr(t) as usize;
        // the Weak keeps the address from being reused while the entry lives
        if self.textures.contains_key(&id) {
            return id;
        }
        let n = t.w as usize * t.h as usize;
        if n == 0 || t.px.len() < n {
            return 0;
        }
        let Some(tex) = ctx.create_texture() else { return 0 };
        ctx.active_texture(Gl::TEXTURE0);
        ctx.bind_texture(Gl::TEXTURE_2D, Some(&tex));
        // cut-outs keep plain bilinear: averaged alpha would thin distant leaves away
        let mips = t.opaque && n > 64;
        let min = if mips { Gl::LINEAR_MIPMAP_LINEAR } else { Gl::LINEAR };
        ctx.tex_parameteri(Gl::TEXTURE_2D, Gl::TEXTURE_MIN_FILTER, min as i32);
        ctx.tex_parameteri(Gl::TEXTURE_2D, Gl::TEXTURE_MAG_FILTER, Gl::LINEAR as i32);
        let _ = ctx.tex_image_2d_with_i32_and_i32_and_i32_and_format_and_type_and_opt_u8_array(
            Gl::TEXTURE_2D, 0, Gl::RGBA as i32, t.w as i32, t.h as i32, 0, Gl::RGBA, Gl::UNSIGNED_BYTE,
            Some(&ling_gl::argb_to_rgba(&t.px[..n])),
        );
        if mips {
            ctx.generate_mipmap(Gl::TEXTURE_2D);
            if self.aniso {
                ctx.tex_parameterf(Gl::TEXTURE_2D, 0x84FE, 4.0); // TEXTURE_MAX_ANISOTROPY_EXT
            }
        }
        self.textures.insert(id, (Arc::downgrade(t), tex));
        id
    }

    fn set_shade(&self, ctx: &Gl, s: &SceneProg, shade: Option<&TexShade>) {
        let Some(sh) = shade else {
            ctx.uniform1i(s.lit.as_ref(), 0);
            ctx.uniform1i(s.far_n.as_ref(), 0);
            ctx.uniform1i(s.rip_n.as_ref(), 0);
            ctx.uniform4f(s.fog.as_ref(), 0.0, 0.0, 0.0, 0.0);
            return;
        };
        ctx.uniform1i(s.lit.as_ref(), sh.lit as i32);
        ctx.uniform1f(s.amb.as_ref(), sh.amb);
        let pack = |far: bool, max: usize| -> Vec<f32> {
            sh.lights
                .iter()
                .filter(|l| (l[7] >= 1.0e5) == far)
                .take(max)
                .flat_map(|l| [l[0], l[1], l[2], l[6], l[3], l[4], l[5], l[7]])
                .collect()
        };
        for (n, u, v) in [(&s.far_n, &s.far, pack(true, MAX_FAR)), (&s.near_n, &s.near, pack(false, MAX_NEAR))] {
            let v = if sh.lit { v } else { vec![] };
            ctx.uniform1i(n.as_ref(), (v.len() / 8) as i32);
            if !v.is_empty() {
                ctx.uniform4fv_with_f32_array(u.as_ref(), &v);
            }
        }
        let rip: Vec<f32> = sh.ripples.iter().take(MAX_RIPPLES).flat_map(|r| [r[0], r[1], r[2], r[3], r[4], r[5], 0.0, 0.0]).collect();
        ctx.uniform1i(s.rip_n.as_ref(), (rip.len() / 8) as i32);
        if !rip.is_empty() {
            ctx.uniform4fv_with_f32_array(s.rip.as_ref(), &rip);
        }
        let fog = sh.fog_end > sh.fog_start && sh.fog_end > 0.0;
        let c = |k: u32| ((sh.fog_color >> k) & 255) as f32 / 255.0;
        ctx.uniform4f(s.fog.as_ref(), c(16), c(8), c(0), fog as i32 as f32);
        ctx.uniform2f(s.fog_range.as_ref(), sh.fog_start, sh.fog_end);
    }
}

/// Turn the GPU frame on or off (page option `?gl=0`).
pub fn set_enabled(on: bool) {
    ENABLED.with(|e| e.set(on));
}

/// Canvas size in device pixels; the scene and the UI are scaled to it.
pub fn set_output(w: u32, h: u32) {
    OUTPUT.with(|o| o.set((w, h)));
}

/// Ship the UI as its own bitmap (the page has something between scene and UI).
pub fn set_split(on: bool) {
    SPLIT.with(|s| s.set(on));
}

/// True once the WebGL2 context and shaders are up and the path is enabled.
pub fn ready() -> bool {
    if !ENABLED.with(|e| e.get()) {
        return false;
    }
    GPU.with(|g| {
        let mut g = g.borrow_mut();
        if matches!(*g, Init::Untried) {
            match super::webgl::with_ctx(Gpu::new) {
                // The canvas isn't initialised yet; try again next frame.
                None => return false,
                Some(Ok(gpu)) => {
                    log("[ling webgl] GPU scene renderer ready");
                    *g = Init::Ready(Box::new(gpu));
                },
                Some(Err(e)) => {
                    log(&format!("[ling webgl] GPU scene renderer unavailable, using the CPU rasteriser: {e}"));
                    *g = Init::Failed;
                },
            }
        }
        matches!(*g, Init::Ready(_))
    })
}

fn with<R>(f: impl FnOnce(&mut Gpu, &Gl) -> R) -> Option<R> {
    GPU.with(|g| match &mut *g.borrow_mut() {
        Init::Ready(gpu) => super::webgl::with_ctx(|ctx| f(gpu, ctx)),
        _ => None,
    })
}

// ─── the depth queue ────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    tex: usize,
    shade: usize,
    /// 0 opaque, 1 cut-out, 2 + blend mode: blended
    kind: u8,
}

struct Batch<'a> {
    key: Key,
    shade: Option<&'a TexShade>,
    verts: Vec<Vtx>,
}

fn bgr_tint(c: u32, a: f32) -> u32 {
    ((c >> 16) & 255) | (c & 0xFF00) | ((c & 255) << 16) | (((a * 255.0 + 0.5) as u32) << 24)
}

/// `fill`: start the frame over in one colour.
pub fn clear(color: u32, buf: &mut PixBuf) {
    if std::mem::take(&mut buf.touched) {
        buf.px.fill(CLEAR);
    }
    with(|gpu, _| {
        gpu.sky = color;
        gpu.begun = false;
    });
}

/// Draw the queue into the scene, over everything drawn before it. `reset_z`: the
/// program cleared the depth buffer since the last flush.
pub fn flush(calls: &[DrawCall], buf: &mut PixBuf, w: usize, h: usize, depth_test: bool, reset_z: bool) {
    with(|gpu, ctx| {
        gpu.under_layer(ctx, buf, w, h);
        let zd = super::raster::persp_zd();
        let zd = if zd.is_finite() { zd } else { 0.0 };

        let mut opaque: Vec<Batch> = Vec::new();
        let mut index: HashMap<Key, usize> = HashMap::new();
        let mut last: Option<(Key, usize)> = None;
        // blended calls (all calls without a depth test) keep the back-to-front order
        let mut order: Vec<u64> = Vec::new();
        let key_of = |gpu: &mut Gpu, c: &DrawCall| -> Key {
            let solid = c.mode == 0 && c.alpha >= 0.999;
            match &c.kind {
                DrawKind::TriangleT { tex, zwrite, shade, .. } => Key {
                    tex: gpu.texture(ctx, tex),
                    shade: shade.as_ref().map_or(0, |s| Arc::as_ptr(s) as usize),
                    kind: if solid && *zwrite { !tex.opaque as u8 } else { 2 + c.mode },
                },
                _ => Key { tex: 0, shade: 0, kind: if solid { 0 } else { 2 + c.mode } },
            }
        };
        let shade_of = |c: &'_ DrawCall| -> Option<*const TexShade> {
            match &c.kind {
                DrawKind::TriangleT { shade: Some(s), .. } => Some(Arc::as_ptr(s)),
                _ => None,
            }
        };
        // Safety: the pointers come from `calls`, which outlives both batch lists.
        let shade_ref = |c: &DrawCall| shade_of(c).map(|p| unsafe { &*p });
        for (i, c) in calls.iter().enumerate() {
            let key = key_of(gpu, c);
            if !depth_test || key.kind >= 2 {
                order.push(super::depth::depth_key(c.depth) << 32 | i as u64);
                continue;
            }
            let at = match last {
                Some((k, at)) if k == key => at,
                _ => *index.entry(key).or_insert_with(|| {
                    opaque.push(Batch { key, shade: shade_ref(c), verts: Vec::new() });
                    opaque.len() - 1
                }),
            };
            last = Some((key, at));
            push_verts(&mut opaque[at].verts, c, zd);
        }
        order.sort_unstable();
        let solid_batches = opaque.len();
        for k in order {
            let c = &calls[k as u32 as usize];
            let key = key_of(gpu, c);
            match opaque[solid_batches..].last_mut() {
                Some(b) if b.key == key => push_verts(&mut b.verts, c, zd),
                _ => {
                    let mut b = Batch { key, shade: shade_ref(c), verts: Vec::new() };
                    push_verts(&mut b.verts, c, zd);
                    opaque.push(b);
                },
            }
        }
        let batches = opaque;
        ctx.depth_mask(true);
        if depth_test && reset_z {
            ctx.clear(Gl::DEPTH_BUFFER_BIT);
        }
        let queued = MESHES.with(|m| std::mem::take(&mut *m.borrow_mut()));
        if !queued.draws.is_empty() {
            gpu.draw_meshes(ctx, queued, w, h);
        }
        let total: usize = batches.iter().map(|b| b.verts.len()).sum();
        if total == 0 {
            return;
        }

        ctx.bind_buffer(Gl::ARRAY_BUFFER, Some(&gpu.vbo));
        ctx.buffer_data_with_i32(Gl::ARRAY_BUFFER, total as i32 * STRIDE, Gl::STREAM_DRAW);
        let mut all: Vec<Vtx> = Vec::with_capacity(total);
        for b in &batches {
            all.extend_from_slice(&b.verts);
        }
        // Safety: Vtx is repr(C) plain data; the call copies it before returning.
        let bytes = unsafe { std::slice::from_raw_parts(all.as_ptr() as *const u8, total * STRIDE as usize) };
        ctx.buffer_sub_data_with_i32_and_u8_array(Gl::ARRAY_BUFFER, 0, bytes);
        for (at, n, ty, off) in [(0, 3, Gl::FLOAT, 0), (1, 2, Gl::FLOAT, 12), (2, 3, Gl::FLOAT, 20), (3, 4, Gl::UNSIGNED_BYTE, 32), (4, 4, Gl::UNSIGNED_BYTE, 36)] {
            ctx.enable_vertex_attrib_array(at);
            ctx.vertex_attrib_pointer_with_i32(at, n, ty, ty == Gl::UNSIGNED_BYTE, STRIDE, off);
        }

        ctx.use_program(Some(&gpu.scene.p));
        ctx.uniform2f(gpu.scene.size.as_ref(), w as f32, h as f32);
        ctx.uniform1f(gpu.scene.zd.as_ref(), zd);
        ctx.blend_equation(Gl::FUNC_ADD);
        if depth_test {
            ctx.enable(Gl::DEPTH_TEST);
            ctx.depth_func(Gl::LEQUAL);
        } else {
            ctx.disable(Gl::DEPTH_TEST);
        }
        let (mut first, mut shade, mut tex) = (0i32, usize::MAX, usize::MAX);
        ctx.active_texture(Gl::TEXTURE0);
        for b in &batches {
            let n = b.verts.len() as i32;
            if b.key.shade != shade {
                shade = b.key.shade;
                gpu.set_shade(ctx, &gpu.scene, b.shade);
            }
            if b.key.tex != tex {
                tex = b.key.tex;
                ctx.bind_texture(Gl::TEXTURE_2D, Some(gpu.textures.get(&tex).map_or(&gpu.white, |t| &t.1)));
            }
            let draw = |pass: i32| {
                ctx.uniform1i(gpu.scene.pass.as_ref(), pass);
                ctx.draw_arrays(Gl::TRIANGLES, first, n);
            };
            let blend = |src: u32, dst: u32| {
                ctx.enable(Gl::BLEND);
                ctx.blend_func_separate(src, dst, Gl::ZERO, Gl::ONE);
                ctx.depth_mask(false);
            };
            if b.key.kind < 2 {
                ctx.disable(Gl::BLEND);
                ctx.depth_mask(true);
                draw(b.key.kind as i32);
                if b.key.kind == 1 {
                    blend(Gl::ONE, Gl::ONE_MINUS_SRC_ALPHA);
                    draw(2);
                }
            } else {
                match b.key.kind - 2 {
                    1 => blend(Gl::ONE, Gl::ONE),
                    2 => blend(Gl::DST_COLOR, Gl::ONE_MINUS_SRC_ALPHA),
                    3 => blend(Gl::ONE, Gl::ONE_MINUS_SRC_COLOR),
                    4 => {
                        blend(Gl::ONE, Gl::ONE);
                        ctx.blend_equation(Gl::FUNC_REVERSE_SUBTRACT);
                    },
                    _ => blend(Gl::ONE, Gl::ONE_MINUS_SRC_ALPHA),
                }
                draw(3);
                ctx.blend_equation(Gl::FUNC_ADD);
            }
            first += n;
        }
        for at in 0..5 {
            ctx.disable_vertex_attrib_array(at);
        }
        ctx.depth_mask(true);
        ctx.disable(Gl::DEPTH_TEST);
    });
}

fn push_verts(out: &mut Vec<Vtx>, c: &DrawCall, zd: f32) {
    let a = c.alpha.clamp(0.0, 1.0);
    let flat = |x: f32, y: f32, z: f32, tint: u32, fx: u32| Vtx { pos: [x, y, z + zd], uv: [0.0; 2], world: [0.0; 3], tint, fx };
    let tri = match &c.kind {
        DrawKind::Triangle { x0, y0, z0, x1, y1, z1, x2, y2, z2 } => {
            let t = bgr_tint(c.color, a);
            [flat(*x0, *y0, *z0, t, 0), flat(*x1, *y1, *z1, t, 0), flat(*x2, *y2, *z2, t, 0)]
        },
        DrawKind::TriangleG { x0, y0, z0, c0, x1, y1, z1, c1, x2, y2, z2, c2, bands, softness } => {
            let fx = (c.unlit as u32 * 255) | (*bands).min(255) << 8 | ((softness.clamp(0.0, 1.0) * 255.0) as u32) << 16;
            [
                flat(*x0, *y0, *z0, bgr_tint(*c0, a), fx),
                flat(*x1, *y1, *z1, bgr_tint(*c1, a), fx),
                flat(*x2, *y2, *z2, bgr_tint(*c2, a), fx),
            ]
        },
        DrawKind::TriangleT { v, tint, .. } => {
            let t = bgr_tint(*tint, a);
            v.map(|v| {
                let r = if v.iw > 1e-12 { 1.0 / v.iw } else { 0.0 };
                Vtx { pos: [v.x, v.y, r], uv: [v.uw * r, v.vw * r], world: [v.wx * r, v.wy * r, v.wz * r], tint: t, fx: 0 }
            })
        },
        DrawKind::Line { x0, y0, z0, x1, y1, z1 } => {
            // a one-pixel-wide quad
            let (dx, dy) = (x1 - x0, y1 - y0);
            let l = (dx * dx + dy * dy).sqrt();
            let (ux, uy) = if l > 1e-3 { (dx / l * 0.5, dy / l * 0.5) } else { (0.5, 0.0) };
            let t = bgr_tint(c.color, a);
            let p = |x: f32, y: f32, z: f32, s: f32, e: f32| flat(x - uy * s + ux * e + 0.5, y + ux * s + uy * e + 0.5, z, t, 255);
            let q = [p(*x0, *y0, *z0, 1.0, -1.0), p(*x1, *y1, *z1, 1.0, 1.0), p(*x1, *y1, *z1, -1.0, 1.0), p(*x0, *y0, *z0, -1.0, -1.0)];
            if q.iter().all(|v| v.pos.iter().all(|f| f.is_finite())) {
                out.extend_from_slice(&[q[0], q[1], q[2], q[0], q[2], q[3]]);
            }
            return;
        },
    };
    if tri.iter().all(|v| v.pos.iter().all(|f| f.is_finite())) {
        out.extend_from_slice(&tri);
    }
}

// ─── meshes kept on the GPU ─────────────────────────────────────────────────

/// Where and how one mesh is drawn.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Place {
    pub at: [f32; 3],
    pub scale: f32,
    /// cos, sin of the yaw
    pub turn: [f32; 2],
    /// flat diffuse shading by the face normal, 0..1
    pub flat: f32,
    /// 0xRRGGBB on input (`Place::new` packs it with the alpha)
    tint: u32,
}

impl Place {
    pub fn new(at: [f32; 3], scale: f32, yaw: f32, flat: f32, tint: u32, alpha: f32) -> Self {
        Place { at, scale, turn: [yaw.cos(), yaw.sin()], flat, tint: bgr_tint(tint, alpha) }
    }
}
const PLACE: i32 = std::mem::size_of::<Place>() as i32;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct MeshKey {
    mesh: usize,
    tex: usize,
    shade: usize,
    cam: usize,
    cull: u8,
    faded: bool,
    /// posed models: 1 + where their vertices start in `Meshes::verts`
    posed: usize,
}

struct MeshDraw {
    key: MeshKey,
    tex: Option<Arc<TexData>>,
    shade: Option<Arc<TexShade>>,
    places: Vec<Place>,
}

#[derive(Default)]
struct Meshes {
    draws: Vec<MeshDraw>,
    index: HashMap<MeshKey, usize>,
    cams: Vec<super::camera::Camera3D>,
    /// this frame's posed vertices
    verts: Vec<[f32; 3]>,
}

thread_local! {
    static MESHES: RefCell<Meshes> = RefCell::new(Meshes::default());
}

impl Meshes {
    fn push(&mut self, cam: &super::camera::Camera3D, mut key: MeshKey, tex: Option<&Arc<TexData>>, shade: Option<&Arc<TexShade>>, place: Place) {
        if self.cams.last().is_none_or(|c| !c.same(cam)) {
            self.cams.push(cam.clone());
        }
        key.cam = self.cams.len() - 1;
        key.tex = tex.map_or(0, |t| Arc::as_ptr(t) as usize);
        key.shade = shade.map_or(0, |s| Arc::as_ptr(s) as usize);
        key.faded = place.tint >> 24 < 255;
        let at = *self.index.entry(key).or_insert_with(|| {
            self.draws.push(MeshDraw { key, tex: tex.cloned(), shade: shade.cloned(), places: vec![] });
            self.draws.len() - 1
        });
        self.draws[at].places.push(place);
    }
}

/// Can 3-D meshes go straight to the GPU now? (the GPU frame, depth-tested, normal blend)
pub fn takes_meshes(g: &super::GfxState) -> bool {
    g.depth_test && g.blend == 0 && super::wasm_gpu_frame(g)
}

/// Queue a static mesh. `id` is the address of its (never changing) data and `tris` its
/// triangle count; `corners` lists position, uv and normal per triangle corner, and is
/// only called the first time. `cull`: 0 none, 1 / 2 as in `set_cull`.
pub fn push_static(
    cam: &super::camera::Camera3D,
    id: usize,
    tris: usize,
    corners: impl FnOnce() -> Vec<([f32; 3], [f32; 2], [f32; 3])>,
    cull: u8,
    tex: &Arc<TexData>,
    shade: Option<&Arc<TexShade>>,
    place: Place,
) {
    with(|gpu, ctx| {
        if gpu.statics.get(&id).is_some_and(|s| s.2 == tris) {
            return;
        }
        let list = corners();
        let mut data: Vec<f32> = Vec::with_capacity(list.len() * 6);
        for (p, uv, n) in &list {
            let b = |v: f32| ((v.clamp(-1.0, 1.0) * 127.0) as i8 as u8) as u32;
            data.extend_from_slice(&[p[0], p[1], p[2], uv[0], uv[1], f32::from_bits(b(n[0]) | b(n[1]) << 8 | b(n[2]) << 16)]);
        }
        if let Some(buf) = ctx.create_buffer() {
            ctx.bind_buffer(Gl::ARRAY_BUFFER, Some(&buf));
            ctx.buffer_data_with_u8_array(Gl::ARRAY_BUFFER, bytes(&data), Gl::STATIC_DRAW);
            if let Some(old) = gpu.statics.insert(id, (buf, list.len() as i32, tris)) {
                ctx.delete_buffer(Some(&old.0));
            }
        }
    });
    let key = MeshKey { mesh: id, tex: 0, shade: 0, cam: 0, cull, faded: false, posed: 0 };
    MESHES.with(|m| m.borrow_mut().push(cam, key, Some(tex), shade, place));
}

/// Queue an animated mesh: this frame's vertex positions, drawn with the uvs and indices
/// of the mesh at address `id` (uploaded once).
#[allow(clippy::too_many_arguments)]
pub fn push_posed(
    cam: &super::camera::Camera3D,
    id: usize,
    uvs: impl FnOnce() -> Vec<[f32; 2]>,
    indices: &[u32],
    verts: impl Iterator<Item = [f32; 3]>,
    cull: u8,
    tex: Option<&Arc<TexData>>,
    shade: Option<&Arc<TexShade>>,
    place: Place,
) {
    with(|gpu, ctx| {
        if gpu.posed.contains_key(&id) {
            return;
        }
        let (Some(uv), Some(ix)) = (ctx.create_buffer(), ctx.create_buffer()) else { return };
        ctx.bind_buffer(Gl::ARRAY_BUFFER, Some(&uv));
        let list = uvs();
        ctx.buffer_data_with_u8_array(Gl::ARRAY_BUFFER, bytes(&list), Gl::STATIC_DRAW);
        ctx.bind_buffer(Gl::ELEMENT_ARRAY_BUFFER, Some(&ix));
        let n = indices.len() / 3 * 3;
        let safe: Vec<u32> = indices[..n].chunks(3).filter(|t| t.iter().all(|i| (*i as usize) < list.len())).flatten().copied().collect();
        ctx.buffer_data_with_u8_array(Gl::ELEMENT_ARRAY_BUFFER, bytes(&safe), Gl::STATIC_DRAW);
        ctx.bind_buffer(Gl::ELEMENT_ARRAY_BUFFER, None);
        gpu.posed.insert(id, (uv, ix, safe.len() as i32));
    });
    MESHES.with(|m| {
        let m = &mut *m.borrow_mut();
        let key = MeshKey { mesh: id, tex: 0, shade: 0, cam: 0, cull, faded: false, posed: m.verts.len() + 1 };
        m.verts.extend(verts);
        m.push(cam, key, tex, shade, place);
    });
}

/// Plain `repr(C)` / numeric data as bytes for an upload (copied by the GL call).
fn bytes<T: Copy>(v: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, std::mem::size_of_val(v)) }
}

impl Gpu {
    fn draw_meshes(&mut self, ctx: &Gl, mut q: Meshes, w: usize, h: usize) {
        for d in &q.draws {
            if let Some(t) = &d.tex {
                self.texture(ctx, t);
            }
        }
        // solid first (by shade, texture: fewer state changes), see-through ones after
        q.draws.sort_by_key(|d| (d.key.faded, d.key.cam, d.key.shade, d.key.tex, d.key.mesh));
        let mut inst: Vec<Place> = Vec::new();
        for d in &q.draws {
            inst.extend_from_slice(&d.places);
        }
        ctx.bind_buffer(Gl::ARRAY_BUFFER, Some(&self.inst));
        ctx.buffer_data_with_u8_array(Gl::ARRAY_BUFFER, bytes(&inst), Gl::STREAM_DRAW);
        if !q.verts.is_empty() {
            ctx.bind_buffer(Gl::ARRAY_BUFFER, Some(&self.vbo));
            ctx.buffer_data_with_u8_array(Gl::ARRAY_BUFFER, bytes(&q.verts), Gl::STREAM_DRAW);
        }
        let p = &self.mesh;
        ctx.use_program(Some(&p.p));
        ctx.uniform2f(p.size.as_ref(), w as f32, h as f32);
        ctx.enable(Gl::DEPTH_TEST);
        ctx.depth_func(Gl::LEQUAL);
        ctx.depth_mask(true);
        ctx.disable(Gl::BLEND);
        ctx.blend_equation(Gl::FUNC_ADD);
        ctx.blend_func_separate(Gl::ONE, Gl::ONE_MINUS_SRC_ALPHA, Gl::ZERO, Gl::ONE);
        for at in 0..6 {
            ctx.enable_vertex_attrib_array(at);
            ctx.vertex_attrib_divisor(at, (at >= 3) as u32);
        }
        ctx.active_texture(Gl::TEXTURE0);
        let (mut cam, mut shade, mut first) = (usize::MAX, usize::MAX, 0i32);
        for d in &q.draws {
            let k = &d.key;
            let n = d.places.len() as i32;
            let at = first * PLACE;
            first += n;
            if k.cam != cam {
                cam = k.cam;
                let c = &q.cams[cam];
                let u = &self.cam;
                ctx.uniform4f(u[0].as_ref(), c.cry, c.sry, c.crx, c.srx);
                ctx.uniform4f(u[1].as_ref(), c.crz, c.srz, c.cx, c.cy);
                ctx.uniform2f(u[2].as_ref(), c.focal, c.zdist);
                ctx.uniform3f(u[3].as_ref(), c.tx, c.ty, c.tz);
                ctx.uniform2f(u[4].as_ref(), c.hyp_r, c.hyp_s);
                ctx.uniform3f(u[5].as_ref(), c.hx, c.hy, c.hz);
                ctx.uniform1f(p.zd.as_ref(), c.zdist);
            }
            if k.shade != shade {
                shade = k.shade;
                self.set_shade(ctx, p, d.shade.as_deref());
            }
            ctx.bind_texture(Gl::TEXTURE_2D, Some(self.textures.get(&k.tex).map_or(&self.white, |t| &t.1)));
            match k.cull {
                0 => ctx.disable(Gl::CULL_FACE),
                c => {
                    ctx.enable(Gl::CULL_FACE);
                    ctx.cull_face(if c == 1 { Gl::BACK } else { Gl::FRONT });
                },
            }
            let count = if k.posed > 0 {
                let Some((uv, ix, count)) = self.posed.get(&k.mesh) else { continue };
                ctx.bind_buffer(Gl::ARRAY_BUFFER, Some(&self.vbo));
                ctx.vertex_attrib_pointer_with_i32(0, 3, Gl::FLOAT, false, 12, (k.posed as i32 - 1) * 12);
                ctx.bind_buffer(Gl::ARRAY_BUFFER, Some(uv));
                ctx.vertex_attrib_pointer_with_i32(1, 2, Gl::FLOAT, false, 8, 0);
                // no normals: `flat` is 0, any readable bytes do
                ctx.vertex_attrib_pointer_with_i32(2, 4, Gl::BYTE, true, 8, 0);
                ctx.bind_buffer(Gl::ELEMENT_ARRAY_BUFFER, Some(ix));
                *count
            } else {
                let Some((buf, count, _)) = self.statics.get(&k.mesh) else { continue };
                ctx.bind_buffer(Gl::ARRAY_BUFFER, Some(buf));
                ctx.vertex_attrib_pointer_with_i32(0, 3, Gl::FLOAT, false, 24, 0);
                ctx.vertex_attrib_pointer_with_i32(1, 2, Gl::FLOAT, false, 24, 12);
                ctx.vertex_attrib_pointer_with_i32(2, 4, Gl::BYTE, true, 24, 20);
                *count
            };
            ctx.bind_buffer(Gl::ARRAY_BUFFER, Some(&self.inst));
            ctx.vertex_attrib_pointer_with_i32(3, 4, Gl::UNSIGNED_BYTE, true, PLACE, at + 28);
            ctx.vertex_attrib_pointer_with_i32(4, 4, Gl::FLOAT, false, PLACE, at);
            ctx.vertex_attrib_pointer_with_i32(5, 3, Gl::FLOAT, false, PLACE, at + 16);
            let draw = |pass: i32| {
                ctx.uniform1i(p.pass.as_ref(), pass);
                if k.posed > 0 {
                    ctx.draw_elements_instanced_with_i32(Gl::TRIANGLES, count, Gl::UNSIGNED_INT, 0, n);
                } else {
                    ctx.draw_arrays_instanced(Gl::TRIANGLES, 0, count, n);
                }
            };
            let cutout = d.tex.as_ref().is_some_and(|t| !t.opaque);
            if k.faded {
                // nearest surface only: depth first, then that surface blended
                ctx.color_mask(false, false, false, false);
                draw(0);
                ctx.color_mask(true, true, true, true);
                ctx.enable(Gl::BLEND);
                draw(3);
                ctx.disable(Gl::BLEND);
            } else if cutout {
                draw(1);
                ctx.enable(Gl::BLEND);
                ctx.depth_mask(false);
                draw(2);
                ctx.depth_mask(true);
                ctx.disable(Gl::BLEND);
            } else {
                draw(0);
            }
        }
        for at in 0..6 {
            ctx.vertex_attrib_divisor(at, 0);
            ctx.disable_vertex_attrib_array(at);
        }
        ctx.bind_buffer(Gl::ELEMENT_ARRAY_BUFFER, None);
        ctx.disable(Gl::CULL_FACE);
    }
}

// ─── the UI layer ───────────────────────────────────────────────────────────

/// `ui_begin`: the UI's own pixels, see-through where nothing is drawn. `probe` is the
/// pointer position `ui_pixel_drawn` will ask about.
pub fn ui_open(w: usize, h: usize, probe: (f32, f32)) -> Vec<u32> {
    let buf = UI.with(|u| {
        let mut u = u.borrow_mut();
        let b = std::mem::take(&mut u.0);
        if u.1 == w && u.2 == h && b.len() == w * h { b } else { vec![CLEAR; w * h] }
    });
    let at = if probe.0 >= 0.0 && probe.1 >= 0.0 && (probe.0 as usize) < w { probe.1 as usize * w + probe.0 as usize } else { usize::MAX };
    PROBE.with(|p| p.set((at, buf.get(at).copied().unwrap_or(CLEAR))));
    buf
}

pub fn ui_close(buf: Vec<u32>, w: usize, h: usize) {
    UI.with(|u| *u.borrow_mut() = (buf, w, h));
}

/// Did the open UI layer draw pixel `at`?
pub fn ui_drew(buf: &[u32], at: usize) -> bool {
    let (p, before) = PROBE.with(|p| p.get());
    buf.get(at).is_some_and(|&c| c != if p == at { before } else { CLEAR })
}

// ─── present ────────────────────────────────────────────────────────────────

/// Finish the frame on the canvas and hand it to `ship(canvas holds the UI alone?)`.
/// `post_done`: `flush_post` ran, so what is in `buf` goes over the graded scene.
pub fn present(buf: &mut PixBuf, w: usize, h: usize, post_done: bool, toon: &super::toon::ToonConfig, mut ship: impl FnMut(bool)) {
    let (ow, oh) = OUTPUT.with(|o| o.get());
    let (ow, oh) = if ow > 0 && oh > 0 { (ow, oh) } else { (w as u32, h as u32) };
    super::webgl::fit_canvas(ow, oh);
    let split = SPLIT.with(|s| s.get());
    let (ramp, dof) = (&toon.ramp, DOF.with(|d| d.take()));
    with(|gpu, ctx| {
        if !post_done || !gpu.begun {
            gpu.under_layer(ctx, buf, w, h);
        }
        let want = toon.fxaa || dof.is_some();
        if want && gpu.lens.is_none() && !gpu.lens_failed {
            match Lens::new(ctx) {
                Ok(l) => gpu.lens = Some(l),
                Err(e) => {
                    log(&format!("[ling webgl] FXAA / depth of field unavailable: {e}"));
                    gpu.lens_failed = true;
                },
            }
        }
        let mut lens = gpu.lens.as_mut().filter(|_| want);
        match &mut lens {
            Some(l) => l.plates[0].target(ctx, w as i32, h as i32),
            None => {
                ctx.bind_framebuffer(Gl::FRAMEBUFFER, None);
                ctx.viewport(0, 0, ow as i32, oh as i32);
            },
        }
        ctx.disable(Gl::DEPTH_TEST);
        ctx.disable(Gl::BLEND);

        let lut = super::toon::ramp_lut(ramp);
        ctx.active_texture(Gl::TEXTURE1);
        ctx.bind_texture(Gl::TEXTURE_2D, Some(&gpu.ramp_tex));
        if lut != gpu.ramp {
            // Safety: the view is read by the call below, before anything can grow wasm memory.
            let n = lut.len().min(2048);
            let data = js_sys::Float32Array::from(&lut[..n]);
            let _ = ctx.tex_image_2d_with_i32_and_i32_and_i32_and_format_and_type_and_opt_array_buffer_view(
                Gl::TEXTURE_2D, 0, Gl::R32F as i32, n as i32, 1, 0, Gl::RED, Gl::FLOAT, Some(&data),
            );
            gpu.ramp = lut;
        }
        let grade = super::grade::current();
        ctx.active_texture(Gl::TEXTURE2);
        ctx.bind_texture(Gl::TEXTURE_2D, Some(&gpu.lut_tex));
        if let Some(l) = &grade {
            if !gpu.lut.as_ref().is_some_and(|o| Arc::ptr_eq(o, l)) {
                upload_rows(ctx, l, 512, 0, 512);
                gpu.lut = Some(l.clone());
            }
        }
        ctx.active_texture(Gl::TEXTURE0);
        ctx.bind_texture(Gl::TEXTURE_2D, gpu.target.as_ref().map(|t| &t.tex));
        ctx.use_program(Some(&gpu.post.0));
        ctx.uniform1i(gpu.post.1.as_ref(), !ramp.stops.is_empty() as i32);
        ctx.uniform1i(gpu.post.2.as_ref(), grade.is_some() as i32);
        ctx.draw_arrays(Gl::TRIANGLES, 0, 3);
        if let (Some(l), Some(t)) = (lens, &gpu.target) {
            l.draw(ctx, &t.depth, (ow, oh), toon.fxaa, dof);
        }

        if post_done && std::mem::take(&mut buf.touched) && gpu.over.take(ctx, &mut buf.px, w, h) {
            gpu.draw_layer(ctx, 1);
        }
        if split {
            ship(false);
            ctx.clear_color(0.0, 0.0, 0.0, 0.0);
            ctx.clear(Gl::COLOR_BUFFER_BIT);
        }
        UI.with(|u| {
            let (px, uw, uh) = &mut *u.borrow_mut();
            if gpu.ui.take(ctx, px, *uw, *uh) {
                gpu.draw_layer(ctx, 2);
            }
        });
        ship(split);

        gpu.begun = false;
        gpu.frames += 1;
        if gpu.frames % 60 == 0 {
            gpu.textures.retain(|_, (weak, tex)| {
                let live = weak.strong_count() > 0;
                if !live {
                    ctx.delete_texture(Some(tex));
                }
                live
            });
        }
    });
}
