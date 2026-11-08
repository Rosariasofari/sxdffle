//! 0.261372：位图纹理复用池的挂载点。
//!
//! `BitmapHandle` 是 `Arc<dyn BitmapHandleImpl>`，而该 trait 只有 `Any + Debug`，
//! **不是 Send/Sync** —— 所以池子不能是全局静态的，只能做在单线程上（thread_local）。
//! 这里只放一个函数指针：wgpu 后端初始化时注册，core 丢弃位图纹理时调用。

use crate::bitmap::BitmapHandle;

type ReturnFn = fn(u32, u32, BitmapHandle);

static RETURN_FN: std::sync::Mutex<Option<ReturnFn>> = std::sync::Mutex::new(None);

pub fn set_return_fn(f: ReturnFn) {
    if let Ok(mut guard) = RETURN_FN.lock() {
        *guard = Some(f);
    }
}

/// 归还一张位图纹理：后端注册了池就进池，否则直接丢弃。
pub fn return_bitmap_handle(width: u32, height: u32, handle: BitmapHandle) {
    let f = RETURN_FN.lock().ok().and_then(|g| *g);
    match f {
        Some(func) => func(width, height, handle),
        None => drop(handle),
    }
}