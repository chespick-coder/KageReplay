use std::sync::Arc;

use eframe::egui::{self, Rect};
use eframe::egui_glow;
use eframe::glow::{self, HasContext};
use parking_lot::Mutex;

use crate::engine::playback::{color_coefficients, VideoFrame};

const VERTEX: &str = r#"#version 140
out vec2 v_uv;
void main() {
    vec2 corner = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));
    v_uv = vec2(corner.x, 1.0 - corner.y);
    gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);
}
"#;

const FRAGMENT: &str = r#"#version 140
in vec2 v_uv;
out vec4 frag;
uniform sampler2D luma_plane;
uniform sampler2D chroma_plane;
uniform mat3 to_rgb;
uniform float luma_offset;
uniform float opacity;
uniform vec2 size;
uniform float radius;
void main() {
    float luma = texture(luma_plane, v_uv).r - luma_offset;
    vec2 chroma = texture(chroma_plane, v_uv).rg - vec2(0.5);
    vec3 rgb = clamp(to_rgb * vec3(luma, chroma), 0.0, 1.0);
    vec2 p = abs(v_uv * size - size * 0.5) - (size * 0.5 - vec2(radius));
    float d = length(max(p, vec2(0.0))) + min(max(p.x, p.y), 0.0) - radius;
    float a = clamp(0.5 - d, 0.0, 1.0) * opacity;
    frag = vec4(rgb * a, a);
}
"#;

struct Gl {
    program: glow::Program,
    vao: glow::VertexArray,
    luma: glow::Texture,
    chroma: glow::Texture,
    size: (i32, i32),
}

struct Upload {
    frame: Option<VideoFrame>,
    matrix: [f32; 9],
    luma_offset: f32,
}

pub struct VideoSurface {
    upload: Arc<Mutex<Upload>>,
    size: Option<(usize, usize)>,
}

static GL: Mutex<Option<Result<Gl, ()>>> = Mutex::new(None);
static FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn failed() -> bool {
    FAILED.load(std::sync::atomic::Ordering::Relaxed)
}

impl VideoSurface {
    pub fn new() -> Self {
        Self { upload: Arc::new(Mutex::new(Upload { frame: None, matrix: matrix(false, false).0, luma_offset: 16.0 / 255.0 })), size: None }
    }

    pub fn push(&mut self, frame: VideoFrame) {
        self.size = Some((frame.width, frame.height));
        let (matrix, luma_offset) = matrix(frame.bt601, frame.full_range);
        let mut upload = self.upload.lock();
        upload.matrix = matrix;
        upload.luma_offset = luma_offset;
        upload.frame = Some(frame);
    }

    pub fn size(&self) -> Option<egui::Vec2> {
        self.size.map(|(w, h)| egui::vec2(w as f32, h as f32))
    }

    pub fn clear(&mut self) {
        self.size = None;
        self.upload.lock().frame = None;
    }

    pub fn paint(&self, painter: &egui::Painter, rect: Rect, radius: f32, opacity: f32) {
        let upload = self.upload.clone();
        let callback = egui_glow::CallbackFn::new(move |info, glow_painter| {
            let gl = glow_painter.gl();
            let pixels_per_point = info.pixels_per_point;
            unsafe { draw(gl, &upload, info.viewport.size() * pixels_per_point, radius * pixels_per_point, opacity) };
        });
        painter.add(egui::PaintCallback { rect, callback: Arc::new(callback) });
    }
}

fn matrix(bt601: bool, full_range: bool) -> ([f32; 9], f32) {
    let (y_scale, y_offset, rv, gu, gv, bu) = color_coefficients(bt601, full_range);
    ([y_scale, y_scale, y_scale, 0.0, -gu, bu, rv, -gv, 0.0], y_offset)
}

unsafe fn compile(gl: &glow::Context) -> Result<Gl, String> {
    unsafe {
        let program = gl.create_program()?;
        let mut shaders = Vec::new();
        for (kind, source) in [(glow::VERTEX_SHADER, VERTEX), (glow::FRAGMENT_SHADER, FRAGMENT)] {
            let shader = gl.create_shader(kind)?;
            gl.shader_source(shader, source);
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                return Err(gl.get_shader_info_log(shader));
            }
            gl.attach_shader(program, shader);
            shaders.push(shader);
        }
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            return Err(gl.get_program_info_log(program));
        }
        for shader in shaders {
            gl.detach_shader(program, shader);
            gl.delete_shader(shader);
        }
        let vao = gl.create_vertex_array()?;
        let texture = || -> Result<glow::Texture, String> {
            let texture = gl.create_texture()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
            Ok(texture)
        };
        let luma = texture()?;
        let chroma = texture()?;
        Ok(Gl { program, vao, luma, chroma, size: (0, 0) })
    }
}

unsafe fn draw(gl: &glow::Context, upload: &Mutex<Upload>, size: egui::Vec2, radius: f32, opacity: f32) {
    let mut slot = GL.lock();
    if slot.is_none() {
        let compiled = unsafe { compile(gl) };
        if let Err(err) = &compiled {
            crate::log_error!("video shader failed: {err}");
            FAILED.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        *slot = Some(compiled.map_err(|_| ()));
    }
    let Some(Ok(state)) = slot.as_mut() else { return };
    let (frame, matrix, luma_offset) = {
        let mut upload = upload.lock();
        (upload.frame.take(), upload.matrix, upload.luma_offset)
    };
    unsafe {
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(state.chroma));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(state.luma));
        if let Some(frame) = &frame {
            let (w, h) = (frame.width as i32, frame.height as i32);
            let (luma, chroma) = frame.nv12.split_at(frame.width * frame.height);
            if state.size != (w, h) {
                state.size = (w, h);
                gl.tex_image_2d(glow::TEXTURE_2D, 0, glow::R8 as i32, w, h, 0, glow::RED, glow::UNSIGNED_BYTE, Some(luma));
                gl.active_texture(glow::TEXTURE1);
                gl.tex_image_2d(glow::TEXTURE_2D, 0, glow::RG8 as i32, w / 2, h / 2, 0, glow::RG, glow::UNSIGNED_BYTE, Some(chroma));
            } else {
                gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, w, h, glow::RED, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(luma));
                gl.active_texture(glow::TEXTURE1);
                gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, w / 2, h / 2, glow::RG, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(chroma));
            }
            gl.active_texture(glow::TEXTURE0);
        }
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
        if state.size.0 == 0 {
            return;
        }
        gl.use_program(Some(state.program));
        gl.bind_vertex_array(Some(state.vao));
        let location = |name: &str| gl.get_uniform_location(state.program, name);
        gl.uniform_1_i32(location("luma_plane").as_ref(), 0);
        gl.uniform_1_i32(location("chroma_plane").as_ref(), 1);
        gl.uniform_matrix_3_f32_slice(location("to_rgb").as_ref(), false, &matrix);
        gl.uniform_1_f32(location("luma_offset").as_ref(), luma_offset);
        gl.uniform_1_f32(location("opacity").as_ref(), opacity.clamp(0.0, 1.0));
        gl.uniform_2_f32(location("size").as_ref(), size.x.max(1.0), size.y.max(1.0));
        gl.uniform_1_f32(location("radius").as_ref(), radius.min(size.x.min(size.y) / 2.0).max(0.0));
        gl.enable(glow::BLEND);
        gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.bind_vertex_array(None);
    }
}
