//! SXDffle iOS 静态库入口（C ABI，供 Swift 调用）。
//!
//! 与 Android GPU 线（sxdffle/src/embed_jni.rs）对齐的最小接口集：
//!   start / stop / resize / touch / scroll / key / set_zoom / status / frame_count /
//!   set_stage_size / set_render_paused / trim_memory / external_call。

mod embed;
mod navigator;
mod trace;
mod ui;

use std::ffi::{c_char, c_void, CStr, CString};

use embed::{EmbedConfig, EmbedSession};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[inline]
unsafe fn session<'a>(handle: *mut c_void) -> Option<&'a EmbedSession> {
    if handle.is_null() {
        None
    } else {
        Some(&*(handle as *const EmbedSession))
    }
}

/// 创建会话并启动渲染线程，立即返回句柄（0 = 失败）。
///
/// `layer` 是 Swift 侧传入的 `CAMetalLayer` 指针（Unmanaged.passUnretained(layer).toOpaque()）；
/// `width`/`height` 是物理像素。
#[no_mangle]
pub unsafe extern "C" fn sxd_embed_start(
    config_json: *const c_char,
    layer: *mut c_void,
    width: u32,
    height: u32,
) -> *mut c_void {
    if config_json.is_null() || layer.is_null() {
        return std::ptr::null_mut();
    }
    let Ok(text) = CStr::from_ptr(config_json).to_str() else {
        return std::ptr::null_mut();
    };
    let config: EmbedConfig = match serde_json::from_str(text) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("SXDffle iOS: 配置 JSON 解析失败: {e}");
            return std::ptr::null_mut();
        }
    };
    trace::install_once(&config.log_path);
    log::info!("SXDffle iOS: sxd_embed_start {}x{}", width, height);
    let session = embed::start(config, layer, width, height);
    Box::into_raw(session) as *mut c_void
}

/// 停止并销毁会话（等待渲染线程退出）。
#[no_mangle]
pub unsafe extern "C" fn sxd_embed_stop(handle: *mut c_void) {
    if !handle.is_null() {
        drop(Box::from_raw(handle as *mut EmbedSession));
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_resize(handle: *mut c_void, width: u32, height: u32) {
    if let Some(s) = session(handle) {
        s.resize(width, height);
    }
}

/// phase: 0=down 1=move 2=up；x/y 为视图物理像素坐标。
#[no_mangle]
pub unsafe extern "C" fn sxd_embed_touch(handle: *mut c_void, phase: u32, x: f32, y: f32) {
    if let Some(s) = session(handle) {
        s.touch(phase as u8, x, y);
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_scroll(handle: *mut c_void, dy: f32) {
    if let Some(s) = session(handle) {
        s.scroll(dy);
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_key(handle: *mut c_void, down: u32, tag: *const c_char) {
    if let (Some(s), false) = (session(handle), tag.is_null()) {
        if let Ok(tag) = CStr::from_ptr(tag).to_str() {
            s.key(down != 0, tag.to_string());
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_set_zoom(handle: *mut c_void, zoom: f32) {
    if let Some(s) = session(handle) {
        s.set_zoom(zoom);
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_set_stage_size(handle: *mut c_void, width: u32, height: u32) {
    if let Some(s) = session(handle) {
        s.set_stage_size(width, height);
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_set_render_paused(handle: *mut c_void, paused: u32) {
    if let Some(s) = session(handle) {
        s.set_render_paused(paused != 0);
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_trim_memory(handle: *mut c_void) {
    if let Some(s) = session(handle) {
        s.trim_memory_now();
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_status(handle: *mut c_void) -> i32 {
    session(handle).map(|s| s.status()).unwrap_or(-1)
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_frame_count(handle: *mut c_void) -> u64 {
    session(handle).map(|s| s.frame_count()).unwrap_or(0)
}

/// 0.1.5：当前内存（RSS 与系统可用），单位 MB；Swift 内存 HUD 每 2 秒调用。
#[no_mangle]
pub unsafe extern "C" fn sxd_embed_memory(rss_mb: *mut u32, avail_mb: *mut u32) -> i32 {
    if !rss_mb.is_null() {
        *rss_mb = embed::mem_rss_mb();
    }
    if !avail_mb.is_null() {
        *avail_mb = embed::mem_avail_mb();
    }
    0
}

/// 网页 JS → SWF ExternalInterface 回调，返回 JSON 字符串（需用 sxd_free_string 释放）。
#[no_mangle]
pub unsafe extern "C" fn sxd_embed_external_call(
    handle: *mut c_void,
    name: *const c_char,
    args_json: *const c_char,
) -> *mut c_char {
    let empty = CString::new("null").unwrap();
    let Some(s) = session(handle) else {
        return empty.into_raw();
    };
    if name.is_null() || args_json.is_null() {
        return empty.into_raw();
    }
    let Ok(name) = CStr::from_ptr(name).to_str() else {
        return empty.into_raw();
    };
    let Ok(args) = CStr::from_ptr(args_json).to_str() else {
        return empty.into_raw();
    };
    let result = s.external_call(name.to_string(), args.to_string());
    match CString::new(result) {
        Ok(c) => c.into_raw(),
        Err(_) => empty.into_raw(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        drop(CString::from_raw(ptr));
    }
}

#[no_mangle]
pub extern "C" fn sxd_build_tag() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr() as *const c_char
}
