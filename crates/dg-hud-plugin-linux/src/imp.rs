//! Linux OpenGL Core implementation of `libDgHudNative.so`.
//!
//! Mirrors the C API and full punch-through stream compositor of
//! `mod/native/darwin-universal/src/DgHudNative.mm`, using Vulkan `OPAQUE_FD`
//! imported into Unity's GLX OpenGL Core context via `GL_EXT_memory_object_fd`.
//!
//! Thread model:
//!   * `on_render_event` runs on Unity's render thread (GLX context current).
//!     All OpenGL calls live strictly here.
//!   * `DgHudNative_*` exports run on Unity's main thread from C#.
//!     `DgHudNative_SamplePixel` uses a separate Vulkan `SamplerGpu` so it
//!     never touches Unity's GLX context.

#![allow(non_snake_case, non_upper_case_globals, clippy::missing_safety_doc)]

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::os::fd::{IntoRawFd, OwnedFd};
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use dg_gpu::{
    canvas_socket_path, dup_fd, format_uuid, CanvasClient, CanvasDescriptor, ReceivedCanvas,
    ShmCanvasReader, CANVAS_STATUS_UUID_MISMATCH, CANVAS_TILING_LINEAR,
    CANVAS_TRANSPORT_CPU_SHM_FD, CPU_FALLBACK_UUID,
};

use crate::gl::*;
use crate::sampler::SamplerGpu;

const BACKEND_OPENGL_CORE: i32 = 1;

const STREAM_RECT_CAPACITY: usize = 16;
const ENCODING_MAGIC: u8 = 0xDD;
const PX_PER_RECT: usize = 7;
const ENCODING_ROW_PIXELS: usize = 1 + PX_PER_RECT * STREAM_RECT_CAPACITY;

// ---------------------------------------------------------------------
// Global state
// ---------------------------------------------------------------------

static BACKEND: AtomicI32 = AtomicI32::new(0);
static DEST_TEX: AtomicUsize = AtomicUsize::new(0);
static DEST_W: AtomicU32 = AtomicU32::new(0);
static DEST_H: AtomicU32 = AtomicU32::new(0);

static PENDING_PACKED: AtomicU64 = AtomicU64::new(0);
static LAST_COMPLETED: AtomicU64 = AtomicU64::new(0);

// Known canvas dimensions from the most recent descriptor (main-thread readable
// by `DgHudNative_GetSourceSize` without touching GL).
static KNOWN_CANVAS_SIZE: Mutex<Option<(u32, u32, u32)>> = Mutex::new(None);

// Diagnostics.
static STAT_BLITS: AtomicU64 = AtomicU64::new(0);
static STAT_ERRORS: AtomicU64 = AtomicU64::new(0);
static STAT_CACHE_MISSES: AtomicU64 = AtomicU64::new(0);
static ERR_NO_CTX: AtomicU64 = AtomicU64::new(0);
static ERR_LOOKUP: AtomicU64 = AtomicU64::new(0);
static ERR_IMPORT: AtomicU64 = AtomicU64::new(0);
static ERR_FBO: AtomicU64 = AtomicU64::new(0);
static ERR_NO_DEST: AtomicU64 = AtomicU64::new(0);

static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

// Render-thread-owned GL state.
struct GlCanvas {
    canvas_id: u32,
    width: u32,
    height: u32,
    mem_obj: GLuint,
    tex: GLuint,
}

enum ActiveCanvas {
    Gpu(GlCanvas),
    Cpu(Arc<ShmCanvasReader>),
}

impl ActiveCanvas {
    fn canvas_id(&self) -> u32 {
        match self {
            Self::Gpu(c) => c.canvas_id,
            Self::Cpu(r) => r.canvas_id(),
        }
    }
}

struct ChromaProgram {
    program: GLuint,
    loc_portrait: GLint,
    loc_rect_origin: GLint,
    loc_rect_size: GLint,
    vao: GLuint,
    _vbo: GLuint,
}

struct RenderState {
    gl: GlFns,
    gl_uuid: Option<[u8; 16]>,
    client: Option<CanvasClient>,
    canvas: Option<ActiveCanvas>,
    src_fbo: GLuint,
    dst_fbo: GLuint,
    last_dst_tex: GLuint,
    fbo_checked: bool,
    chroma: Option<ChromaProgram>,
    chroma_failed: bool,
    logged_first_decode: bool,
    logged_rect_count: i32,
    logged_first_clip: bool,
    logged_uuid_mismatch: bool,
}

unsafe impl Send for RenderState {}

static RENDER_STATE: Mutex<Option<RenderState>> = Mutex::new(None);

// Main-thread sampler state: GPU path uses a lightweight Vulkan 1×1 staging
// copy; CPU fallback path shares the double-buffered memfd `ShmCanvasReader`.
static PENDING_SAMPLER: Mutex<Option<ReceivedCanvas>> = Mutex::new(None);
static SAMPLER: Mutex<Option<SamplerGpu>> = Mutex::new(None);
static CPU_SAMPLER: Mutex<Option<Arc<ShmCanvasReader>>> = Mutex::new(None);

// Punch-through stream texture registry (C# main thread -> render thread).
struct StreamTexEntry {
    tex: GLuint,
    width: u32,
    height: u32,
    pending_bytes: Vec<u8>,
    pending_w: u32,
    pending_h: u32,
    has_pending: bool,
}

static STREAM_TEX: Mutex<Option<HashMap<u32, StreamTexEntry>>> = Mutex::new(None);

#[derive(Clone, Copy, Default)]
struct StreamRectSlot {
    id_hash: u32,
    x: i16,
    y: i16,
    w: u16,
    h: u16,
    clip_x: i16,
    clip_y: i16,
    clip_w: u16,
    clip_h: u16,
}

// ---------------------------------------------------------------------
// Logging & helpers
// ---------------------------------------------------------------------

fn log(msg: &str) {
    use std::io::Write;
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "[DgHudNative] {msg}");
    let _ = err.flush();
}

fn set_last_error(msg: impl Into<String>) {
    let msg = msg.into();
    log(&format!("last_error set: {msg}"));
    if let Ok(mut guard) = LAST_ERROR.lock() {
        *guard = msg;
    }
}

fn pack_pending(id: u32, gen: u32) -> u64 {
    ((gen as u64) << 32) | (id as u64)
}

fn unpack_pending(packed: u64) -> (u32, u32) {
    (packed as u32, (packed >> 32) as u32)
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811C_9DC5;
    for &b in bytes {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

fn session_id_from_env() -> String {
    std::env::var("DRAGONGLASS_SESSION")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".into())
}

// ---------------------------------------------------------------------
// GL initialization, canvas import, blit, and punch-through compositor
// ---------------------------------------------------------------------

unsafe fn ensure_render_state(
    slot: &mut Option<RenderState>,
) -> Option<&mut RenderState> {
    if slot.is_none() {
        let gl = match GlFns::load() {
            Ok(g) => g,
            Err(e) => {
                ERR_NO_CTX.fetch_add(1, Ordering::Relaxed);
                STAT_ERRORS.fetch_add(1, Ordering::Relaxed);
                set_last_error(format!("GL load failed: {e}"));
                return None;
            }
        };

        let force_cpu = std::env::var("DRAGONGLASS_FORCE_CPU")
            .ok()
            .is_some_and(|v| !v.is_empty() && v != "0");

        let renderer = gl.renderer_string();
        let gl_uuid = gl.device_uuid();
        let uuid_str = gl_uuid
            .as_ref()
            .map(format_uuid)
            .unwrap_or_else(|| "<unavailable>".into());
        log(&format!(
            "GL init: renderer={renderer:?} mem_obj_fd={} uuid={uuid_str} force_cpu={force_cpu}",
            gl.has_memory_object_fd
        ));

        let handshake_uuid = if force_cpu {
            log("DRAGONGLASS_FORCE_CPU is set — requesting CPU SHM fallback");
            CPU_FALLBACK_UUID
        } else if !gl.has_memory_object_fd {
            log(&format!(
                "GL driver ({renderer}) lacks GL_EXT_memory_object_fd — requesting CPU SHM fallback"
            ));
            CPU_FALLBACK_UUID
        } else if let Some(uuid) = gl_uuid {
            uuid
        } else {
            log("GL_DEVICE_UUID_EXT unavailable — requesting CPU SHM fallback");
            CPU_FALLBACK_UUID
        };

        let session = session_id_from_env();
        let sock_path = canvas_socket_path(&session);
        let client = match CanvasClient::start(sock_path.clone(), handshake_uuid) {
            Ok(c) => {
                log(&format!("canvas IPC client started: {}", sock_path.display()));
                Some(c)
            }
            Err(e) => {
                set_last_error(format!("canvas IPC client start failed: {e}"));
                None
            }
        };

        let mut src_fbo: GLuint = 0;
        let mut dst_fbo: GLuint = 0;
        (gl.gen_framebuffers)(1, &mut src_fbo);
        (gl.gen_framebuffers)(1, &mut dst_fbo);

        *slot = Some(RenderState {
            gl,
            gl_uuid,
            client,
            canvas: None,
            src_fbo,
            dst_fbo,
            last_dst_tex: 0,
            fbo_checked: false,
            chroma: None,
            chroma_failed: false,
            logged_first_decode: false,
            logged_rect_count: -1,
            logged_first_clip: false,
            logged_uuid_mismatch: false,
        });
    }
    slot.as_mut()
}

unsafe fn drop_old_canvas(rs: &mut RenderState) {
    if let Some(ActiveCanvas::Gpu(old)) = rs.canvas.take() {
        (rs.gl.delete_textures)(1, &old.tex);
        if let Some(del_mem) = rs.gl.delete_memory_objects_ext {
            del_mem(1, &old.mem_obj);
        }
    }
}

unsafe fn import_canvas(
    rs: &mut RenderState,
    desc: &CanvasDescriptor,
    fd: OwnedFd,
) -> Result<(), String> {
    if desc.transport == CANVAS_TRANSPORT_CPU_SHM_FD {
        let reader = Arc::new(ShmCanvasReader::open(desc, fd)?);
        drop_old_canvas(rs);

        if let Ok(mut sz) = KNOWN_CANVAS_SIZE.lock() {
            *sz = Some((desc.canvas_id, desc.width, desc.height));
        }
        if let Ok(mut cpu) = CPU_SAMPLER.lock() {
            *cpu = Some(Arc::clone(&reader));
        }
        if let Ok(mut pend) = PENDING_SAMPLER.lock() {
            *pend = None;
        }

        STAT_CACHE_MISSES.fetch_add(1, Ordering::Relaxed);
        log(&format!(
            "cpu-shm: attached canvas id=0x{:08x} {}x{} bytes={}",
            desc.canvas_id, desc.width, desc.height, desc.alloc_size
        ));
        rs.canvas = Some(ActiveCanvas::Cpu(reader));
        return Ok(());
    }

    if !rs.gl.has_memory_object_fd {
        return Err("received GPU canvas FD but GL_EXT_memory_object_fd is unavailable".into());
    }

    // Safety guard: GL_HANDLE_TYPE_OPAQUE_FD_EXT requires matching device UUIDs;
    // mismatched drivers (e.g. legacy Nouveau GLX + NVK Vulkan) can segfault inside
    // glImportMemoryFdEXT. Refuse cleanly before calling into the driver.
    if let Some(gl_uuid) = rs.gl_uuid {
        if desc.device_uuid != gl_uuid {
            return Err(format!(
                "GPU UUID mismatch: GL={} vs Vulkan={}",
                format_uuid(&gl_uuid),
                format_uuid(&desc.device_uuid)
            ));
        }
    }

    // Hand a dup() to the main-thread Vulkan sampler before GL consumes `fd`.
    if let Ok(sampler_fd) = dup_fd(std::os::fd::AsRawFd::as_raw_fd(&fd)) {
        if let Ok(mut slot) = PENDING_SAMPLER.lock() {
            *slot = Some(ReceivedCanvas {
                desc: *desc,
                fd: sampler_fd,
            });
        }
    }
    if let Ok(mut cpu) = CPU_SAMPLER.lock() {
        *cpu = None;
    }

    if let Ok(mut sz) = KNOWN_CANVAS_SIZE.lock() {
        *sz = Some((desc.canvas_id, desc.width, desc.height));
    }

    // Tear down any previous imported canvas before replacing it.
    drop_old_canvas(rs);

    let gl = &rs.gl;

    // Clear any stale GL errors Unity may have left before we check ours.
    while (gl.get_error)() != GL_NO_ERROR {}

    let mut prev_tex_2d: GLint = 0;
    (gl.get_integerv)(GL_TEXTURE_BINDING_2D, &mut prev_tex_2d);

    let create_mem = gl.create_memory_objects_ext.unwrap();
    let mem_param = gl.memory_object_parameteriv_ext.unwrap();
    let import_fd = gl.import_memory_fd_ext.unwrap();
    let tex_storage_mem = gl.tex_storage_mem_2d_ext.unwrap();
    let delete_mem = gl.delete_memory_objects_ext.unwrap();

    let mut mem_obj: GLuint = 0;
    create_mem(1, &mut mem_obj);
    let dedicated: GLint = if desc.dedicated != 0 { 1 } else { 0 };
    mem_param(mem_obj, GL_DEDICATED_MEMORY_OBJECT_EXT, &dedicated);

    let raw_fd = fd.into_raw_fd();
    import_fd(mem_obj, desc.alloc_size, GL_HANDLE_TYPE_OPAQUE_FD_EXT, raw_fd);
    let err1 = (gl.get_error)();
    if err1 != GL_NO_ERROR {
        // Per GL_EXT_memory_object_fd, FD ownership only transfers on success.
        libc::close(raw_fd);
        delete_mem(1, &mem_obj);
        return Err(format!(
            "glImportMemoryFdEXT failed (glError=0x{err1:x}, size={})",
            desc.alloc_size
        ));
    }

    let mut tex: GLuint = 0;
    (gl.gen_textures)(1, &mut tex);
    (gl.bind_texture)(GL_TEXTURE_2D, tex);
    (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
    (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
    (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    let gl_tiling = if desc.tiling == CANVAS_TILING_LINEAR {
        GL_LINEAR_TILING_EXT
    } else {
        GL_OPTIMAL_TILING_EXT
    };
    (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_TILING_EXT, gl_tiling);
    tex_storage_mem(
        GL_TEXTURE_2D,
        1,
        GL_RGBA8,
        desc.width as GLsizei,
        desc.height as GLsizei,
        mem_obj,
        0,
    );
    let err2 = (gl.get_error)();
    (gl.bind_texture)(GL_TEXTURE_2D, prev_tex_2d as GLuint);

    if err2 != GL_NO_ERROR {
        (gl.delete_textures)(1, &tex);
        delete_mem(1, &mem_obj);
        return Err(format!(
            "glTexStorageMem2DEXT failed (glError=0x{err2:x}, {}x{})",
            desc.width, desc.height
        ));
    }

    STAT_CACHE_MISSES.fetch_add(1, Ordering::Relaxed);
    log(&format!(
        "gl: imported canvas id=0x{:08x} {}x{} tex={} mem={} alloc={}",
        desc.canvas_id, desc.width, desc.height, tex, mem_obj, desc.alloc_size
    ));
    rs.canvas = Some(ActiveCanvas::Gpu(GlCanvas {
        canvas_id: desc.canvas_id,
        width: desc.width,
        height: desc.height,
        mem_obj,
        tex,
    }));
    rs.fbo_checked = false;
    Ok(())
}

/// Pure byte-level decoder for the 1-px hidden punch-through encoding row.
/// Expects `row0` in RGBA8 byte order (length `ENCODING_ROW_PIXELS * 4`).
fn decode_row0_bytes(
    row0: &[u8],
    out_rects: &mut [StreamRectSlot; STREAM_RECT_CAPACITY],
) -> usize {
    if row0.len() < ENCODING_ROW_PIXELS * 4 || row0[0] != ENCODING_MAGIC {
        return 0;
    }

    let count = (row0[1] as usize).min(STREAM_RECT_CAPACITY);
    let page_r = |px: usize| row0[px * 4];
    let page_g = |px: usize| row0[px * 4 + 1];
    let page_b = |px: usize| row0[px * 4 + 2];

    for (i, slot) in out_rects.iter_mut().enumerate().take(count) {
        let base = 1 + i * PX_PER_RECT;
        let p1 = base;
        let p2 = base + 1;
        let p3 = base + 2;
        let p4 = base + 3;
        let p5 = base + 4;
        let p6 = base + 5;
        let p7 = base + 6;

        let id_hash = (page_r(p1) as u32)
            | ((page_g(p1) as u32) << 8)
            | ((page_b(p1) as u32) << 16)
            | ((page_b(p4) as u32) << 24);

        let x = u16::from_le_bytes([page_r(p2), page_g(p2)]) as i16;
        let y = u16::from_le_bytes([page_b(p2), page_r(p3)]) as i16;
        let w = u16::from_le_bytes([page_g(p3), page_b(p3)]);
        let h = u16::from_le_bytes([page_r(p4), page_g(p4)]);

        let cx = u16::from_le_bytes([page_r(p5), page_g(p5)]) as i16;
        let cy = u16::from_le_bytes([page_b(p5), page_r(p6)]) as i16;
        let cw = u16::from_le_bytes([page_g(p6), page_b(p6)]);
        let ch = u16::from_le_bytes([page_r(p7), page_g(p7)]);

        *slot = StreamRectSlot {
            id_hash,
            x,
            y,
            w,
            h,
            clip_x: cx,
            clip_y: cy,
            clip_w: cw,
            clip_h: ch,
        };
    }

    count
}

/// Decode the 1-px hidden punch-through encoding row at y=0 from the currently
/// bound `GL_READ_FRAMEBUFFER` (holding the imported CEF canvas in RGBA8).
unsafe fn decode_stream_rects_from_read_fbo(
    rs: &mut RenderState,
    src_w: u32,
    out_rects: &mut [StreamRectSlot; STREAM_RECT_CAPACITY],
) -> usize {
    if (src_w as usize) < ENCODING_ROW_PIXELS {
        return 0;
    }

    let gl = &rs.gl;

    // Save pixel-pack state (Unity may leave a PBO or non-default row length bound).
    let mut prev_pack_pbo: GLint = 0;
    let mut prev_pack_align: GLint = 4;
    let mut prev_pack_row: GLint = 0;
    (gl.get_integerv)(GL_PIXEL_PACK_BUFFER_BINDING, &mut prev_pack_pbo);
    (gl.get_integerv)(GL_PACK_ALIGNMENT, &mut prev_pack_align);
    (gl.get_integerv)(GL_PACK_ROW_LENGTH, &mut prev_pack_row);

    if prev_pack_pbo != 0 {
        (gl.bind_buffer)(GL_PIXEL_PACK_BUFFER, 0);
    }
    (gl.pixel_storei)(GL_PACK_ALIGNMENT, 1);
    (gl.pixel_storei)(GL_PACK_ROW_LENGTH, 0);

    let mut row0 = [0u8; ENCODING_ROW_PIXELS * 4];
    (gl.read_pixels)(
        0,
        0,
        ENCODING_ROW_PIXELS as GLsizei,
        1,
        GL_RGBA,
        GL_UNSIGNED_BYTE,
        row0.as_mut_ptr() as *mut c_void,
    );

    // Restore pixel-pack state.
    (gl.pixel_storei)(GL_PACK_ALIGNMENT, prev_pack_align);
    (gl.pixel_storei)(GL_PACK_ROW_LENGTH, prev_pack_row);
    if prev_pack_pbo != 0 {
        (gl.bind_buffer)(GL_PIXEL_PACK_BUFFER, prev_pack_pbo as GLuint);
    }

    // Canvas is already RGBA8 so page (R, G, B) sit at bytes (0, 1, 2).
    if !rs.logged_first_decode {
        log(&format!(
            "decode probe: header pixel RGBA = {:02x} {:02x} {:02x} {:02x} (expect R=0x{:02x} for magic)",
            row0[0], row0[1], row0[2], row0[3], ENCODING_MAGIC
        ));
        rs.logged_first_decode = true;
    }

    let count = decode_row0_bytes(&row0, out_rects);
    if row0[0] == ENCODING_MAGIC {
        if rs.logged_rect_count != count as i32 {
            log(&format!("decode: header magic OK, {count} rect(s) declared"));
            rs.logged_rect_count = count as i32;
        }
        if count > 0 && !rs.logged_first_clip {
            let r = &out_rects[0];
            if r.clip_x != r.x || r.clip_y != r.y || r.clip_w != r.w || r.clip_h != r.h {
                log(&format!(
                    "decode: first clipped rect — element={},{},{}x{} clip={},{},{}x{}",
                    r.x, r.y, r.w, r.h, r.clip_x, r.clip_y, r.clip_w, r.clip_h
                ));
                rs.logged_first_clip = true;
            }
        }
    }

    count
}

const CHROMA_VERT_SRC: &CStr = c"#version 150 core
in vec2 a_pos;
void main() { gl_Position = vec4(a_pos, 0.0, 1.0); }
";

const CHROMA_FRAG_SRC: &CStr = c"#version 150 core
out vec4 frag_color;
uniform sampler2D u_portrait;
uniform vec2 u_rect_origin;
uniform vec2 u_rect_size;
void main() {
    vec2 local = (gl_FragCoord.xy - u_rect_origin) / u_rect_size;
    vec2 portrait_uv = vec2(local.x, 1.0 - local.y);
    frag_color = texture(u_portrait, portrait_uv);
}
";

unsafe fn compile_shader(gl: &GlFns, kind: GLenum, src: &CStr) -> GLuint {
    let sh = (gl.create_shader)(kind);
    let ptr = src.as_ptr();
    (gl.shader_source)(sh, 1, &ptr, std::ptr::null());
    (gl.compile_shader)(sh);
    let mut ok: GLint = 0;
    (gl.get_shaderiv)(sh, GL_COMPILE_STATUS, &mut ok);
    if ok == 0 {
        let mut buf = [0i8; 1024];
        (gl.get_shader_info_log)(sh, (buf.len() - 1) as GLsizei, std::ptr::null_mut(), buf.as_mut_ptr());
        let msg = CStr::from_ptr(buf.as_ptr()).to_string_lossy();
        log(&format!("chroma: shader compile failed (0x{kind:x}): {msg}"));
        (gl.delete_shader)(sh);
        return 0;
    }
    sh
}

unsafe fn ensure_chroma_program(rs: &mut RenderState) -> bool {
    if rs.chroma.is_some() {
        return true;
    }
    if rs.chroma_failed {
        return false;
    }

    let gl = &rs.gl;
    let vs = compile_shader(gl, GL_VERTEX_SHADER, CHROMA_VERT_SRC);
    if vs == 0 {
        rs.chroma_failed = true;
        return false;
    }
    let fs = compile_shader(gl, GL_FRAGMENT_SHADER, CHROMA_FRAG_SRC);
    if fs == 0 {
        (gl.delete_shader)(vs);
        rs.chroma_failed = true;
        return false;
    }

    let prog = (gl.create_program)();
    (gl.attach_shader)(prog, vs);
    (gl.attach_shader)(prog, fs);
    (gl.bind_attrib_location)(prog, 0, c"a_pos".as_ptr());
    (gl.link_program)(prog);
    (gl.delete_shader)(vs);
    (gl.delete_shader)(fs);

    let mut linked: GLint = 0;
    (gl.get_programiv)(prog, GL_LINK_STATUS, &mut linked);
    if linked == 0 {
        let mut buf = [0i8; 1024];
        (gl.get_program_info_log)(prog, (buf.len() - 1) as GLsizei, std::ptr::null_mut(), buf.as_mut_ptr());
        let msg = CStr::from_ptr(buf.as_ptr()).to_string_lossy();
        log(&format!("chroma: program link failed: {msg}"));
        (gl.delete_program)(prog);
        rs.chroma_failed = true;
        return false;
    }

    let loc_portrait = (gl.get_uniform_location)(prog, c"u_portrait".as_ptr());
    let loc_rect_origin = (gl.get_uniform_location)(prog, c"u_rect_origin".as_ptr());
    let loc_rect_size = (gl.get_uniform_location)(prog, c"u_rect_size".as_ptr());

    let quad: [GLfloat; 8] = [-1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0];
    let mut prev_vao: GLint = 0;
    let mut prev_vbo: GLint = 0;
    (gl.get_integerv)(GL_VERTEX_ARRAY_BINDING, &mut prev_vao);
    // GL_ARRAY_BUFFER_BINDING = 0x8894
    (gl.get_integerv)(0x8894, &mut prev_vbo);

    let mut vao: GLuint = 0;
    let mut vbo: GLuint = 0;
    (gl.gen_vertex_arrays)(1, &mut vao);
    (gl.gen_buffers)(1, &mut vbo);
    (gl.bind_vertex_array)(vao);
    (gl.bind_buffer)(GL_ARRAY_BUFFER, vbo);
    (gl.buffer_data)(
        GL_ARRAY_BUFFER,
        std::mem::size_of_val(&quad) as isize,
        quad.as_ptr() as *const c_void,
        GL_STATIC_DRAW,
    );
    (gl.enable_vertex_attrib_array)(0);
    (gl.vertex_attrib_pointer)(0, 2, GL_FLOAT, GL_FALSE, 0, std::ptr::null());
    (gl.bind_vertex_array)(prev_vao as GLuint);
    (gl.bind_buffer)(GL_ARRAY_BUFFER, prev_vbo as GLuint);

    log(&format!("chroma: program ready (id={prog})"));
    rs.chroma = Some(ChromaProgram {
        program: prog,
        loc_portrait,
        loc_rect_origin,
        loc_rect_size,
        vao,
        _vbo: vbo,
    });
    true
}

unsafe fn stream_tex_get_or_upload(gl: &GlFns, id_hash: u32) -> GLuint {
    let mut guard = match STREAM_TEX.lock() {
        Ok(g) => g,
        Err(_) => return 0,
    };
    let map = match guard.as_mut() {
        Some(m) => m,
        None => return 0,
    };
    let entry = match map.get_mut(&id_hash) {
        Some(e) => e,
        None => return 0,
    };

    if entry.has_pending {
        let mut prev_unpack_pbo: GLint = 0;
        let mut prev_unpack_align: GLint = 4;
        let mut prev_unpack_row: GLint = 0;
        (gl.get_integerv)(GL_PIXEL_UNPACK_BUFFER_BINDING, &mut prev_unpack_pbo);
        (gl.get_integerv)(GL_UNPACK_ALIGNMENT, &mut prev_unpack_align);
        (gl.get_integerv)(GL_UNPACK_ROW_LENGTH, &mut prev_unpack_row);
        if prev_unpack_pbo != 0 {
            (gl.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, 0);
        }
        (gl.pixel_storei)(GL_UNPACK_ALIGNMENT, 1);
        (gl.pixel_storei)(GL_UNPACK_ROW_LENGTH, 0);

        if entry.tex == 0 {
            (gl.gen_textures)(1, &mut entry.tex);
            (gl.bind_texture)(GL_TEXTURE_2D, entry.tex);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
        } else {
            (gl.bind_texture)(GL_TEXTURE_2D, entry.tex);
        }

        if entry.pending_w != entry.width || entry.pending_h != entry.height {
            (gl.tex_image_2d)(
                GL_TEXTURE_2D,
                0,
                GL_RGBA as GLint,
                entry.pending_w as GLsizei,
                entry.pending_h as GLsizei,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                entry.pending_bytes.as_ptr() as *const c_void,
            );
            entry.width = entry.pending_w;
            entry.height = entry.pending_h;
        } else {
            (gl.tex_sub_image_2d)(
                GL_TEXTURE_2D,
                0,
                0,
                0,
                entry.width as GLsizei,
                entry.height as GLsizei,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                entry.pending_bytes.as_ptr() as *const c_void,
            );
        }

        (gl.bind_texture)(GL_TEXTURE_2D, 0);
        (gl.pixel_storei)(GL_UNPACK_ALIGNMENT, prev_unpack_align);
        (gl.pixel_storei)(GL_UNPACK_ROW_LENGTH, prev_unpack_row);
        if prev_unpack_pbo != 0 {
            (gl.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, prev_unpack_pbo as GLuint);
        }
        entry.has_pending = false;
    }

    entry.tex
}

unsafe fn gl_composite_streams(
    rs: &mut RenderState,
    rects: &[StreamRectSlot],
) {
    if rects.is_empty() {
        return;
    }
    if !ensure_chroma_program(rs) {
        return;
    }
    if DEST_TEX.load(Ordering::Acquire) == 0 {
        return;
    }

    let gl = &rs.gl;
    let chroma = rs.chroma.as_ref().unwrap();

    // Save GL state we touch so Unity's pipeline stays intact.
    let mut prev_program: GLint = 0;
    let mut prev_vao: GLint = 0;
    let mut prev_active_tex: GLint = GL_TEXTURE0 as GLint;
    let mut prev_tex_2d: GLint = 0;
    let mut prev_fbo_draw: GLint = 0;
    let mut prev_viewport: [GLint; 4] = [0; 4];
    (gl.get_integerv)(GL_CURRENT_PROGRAM, &mut prev_program);
    (gl.get_integerv)(GL_VERTEX_ARRAY_BINDING, &mut prev_vao);
    (gl.get_integerv)(GL_ACTIVE_TEXTURE, &mut prev_active_tex);
    (gl.get_integerv)(GL_TEXTURE_BINDING_2D, &mut prev_tex_2d);
    (gl.get_integerv)(GL_DRAW_FRAMEBUFFER_BINDING, &mut prev_fbo_draw);
    (gl.get_integerv)(GL_VIEWPORT, prev_viewport.as_mut_ptr());
    let prev_blend = (gl.is_enabled)(GL_BLEND);
    let prev_depth = (gl.is_enabled)(GL_DEPTH_TEST);
    let prev_cull = (gl.is_enabled)(GL_CULL_FACE);
    let prev_scissor = (gl.is_enabled)(GL_SCISSOR_TEST);

    (gl.disable)(GL_BLEND);
    (gl.disable)(GL_DEPTH_TEST);
    (gl.disable)(GL_CULL_FACE);
    (gl.disable)(GL_SCISSOR_TEST);

    (gl.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, rs.dst_fbo);
    (gl.use_program)(chroma.program);
    (gl.uniform1i)(chroma.loc_portrait, 0);
    (gl.bind_vertex_array)(chroma.vao);

    for r in rects {
        if r.w == 0 || r.h == 0 || r.clip_w == 0 || r.clip_h == 0 {
            continue;
        }
        let portrait = stream_tex_get_or_upload(gl, r.id_hash);
        if portrait == 0 {
            continue;
        }

        (gl.viewport)(
            r.clip_x as GLint,
            r.clip_y as GLint,
            r.clip_w as GLsizei,
            r.clip_h as GLsizei,
        );
        (gl.uniform2f)(chroma.loc_rect_origin, r.x as GLfloat, r.y as GLfloat);
        (gl.uniform2f)(chroma.loc_rect_size, r.w as GLfloat, r.h as GLfloat);

        (gl.active_texture)(GL_TEXTURE0);
        (gl.bind_texture)(GL_TEXTURE_2D, portrait);
        (gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
    }

    // Restore GL state.
    (gl.bind_vertex_array)(prev_vao as GLuint);
    (gl.active_texture)(GL_TEXTURE0);
    (gl.bind_texture)(GL_TEXTURE_2D, prev_tex_2d as GLuint);
    (gl.active_texture)(prev_active_tex as GLenum);
    (gl.use_program)(prev_program as GLuint);
    (gl.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, prev_fbo_draw as GLuint);
    (gl.viewport)(
        prev_viewport[0],
        prev_viewport[1],
        prev_viewport[2],
        prev_viewport[3],
    );
    if prev_blend != GL_FALSE {
        (gl.enable)(GL_BLEND);
    }
    if prev_depth != GL_FALSE {
        (gl.enable)(GL_DEPTH_TEST);
    }
    if prev_cull != GL_FALSE {
        (gl.enable)(GL_CULL_FACE);
    }
    if prev_scissor != GL_FALSE {
        (gl.enable)(GL_SCISSOR_TEST);
    }
}

// ---------------------------------------------------------------------
// Render-thread event callback
// ---------------------------------------------------------------------

extern "C" fn on_render_event(_event_id: i32) {
    let packed = PENDING_PACKED.load(Ordering::Acquire);
    if packed == 0 {
        return;
    }
    if packed == LAST_COMPLETED.load(Ordering::Relaxed) {
        return;
    }
    let (wanted_id, _gen) = unpack_pending(packed);
    if wanted_id == 0 {
        return;
    }

    let dest_tex = DEST_TEX.load(Ordering::Acquire) as GLuint;
    if dest_tex == 0 {
        ERR_NO_DEST.fetch_add(1, Ordering::Relaxed);
        return;
    }

    let mut guard = match RENDER_STATE.lock() {
        Ok(g) => g,
        Err(_) => return,
    };

    unsafe {
        let Some(rs) = ensure_render_state(&mut guard) else {
            return;
        };

        if (rs.gl.glx_get_current_context)().is_null() {
            ERR_NO_CTX.fetch_add(1, Ordering::Relaxed);
            STAT_ERRORS.fetch_add(1, Ordering::Relaxed);
            return;
        }

        // Drain any newly arrived canvas FD from the background socket client.
        if let Some(ref client) = rs.client {
            if let Some(received) = client.take_latest() {
                if let Err(e) = import_canvas(rs, &received.desc, received.fd) {
                    ERR_IMPORT.fetch_add(1, Ordering::Relaxed);
                    STAT_ERRORS.fetch_add(1, Ordering::Relaxed);
                    set_last_error(e);
                }
            } else if client.last_error_status() == CANVAS_STATUS_UUID_MISMATCH
                && !rs.logged_uuid_mismatch
            {
                rs.logged_uuid_mismatch = true;
                ERR_IMPORT.fetch_add(1, Ordering::Relaxed);
                STAT_ERRORS.fetch_add(1, Ordering::Relaxed);
                set_last_error("sidecar reported GPU UUID mismatch and CPU fallback unavailable");
            }
        }

        // Wait until we have imported the canvas matching `wanted_id` (don't
        // advance LAST_COMPLETED so the next frame retries once the FD lands).
        let Some(ref active) = rs.canvas else {
            ERR_LOOKUP.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if active.canvas_id() != wanted_id {
            ERR_LOOKUP.fetch_add(1, Ordering::Relaxed);
            return;
        }

        let dst_w = DEST_W.load(Ordering::Acquire);
        let dst_h = DEST_H.load(Ordering::Acquire);
        if dst_w == 0 || dst_h == 0 {
            ERR_NO_DEST.fetch_add(1, Ordering::Relaxed);
            return;
        }

        match active {
            ActiveCanvas::Cpu(reader) => {
                let reader = Arc::clone(reader);
                let src_w = reader.width();
                let src_h = reader.height();
                let rgba = reader.active_rgba_slice();

                // Upload straight-alpha RGBA8 directly into Unity's destination Texture2D.
                let mut prev_tex_2d: GLint = 0;
                let mut prev_unpack_pbo: GLint = 0;
                let mut prev_unpack_align: GLint = 4;
                let mut prev_unpack_row: GLint = 0;
                (rs.gl.get_integerv)(GL_TEXTURE_BINDING_2D, &mut prev_tex_2d);
                (rs.gl.get_integerv)(GL_PIXEL_UNPACK_BUFFER_BINDING, &mut prev_unpack_pbo);
                (rs.gl.get_integerv)(GL_UNPACK_ALIGNMENT, &mut prev_unpack_align);
                (rs.gl.get_integerv)(GL_UNPACK_ROW_LENGTH, &mut prev_unpack_row);

                if prev_unpack_pbo != 0 {
                    (rs.gl.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, 0);
                }
                (rs.gl.pixel_storei)(GL_UNPACK_ALIGNMENT, 1);
                (rs.gl.pixel_storei)(
                    GL_UNPACK_ROW_LENGTH,
                    if src_w == dst_w { 0 } else { src_w as GLint },
                );

                let upload_w = src_w.min(dst_w);
                let upload_h = src_h.min(dst_h);
                (rs.gl.bind_texture)(GL_TEXTURE_2D, dest_tex);
                (rs.gl.tex_sub_image_2d)(
                    GL_TEXTURE_2D,
                    0,
                    0,
                    0,
                    upload_w as GLsizei,
                    upload_h as GLsizei,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    rgba.as_ptr() as *const c_void,
                );
                (rs.gl.bind_texture)(GL_TEXTURE_2D, prev_tex_2d as GLuint);
                (rs.gl.pixel_storei)(GL_UNPACK_ALIGNMENT, prev_unpack_align);
                (rs.gl.pixel_storei)(GL_UNPACK_ROW_LENGTH, prev_unpack_row);
                if prev_unpack_pbo != 0 {
                    (rs.gl.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, prev_unpack_pbo as GLuint);
                }

                // Decode row-0 punch-through rects directly from the mmap (no glReadPixels!).
                let mut rects = [StreamRectSlot::default(); STREAM_RECT_CAPACITY];
                let rect_count = if (src_w as usize) >= ENCODING_ROW_PIXELS {
                    if !rs.logged_first_decode {
                        log(&format!(
                            "decode probe (cpu-shm): header pixel RGBA = {:02x} {:02x} {:02x} {:02x} (expect R=0x{:02x} for magic)",
                            rgba[0], rgba[1], rgba[2], rgba[3], ENCODING_MAGIC
                        ));
                        rs.logged_first_decode = true;
                    }
                    let count = decode_row0_bytes(rgba, &mut rects);
                    if rgba[0] == ENCODING_MAGIC && rs.logged_rect_count != count as i32 {
                        log(&format!("decode (cpu-shm): header magic OK, {count} rect(s) declared"));
                        rs.logged_rect_count = count as i32;
                    }
                    count
                } else {
                    0
                };

                if rect_count > 0 {
                    // Ensure Unity's dest texture is attached to dst_fbo for stream compositing.
                    if rs.last_dst_tex != dest_tex {
                        let mut prev_draw_fbo: GLint = 0;
                        (rs.gl.get_integerv)(GL_DRAW_FRAMEBUFFER_BINDING, &mut prev_draw_fbo);
                        (rs.gl.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, rs.dst_fbo);
                        (rs.gl.framebuffer_texture_2d)(
                            GL_DRAW_FRAMEBUFFER,
                            GL_COLOR_ATTACHMENT0,
                            GL_TEXTURE_2D,
                            dest_tex,
                            0,
                        );
                        (rs.gl.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, prev_draw_fbo as GLuint);
                        rs.last_dst_tex = dest_tex;
                    }
                    gl_composite_streams(rs, &rects[..rect_count]);
                }

                STAT_BLITS.fetch_add(1, Ordering::Relaxed);
                LAST_COMPLETED.store(packed, Ordering::Release);
            }
            ActiveCanvas::Gpu(c) => {
                let (src_tex, src_w, src_h) = (c.tex, c.width, c.height);

                // Save previous FBO bindings so Unity's render loop is undisturbed.
                let mut prev_read_fbo: GLint = 0;
                let mut prev_draw_fbo: GLint = 0;
                (rs.gl.get_integerv)(GL_READ_FRAMEBUFFER_BINDING, &mut prev_read_fbo);
                (rs.gl.get_integerv)(GL_DRAW_FRAMEBUFFER_BINDING, &mut prev_draw_fbo);

                (rs.gl.bind_framebuffer)(GL_READ_FRAMEBUFFER, rs.src_fbo);
                (rs.gl.framebuffer_texture_2d)(
                    GL_READ_FRAMEBUFFER,
                    GL_COLOR_ATTACHMENT0,
                    GL_TEXTURE_2D,
                    src_tex,
                    0,
                );

                (rs.gl.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, rs.dst_fbo);
                if rs.last_dst_tex != dest_tex {
                    (rs.gl.framebuffer_texture_2d)(
                        GL_DRAW_FRAMEBUFFER,
                        GL_COLOR_ATTACHMENT0,
                        GL_TEXTURE_2D,
                        dest_tex,
                        0,
                    );
                    rs.last_dst_tex = dest_tex;
                    rs.fbo_checked = false;
                }

                if !rs.fbo_checked {
                    let r_status = (rs.gl.check_framebuffer_status)(GL_READ_FRAMEBUFFER);
                    let d_status = (rs.gl.check_framebuffer_status)(GL_DRAW_FRAMEBUFFER);
                    if r_status != GL_FRAMEBUFFER_COMPLETE || d_status != GL_FRAMEBUFFER_COMPLETE {
                        log(&format!(
                            "gl: FBO incomplete read=0x{r_status:x} draw=0x{d_status:x}"
                        ));
                        ERR_FBO.fetch_add(1, Ordering::Relaxed);
                        STAT_ERRORS.fetch_add(1, Ordering::Relaxed);
                        (rs.gl.bind_framebuffer)(GL_READ_FRAMEBUFFER, prev_read_fbo as GLuint);
                        (rs.gl.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, prev_draw_fbo as GLuint);
                        return;
                    }
                    rs.fbo_checked = true;
                    log(&format!(
                        "gl: FBOs complete — blit ready (src={src_w}x{src_h} dst={dst_w}x{dst_h})"
                    ));
                }

                // Disable scissor during blit in case Unity left a scissor rect active.
                let prev_scissor = (rs.gl.is_enabled)(GL_SCISSOR_TEST);
                if prev_scissor != GL_FALSE {
                    (rs.gl.disable)(GL_SCISSOR_TEST);
                }

                (rs.gl.blit_framebuffer)(
                    0,
                    0,
                    src_w as GLint,
                    src_h as GLint,
                    0,
                    0,
                    dst_w as GLint,
                    dst_h as GLint,
                    GL_COLOR_BUFFER_BIT,
                    GL_NEAREST as GLenum,
                );

                if prev_scissor != GL_FALSE {
                    (rs.gl.enable)(GL_SCISSOR_TEST);
                }

                // Decode row-0 punch-through rects while src_fbo is still bound for read.
                let mut rects = [StreamRectSlot::default(); STREAM_RECT_CAPACITY];
                let rect_count = decode_stream_rects_from_read_fbo(rs, src_w, &mut rects);

                (rs.gl.bind_framebuffer)(GL_READ_FRAMEBUFFER, prev_read_fbo as GLuint);
                (rs.gl.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, prev_draw_fbo as GLuint);

                // Composite any active punch-through stream portraits over the dest texture.
                if rect_count > 0 {
                    gl_composite_streams(rs, &rects[..rect_count]);
                }

                STAT_BLITS.fetch_add(1, Ordering::Relaxed);
                LAST_COMPLETED.store(packed, Ordering::Release);
            }
        }
    }
}

// ---------------------------------------------------------------------
// Exported C API — parity with DgHudNative.mm and dg-hud-plugin-win
// ---------------------------------------------------------------------

#[no_mangle]
pub unsafe extern "C" fn UnityPluginLoad(_unity_interfaces: *mut c_void) {
    // Pure DllImport plugins under KSP don't reliably receive UnityPluginLoad;
    // C# calls DgHudNative_SetBackend directly. Keep the export for parity.
    log("UnityPluginLoad");
}

#[no_mangle]
pub unsafe extern "C" fn UnityPluginUnload() {
    log(&format!(
        "UnityPluginUnload (blits={} errors={})",
        STAT_BLITS.load(Ordering::Relaxed),
        STAT_ERRORS.load(Ordering::Relaxed)
    ));
    if let Ok(mut guard) = RENDER_STATE.lock() {
        // Render thread is tearing down; drop client thread & forget GL names.
        *guard = None;
    }
    if let Ok(mut guard) = SAMPLER.lock() {
        *guard = None;
    }
    if let Ok(mut guard) = PENDING_SAMPLER.lock() {
        *guard = None;
    }
    if let Ok(mut guard) = CPU_SAMPLER.lock() {
        *guard = None;
    }
    if let Ok(mut guard) = STREAM_TEX.lock() {
        *guard = None;
    }
    DEST_TEX.store(0, Ordering::Release);
    BACKEND.store(0, Ordering::Release);
}

#[no_mangle]
pub extern "C" fn DgHudNative_IsReady() -> i32 {
    if BACKEND.load(Ordering::Acquire) == BACKEND_OPENGL_CORE {
        1
    } else {
        0
    }
}

#[no_mangle]
pub extern "C" fn DgHudNative_GetBackend() -> i32 {
    BACKEND.load(Ordering::Acquire)
}

#[no_mangle]
pub extern "C" fn DgHudNative_SetBackend(backend: i32) {
    if backend != BACKEND_OPENGL_CORE {
        log(&format!(
            "SetBackend: {backend} requested but Linux only supports OpenGLCore (1)"
        ));
        return;
    }
    BACKEND.store(BACKEND_OPENGL_CORE, Ordering::Release);
    log("SetBackend: 1 -> OpenGLCore");
}

#[no_mangle]
pub unsafe extern "C" fn DgHudNative_SetTargetTexture(
    native_tex: *mut c_void,
    width: i32,
    height: i32,
) {
    DEST_TEX.store(native_tex as usize, Ordering::Release);
    DEST_W.store(width.max(0) as u32, Ordering::Release);
    DEST_H.store(height.max(0) as u32, Ordering::Release);
    if let Ok(mut guard) = RENDER_STATE.lock() {
        if let Some(rs) = guard.as_mut() {
            rs.last_dst_tex = 0;
            rs.fbo_checked = false;
        }
    }
    log(&format!(
        "SetTargetTexture: handle={native_tex:?} {width}x{height}"
    ));
}

#[no_mangle]
pub extern "C" fn DgHudNative_UpdatePending(io_surface_id: u32, io_surface_gen: u32) {
    PENDING_PACKED.store(pack_pending(io_surface_id, io_surface_gen), Ordering::Release);
}

#[no_mangle]
pub extern "C" fn DgHudNative_GetRenderEventFunc() -> extern "C" fn(i32) {
    on_render_event
}

#[no_mangle]
pub unsafe extern "C" fn DgHudNative_GetSourceSize(
    io_surface_id: u32,
    out_w: *mut u32,
    out_h: *mut u32,
) -> i32 {
    if out_w.is_null() || out_h.is_null() || io_surface_id == 0 {
        return 0;
    }
    if let Ok(guard) = KNOWN_CANVAS_SIZE.lock() {
        if let Some((id, w, h)) = *guard {
            if id == io_surface_id {
                *out_w = w;
                *out_h = h;
                return 1;
            }
        }
    }
    0
}

#[no_mangle]
pub extern "C" fn DgHudNative_GetBackingScale() -> f32 {
    // Caller falls back to Screen.dpi / 96. Returning 0.0 signals "unavailable".
    0.0
}

#[no_mangle]
pub unsafe extern "C" fn DgHudNative_SamplePixel(
    io_surface_id: u32,
    x: i32,
    y: i32,
    out_bgra: *mut u32,
) -> i32 {
    if out_bgra.is_null() || io_surface_id == 0 || x < 0 || y < 0 {
        return 0;
    }
    *out_bgra = 0;

    // Fast path: CPU SHM fallback shares the double-buffered memfd directly.
    if let Ok(guard) = CPU_SAMPLER.lock() {
        if let Some(ref reader) = *guard {
            if reader.canvas_id() == io_surface_id {
                return match reader.sample_bgra(x, y) {
                    Some(bgra) => {
                        *out_bgra = bgra;
                        1
                    }
                    None => 0,
                };
            }
        }
    }

    // Drain any new canvas FD handed off by the render thread.
    let pending = PENDING_SAMPLER.lock().ok().and_then(|mut g| g.take());

    let mut sampler_guard = match SAMPLER.lock() {
        Ok(g) => g,
        Err(_) => return 0,
    };

    if let Some(rc) = pending {
        let need_new_device = match sampler_guard.as_ref() {
            Some(s) => s.device_uuid() != rc.desc.device_uuid,
            None => true,
        };
        if need_new_device {
            match SamplerGpu::create(rc.desc.device_uuid) {
                Ok(s) => *sampler_guard = Some(s),
                Err(e) => {
                    set_last_error(format!("sampler init failed: {e}"));
                    return 0;
                }
            }
        }
        if let Some(sampler) = sampler_guard.as_mut() {
            if let Err(e) = sampler.import_canvas(&rc.desc, rc.fd) {
                set_last_error(format!("sampler import failed: {e}"));
                return 0;
            }
        }
    }

    let Some(sampler) = sampler_guard.as_ref() else {
        return 0;
    };
    match sampler.sample_bgra(io_surface_id, x, y) {
        Some(bgra) => {
            *out_bgra = bgra;
            1
        }
        None => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn DgHudNative_PushStreamFrame(
    id_hash: u32,
    width: i32,
    height: i32,
    rgba_bytes: *const c_void,
) {
    if id_hash == 0 || width <= 0 || height <= 0 || rgba_bytes.is_null() {
        return;
    }
    let byte_count = (width as usize) * (height as usize) * 4;
    let slice = std::slice::from_raw_parts(rgba_bytes as *const u8, byte_count);
    let Ok(mut guard) = STREAM_TEX.lock() else {
        return;
    };
    let map = guard.get_or_insert_with(HashMap::new);
    let entry = map.entry(id_hash).or_insert_with(|| StreamTexEntry {
        tex: 0,
        width: 0,
        height: 0,
        pending_bytes: Vec::new(),
        pending_w: 0,
        pending_h: 0,
        has_pending: false,
    });
    entry.pending_bytes.clear();
    entry.pending_bytes.extend_from_slice(slice);
    entry.pending_w = width as u32;
    entry.pending_h = height as u32;
    entry.has_pending = true;
}

#[no_mangle]
pub extern "C" fn DgHudNative_RemoveStream(id_hash: u32) {
    if id_hash == 0 {
        return;
    }
    if let Ok(mut guard) = STREAM_TEX.lock() {
        if let Some(map) = guard.as_mut() {
            if let Some(removed) = map.remove(&id_hash) {
                if removed.tex != 0 {
                    log(&format!(
                        "stream {id_hash} removed (orphaning tex={})",
                        removed.tex
                    ));
                }
            }
        }
    }
}

#[no_mangle]
pub extern "C" fn DgHudNative_RegisterTestStream(width: i32, height: i32) -> u32 {
    let w = if width <= 0 { 128 } else { width };
    let h = if height <= 0 { 128 } else { height };
    let mut px = vec![0u8; (w as usize) * (h as usize) * 4];
    let cell = 16;
    for y in 0..h {
        for x in 0..w {
            let a = (((x / cell) + (y / cell)) & 1) != 0;
            let off = ((y as usize) * (w as usize) + (x as usize)) * 4;
            if a {
                px[off] = 0x88;
                px[off + 1] = 0x44;
                px[off + 2] = 0xCC;
                px[off + 3] = 0xFF;
            } else {
                px[off] = 0x22;
                px[off + 1] = 0x22;
                px[off + 2] = 0x22;
                px[off + 3] = 0xFF;
            }
        }
    }
    let hash = fnv1a_32(b"test");
    unsafe {
        DgHudNative_PushStreamFrame(hash, w, h, px.as_ptr() as *const c_void);
    }
    log(&format!(
        "test stream registered (id_hash=0x{hash:08x}, {w}x{h})"
    ));
    hash
}

#[no_mangle]
pub unsafe extern "C" fn DgHudNative_GetStats(
    out_blits: *mut u64,
    out_errors: *mut u64,
    out_cache_misses: *mut u64,
) {
    if !out_blits.is_null() {
        *out_blits = STAT_BLITS.load(Ordering::Relaxed);
    }
    if !out_errors.is_null() {
        *out_errors = STAT_ERRORS.load(Ordering::Relaxed);
    }
    if !out_cache_misses.is_null() {
        *out_cache_misses = STAT_CACHE_MISSES.load(Ordering::Relaxed);
    }
}

#[no_mangle]
pub unsafe extern "C" fn DgHudNative_GetErrorBreakdown(
    out_no_ctx: *mut u64,
    out_iosurface_lookup: *mut u64,
    out_cgl_tex_image: *mut u64,
    out_fbo_incomplete: *mut u64,
    out_no_dest: *mut u64,
) {
    if !out_no_ctx.is_null() {
        *out_no_ctx = ERR_NO_CTX.load(Ordering::Relaxed);
    }
    if !out_iosurface_lookup.is_null() {
        *out_iosurface_lookup = ERR_LOOKUP.load(Ordering::Relaxed);
    }
    if !out_cgl_tex_image.is_null() {
        *out_cgl_tex_image = ERR_IMPORT.load(Ordering::Relaxed);
    }
    if !out_fbo_incomplete.is_null() {
        *out_fbo_incomplete = ERR_FBO.load(Ordering::Relaxed);
    }
    if !out_no_dest.is_null() {
        *out_no_dest = ERR_NO_DEST.load(Ordering::Relaxed);
    }
}

#[no_mangle]
pub unsafe extern "C" fn DgHudNative_GetLastError(buf: *mut c_char, buf_len: i32) {
    if buf.is_null() || buf_len <= 0 {
        return;
    }
    let Ok(guard) = LAST_ERROR.lock() else {
        return;
    };
    let bytes = guard.as_bytes();
    let cap = (buf_len as usize).saturating_sub(1);
    let n = bytes.len().min(cap);
    for (i, &b) in bytes.iter().enumerate().take(n) {
        *buf.add(i) = b as c_char;
    }
    *buf.add(n) = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a_matches_known_test_hash() {
        assert_eq!(fnv1a_32(b"test"), 0xafd0_71e5);
    }

    #[test]
    fn decode_row0_roundtrips_rect_and_clip_with_negative_coords() {
        let mut row0 = [0u8; ENCODING_ROW_PIXELS * 4];
        let mut set_px = |idx: usize, r: u8, g: u8, b: u8| {
            row0[idx * 4] = r;
            row0[idx * 4 + 1] = g;
            row0[idx * 4 + 2] = b;
            row0[idx * 4 + 3] = 255;
        };

        set_px(0, ENCODING_MAGIC, 1, 0);
        let hash: u32 = 0xafd0_71e5;
        let x: i16 = -24;
        let y: i16 = 310;
        let w: u16 = 256;
        let h: u16 = 192;
        let cx: i16 = 0;
        let cy: i16 = 310;
        let cw: u16 = 232;
        let ch: u16 = 192;

        let [x_lo, x_hi] = (x as u16).to_le_bytes();
        let [y_lo, y_hi] = (y as u16).to_le_bytes();
        let [w_lo, w_hi] = w.to_le_bytes();
        let [h_lo, h_hi] = h.to_le_bytes();
        let [cx_lo, cx_hi] = (cx as u16).to_le_bytes();
        let [cy_lo, cy_hi] = (cy as u16).to_le_bytes();
        let [cw_lo, cw_hi] = cw.to_le_bytes();
        let [ch_lo, ch_hi] = ch.to_le_bytes();

        set_px(1, hash as u8, (hash >> 8) as u8, (hash >> 16) as u8);
        set_px(2, x_lo, x_hi, y_lo);
        set_px(3, y_hi, w_lo, w_hi);
        set_px(4, h_lo, h_hi, (hash >> 24) as u8);
        set_px(5, cx_lo, cx_hi, cy_lo);
        set_px(6, cy_hi, cw_lo, cw_hi);
        set_px(7, ch_lo, ch_hi, 0);

        let mut rects = [StreamRectSlot::default(); STREAM_RECT_CAPACITY];
        let n = decode_row0_bytes(&row0, &mut rects);
        assert_eq!(n, 1);
        assert_eq!(rects[0].id_hash, hash);
        assert_eq!((rects[0].x, rects[0].y, rects[0].w, rects[0].h), (x, y, w, h));
        assert_eq!(
            (rects[0].clip_x, rects[0].clip_y, rects[0].clip_w, rects[0].clip_h),
            (cx, cy, cw, ch)
        );
    }
}
