use eframe::egui;
use eframe::glow::{self, HasContext};
use std::ffi::{c_char, c_double, c_int, c_void, CStr, CString};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// --- Win32 dynamic loader ---
#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
}

#[link(name = "opengl32")]
extern "system" {
    fn wglGetProcAddress(lpsz_proc: *const c_char) -> *mut c_void;
}

fn to_wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

// --- libmpv C ABI ---
const MPV_FORMAT_FLAG: c_int = 3;
const MPV_FORMAT_INT64: c_int = 4;
const MPV_FORMAT_DOUBLE: c_int = 5;

const MPV_EVENT_NONE: c_int = 0;
const MPV_EVENT_COMMAND_REPLY: c_int = 5;
const MPV_EVENT_END_FILE: c_int = 7;
const MPV_EVENT_FILE_LOADED: c_int = 8;
const MPV_EVENT_VIDEO_RECONFIG: c_int = 17;
const MPV_EVENT_PLAYBACK_RESTART: c_int = 21;

#[repr(C)]
struct MpvEventEndFile {
    reason: c_int,
    error: c_int,
    playlist_entry_id: i64,
}

const MPV_RENDER_PARAM_INVALID: c_int = 0;
const MPV_RENDER_PARAM_API_TYPE: c_int = 1;
const MPV_RENDER_PARAM_OPENGL_INIT_PARAMS: c_int = 2;
const MPV_RENDER_PARAM_OPENGL_FBO: c_int = 3;
const MPV_RENDER_PARAM_FLIP_Y: c_int = 4;
const MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME: c_int = 12;

const MPV_RENDER_UPDATE_FRAME: u64 = 1;

#[repr(C)]
struct MpvEvent {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct MpvRenderParam {
    param_type: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct MpvOpenGlInitParams {
    get_proc_address: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    get_proc_address_ctx: *mut c_void,
}

#[repr(C)]
struct MpvOpenGlFbo {
    fbo: c_int,
    w: c_int,
    h: c_int,
    internal_format: c_int,
}

type FnCreate = unsafe extern "C" fn() -> *mut c_void;
type FnInit = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnTermDestroy = unsafe extern "C" fn(*mut c_void);
type FnFree = unsafe extern "C" fn(*mut c_void);
type FnSetOptStr = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type FnSetProp = unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut c_void) -> c_int;
type FnSetPropStr = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type FnGetProp = unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut c_void) -> c_int;
type FnGetPropStr = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char;
type FnCommandAsync = unsafe extern "C" fn(*mut c_void, u64, *const *const c_char) -> c_int;
type FnWaitEvent = unsafe extern "C" fn(*mut c_void, c_double) -> *mut MpvEvent;
type FnRenderCreate = unsafe extern "C" fn(*mut *mut c_void, *mut c_void, *mut MpvRenderParam) -> c_int;
type FnRenderSetCb = unsafe extern "C" fn(*mut c_void, unsafe extern "C" fn(*mut c_void), *mut c_void);
type FnRenderUpdate = unsafe extern "C" fn(*mut c_void) -> u64;
type FnRenderRender = unsafe extern "C" fn(*mut c_void, *mut MpvRenderParam) -> c_int;
type FnRenderFree = unsafe extern "C" fn(*mut c_void);

#[derive(Clone, Copy)]
struct MpvApi {
    create: FnCreate,
    initialize: FnInit,
    terminate_destroy: FnTermDestroy,
    free: FnFree,
    set_option_string: FnSetOptStr,
    set_property: FnSetProp,
    set_property_string: FnSetPropStr,
    get_property: FnGetProp,
    get_property_string: FnGetPropStr,
    command_async: FnCommandAsync,
    wait_event: FnWaitEvent,
    render_create: FnRenderCreate,
    render_set_cb: FnRenderSetCb,
    render_update: FnRenderUpdate,
    render_render: FnRenderRender,
    render_free: FnRenderFree,
}

unsafe impl Send for MpvApi {}
unsafe impl Sync for MpvApi {}

impl MpvApi {
    fn load() -> Option<Self> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("libmpv-2.dll"));
            }
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            candidates.push(Path::new(&local).join("mpv").join("libmpv-2.dll"));
        }

        let mut hmod: *mut c_void = std::ptr::null_mut();
        for p in &candidates {
            if p.exists() {
                let w = to_wide(&p.to_string_lossy());
                hmod = unsafe { LoadLibraryW(w.as_ptr()) };
                if !hmod.is_null() {
                    break;
                }
            }
        }
        if hmod.is_null() {
            let w = to_wide("libmpv-2.dll");
            hmod = unsafe { LoadLibraryW(w.as_ptr()) };
        }
        if hmod.is_null() {
            return None;
        }

        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let c = CString::new($name).ok()?;
                let p = unsafe { GetProcAddress(hmod, c.as_ptr()) };
                if p.is_null() {
                    return None;
                }
                unsafe { std::mem::transmute::<*mut c_void, $ty>(p) }
            }};
        }

        Some(Self {
            create: sym!("mpv_create", FnCreate),
            initialize: sym!("mpv_initialize", FnInit),
            terminate_destroy: sym!("mpv_terminate_destroy", FnTermDestroy),
            free: sym!("mpv_free", FnFree),
            set_option_string: sym!("mpv_set_option_string", FnSetOptStr),
            set_property: sym!("mpv_set_property", FnSetProp),
            set_property_string: sym!("mpv_set_property_string", FnSetPropStr),
            get_property: sym!("mpv_get_property", FnGetProp),
            get_property_string: sym!("mpv_get_property_string", FnGetPropStr),
            command_async: sym!("mpv_command_async", FnCommandAsync),
            wait_event: sym!("mpv_wait_event", FnWaitEvent),
            render_create: sym!("mpv_render_context_create", FnRenderCreate),
            render_set_cb: sym!("mpv_render_context_set_update_callback", FnRenderSetCb),
            render_update: sym!("mpv_render_context_update", FnRenderUpdate),
            render_render: sym!("mpv_render_context_render", FnRenderRender),
            render_free: sym!("mpv_render_context_free", FnRenderFree),
        })
    }
}

unsafe extern "C" fn gl_get_proc_address(ctx: *mut c_void, name: *const c_char) -> *mut c_void {
    let p = wglGetProcAddress(name);
    let addr = p as isize;
    if !p.is_null() && addr != 1 && addr != 2 && addr != 3 && addr != -1 {
        return p;
    }
    if !ctx.is_null() {
        return GetProcAddress(ctx, name);
    }
    std::ptr::null_mut()
}

struct WakeupCtx {
    egui_ctx: egui::Context,
    needs_render: Arc<AtomicBool>,
}

unsafe extern "C" fn on_mpv_render_update(cb_ctx: *mut c_void) {
    if cb_ctx.is_null() {
        return;
    }
    let w = &*(cb_ctx as *const WakeupCtx);
    w.needs_render.store(true, Ordering::Release);
    w.egui_ctx.request_repaint();
}

#[derive(Clone, Debug)]
pub struct MediaTrack {
    pub id: i64,
    pub label: String,
}

#[derive(Clone, Debug, Default)]
pub struct VideoMeta {
    pub width: i64,
    pub height: i64,
    pub fps: f64,
    pub video_bitrate: f64, // bits/sec
    pub audio_bitrate: f64, // bits/sec
    pub video_codec: String,
    pub audio_codec: String,
    pub hwdec_current: String,
}

pub struct MpvGlState {
    api: MpvApi,
    mpv_handle: *mut c_void,
    render_ctx: *mut c_void,
    opengl32_mod: *mut c_void,
    wakeup_ptr: *mut WakeupCtx,
    needs_render: Arc<AtomicBool>,
    egui_ctx: egui::Context,
    fbo: Option<glow::Framebuffer>,
    tex: Option<glow::Texture>,
    fbo_w: i32,
    fbo_h: i32,
    pub has_frame: bool,
    pub accept_frames: bool,
    /// Идёт сик: рендер в FBO не пишем, чтобы не затирать последний кадр
    /// пустым (mpv на время сика отдаёт cleared-кадры — экран моргает серым).
    pub seek_pending: bool,
    seek_since: Option<Instant>,
}

unsafe impl Send for MpvGlState {}

impl MpvGlState {
    fn ensure_render_ctx(&mut self) -> bool {
        if !self.render_ctx.is_null() {
            return true;
        }
        if self.mpv_handle.is_null() {
            return false;
        }
        if self.opengl32_mod.is_null() {
            let w = to_wide("opengl32.dll");
            self.opengl32_mod = unsafe { LoadLibraryW(w.as_ptr()) };
        }
        let Ok(api_type) = CString::new("opengl") else {
            return false;
        };
        let mut gl_init = MpvOpenGlInitParams {
            get_proc_address: gl_get_proc_address,
            get_proc_address_ctx: self.opengl32_mod,
        };
        let mut params = [
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_API_TYPE,
                data: api_type.as_ptr() as *mut c_void,
            },
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_OPENGL_INIT_PARAMS,
                data: (&mut gl_init as *mut MpvOpenGlInitParams).cast(),
            },
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_INVALID,
                data: std::ptr::null_mut(),
            },
        ];
        let mut rctx: *mut c_void = std::ptr::null_mut();
        let rc = unsafe { (self.api.render_create)(&mut rctx, self.mpv_handle, params.as_mut_ptr()) };
        if rc < 0 || rctx.is_null() {
            return false;
        }
        self.render_ctx = rctx;
        let wakeup = Box::new(WakeupCtx {
            egui_ctx: self.egui_ctx.clone(),
            needs_render: self.needs_render.clone(),
        });
        self.wakeup_ptr = Box::into_raw(wakeup);
        unsafe {
            (self.api.render_set_cb)(self.render_ctx, on_mpv_render_update, self.wakeup_ptr.cast());
        }
        true
    }

    fn ensure_fbo(&mut self, gl: &glow::Context, w: i32, h: i32) -> Option<i32> {
        let w = w.clamp(64, 2560);
        let h = h.clamp(64, 1440);
        if self.fbo.is_some() && self.fbo_w == w && self.fbo_h == h {
            return self.fbo.map(|f| f.0.get() as i32);
        }
        unsafe {
            if let Some(old_fbo) = self.fbo.take() {
                gl.delete_framebuffer(old_fbo);
            }
            if let Some(old_tex) = self.tex.take() {
                gl.delete_texture(old_tex);
            }
            let tex = gl.create_texture().ok()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                w,
                h,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                None,
            );
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
            gl.bind_texture(glow::TEXTURE_2D, None);

            let fbo = gl.create_framebuffer().ok()?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(tex),
                0,
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);

            self.tex = Some(tex);
            self.fbo = Some(fbo);
            self.fbo_w = w;
            self.fbo_h = h;
            Some(fbo.0.get() as i32)
        }
    }

    pub fn paint(
        &mut self,
        gl: &glow::Context,
        target_w: i32,
        target_h: i32,
        clip_px: [i32; 4],
        dst_px: [i32; 4],
    ) {
        if !self.ensure_render_ctx() {
            return;
        }
        let clamped_w = target_w.clamp(64, 2560);
        let clamped_h = target_h.clamp(64, 1440);
        let resized = self.fbo.is_none() || self.fbo_w != clamped_w || self.fbo_h != clamped_h;
        let Some(fbo_id) = self.ensure_fbo(gl, clamped_w, clamped_h) else {
            return;
        };

        let update_flags = unsafe { (self.api.render_update)(self.render_ctx) };
        let got_new_frame = (update_flags & MPV_RENDER_UPDATE_FRAME) != 0
            || self.needs_render.swap(false, Ordering::AcqRel);

        // If switching videos and the new file isn't ready yet, drain mpv updates without blitting stale old frames
        if !self.accept_frames {
            return;
        }

        // Во время сика не перезаписываем FBO: mpv в это время отдаёт пустые
        // кадры, и экран моргает серым на весь кадр. Держим последний кадр
        // до PLAYBACK_RESTART (poll сбросит seek_pending); страховка — 2.5с.
        let seek_blocked = if self.seek_pending {
            match self.seek_since {
                Some(t) if t.elapsed() < Duration::from_millis(2500) => true,
                _ => {
                    self.seek_pending = false;
                    false
                }
            }
        } else {
            false
        };

        if (got_new_frame || (resized && self.has_frame)) && !seek_blocked {
            unsafe {
                // mpv render_gl.h requires standard OpenGL defaults (CRITICAL: egui_glow leaves GL_SCISSOR_TEST enabled!)
                gl.disable(glow::SCISSOR_TEST);
                gl.disable(glow::BLEND);
                gl.disable(glow::DEPTH_TEST);
                gl.disable(glow::STENCIL_TEST);
                gl.disable(glow::CULL_FACE);
                gl.bind_framebuffer(glow::FRAMEBUFFER, self.fbo);
                gl.viewport(0, 0, self.fbo_w, self.fbo_h);
                gl.clear_color(0.067, 0.067, 0.106, 1.0);
                gl.clear(glow::COLOR_BUFFER_BIT);
            }
            let mut fbo_param = MpvOpenGlFbo {
                fbo: fbo_id,
                w: self.fbo_w,
                h: self.fbo_h,
                internal_format: glow::RGBA8 as i32,
            };
            let mut flip_y: c_int = 1;
            let mut block: c_int = 0;
            let mut params = [
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_OPENGL_FBO,
                    data: (&mut fbo_param as *mut MpvOpenGlFbo).cast(),
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_FLIP_Y,
                    data: (&mut flip_y as *mut c_int).cast(),
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                    data: (&mut block as *mut c_int).cast(),
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_INVALID,
                    data: std::ptr::null_mut(),
                },
            ];
            let rc = unsafe { (self.api.render_render)(self.render_ctx, params.as_mut_ptr()) };
            if rc >= 0 {
                self.has_frame = true;
            }
        }

        if self.has_frame {
            unsafe {
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, self.fbo);
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
                gl.enable(glow::SCISSOR_TEST);
                gl.scissor(clip_px[0], clip_px[1], clip_px[2].max(0), clip_px[3].max(0));
                gl.blit_framebuffer(
                    0,
                    0,
                    self.fbo_w,
                    self.fbo_h,
                    dst_px[0],
                    dst_px[1],
                    dst_px[2],
                    dst_px[3],
                    glow::COLOR_BUFFER_BIT,
                    glow::LINEAR,
                );
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
                gl.disable(glow::SCISSOR_TEST);
            }
        }
    }

    pub fn destroy_gl(&mut self, gl: Option<&glow::Context>) {
        if !self.render_ctx.is_null() {
            unsafe { (self.api.render_free)(self.render_ctx) };
            self.render_ctx = std::ptr::null_mut();
        }
        if !self.wakeup_ptr.is_null() {
            unsafe { drop(Box::from_raw(self.wakeup_ptr)) };
            self.wakeup_ptr = std::ptr::null_mut();
        }
        if let Some(gl) = gl {
            unsafe {
                if let Some(fbo) = self.fbo.take() {
                    gl.delete_framebuffer(fbo);
                }
                if let Some(tex) = self.tex.take() {
                    gl.delete_texture(tex);
                }
            }
        }
    }
}

pub struct MpvPlayer {
    api: Option<MpvApi>,
    handle: *mut c_void,
    pub gl_state: Option<Arc<Mutex<MpvGlState>>>,
    pub available: bool,
    pub active: bool,
    pub playing: bool,
    pub pos_sec: f64,
    pub duration_sec: f64,
    pub volume: i32,
    pub speed: f64,
    pub meta: VideoMeta,
    pub audio_tracks: Vec<MediaTrack>,
    pub sub_tracks: Vec<MediaTrack>,
    pub current_aid: i64,
    pub current_sid: i64,
    pub eof_triggered: bool,
    eof_latched: bool,
    pub file_loaded: bool,
    pub audio_only: bool,
    video_track_count: usize,
    load_seq: u64,
    command_acked: bool,
    load_started_at: Instant,
    last_prop_poll: Instant,
    current_source: String,
}

impl MpvPlayer {
    pub fn new(ctx: &egui::Context) -> Self {
        let mut player = Self {
            api: None,
            handle: std::ptr::null_mut(),
            gl_state: None,
            available: false,
            active: false,
            playing: false,
            pos_sec: 0.0,
            duration_sec: 0.0,
            volume: 80,
            speed: 1.0,
            meta: VideoMeta::default(),
            audio_tracks: Vec::new(),
            sub_tracks: Vec::new(),
            current_aid: 0,
            current_sid: 0,
            eof_triggered: false,
            eof_latched: false,
            file_loaded: false,
            audio_only: false,
            video_track_count: 0,
            load_seq: 0,
            command_acked: false,
            load_started_at: Instant::now(),
            last_prop_poll: Instant::now(),
            current_source: String::new(),
        };

        let Some(api) = MpvApi::load() else {
            return player;
        };
        let handle = unsafe { (api.create)() };
        if handle.is_null() {
            return player;
        }

        let set_opt = |k: &str, v: &str| {
            if let (Ok(ck), Ok(cv)) = (CString::new(k), CString::new(v)) {
                unsafe { (api.set_option_string)(handle, ck.as_ptr(), cv.as_ptr()) };
            }
        };

        set_opt("vo", "libmpv");
        set_opt("hwdec", "auto-copy");
        set_opt("keep-open", "yes");
        set_opt("osc", "no");
        set_opt("osd-level", "0");
        set_opt("input-default-bindings", "no");
        set_opt("input-vo-keyboard", "no");
        set_opt("sub-auto", "fuzzy");
        set_opt("alang", "ru,rus,russian,en,eng");
        set_opt("slang", "ru,rus,russian");
        set_opt("ytdl", "no");
        set_opt("volume", "80");
        set_opt("volume-max", "150");
        set_opt("demuxer-max-bytes", "64MiB");
        set_opt("network-timeout", "15");

        if unsafe { (api.initialize)(handle) } < 0 {
            unsafe { (api.terminate_destroy)(handle) };
            return player;
        }

        let mut gl_inner = MpvGlState {
            api,
            mpv_handle: handle,
            render_ctx: std::ptr::null_mut(),
            opengl32_mod: std::ptr::null_mut(),
            wakeup_ptr: std::ptr::null_mut(),
            needs_render: Arc::new(AtomicBool::new(false)),
            egui_ctx: ctx.clone(),
            fbo: None,
            tex: None,
            fbo_w: 0,
            fbo_h: 0,
            has_frame: false,
            accept_frames: false,
            seek_pending: false,
            seek_since: None,
        };
        // Eagerly attach OpenGL render context while eframe's GL context is current so the very first video renders immediately!
        gl_inner.ensure_render_ctx();
        let gl_state = Arc::new(Mutex::new(gl_inner));

        player.api = Some(api);
        player.handle = handle;
        player.gl_state = Some(gl_state);
        player.available = true;
        player
    }

    fn cmd(&self, args: &[&str]) {
        self.cmd_with_id(args, 0);
    }

    fn cmd_with_id(&self, args: &[&str], reply_id: u64) {
        let Some(api) = self.api else { return };
        if self.handle.is_null() {
            return;
        }
        let cstrings: Vec<CString> = args.iter().filter_map(|s| CString::new(*s).ok()).collect();
        if cstrings.len() != args.len() {
            return;
        }
        let mut ptrs: Vec<*const c_char> = cstrings.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe { (api.command_async)(self.handle, reply_id, ptrs.as_ptr()) };
    }

    fn set_prop_str(&self, name: &str, val: &str) {
        let Some(api) = self.api else { return };
        if let (Ok(cn), Ok(cv)) = (CString::new(name), CString::new(val)) {
            unsafe { (api.set_property_string)(self.handle, cn.as_ptr(), cv.as_ptr()) };
        }
    }

    fn set_prop_flag(&self, name: &str, val: bool) {
        let Some(api) = self.api else { return };
        if let Ok(cn) = CString::new(name) {
            let mut flag: c_int = if val { 1 } else { 0 };
            unsafe { (api.set_property)(self.handle, cn.as_ptr(), MPV_FORMAT_FLAG, (&mut flag as *mut c_int).cast()) };
        }
    }

    fn set_prop_f64(&self, name: &str, mut val: f64) {
        let Some(api) = self.api else { return };
        if let Ok(cn) = CString::new(name) {
            unsafe { (api.set_property)(self.handle, cn.as_ptr(), MPV_FORMAT_DOUBLE, (&mut val as *mut f64).cast()) };
        }
    }

    fn set_prop_i64(&self, name: &str, mut val: i64) {
        let Some(api) = self.api else { return };
        if let Ok(cn) = CString::new(name) {
            unsafe { (api.set_property)(self.handle, cn.as_ptr(), MPV_FORMAT_INT64, (&mut val as *mut i64).cast()) };
        }
    }

    fn get_prop_f64(&self, name: &str) -> Option<f64> {
        let api = self.api?;
        let cn = CString::new(name).ok()?;
        let mut val: f64 = 0.0;
        let rc = unsafe { (api.get_property)(self.handle, cn.as_ptr(), MPV_FORMAT_DOUBLE, (&mut val as *mut f64).cast()) };
        if rc >= 0 { Some(val) } else { None }
    }

    fn get_prop_i64(&self, name: &str) -> Option<i64> {
        let api = self.api?;
        let cn = CString::new(name).ok()?;
        let mut val: i64 = 0;
        let rc = unsafe { (api.get_property)(self.handle, cn.as_ptr(), MPV_FORMAT_INT64, (&mut val as *mut i64).cast()) };
        if rc >= 0 { Some(val) } else { None }
    }

    fn get_prop_flag(&self, name: &str) -> Option<bool> {
        let api = self.api?;
        let cn = CString::new(name).ok()?;
        let mut val: c_int = 0;
        let rc = unsafe { (api.get_property)(self.handle, cn.as_ptr(), MPV_FORMAT_FLAG, (&mut val as *mut c_int).cast()) };
        if rc >= 0 { Some(val != 0) } else { None }
    }

    fn get_prop_str(&self, name: &str) -> Option<String> {
        let api = self.api?;
        let cn = CString::new(name).ok()?;
        let ptr = unsafe { (api.get_property_string)(self.handle, cn.as_ptr()) };
        if ptr.is_null() {
            return None;
        }
        let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().to_string();
        unsafe { (api.free)(ptr.cast()) };
        Some(s)
    }

    pub fn load(&mut self, source: String, start_sec: f64, fallback_dur: f64) {
        if !self.available {
            return;
        }
        self.current_source = source.clone();
        self.active = true;
        self.playing = true;
        self.pos_sec = start_sec.max(0.0);
        self.duration_sec = fallback_dur.max(0.0);
        self.meta = VideoMeta::default();
        self.audio_tracks.clear();
        self.sub_tracks.clear();
        self.current_aid = 0;
        self.current_sid = 0;
        self.eof_triggered = false;
        self.eof_latched = false;
        self.file_loaded = false;
        self.audio_only = false;
        self.video_track_count = 0;
        self.load_seq = self.load_seq.wrapping_add(1).max(1);
        self.command_acked = false;
        self.load_started_at = Instant::now();

        if let Some(ref gs) = self.gl_state {
            if let Ok(mut g) = gs.lock() {
                g.has_frame = false;
                g.accept_frames = false;
                g.seek_pending = false;
                g.seek_since = None;
                g.needs_render.store(false, Ordering::Release);
            }
        }

        if start_sec >= 1.0 {
            self.set_prop_str("start", &format!("+{:.2}", start_sec));
        } else {
            self.set_prop_str("start", "none");
        }
        self.set_prop_f64("volume", self.volume.clamp(0, 150) as f64);
        self.set_prop_f64("speed", self.speed);
        self.set_prop_flag("pause", false);
        self.cmd_with_id(&["loadfile", &source, "replace"], self.load_seq);
    }

    pub fn stop(&mut self) {
        if !self.available {
            return;
        }
        self.active = false;
        self.playing = false;
        self.eof_triggered = false;
        self.eof_latched = false;
        self.file_loaded = false;
        self.audio_only = false;
        self.video_track_count = 0;
        self.cmd(&["stop"]);
        if let Some(ref gs) = self.gl_state {
            if let Ok(mut g) = gs.lock() {
                g.has_frame = false;
                g.accept_frames = false;
                g.seek_pending = false;
                g.seek_since = None;
            }
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        if !self.available || !self.active {
            return;
        }
        self.playing = !paused;
        self.set_prop_flag("pause", paused);
    }

    pub fn toggle_pause(&mut self) {
        if !self.available || !self.active {
            return;
        }
        // If at EOF, restart from 0
        if self.eof_latched {
            self.seek_absolute(0.0);
            self.eof_latched = false;
            self.set_paused(false);
            return;
        }
        let next_paused = self.playing;
        self.set_paused(next_paused);
    }

    fn mark_seek_pending(&self) {
        if let Some(ref gs) = self.gl_state {
            if let Ok(mut g) = gs.lock() {
                g.seek_pending = true;
                g.seek_since = Some(Instant::now());
            }
        }
    }

    pub fn seek_absolute(&mut self, sec: f64) {
        if !self.available || !self.active {
            return;
        }
        let clamped = sec.max(0.0);
        self.pos_sec = clamped;
        self.eof_latched = false;
        self.mark_seek_pending();
        self.cmd(&["seek", &format!("{:.3}", clamped), "absolute"]);
    }

    pub fn seek_relative(&mut self, delta: f64) {
        if !self.available || !self.active {
            return;
        }
        self.eof_latched = false;
        self.mark_seek_pending();
        self.cmd(&["seek", &format!("{:.3}", delta), "relative"]);
    }

    pub fn set_volume(&mut self, vol: i32) {
        self.volume = vol.clamp(0, 150);
        if self.available {
            self.set_prop_f64("volume", self.volume as f64);
        }
    }

    pub fn set_speed(&mut self, speed: f64) {
        self.speed = speed.clamp(0.25, 3.0);
        if self.available {
            self.set_prop_f64("speed", self.speed);
        }
    }

    pub fn set_audio_track(&mut self, aid: i64) {
        self.current_aid = aid;
        if self.available {
            if aid <= 0 {
                self.set_prop_str("aid", "no");
            } else {
                self.set_prop_i64("aid", aid);
            }
            self.refresh_tracks();
        }
    }

    pub fn set_sub_track(&mut self, sid: i64) {
        self.current_sid = sid;
        if self.available {
            if sid <= 0 {
                self.set_prop_str("sid", "no");
            } else {
                self.set_prop_i64("sid", sid);
            }
            self.refresh_tracks();
        }
    }

    fn refresh_tracks(&mut self) {
        self.audio_tracks.clear();
        self.sub_tracks.clear();
        self.video_track_count = 0;
        let count = self.get_prop_i64("track-list/count").unwrap_or(0);
        for i in 0..count {
            let Some(ttype) = self.get_prop_str(&format!("track-list/{}/type", i)) else {
                continue;
            };
            if ttype == "video" {
                let is_art = self
                    .get_prop_flag(&format!("track-list/{}/albumart", i))
                    .unwrap_or(false);
                if !is_art {
                    self.video_track_count += 1;
                }
                continue;
            }
            let id = self.get_prop_i64(&format!("track-list/{}/id", i)).unwrap_or(0);
            let lang = self.get_prop_str(&format!("track-list/{}/lang", i)).unwrap_or_default();
            let title = self.get_prop_str(&format!("track-list/{}/title", i)).unwrap_or_default();
            let codec = self.get_prop_str(&format!("track-list/{}/codec", i)).unwrap_or_default();
            let selected = self.get_prop_flag(&format!("track-list/{}/selected", i)).unwrap_or(false);

            let mut parts = Vec::new();
            if !lang.is_empty() {
                parts.push(lang.to_uppercase());
            }
            if !title.is_empty() {
                parts.push(title);
            }
            if parts.is_empty() && !codec.is_empty() {
                parts.push(codec);
            }
            let label = if parts.is_empty() {
                format!("#{}", id)
            } else {
                format!("#{} {}", id, parts.join(" — "))
            };

            if ttype == "audio" {
                if selected {
                    self.current_aid = id;
                }
                self.audio_tracks.push(MediaTrack { id, label });
            } else if ttype == "sub" {
                if selected {
                    self.current_sid = id;
                }
                self.sub_tracks.push(MediaTrack { id, label });
            }
        }
    }

    fn refresh_metadata(&mut self) {
        if let Some(d) = self.get_prop_f64("duration") {
            if d > 0.0 {
                self.duration_sec = d;
            }
        }
        if let Some(w) = self.get_prop_i64("dwidth").or_else(|| self.get_prop_i64("width")) {
            if w > 0 {
                self.meta.width = w;
            }
        }
        if let Some(h) = self.get_prop_i64("dheight").or_else(|| self.get_prop_i64("height")) {
            if h > 0 {
                self.meta.height = h;
            }
        }
        if let Some(fps) = self.get_prop_f64("container-fps").or_else(|| self.get_prop_f64("estimated-vf-fps")) {
            if fps > 0.0 {
                self.meta.fps = fps;
            }
        }
        if let Some(vb) = self.get_prop_f64("video-bitrate") {
            if vb > 0.0 {
                self.meta.video_bitrate = vb;
            }
        }
        if let Some(ab) = self.get_prop_f64("audio-bitrate") {
            if ab > 0.0 {
                self.meta.audio_bitrate = ab;
            }
        }
        if let Some(vc) = self.get_prop_str("video-format") {
            self.meta.video_codec = vc;
        }
        if let Some(ac) = self.get_prop_str("audio-codec-name") {
            self.meta.audio_codec = ac;
        }
        if let Some(hw) = self.get_prop_str("hwdec-current") {
            self.meta.hwdec_current = hw;
        }
    }

    pub fn poll(&mut self) {
        let Some(api) = self.api else { return };
        if self.handle.is_null() {
            return;
        }

        self.eof_triggered = false;

        loop {
            let ev_ptr = unsafe { (api.wait_event)(self.handle, 0.0) };
            if ev_ptr.is_null() {
                break;
            }
            let ev = unsafe { &*ev_ptr };
            if ev.event_id == MPV_EVENT_NONE {
                break;
            }
            if ev.event_id == MPV_EVENT_COMMAND_REPLY && ev.reply_userdata == self.load_seq && self.load_seq > 0 {
                self.command_acked = true;
            } else if self.command_acked && ev.event_id == MPV_EVENT_FILE_LOADED {
                self.refresh_tracks();
                self.refresh_metadata();
                self.file_loaded = true;
                self.audio_only = self.video_track_count == 0
                    && (self.meta.width == 0 || self.meta.height == 0);
                if let Some(ref gs) = self.gl_state {
                    if let Ok(mut g) = gs.lock() {
                        g.has_frame = false;
                        g.accept_frames = !self.audio_only;
                        g.needs_render.store(!self.audio_only, Ordering::Release);
                    }
                }
            } else if self.file_loaded
                && (ev.event_id == MPV_EVENT_VIDEO_RECONFIG || ev.event_id == MPV_EVENT_PLAYBACK_RESTART)
            {
                if ev.event_id == MPV_EVENT_PLAYBACK_RESTART {
                    // Первый кадр после сика готов к рендеру — отпускаем заморозку FBO
                    if let Some(ref gs) = self.gl_state {
                        if let Ok(mut g) = gs.lock() {
                            g.seek_pending = false;
                            g.seek_since = None;
                        }
                    }
                }
                self.refresh_tracks();
                self.refresh_metadata();
                if self.meta.width > 0 && self.meta.height > 0 {
                    self.audio_only = false;
                }
            }
        }

        if self.active {
            // Safety fallback only if MPV_EVENT_FILE_LOADED somehow never arrived within 1.2s
            if !self.file_loaded && self.load_started_at.elapsed() >= Duration::from_millis(1200) {
                self.command_acked = true;
                self.refresh_tracks();
                self.refresh_metadata();
                if self.meta.width > 0 && self.meta.height > 0 {
                    self.file_loaded = true;
                    self.audio_only = false;
                    if let Some(ref gs) = self.gl_state {
                        if let Ok(mut g) = gs.lock() {
                            g.has_frame = false;
                            g.accept_frames = true;
                            g.needs_render.store(true, Ordering::Release);
                        }
                    }
                } else if self.video_track_count == 0 && !self.audio_tracks.is_empty() {
                    self.file_loaded = true;
                    self.audio_only = true;
                }
            } else if self.file_loaded {
                if !self.audio_only && (self.meta.width == 0 || self.meta.height == 0) {
                    self.refresh_metadata();
                }
                // Read playback position every frame for silky-smooth 60-144Hz seek bar glide
                if let Some(t) = self.get_prop_f64("time-pos") {
                    self.pos_sec = t;
                }
                if self.last_prop_poll.elapsed() >= Duration::from_millis(120) {
                    self.last_prop_poll = Instant::now();
                    if let Some(paused) = self.get_prop_flag("pause") {
                        self.playing = !paused;
                    }
                    if (!self.audio_only && self.meta.video_bitrate <= 0.0) || self.duration_sec <= 1.0 {
                        self.refresh_metadata();
                    }
                    if let Some(eof) = self.get_prop_flag("eof-reached") {
                        if eof && !self.eof_latched {
                            self.eof_latched = true;
                            self.eof_triggered = true;
                            self.playing = false;
                        } else if !eof {
                            self.eof_latched = false;
                        }
                    }
                }
            }
        }
    }

    pub fn has_frame(&self) -> bool {
        self.gl_state
            .as_ref()
            .and_then(|s| s.lock().ok())
            .map(|g| g.has_frame)
            .unwrap_or(false)
    }

    pub fn is_seeking(&self) -> bool {
        self.gl_state
            .as_ref()
            .and_then(|s| s.lock().ok())
            .map(|g| {
                g.seek_pending
                    && g.seek_since
                        .map_or(false, |t| t.elapsed() < Duration::from_millis(2500))
            })
            .unwrap_or(false)
    }

    pub fn shutdown(&mut self, gl: Option<&glow::Context>) {
        self.stop();
        if let Some(ref gs) = self.gl_state {
            if let Ok(mut g) = gs.lock() {
                g.destroy_gl(gl);
            }
        }
        if let Some(api) = self.api.take() {
            if !self.handle.is_null() {
                unsafe { (api.terminate_destroy)(self.handle) };
                self.handle = std::ptr::null_mut();
            }
        }
    }
}

impl Drop for MpvPlayer {
    fn drop(&mut self) {
        self.shutdown(None);
    }
}

/// Lightweight audio-only libmpv player (vo=null, vid=no) for persistent AIMP-style background music/ASMR/audiobooks.
pub struct MpvAudioPlayer {
    api: Option<MpvApi>,
    handle: *mut c_void,
    pub available: bool,
    pub active: bool,
    pub playing: bool,
    pub pos_sec: f64,
    pub duration_sec: f64,
    pub volume: i32,
    pub speed: f64,
    pub track_finished: bool,
    load_seq: u64,
    command_acked: bool,
    last_prop_poll: Instant,
}

impl MpvAudioPlayer {
    pub fn new() -> Self {
        let mut p = Self {
            api: None,
            handle: std::ptr::null_mut(),
            available: false,
            active: false,
            playing: false,
            pos_sec: 0.0,
            duration_sec: 0.0,
            volume: 80,
            speed: 1.0,
            track_finished: false,
            load_seq: 0,
            command_acked: false,
            last_prop_poll: Instant::now(),
        };
        let Some(api) = MpvApi::load() else { return p };
        let handle = unsafe { (api.create)() };
        if handle.is_null() {
            return p;
        }
        let set_opt = |k: &str, v: &str| {
            if let (Ok(ck), Ok(cv)) = (CString::new(k), CString::new(v)) {
                unsafe { (api.set_option_string)(handle, ck.as_ptr(), cv.as_ptr()) };
            }
        };
        set_opt("vo", "null");
        set_opt("vid", "no");
        set_opt("keep-open", "no");
        set_opt("osc", "no");
        set_opt("ytdl", "no");
        set_opt("volume", "80");
        set_opt("volume-max", "150");
        set_opt("network-timeout", "15");
        if unsafe { (api.initialize)(handle) } < 0 {
            unsafe { (api.terminate_destroy)(handle) };
            return p;
        }
        p.api = Some(api);
        p.handle = handle;
        p.available = true;
        p
    }

    fn cmd_with_id(&self, args: &[&str], reply_id: u64) {
        let Some(api) = self.api else { return };
        if self.handle.is_null() {
            return;
        }
        let cstrings: Vec<CString> = args.iter().filter_map(|s| CString::new(*s).ok()).collect();
        if cstrings.len() != args.len() {
            return;
        }
        let mut ptrs: Vec<*const c_char> = cstrings.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe { (api.command_async)(self.handle, reply_id, ptrs.as_ptr()) };
    }

    fn set_prop_str(&self, name: &str, val: &str) {
        let Some(api) = self.api else { return };
        if let (Ok(cn), Ok(cv)) = (CString::new(name), CString::new(val)) {
            unsafe { (api.set_property_string)(self.handle, cn.as_ptr(), cv.as_ptr()) };
        }
    }

    fn set_prop_flag(&self, name: &str, val: bool) {
        let Some(api) = self.api else { return };
        if let Ok(cn) = CString::new(name) {
            let mut flag: c_int = if val { 1 } else { 0 };
            unsafe { (api.set_property)(self.handle, cn.as_ptr(), MPV_FORMAT_FLAG, (&mut flag as *mut c_int).cast()) };
        }
    }

    fn set_prop_f64(&self, name: &str, mut val: f64) {
        let Some(api) = self.api else { return };
        if let Ok(cn) = CString::new(name) {
            unsafe { (api.set_property)(self.handle, cn.as_ptr(), MPV_FORMAT_DOUBLE, (&mut val as *mut f64).cast()) };
        }
    }

    fn get_prop_f64(&self, name: &str) -> Option<f64> {
        let api = self.api?;
        let cn = CString::new(name).ok()?;
        let mut val: f64 = 0.0;
        let rc = unsafe { (api.get_property)(self.handle, cn.as_ptr(), MPV_FORMAT_DOUBLE, (&mut val as *mut f64).cast()) };
        if rc >= 0 { Some(val) } else { None }
    }

    fn get_prop_flag(&self, name: &str) -> Option<bool> {
        let api = self.api?;
        let cn = CString::new(name).ok()?;
        let mut val: c_int = 0;
        let rc = unsafe { (api.get_property)(self.handle, cn.as_ptr(), MPV_FORMAT_FLAG, (&mut val as *mut c_int).cast()) };
        if rc >= 0 { Some(val != 0) } else { None }
    }

    pub fn load(&mut self, source: String, start_sec: f64, fallback_dur: f64) {
        if !self.available {
            return;
        }
        self.active = true;
        self.playing = true;
        self.pos_sec = start_sec.max(0.0);
        self.duration_sec = fallback_dur.max(0.0);
        self.track_finished = false;
        self.load_seq = self.load_seq.wrapping_add(1).max(1);
        self.command_acked = false;

        if start_sec >= 1.0 {
            self.set_prop_str("start", &format!("+{:.2}", start_sec));
        } else {
            self.set_prop_str("start", "none");
        }
        self.set_prop_f64("volume", self.volume.clamp(0, 150) as f64);
        self.set_prop_f64("speed", self.speed);
        self.set_prop_flag("pause", false);
        self.cmd_with_id(&["loadfile", &source, "replace"], self.load_seq);
    }

    pub fn stop(&mut self) {
        if !self.available {
            return;
        }
        self.active = false;
        self.playing = false;
        self.track_finished = false;
        self.cmd_with_id(&["stop"], 0);
    }

    pub fn set_paused(&mut self, paused: bool) {
        if !self.available || !self.active {
            return;
        }
        self.playing = !paused;
        self.set_prop_flag("pause", paused);
    }

    pub fn toggle_pause(&mut self) {
        let next = self.playing;
        self.set_paused(next);
    }

    pub fn seek_absolute(&mut self, sec: f64) {
        if !self.available || !self.active {
            return;
        }
        let clamped = sec.max(0.0);
        self.pos_sec = clamped;
        self.cmd_with_id(&["seek", &format!("{:.3}", clamped), "absolute"], 0);
    }

    pub fn set_volume(&mut self, vol: i32) {
        self.volume = vol.clamp(0, 150);
        if self.available {
            self.set_prop_f64("volume", self.volume as f64);
        }
    }

    pub fn set_speed(&mut self, speed: f64) {
        self.speed = speed.clamp(0.5, 2.5);
        if self.available {
            self.set_prop_f64("speed", self.speed);
        }
    }

    pub fn poll(&mut self) {
        let Some(api) = self.api else { return };
        if self.handle.is_null() {
            return;
        }
        self.track_finished = false;
        loop {
            let ev_ptr = unsafe { (api.wait_event)(self.handle, 0.0) };
            if ev_ptr.is_null() {
                break;
            }
            let ev = unsafe { &*ev_ptr };
            if ev.event_id == MPV_EVENT_NONE {
                break;
            }
            if ev.event_id == MPV_EVENT_COMMAND_REPLY && ev.reply_userdata == self.load_seq && self.load_seq > 0 {
                self.command_acked = true;
            } else if ev.event_id == MPV_EVENT_FILE_LOADED && self.command_acked {
                if let Some(d) = self.get_prop_f64("duration") {
                    if d > 0.0 {
                        self.duration_sec = d;
                    }
                }
            } else if ev.event_id == MPV_EVENT_END_FILE && self.command_acked && self.active {
                if !ev.data.is_null() {
                    let ef = unsafe { &*(ev.data as *const MpvEventEndFile) };
                    // reason == 0 is MPV_END_FILE_REASON_EOF
                    if ef.reason == 0 {
                        self.track_finished = true;
                        self.playing = false;
                    }
                }
            }
        }
        if self.active && self.command_acked {
            if let Some(t) = self.get_prop_f64("time-pos") {
                self.pos_sec = t;
            }
            if self.last_prop_poll.elapsed() >= Duration::from_millis(150) {
                self.last_prop_poll = Instant::now();
                if let Some(paused) = self.get_prop_flag("pause") {
                    self.playing = !paused;
                }
                if self.duration_sec <= 1.0 {
                    if let Some(d) = self.get_prop_f64("duration") {
                        if d > 0.0 {
                            self.duration_sec = d;
                        }
                    }
                }
            }
        }
    }

    pub fn shutdown(&mut self) {
        self.stop();
        if let Some(api) = self.api.take() {
            if !self.handle.is_null() {
                unsafe { (api.terminate_destroy)(self.handle) };
                self.handle = std::ptr::null_mut();
            }
        }
    }
}

impl Drop for MpvAudioPlayer {
    fn drop(&mut self) {
        self.shutdown();
    }
}
