//! Blur the video under the controls before egui draws the controls.

use std::sync::Arc;

use eframe::egui::{Rect, TextureId, pos2, vec2};
use eframe::glow::{self, HasContext as _};

pub(super) struct Backdrop {
    gl: Arc<glow::Context>,
    program: glow::Program,
    vertices: glow::VertexArray,
    framebuffer: glow::Framebuffer,
    scratch: glow::Texture,
    output: glow::Texture,
    id: TextureId,
    allocated: [[i32; 2]; 2],
}

impl Backdrop {
    pub(super) fn new(
        gl: Arc<glow::Context>,
        register: impl FnOnce(glow::Texture) -> TextureId,
    ) -> Option<Self> {
        let version = gl.version();
        let header = if version.is_embedded && version.major >= 3 {
            "#version 300 es\nprecision highp float;\n"
        } else if !version.is_embedded && (version.major, version.minor) >= (3, 2) {
            "#version 150\n"
        } else {
            return None;
        };
        // SAFETY: As for the video surface, eframe keeps this context
        // current throughout creation, drawing and shutdown.
        unsafe {
            let program = gl.create_program().ok()?;
            if !link(&gl, program, header) {
                gl.delete_program(program);
                return None;
            }
            let vertices = gl.create_vertex_array();
            let framebuffer = gl.create_framebuffer();
            let scratch = gl.create_texture();
            let output = gl.create_texture();
            if let (Ok(vertices), Ok(framebuffer), Ok(scratch), Ok(output)) =
                (&vertices, &framebuffer, &scratch, &output)
            {
                return Some(Self {
                    gl,
                    program,
                    vertices: *vertices,
                    framebuffer: *framebuffer,
                    scratch: *scratch,
                    output: *output,
                    id: register(*output),
                    allocated: [[0; 2]; 2],
                });
            }
            gl.delete_program(program);
            if let Ok(vao) = vertices {
                gl.delete_vertex_array(vao);
            }
            if let Ok(fbo) = framebuffer {
                gl.delete_framebuffer(fbo);
            }
            for texture in [scratch, output].into_iter().flatten() {
                gl.delete_texture(texture);
            }
            None
        }
    }

    pub(super) fn draw(
        &mut self,
        video: glow::Texture,
        viewport: Rect,
        bounds: Rect,
        scale: f32,
    ) -> Option<TextureId> {
        let crop = Crop::new(viewport, bounds, scale)?;
        let gl = &self.gl;
        // SAFETY: Each pass reads and writes distinct textures in
        // the current window context. Return to the default framebuffer
        // even if allocation fails. Egui sets its own viewport and
        // blending before compositing the sharp controls.
        unsafe {
            gl.disable(glow::BLEND);
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::DEPTH_TEST);
            gl.disable(glow::CULL_FACE);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.framebuffer));
            gl.bind_vertex_array(Some(self.vertices));
            gl.use_program(Some(self.program));
            let complete = self.pass(0, video, self.scratch, crop.horizontal, crop.sigma)
                && self.pass(1, self.scratch, self.output, crop.vertical, crop.sigma);
            gl.use_program(None);
            gl.bind_vertex_array(None);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
            self.allocated = if complete {
                [crop.horizontal.size, crop.vertical.size]
            } else {
                [[0; 2]; 2]
            };
            complete.then_some(self.id)
        }
    }

    fn pass(
        &self,
        axis: usize,
        source: glow::Texture,
        target: glow::Texture,
        pass: Pass,
        sigma: f32,
    ) -> bool {
        let gl = &self.gl;
        let [width, height] = pass.size;
        let region = pass.source;
        // SAFETY: The program and framebuffer are bound by draw.
        // Allocate only when dimensions change, including scale.
        unsafe {
            if self.allocated[axis] != pass.size {
                gl.bind_texture(glow::TEXTURE_2D, Some(target));
                for key in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, key, glow::LINEAR.cast_signed());
                }
                for key in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, key, glow::CLAMP_TO_EDGE.cast_signed());
                }
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8.cast_signed(),
                    width,
                    height,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
            }
            gl.framebuffer_texture_2d(
                glow::DRAW_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(target),
                0,
            );
            if self.allocated[axis] != pass.size
                && gl.check_framebuffer_status(glow::DRAW_FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE
            {
                return false;
            }
            gl.viewport(0, 0, width, height);
            gl.bind_texture(glow::TEXTURE_2D, Some(source));
            let location = |name| gl.get_uniform_location(self.program, name);
            gl.uniform_4_f32(
                location("region").as_ref(),
                region.left(),
                region.top(),
                region.width(),
                region.height(),
            );
            let direction = if axis == 0 { [1.0, 0.0] } else { [0.0, 1.0] };
            gl.uniform_3_f32(
                location("kernel").as_ref(),
                direction[0],
                direction[1],
                sigma,
            );
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            true
        }
    }
}

impl Drop for Backdrop {
    fn drop(&mut self) {
        // SAFETY: Eframe owns the registered output texture. The
        // remaining objects live only as long as the video surface.
        unsafe {
            self.gl.delete_program(self.program);
            self.gl.delete_framebuffer(self.framebuffer);
            self.gl.delete_vertex_array(self.vertices);
            self.gl.delete_texture(self.scratch);
        }
    }
}

struct Crop {
    horizontal: Pass,
    vertical: Pass,
    sigma: f32,
}

#[derive(Clone, Copy)]
struct Pass {
    source: Rect,
    size: [i32; 2],
}

impl Crop {
    #[expect(clippy::cast_possible_truncation)]
    fn new(viewport: Rect, bounds: Rect, scale: f32) -> Option<Self> {
        if !bounds.is_positive() || !viewport.contains_rect(bounds) || scale <= 0.0 {
            return None;
        }
        // A ten-point standard deviation softens detail at any DPI.
        // Three standard deviations cover over 99% of the kernel.
        let sigma = 10.0 * scale;
        let margin = (3.0 * sigma).ceil();
        let origin = ((bounds.min - viewport.min) * scale).round();
        let size = ((bounds.max - viewport.min) * scale).round() - origin;
        if size.x < 1.0 || size.y < 1.0 {
            return None;
        }
        // PERF: Reduce each axis only after filtering it. Two points
        // per output sample are ample for this soft gradient. Preserve
        // every source row plus the margin for the vertical pass.
        let width = (bounds.width() * 0.5).ceil();
        let height = (bounds.height() * 0.5).ceil();
        let strip = size.y + 2.0 * margin;
        Some(Self {
            horizontal: Pass {
                source: Rect::from_min_size(pos2(origin.x, origin.y - margin), vec2(size.x, strip)),
                size: [width as i32, strip as i32],
            },
            vertical: Pass {
                source: Rect::from_min_size(pos2(0.0, margin), vec2(width, size.y)),
                size: [width as i32, height as i32],
            },
            sigma,
        })
    }
}

fn link(gl: &glow::Context, program: glow::Program, header: &str) -> bool {
    // SAFETY: The program belongs to the current context. Attached
    // shaders remain alive until their program releases them.
    unsafe {
        for (kind, body) in [
            (glow::VERTEX_SHADER, VERTEX),
            (glow::FRAGMENT_SHADER, FRAGMENT),
        ] {
            let Ok(shader) = gl.create_shader(kind) else {
                return false;
            };
            gl.shader_source(shader, &format!("{header}{body}"));
            gl.compile_shader(shader);
            let compiled = gl.get_shader_compile_status(shader);
            if compiled {
                gl.attach_shader(program, shader);
            }
            gl.delete_shader(shader);
            if !compiled {
                return false;
            }
        }
        gl.link_program(program);
        gl.get_program_link_status(program)
    }
}

const VERTEX: &str = "
uniform vec4 region;
out vec2 pixel;
void main() {
    // Cover the target with one triangle. The first video row is
    // the top row in egui, so keep its orientation in both passes.
    vec2 uv = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2);
    pixel = region.xy + uv * region.zw;
    gl_Position = vec4(uv * 2.0 - 1.0, 0.0, 1.0);
}
";

const FRAGMENT: &str = "
uniform sampler2D source;
uniform vec3 kernel;
in vec2 pixel;
out vec4 color;
void main() {
    vec2 size = vec2(textureSize(source, 0));
    vec2 axis = kernel.xy;
    float sigma = kernel.z;
    // Each linear fetch averages two adjacent texels. Anchor the
    // pairs to the source so fine detail stays steady while dragging.
    float phase = 1.0 - mod(dot(pixel, axis), 2.0);
    float radius = ceil(1.5 * sigma);
    vec3 sum = vec3(0.0);
    float total = 0.0;
    for (float i = -radius; i <= radius; i += 1.0) {
        float offset = phase + 2.0 * i;
        float weight = exp(-0.5 * offset * offset / (sigma * sigma));
        vec2 point = clamp(pixel + offset * axis, vec2(0.5), size - 0.5);
        sum += weight * texture(source, point / size).rgb;
        total += weight;
    }
    color = vec4(sum / total, 1.0);
}
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_includes_surrounding_rows_and_keeps_the_panel_at_the_same_scale() {
        let viewport = Rect::from_min_size(pos2(10.0, 40.0), vec2(640.0, 480.0));
        let panel = Rect::from_min_size(pos2(90.0, 240.0), vec2(440.0, 70.0));
        let crop = Crop::new(viewport, panel, 2.0).unwrap();
        assert_eq!(crop.horizontal.source.min, pos2(160.0, 340.0));
        assert_eq!(crop.horizontal.source.max, pos2(1040.0, 600.0));
        assert_eq!(crop.horizontal.size, [220, 260]);
        assert_eq!(crop.vertical.source.min, pos2(0.0, 60.0));
        assert_eq!(crop.vertical.source.max, pos2(220.0, 200.0));
        assert_eq!(crop.vertical.size, [220, 35]);
        let single = Crop::new(viewport, panel, 1.0).unwrap();
        assert_eq!(crop.vertical.size, single.vertical.size);
        assert_eq!(single.horizontal.size, [220, 130]);
    }

    #[test]
    fn crop_handles_a_fractional_video_edge_but_rejects_an_outside_panel() {
        let viewport = Rect::from_min_size(pos2(5.5, 11.0), vec2(461.5, 275.0));
        let panel = Rect::from_min_max(pos2(13.0, 201.0), viewport.max);
        let crop = Crop::new(viewport, panel, 1.5).unwrap();
        assert_eq!(crop.horizontal.source.right(), 692.0);
        assert_eq!(crop.vertical.size, [227, 43]);
        assert!(Crop::new(viewport, panel.translate(vec2(1.0, 0.0)), 1.5).is_none());
        assert!(Crop::new(viewport, Rect::ZERO, 1.0).is_none());
    }
}
