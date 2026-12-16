//! Minimal dynamic OpenGL Core + `GL_EXT_memory_object_fd` loader via
//! `dlopen("libGL.so.1")` and `glXGetProcAddress`. Avoids any C `-dev` header
//! dependencies while giving full access to Unity's GLX OpenGL Core context.

#![allow(dead_code, clippy::missing_transmute_annotations)]

use std::ffi::{c_char, c_int, c_uint, c_void, CStr};

pub type GLenum = u32;
pub type GLuint = u32;
pub type GLint = i32;
pub type GLsizei = i32;
pub type GLboolean = u8;
pub type GLbitfield = u32;
pub type GLuint64 = u64;
pub type GLfloat = f32;

pub const GL_FALSE: GLboolean = 0;
pub const GL_NO_ERROR: GLenum = 0;
pub const GL_TRIANGLE_STRIP: GLenum = 0x0005;
pub const GL_DEPTH_TEST: GLenum = 0x0B71;
pub const GL_CULL_FACE: GLenum = 0x0B44;
pub const GL_BLEND: GLenum = 0x0BE2;
pub const GL_SCISSOR_TEST: GLenum = 0x0C11;
pub const GL_VIEWPORT: GLenum = 0x0BA2;
pub const GL_UNPACK_ROW_LENGTH: GLenum = 0x0CF2;
pub const GL_UNPACK_ALIGNMENT: GLenum = 0x0CF5;
pub const GL_PACK_ROW_LENGTH: GLenum = 0x0D02;
pub const GL_PACK_ALIGNMENT: GLenum = 0x0D05;
pub const GL_TEXTURE_2D: GLenum = 0x0DE1;
pub const GL_UNSIGNED_BYTE: GLenum = 0x1401;
pub const GL_FLOAT: GLenum = 0x1406;
pub const GL_RGBA: GLenum = 0x1908;
pub const GL_VENDOR: GLenum = 0x1F00;
pub const GL_RENDERER: GLenum = 0x1F01;
pub const GL_VERSION: GLenum = 0x1F02;
pub const GL_EXTENSIONS: GLenum = 0x1F03;
pub const GL_NEAREST: GLint = 0x2600;
pub const GL_LINEAR: GLint = 0x2601;
pub const GL_TEXTURE_MAG_FILTER: GLenum = 0x2800;
pub const GL_TEXTURE_MIN_FILTER: GLenum = 0x2801;
pub const GL_TEXTURE_WRAP_S: GLenum = 0x2802;
pub const GL_TEXTURE_WRAP_T: GLenum = 0x2803;
pub const GL_COLOR_BUFFER_BIT: GLbitfield = 0x0000_4000;
pub const GL_RGBA8: GLenum = 0x8058;
pub const GL_TEXTURE_BINDING_2D: GLenum = 0x8069;
pub const GL_CLAMP_TO_EDGE: GLint = 0x812F;
pub const GL_NUM_EXTENSIONS: GLenum = 0x821D;
pub const GL_TEXTURE0: GLenum = 0x84C0;
pub const GL_ACTIVE_TEXTURE: GLenum = 0x84E0;
pub const GL_VERTEX_ARRAY_BINDING: GLenum = 0x85B5;
pub const GL_ARRAY_BUFFER: GLenum = 0x8892;
pub const GL_STATIC_DRAW: GLenum = 0x88E4;
pub const GL_PIXEL_PACK_BUFFER: GLenum = 0x88EB;
pub const GL_PIXEL_UNPACK_BUFFER: GLenum = 0x88EC;
pub const GL_PIXEL_PACK_BUFFER_BINDING: GLenum = 0x88ED;
pub const GL_PIXEL_UNPACK_BUFFER_BINDING: GLenum = 0x88EF;
pub const GL_FRAGMENT_SHADER: GLenum = 0x8B30;
pub const GL_VERTEX_SHADER: GLenum = 0x8B31;
pub const GL_COMPILE_STATUS: GLenum = 0x8B81;
pub const GL_LINK_STATUS: GLenum = 0x8B82;
pub const GL_CURRENT_PROGRAM: GLenum = 0x8B8D;
pub const GL_DRAW_FRAMEBUFFER_BINDING: GLenum = 0x8CA6;
pub const GL_READ_FRAMEBUFFER: GLenum = 0x8CA8;
pub const GL_DRAW_FRAMEBUFFER: GLenum = 0x8CA9;
pub const GL_READ_FRAMEBUFFER_BINDING: GLenum = 0x8CAA;
pub const GL_FRAMEBUFFER_COMPLETE: GLenum = 0x8CD5;
pub const GL_COLOR_ATTACHMENT0: GLenum = 0x8CE0;

// GL_EXT_memory_object / GL_EXT_memory_object_fd
pub const GL_TEXTURE_TILING_EXT: GLenum = 0x9580;
pub const GL_DEDICATED_MEMORY_OBJECT_EXT: GLenum = 0x9581;
pub const GL_OPTIMAL_TILING_EXT: GLint = 0x9584;
pub const GL_LINEAR_TILING_EXT: GLint = 0x9585;
pub const GL_HANDLE_TYPE_OPAQUE_FD_EXT: GLenum = 0x9586;
pub const GL_NUM_DEVICE_UUIDS_EXT: GLenum = 0x9596;
pub const GL_DEVICE_UUID_EXT: GLenum = 0x9597;

type GlxGetCurrentContextFn = unsafe extern "C" fn() -> *mut c_void;
type GlxGetProcAddressFn = unsafe extern "C" fn(*const u8) -> *mut c_void;

pub struct GlFns {
    pub glx_get_current_context: GlxGetCurrentContextFn,

    pub get_string: unsafe extern "C" fn(GLenum) -> *const u8,
    pub get_stringi: unsafe extern "C" fn(GLenum, GLuint) -> *const u8,
    pub get_integerv: unsafe extern "C" fn(GLenum, *mut GLint),
    pub get_error: unsafe extern "C" fn() -> GLenum,
    pub is_enabled: unsafe extern "C" fn(GLenum) -> GLboolean,
    pub enable: unsafe extern "C" fn(GLenum),
    pub disable: unsafe extern "C" fn(GLenum),
    pub pixel_storei: unsafe extern "C" fn(GLenum, GLint),

    pub gen_textures: unsafe extern "C" fn(GLsizei, *mut GLuint),
    pub delete_textures: unsafe extern "C" fn(GLsizei, *const GLuint),
    pub bind_texture: unsafe extern "C" fn(GLenum, GLuint),
    pub tex_parameteri: unsafe extern "C" fn(GLenum, GLenum, GLint),
    pub tex_image_2d: unsafe extern "C" fn(
        GLenum,
        GLint,
        GLint,
        GLsizei,
        GLsizei,
        GLint,
        GLenum,
        GLenum,
        *const c_void,
    ),
    pub tex_sub_image_2d: unsafe extern "C" fn(
        GLenum,
        GLint,
        GLint,
        GLint,
        GLsizei,
        GLsizei,
        GLenum,
        GLenum,
        *const c_void,
    ),
    pub active_texture: unsafe extern "C" fn(GLenum),

    pub gen_framebuffers: unsafe extern "C" fn(GLsizei, *mut GLuint),
    pub delete_framebuffers: unsafe extern "C" fn(GLsizei, *const GLuint),
    pub bind_framebuffer: unsafe extern "C" fn(GLenum, GLuint),
    pub framebuffer_texture_2d: unsafe extern "C" fn(GLenum, GLenum, GLenum, GLuint, GLint),
    pub check_framebuffer_status: unsafe extern "C" fn(GLenum) -> GLenum,
    pub blit_framebuffer: unsafe extern "C" fn(
        GLint,
        GLint,
        GLint,
        GLint,
        GLint,
        GLint,
        GLint,
        GLint,
        GLbitfield,
        GLenum,
    ),
    pub read_pixels: unsafe extern "C" fn(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, *mut c_void),

    pub create_shader: unsafe extern "C" fn(GLenum) -> GLuint,
    pub shader_source: unsafe extern "C" fn(GLuint, GLsizei, *const *const c_char, *const GLint),
    pub compile_shader: unsafe extern "C" fn(GLuint),
    pub get_shaderiv: unsafe extern "C" fn(GLuint, GLenum, *mut GLint),
    pub get_shader_info_log: unsafe extern "C" fn(GLuint, GLsizei, *mut GLsizei, *mut c_char),
    pub delete_shader: unsafe extern "C" fn(GLuint),

    pub create_program: unsafe extern "C" fn() -> GLuint,
    pub attach_shader: unsafe extern "C" fn(GLuint, GLuint),
    pub bind_attrib_location: unsafe extern "C" fn(GLuint, GLuint, *const c_char),
    pub link_program: unsafe extern "C" fn(GLuint),
    pub get_programiv: unsafe extern "C" fn(GLuint, GLenum, *mut GLint),
    pub get_program_info_log: unsafe extern "C" fn(GLuint, GLsizei, *mut GLsizei, *mut c_char),
    pub delete_program: unsafe extern "C" fn(GLuint),
    pub use_program: unsafe extern "C" fn(GLuint),
    pub get_uniform_location: unsafe extern "C" fn(GLuint, *const c_char) -> GLint,
    pub uniform1i: unsafe extern "C" fn(GLint, GLint),
    pub uniform2f: unsafe extern "C" fn(GLint, GLfloat, GLfloat),

    pub gen_vertex_arrays: unsafe extern "C" fn(GLsizei, *mut GLuint),
    pub delete_vertex_arrays: unsafe extern "C" fn(GLsizei, *const GLuint),
    pub bind_vertex_array: unsafe extern "C" fn(GLuint),
    pub gen_buffers: unsafe extern "C" fn(GLsizei, *mut GLuint),
    pub delete_buffers: unsafe extern "C" fn(GLsizei, *const GLuint),
    pub bind_buffer: unsafe extern "C" fn(GLenum, GLuint),
    pub buffer_data: unsafe extern "C" fn(GLenum, isize, *const c_void, GLenum),
    pub enable_vertex_attrib_array: unsafe extern "C" fn(GLuint),
    pub vertex_attrib_pointer:
        unsafe extern "C" fn(GLuint, GLint, GLenum, GLboolean, GLsizei, *const c_void),

    pub viewport: unsafe extern "C" fn(GLint, GLint, GLsizei, GLsizei),
    pub draw_arrays: unsafe extern "C" fn(GLenum, GLint, GLsizei),

    // GL_EXT_memory_object + GL_EXT_memory_object_fd (optional — checked at runtime)
    pub has_memory_object_fd: bool,
    pub get_unsigned_bytei_v_ext: Option<unsafe extern "C" fn(GLenum, GLuint, *mut u8)>,
    pub create_memory_objects_ext: Option<unsafe extern "C" fn(GLsizei, *mut GLuint)>,
    pub delete_memory_objects_ext: Option<unsafe extern "C" fn(GLsizei, *const GLuint)>,
    pub memory_object_parameteriv_ext: Option<unsafe extern "C" fn(GLuint, GLenum, *const GLint)>,
    pub import_memory_fd_ext: Option<unsafe extern "C" fn(GLuint, GLuint64, GLenum, c_int)>,
    pub tex_storage_mem_2d_ext:
        Option<unsafe extern "C" fn(GLenum, GLsizei, GLenum, GLsizei, GLsizei, GLuint, GLuint64)>,
}

unsafe impl Send for GlFns {}
unsafe impl Sync for GlFns {}

impl GlFns {
    /// Load OpenGL Core + `GL_EXT_memory_object_fd` entry points. Must be
    /// called on a thread with a current GLX context.
    pub unsafe fn load() -> Result<Self, String> {
        let lib = libc::dlopen(
            c"libGL.so.1".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        if lib.is_null() {
            return Err("dlopen(libGL.so.1) failed".into());
        }

        let get_ctx_sym = libc::dlsym(lib, c"glXGetCurrentContext".as_ptr());
        if get_ctx_sym.is_null() {
            return Err("dlsym(glXGetCurrentContext) failed".into());
        }
        let glx_get_current_context: GlxGetCurrentContextFn = std::mem::transmute(get_ctx_sym);
        if glx_get_current_context().is_null() {
            return Err("no current GLX context".into());
        }

        let proc_sym = {
            let p = libc::dlsym(lib, c"glXGetProcAddressARB".as_ptr());
            if !p.is_null() {
                p
            } else {
                libc::dlsym(lib, c"glXGetProcAddress".as_ptr())
            }
        };
        if proc_sym.is_null() {
            return Err("dlsym(glXGetProcAddress) failed".into());
        }
        let get_proc: GlxGetProcAddressFn = std::mem::transmute(proc_sym);

        let load_raw = |name: &[u8]| -> *mut c_void {
            let p = get_proc(name.as_ptr());
            if !p.is_null() {
                p
            } else {
                libc::dlsym(lib, name.as_ptr() as *const c_char)
            }
        };

        macro_rules! req {
            ($name:literal) => {{
                let p = load_raw(concat!($name, "\0").as_bytes());
                if p.is_null() {
                    return Err(format!("missing GL symbol {}", $name));
                }
                std::mem::transmute(p)
            }};
        }

        macro_rules! opt {
            ($name:literal) => {{
                let p = load_raw(concat!($name, "\0").as_bytes());
                if p.is_null() {
                    None
                } else {
                    Some(std::mem::transmute(p))
                }
            }};
        }

        let get_string: unsafe extern "C" fn(GLenum) -> *const u8 = req!("glGetString");
        let get_stringi: unsafe extern "C" fn(GLenum, GLuint) -> *const u8 = req!("glGetStringi");
        let get_integerv: unsafe extern "C" fn(GLenum, *mut GLint) = req!("glGetIntegerv");

        // Probe GL extensions via glGetStringi.
        let mut num_exts: GLint = 0;
        get_integerv(GL_NUM_EXTENSIONS, &mut num_exts);
        let mut has_mem = false;
        let mut has_mem_fd = false;
        for i in 0..(num_exts.max(0) as c_uint) {
            let p = get_stringi(GL_EXTENSIONS, i);
            if p.is_null() {
                continue;
            }
            if let Ok(s) = CStr::from_ptr(p as *const c_char).to_str() {
                if s == "GL_EXT_memory_object" {
                    has_mem = true;
                } else if s == "GL_EXT_memory_object_fd" {
                    has_mem_fd = true;
                }
            }
        }

        let create_memory_objects_ext = opt!("glCreateMemoryObjectsEXT");
        let delete_memory_objects_ext = opt!("glDeleteMemoryObjectsEXT");
        let memory_object_parameteriv_ext = opt!("glMemoryObjectParameterivEXT");
        let import_memory_fd_ext = opt!("glImportMemoryFdEXT");
        let tex_storage_mem_2d_ext = opt!("glTexStorageMem2DEXT");
        let get_unsigned_bytei_v_ext = opt!("glGetUnsignedBytei_vEXT");

        let has_memory_object_fd = has_mem
            && has_mem_fd
            && create_memory_objects_ext.is_some()
            && delete_memory_objects_ext.is_some()
            && memory_object_parameteriv_ext.is_some()
            && import_memory_fd_ext.is_some()
            && tex_storage_mem_2d_ext.is_some();

        Ok(Self {
            glx_get_current_context,
            get_string,
            get_stringi,
            get_integerv,
            get_error: req!("glGetError"),
            is_enabled: req!("glIsEnabled"),
            enable: req!("glEnable"),
            disable: req!("glDisable"),
            pixel_storei: req!("glPixelStorei"),
            gen_textures: req!("glGenTextures"),
            delete_textures: req!("glDeleteTextures"),
            bind_texture: req!("glBindTexture"),
            tex_parameteri: req!("glTexParameteri"),
            tex_image_2d: req!("glTexImage2D"),
            tex_sub_image_2d: req!("glTexSubImage2D"),
            active_texture: req!("glActiveTexture"),
            gen_framebuffers: req!("glGenFramebuffers"),
            delete_framebuffers: req!("glDeleteFramebuffers"),
            bind_framebuffer: req!("glBindFramebuffer"),
            framebuffer_texture_2d: req!("glFramebufferTexture2D"),
            check_framebuffer_status: req!("glCheckFramebufferStatus"),
            blit_framebuffer: req!("glBlitFramebuffer"),
            read_pixels: req!("glReadPixels"),
            create_shader: req!("glCreateShader"),
            shader_source: req!("glShaderSource"),
            compile_shader: req!("glCompileShader"),
            get_shaderiv: req!("glGetShaderiv"),
            get_shader_info_log: req!("glGetShaderInfoLog"),
            delete_shader: req!("glDeleteShader"),
            create_program: req!("glCreateProgram"),
            attach_shader: req!("glAttachShader"),
            bind_attrib_location: req!("glBindAttribLocation"),
            link_program: req!("glLinkProgram"),
            get_programiv: req!("glGetProgramiv"),
            get_program_info_log: req!("glGetProgramInfoLog"),
            delete_program: req!("glDeleteProgram"),
            use_program: req!("glUseProgram"),
            get_uniform_location: req!("glGetUniformLocation"),
            uniform1i: req!("glUniform1i"),
            uniform2f: req!("glUniform2f"),
            gen_vertex_arrays: req!("glGenVertexArrays"),
            delete_vertex_arrays: req!("glDeleteVertexArrays"),
            bind_vertex_array: req!("glBindVertexArray"),
            gen_buffers: req!("glGenBuffers"),
            delete_buffers: req!("glDeleteBuffers"),
            bind_buffer: req!("glBindBuffer"),
            buffer_data: req!("glBufferData"),
            enable_vertex_attrib_array: req!("glEnableVertexAttribArray"),
            vertex_attrib_pointer: req!("glVertexAttribPointer"),
            viewport: req!("glViewport"),
            draw_arrays: req!("glDrawArrays"),
            has_memory_object_fd,
            get_unsigned_bytei_v_ext,
            create_memory_objects_ext,
            delete_memory_objects_ext,
            memory_object_parameteriv_ext,
            import_memory_fd_ext,
            tex_storage_mem_2d_ext,
        })
    }

    pub unsafe fn renderer_string(&self) -> String {
        let p = (self.get_string)(GL_RENDERER);
        if p.is_null() {
            return "<null>".into();
        }
        CStr::from_ptr(p as *const c_char)
            .to_string_lossy()
            .into_owned()
    }

    pub unsafe fn device_uuid(&self) -> Option<[u8; 16]> {
        let get_uuid = self.get_unsigned_bytei_v_ext?;
        let mut count: GLint = 0;
        (self.get_integerv)(GL_NUM_DEVICE_UUIDS_EXT, &mut count);
        if count <= 0 {
            return None;
        }
        let mut uuid = [0u8; 16];
        get_uuid(GL_DEVICE_UUID_EXT, 0, uuid.as_mut_ptr());
        Some(uuid)
    }
}
