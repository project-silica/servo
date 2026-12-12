/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust CPU software rasterizer for `egui 0.38` (`ClippedPrimitive` meshes
//! and `TexturesDelta` RGBA8 font/favicon atlases) directly into Silica's
//! BGRA8888 `silica.ui.Surface` pixel buffer.
//!
//! No OpenGL / Mesa / EGL required; composes seamlessly with WebRender's `swgl`
//! CPU output!

use std::collections::HashMap;

use egui::TexturesDelta;
use egui::epaint::{ClippedPrimitive, ImageData, Mesh, Primitive, TextureId, Vertex};

struct Texture {
    width: usize,
    height: usize,
    /// Premultiplied sRGBA `[r, g, b, a]` per texel (matching `egui::Color32`).
    pixels: Vec<[u8; 4]>,
}

impl Texture {
    fn sample_nearest(&self, u: f32, v: f32) -> [u8; 4] {
        if self.width == 0 || self.height == 0 {
            return [255, 255, 255, 255];
        }
        let x = ((u * self.width as f32).floor() as isize).clamp(0, self.width as isize - 1) as usize;
        let y = ((v * self.height as f32).floor() as isize).clamp(0, self.height as isize - 1) as usize;
        self.pixels[y * self.width + x]
    }

    fn sample_bilinear(&self, u: f32, v: f32) -> [u8; 4] {
        if self.width == 0 || self.height == 0 {
            return [255, 255, 255, 255];
        }
        let fx = (u * self.width as f32 - 0.5).clamp(0.0, (self.width - 1) as f32);
        let fy = (v * self.height as f32 - 0.5).clamp(0.0, (self.height - 1) as f32);
        let x0 = fx.floor() as usize;
        let y0 = fy.floor() as usize;
        let x1 = (x0 + 1).min(self.width - 1);
        let y1 = (y0 + 1).min(self.height - 1);
        let tx = fx - x0 as f32;
        let ty = fy - y0 as f32;

        let p00 = self.pixels[y0 * self.width + x0];
        let p10 = self.pixels[y0 * self.width + x1];
        let p01 = self.pixels[y1 * self.width + x0];
        let p11 = self.pixels[y1 * self.width + x1];

        let w00 = (1.0 - tx) * (1.0 - ty);
        let w10 = tx * (1.0 - ty);
        let w01 = (1.0 - tx) * ty;
        let w11 = tx * ty;

        let mut out = [0u8; 4];
        for c in 0..4 {
            let val = p00[c] as f32 * w00
                + p10[c] as f32 * w10
                + p01[c] as f32 * w01
                + p11[c] as f32 * w11;
            out[c] = (val + 0.5).clamp(0.0, 255.0) as u8;
        }
        out
    }
}

/// Persistent texture atlas + triangle rasterizer for `egui` primitives.
#[derive(Default)]
pub struct EguiSoftwareRasterizer {
    textures: HashMap<TextureId, Texture>,
}

impl EguiSoftwareRasterizer {
    pub fn apply_textures_delta(&mut self, delta: &TexturesDelta) {
        for (id, image_deltas) in &delta.set {
            for image_delta in image_deltas {
                let ImageData::Color(color_img) = &image_delta.image;
                let [w, h] = color_img.resolution();
                let src_pixels: Vec<[u8; 4]> = color_img
                    .pixels()
                    .iter()
                    .map(|c| c.to_array())
                    .collect();

                if let Some([px, py]) = image_delta.pos {
                    if let Some(tex) = self.textures.get_mut(id) {
                        for row in 0..h {
                            let dy = py + row;
                            if dy >= tex.height {
                                break;
                            }
                            for col in 0..w {
                                let dx = px + col;
                                if dx >= tex.width {
                                    break;
                                }
                                tex.pixels[dy * tex.width + dx] = src_pixels[row * w + col];
                            }
                        }
                        continue;
                    }
                }
                self.textures.insert(
                    *id,
                    Texture {
                        width: w,
                        height: h,
                        pixels: src_pixels,
                    },
                );
            }
        }

        for id in &delta.free {
            self.textures.remove(id);
        }
    }

    /// Rasterize all tessellated `egui` primitives onto `dst_bgra` (`width x height`, BGRA8888),
    /// shifted down by `y_offset_px` physical pixels (below Silica's window titlebar).
    pub fn paint(
        &self,
        dst_bgra: &mut [u8],
        fb_width: u32,
        fb_height: u32,
        y_offset_px: i32,
        pixels_per_point: f32,
        primitives: &[ClippedPrimitive],
    ) {
        let fb_w = fb_width as usize;
        let fb_h = fb_height as usize;
        if fb_w == 0 || fb_h == 0 || dst_bgra.len() < fb_w * fb_h * 4 {
            return;
        }
        let min_y_bound = y_offset_px.clamp(0, fb_h as i32);

        for prim in primitives {
            let Primitive::Mesh(mesh) = &prim.primitive else {
                continue;
            };
            if mesh.indices.len() < 3 || mesh.vertices.is_empty() {
                continue;
            }
            let clip_min_x = ((prim.clip_rect.min.x * pixels_per_point).floor() as i32).clamp(0, fb_w as i32);
            let clip_min_y = ((prim.clip_rect.min.y * pixels_per_point).floor() as i32 + y_offset_px).clamp(min_y_bound, fb_h as i32);
            let clip_max_x = ((prim.clip_rect.max.x * pixels_per_point).ceil() as i32).clamp(0, fb_w as i32);
            let clip_max_y = ((prim.clip_rect.max.y * pixels_per_point).ceil() as i32 + y_offset_px).clamp(min_y_bound, fb_h as i32);
            if clip_min_x >= clip_max_x || clip_min_y >= clip_max_y {
                continue;
            }

            let tex = self.textures.get(&mesh.texture_id);
            self.rasterize_mesh(
                dst_bgra,
                fb_w,
                y_offset_px as f32,
                pixels_per_point,
                mesh,
                tex,
                [clip_min_x, clip_min_y, clip_max_x, clip_max_y],
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rasterize_mesh(
        &self,
        dst_bgra: &mut [u8],
        fb_w: usize,
        y_off: f32,
        ppp: f32,
        mesh: &Mesh,
        tex: Option<&Texture>,
        clip: [i32; 4],
    ) {
        let verts = &mesh.vertices;
        let indices = &mesh.indices;
        let is_font_atlas = mesh.texture_id == TextureId::Managed(0);

        let mut i = 0;
        while i + 2 < indices.len() {
            let (i0, i1, i2) = (indices[i] as usize, indices[i + 1] as usize, indices[i + 2] as usize);
            i += 3;
            if i0 >= verts.len() || i1 >= verts.len() || i2 >= verts.len() {
                continue;
            }
            let v0 = verts[i0];
            let v1 = verts[i1];
            let v2 = verts[i2];

            // Fast path: axis-aligned solid untextured quad pair (2 triangles sharing same color + white UV).
            if i + 2 < indices.len() {
                let (j0, j1, j2) = (indices[i] as usize, indices[i + 1] as usize, indices[i + 2] as usize);
                if j0 < verts.len() && j1 < verts.len() && j2 < verts.len() {
                    if let Some((x0, y0, x1, y1, color)) =
                        detect_solid_rect(&v0, &v1, &v2, &verts[j0], &verts[j1], &verts[j2], y_off, ppp)
                    {
                        fill_rect_premul(dst_bgra, fb_w, x0, y0, x1, y1, color, clip);
                        i += 3;
                        continue;
                    }
                }
            }

            rasterize_triangle(dst_bgra, fb_w, y_off, ppp, &v0, &v1, &v2, tex, is_font_atlas, clip);
        }
    }
}

/// Detect a pair of triangles forming an axis-aligned solid-color rectangle using
/// egui's white pixel UV (`uv == (0, 0)` on the managed font atlas).
#[allow(clippy::too_many_arguments)]
fn detect_solid_rect(
    a0: &Vertex,
    a1: &Vertex,
    a2: &Vertex,
    b0: &Vertex,
    b1: &Vertex,
    b2: &Vertex,
    y_off: f32,
    ppp: f32,
) -> Option<(i32, i32, i32, i32, [u8; 4])> {
    let c = a0.color;
    if a1.color != c || a2.color != c || b0.color != c || b1.color != c || b2.color != c {
        return None;
    }
    let white_uv = |v: &Vertex| v.uv.x <= 1e-4 && v.uv.y <= 1e-4;
    if !(white_uv(a0) && white_uv(a1) && white_uv(a2) && white_uv(b0) && white_uv(b1) && white_uv(b2)) {
        return None;
    }
    let pts = [a0.pos, a1.pos, a2.pos, b0.pos, b1.pos, b2.pos];
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for p in pts {
        min_x = min_x.min(p.x);
        min_y = min_y.min(p.y);
        max_x = max_x.max(p.x);
        max_y = max_y.max(p.y);
    }
    // Every vertex must lie on one of the 4 corners of the bounding box.
    for p in pts {
        let on_x = (p.x - min_x).abs() < 1e-3 || (p.x - max_x).abs() < 1e-3;
        let on_y = (p.y - min_y).abs() < 1e-3 || (p.y - max_y).abs() < 1e-3;
        if !(on_x && on_y) {
            return None;
        }
    }
    Some((
        (min_x * ppp).round() as i32,
        (min_y * ppp + y_off).round() as i32,
        (max_x * ppp).round() as i32,
        (max_y * ppp + y_off).round() as i32,
        c.to_array(),
    ))
}

/// Composite a premultiplied `[r, g, b, a]` source over one straight-alpha
/// BGRA8888 destination pixel, keeping the result straight alpha: the form
/// `silica.ui.Surface` buffers hold, so the compositor's glass shows through
/// what is translucent. Over an opaque destination this is the plain
/// premultiplied `over`.
#[inline]
fn over_straight(d: &mut [u8], src: [u8; 4]) {
    let [sr, sg, sb, sa] = src;
    let (sa32, da) = (sa as u32, d[3] as u32);
    if sa == 0 {
        return;
    }
    if sa == 255 || da == 0 {
        // Nothing beneath to keep: un-premultiply the source.
        let un = |c: u8| ((c as u32 * 255 + sa32 / 2) / sa32).min(255) as u8;
        d.copy_from_slice(&[un(sb), un(sg), un(sr), sa]);
        return;
    }
    let inv = 255 - sa32;
    if da == 255 {
        d[0] = (sb as u32 + (d[0] as u32 * inv + 127) / 255).min(255) as u8;
        d[1] = (sg as u32 + (d[1] as u32 * inv + 127) / 255).min(255) as u8;
        d[2] = (sr as u32 + (d[2] as u32 * inv + 127) / 255).min(255) as u8;
        return;
    }
    // Both translucent: premultiply the destination, `over`, un-premultiply.
    let out_a = sa32 + (da * inv + 127) / 255;
    let ch = |s: u8, dc: u8| {
        let dpm = (dc as u32 * da + 127) / 255;
        let opm = s as u32 + (dpm * inv + 127) / 255;
        ((opm * 255 + out_a / 2) / out_a).min(255) as u8
    };
    let (b, g, r) = (ch(sb, d[0]), ch(sg, d[1]), ch(sr, d[2]));
    d.copy_from_slice(&[b, g, r, out_a.min(255) as u8]);
}

fn fill_rect_premul(
    dst_bgra: &mut [u8],
    fb_w: usize,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    src: [u8; 4],
    clip: [i32; 4],
) {
    let sx = x0.max(clip[0]);
    let sy = y0.max(clip[1]);
    let ex = x1.min(clip[2]);
    let ey = y1.min(clip[3]);
    if sx >= ex || sy >= ey {
        return;
    }
    let [sr, sg, sb, sa] = src;
    if sa == 0 {
        return;
    }
    if sa == 255 {
        let px = [sb, sg, sr, 255u8];
        for y in sy..ey {
            let row_off = (y as usize * fb_w + sx as usize) * 4;
            let count = (ex - sx) as usize;
            let row = &mut dst_bgra[row_off..row_off + count * 4];
            for chunk in row.chunks_exact_mut(4) {
                chunk.copy_from_slice(&px);
            }
        }
    } else {
        for y in sy..ey {
            let row_off = (y as usize * fb_w + sx as usize) * 4;
            let count = (ex - sx) as usize;
            let row = &mut dst_bgra[row_off..row_off + count * 4];
            for chunk in row.chunks_exact_mut(4) {
                over_straight(chunk, src);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn rasterize_triangle(
    dst_bgra: &mut [u8],
    fb_w: usize,
    y_off: f32,
    ppp: f32,
    v0: &Vertex,
    v1: &Vertex,
    v2: &Vertex,
    tex: Option<&Texture>,
    is_font_atlas: bool,
    clip: [i32; 4],
) {
    let x0 = v0.pos.x * ppp;
    let y0 = v0.pos.y * ppp + y_off;
    let x1 = v1.pos.x * ppp;
    let y1 = v1.pos.y * ppp + y_off;
    let x2 = v2.pos.x * ppp;
    let y2 = v2.pos.y * ppp + y_off;

    let area = edge(x0, y0, x1, y1, x2, y2);
    if area.abs() < 1e-4 {
        return;
    }
    let inv_area = 1.0 / area;

    let min_x = (x0.min(x1).min(x2).floor() as i32).max(clip[0]);
    let min_y = (y0.min(y1).min(y2).floor() as i32).max(clip[1]);
    let max_x = (x0.max(x1).max(x2).ceil() as i32).min(clip[2]);
    let max_y = (y0.max(y1).max(y2).ceil() as i32).min(clip[3]);
    if min_x >= max_x || min_y >= max_y {
        return;
    }

    let c0 = v0.color.to_array();
    let c1 = v1.color.to_array();
    let c2 = v2.color.to_array();
    let uniform_color = c0 == c1 && c1 == c2;
    let white_uv = v0.uv.x <= 1e-4
        && v0.uv.y <= 1e-4
        && v1.uv.x <= 1e-4
        && v1.uv.y <= 1e-4
        && v2.uv.x <= 1e-4
        && v2.uv.y <= 1e-4;

    for py in min_y..max_y {
        let fy = py as f32 + 0.5;
        let row_base = py as usize * fb_w;
        for px in min_x..max_x {
            let fx = px as f32 + 0.5;
            let w0 = edge(x1, y1, x2, y2, fx, fy) * inv_area;
            let w1 = edge(x2, y2, x0, y0, fx, fy) * inv_area;
            let w2 = 1.0 - w0 - w1;
            if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                continue;
            }

            let vc = if uniform_color {
                c0
            } else {
                [
                    (c0[0] as f32 * w0 + c1[0] as f32 * w1 + c2[0] as f32 * w2 + 0.5).clamp(0.0, 255.0) as u8,
                    (c0[1] as f32 * w0 + c1[1] as f32 * w1 + c2[1] as f32 * w2 + 0.5).clamp(0.0, 255.0) as u8,
                    (c0[2] as f32 * w0 + c1[2] as f32 * w1 + c2[2] as f32 * w2 + 0.5).clamp(0.0, 255.0) as u8,
                    (c0[3] as f32 * w0 + c1[3] as f32 * w1 + c2[3] as f32 * w2 + 0.5).clamp(0.0, 255.0) as u8,
                ]
            };

            let src = if white_uv {
                vc
            } else if let Some(t) = tex {
                let u = v0.uv.x * w0 + v1.uv.x * w1 + v2.uv.x * w2;
                let v = v0.uv.y * w0 + v1.uv.y * w1 + v2.uv.y * w2;
                let tc = if is_font_atlas {
                    t.sample_nearest(u, v)
                } else {
                    t.sample_bilinear(u, v)
                };
                [
                    ((vc[0] as u32 * tc[0] as u32 + 127) / 255) as u8,
                    ((vc[1] as u32 * tc[1] as u32 + 127) / 255) as u8,
                    ((vc[2] as u32 * tc[2] as u32 + 127) / 255) as u8,
                    ((vc[3] as u32 * tc[3] as u32 + 127) / 255) as u8,
                ]
            } else {
                vc
            };

            let sa = src[3];
            if sa == 0 {
                continue;
            }
            let off = (row_base + px as usize) * 4;
            over_straight(&mut dst_bgra[off..off + 4], src);
        }
    }
}

#[inline]
fn edge(ax: f32, ay: f32, bx: f32, by: f32, px: f32, py: f32) -> f32 {
    (px - ax) * (by - ay) - (py - ay) * (bx - ax)
}
