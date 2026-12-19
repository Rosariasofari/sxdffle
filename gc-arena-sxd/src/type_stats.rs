//! SXDffle 0.1.23：GC 分配按 Rust 类型采样（1/512）——回答「一百多万个 GC 对象都是什么」。
//!
//! 只用 core 原子量与定长静态数组（no_std 可用、不调用分配器）。
//! 记录的是**累计创建**次数与累计 size_of，不是当前存活。
use core::any::type_name;
use core::mem::size_of;
use core::sync::atomic::{AtomicUsize, Ordering};
use alloc::string::String;
use alloc::vec::Vec;

const SLOTS: usize = 256;
const SHIFT: usize = 9; // 1/512

struct Slot {
    name_ptr: AtomicUsize,
    name_len: AtomicUsize,
    count: AtomicUsize,
    bytes: AtomicUsize,
}

static SLOTS_ARR: [Slot; SLOTS] = [const { Slot {
    name_ptr: AtomicUsize::new(0),
    name_len: AtomicUsize::new(0),
    count: AtomicUsize::new(0),
    bytes: AtomicUsize::new(0),
} }; SLOTS];
static COUNTER: AtomicUsize = AtomicUsize::new(0);

#[inline]
pub fn sample<T>() {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    if n & ((1 << SHIFT) - 1) != 0 {
        return;
    }
    let name: &'static str = type_name::<T>();
    let ptr = name.as_ptr() as usize;
    let len = name.len();
    let mut i = (ptr >> 4) & (SLOTS - 1);
    for _ in 0..SLOTS {
        let s = &SLOTS_ARR[i];
        let p = s.name_ptr.load(Ordering::Relaxed);
        if p == 0 {
            if s.name_ptr.compare_exchange(0, ptr, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                s.name_len.store(len, Ordering::Relaxed);
                s.count.fetch_add(1, Ordering::Relaxed);
                s.bytes.fetch_add(size_of::<T>(), Ordering::Relaxed);
                return;
            }
            // 抢输给别的线程 → 重新比较
            let p2 = s.name_ptr.load(Ordering::Relaxed);
            if p2 == ptr && s.name_len.load(Ordering::Relaxed) == len {
                s.count.fetch_add(1, Ordering::Relaxed);
                s.bytes.fetch_add(size_of::<T>(), Ordering::Relaxed);
                return;
            }
        } else if p == ptr && s.name_len.load(Ordering::Relaxed) == len {
            s.count.fetch_add(1, Ordering::Relaxed);
            s.bytes.fetch_add(size_of::<T>(), Ordering::Relaxed);
            return;
        }
        i = (i + 1) & (SLOTS - 1);
    }
}

/// 返回 (类型名, 估算创建次数, 估算累计字节) —— 已乘回采样倍数，按次数降序。
pub fn snapshot_top(n: usize) -> Vec<(String, u64, u64)> {
    let mut v: Vec<(String, u64, u64)> = Vec::new();
    for s in SLOTS_ARR.iter() {
        let p = s.name_ptr.load(Ordering::Relaxed);
        if p == 0 { continue; }
        let len = s.name_len.load(Ordering::Relaxed);
        let c = s.count.load(Ordering::Relaxed) as u64;
        let b = s.bytes.load(Ordering::Relaxed) as u64;
        if c == 0 { continue; }
        let bytes = unsafe { core::slice::from_raw_parts(p as *const u8, len) };
        let name = String::from_utf8_lossy(bytes).into_owned();
        v.push((name, c << SHIFT, b << SHIFT));
    }
    v.sort_by(|a, b| b.1.cmp(&a.1));
    v.truncate(n);
    v
}