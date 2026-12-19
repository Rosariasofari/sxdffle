//! SXDffle iOS 日志模块：stderr（Xcode 控制台）+ 应用内文件双写。

use ruffle_core::backend::log::LogBackend;
use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{LineWriter, Write};
use std::path::Path;
use std::sync::Mutex;

static LOG_FILE: Mutex<Option<File>> = Mutex::new(None);

fn wall_clock_hms() -> String {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let secs = now_ms / 1000;
    #[cfg(unix)]
    {
        let t = secs as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
        if ok {
            return format!("{:02}:{:02}:{:02}.{:03}", tm.tm_hour, tm.tm_min, tm.tm_sec, now_ms % 1000);
        }
    }
    let day = secs.rem_euclid(86400);
    format!("{:02}:{:02}:{:02}.{:03}", day / 3600, (day / 60) % 60, day % 60, now_ms % 1000)
}

struct IosLogger;

impl log::Log for IosLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!(
            "{} {:<5} [{}] {}\n",
            wall_clock_hms(),
            record.level(),
            record.target(),
            record.args()
        );
        // Xcode 控制台
        let _ = std::io::stderr().write_all(line.as_bytes());
        // 应用内文件（Documents/sxdffle.log，可由 iOS 文件 App 或导出功能取走）
        if let Ok(mut guard) = LOG_FILE.lock() {
            if let Some(file) = guard.as_mut() {
                let _ = file.write_all(line.as_bytes());
            }
        }
    }

    fn flush(&self) {
        if let Ok(mut guard) = LOG_FILE.lock() {
            if let Some(file) = guard.as_mut() {
                let _ = file.flush();
            }
        }
    }
}

/// 0.1.15：把 C/标准库 stderr 也落到文件。
///
/// Rust 的「memory allocation of N bytes failed」（OOM abort）和 wgpu/C 侧的报错只写 stderr，
/// 不会经过我们的 logger —— 0.1.14 的 SIGABRT 就没有任何日志线索。这里 dup2 到
/// Documents/sxdffle_stderr.log，下次 OOM/abort 能知道失败的是多大一次分配。
#[cfg(unix)]
fn redirect_stderr(log_path: &Path) {
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let err_path = log_path.with_file_name("sxdffle_stderr.log");
    if let Ok(f) = OpenOptions::new().create(true).append(true).open(&err_path) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::dup2(f.as_raw_fd(), 2);
        }
        std::mem::forget(f);
    }
}

#[cfg(not(unix))]
fn redirect_stderr(_log_path: &Path) {}

/// 安装全局 logger（必须最先调用）。
pub fn init_logger(log_path: &Path) {
    redirect_stderr(log_path);
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match OpenOptions::new().create(true).append(true).open(log_path) {
        Ok(file) => {
            if let Ok(mut guard) = LOG_FILE.lock() {
                *guard = Some(file);
            }
        }
        Err(e) => {
            eprintln!("SXDffle: 无法打开日志文件 {}: {e}", log_path.display());
        }
    }
    if log::set_boxed_logger(Box::new(IosLogger)).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
}

/// 捕获 panic：写日志而不是让 App 直接闪退（引擎内部 unwrap 不应带走整个 App）。
pub fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "?".to_string());
        let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic".to_string()
        };
        log::error!("SXDffle PANIC at {}: {}", loc, msg);
        if std::thread::current().name().map(|n| n.contains("sxdffle-embed")).unwrap_or(false) {
            // 内嵌渲染线程的 panic 由线程内的 catch_unwind 处理，不打印回溯刷屏
            return;
        }
        default(info);
    }));
}

// ======================= AS3 trace 后端 =======================

pub struct FileLogBackend {
    writer: Option<RefCell<LineWriter<File>>>,
}

impl FileLogBackend {
    pub fn new(path: Option<&Path>) -> Self {
        Self {
            writer: path
                .map(|path| File::create(path).unwrap())
                .map(LineWriter::new)
                .map(RefCell::new),
        }
    }
}

impl LogBackend for FileLogBackend {
    fn avm_trace(&self, message: &str) {
        log::info!("avm_trace: {message}");
        if let Some(writer) = &self.writer {
            writer.borrow_mut().write_all(message.as_bytes()).unwrap();
            writer.borrow_mut().write_all(b"\n").unwrap();
        }
    }

    fn avm_warning(&self, message: &str) {
        log::info!("avm_warning: {message}");
        if let Some(writer) = &self.writer {
            writer.borrow_mut().write_all(message.as_bytes()).unwrap();
            writer.borrow_mut().write_all(b"\n").unwrap();
        }
    }
}

/// 每个进程只安装一次 logger + panic hook。
pub fn install_once(log_path: &str) {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let path = if log_path.is_empty() {
            std::path::PathBuf::from("/tmp/sxdffle-ios.log")
        } else {
            std::path::PathBuf::from(log_path)
        };
        init_logger(&path);
        install_panic_hook();
    });
}
