import UIKit
import QuartzCore

struct FlashEmbedParams {
    var swfUrl: String
    var referer: String
    var flashVars: String
}

/// 与 Rust 静态库（sxdffle-ios）的 C ABI 对接。
final class FlashEmbedController {
    private var handle: UnsafeMutableRawPointer?

    var isRunning: Bool { handle != nil }

    func start(params: FlashEmbedParams, cookie: String, layer: CAMetalLayer, width: UInt32, height: UInt32, vpScale: CGFloat, stageW: UInt32 = 0, stageH: UInt32 = 0) {
        guard handle == nil else { return }
        let fm = FileManager.default
        guard let docs = fm.urls(for: .documentDirectory, in: .userDomainMask).first else { return }
        let storage = docs.appendingPathComponent("storage", isDirectory: true)
        try? fm.createDirectory(at: storage, withIntermediateDirectories: true)
        let logPath = docs.appendingPathComponent("sxdffle.log").path
        let tracePath = docs.appendingPathComponent("avm_trace.txt").path
        let config: [String: Any] = [
            "swf_url": params.swfUrl,
            "referer": params.referer,
            "cookie": cookie,
            "flash_vars": params.flashVars,
            "storage_dir": storage.path,
            "trace_output": tracePath,
            "log_path": logPath,
            "viewport_scale": Double(vpScale),
            "stage_w": Int(stageW),
            "stage_h": Int(stageH),
            "audio": (UserDefaults.standard.object(forKey: "audio_enabled") as? Bool ?? true),
            "external": true,
        ]
        guard let data = try? JSONSerialization.data(withJSONObject: config),
              let json = String(data: data, encoding: .utf8) else { return }
        let layerPtr = Unmanaged.passUnretained(layer).toOpaque()
        handle = json.withCString { cstr in
            sxd_embed_start(cstr, layerPtr, width, height)
        }
        NSLog("SXDffle: embed start handle=%@ size=%ux%u", String(describing: handle), width, height)
    }

    func stop() {
        if let h = handle {
            sxd_embed_stop(h)
            handle = nil
        }
    }

    /// 0.1.18：在后台线程等 Rust 收尾（旧 player 实测要 3.5s），不卡主线程；
    /// 立刻清空 handle 防止重复 stop。Rust 侧 ENGINE_ACTIVE 保证新会话等旧线程退出。
    func stopAsync() {
        guard let h = handle else { return }
        handle = nil
        NSLog("SXDffle: stopAsync 开始")
        DispatchQueue.global(qos: .userInitiated).async {
            sxd_embed_stop(h)
            NSLog("SXDffle: stopAsync 结束")
        }
    }

    func resize(width: UInt32, height: UInt32) {
        if let h = handle { sxd_embed_resize(h, width, height) }
    }

    func touch(phase: UInt32, x: Float, y: Float) {
        if let h = handle { sxd_embed_touch(h, phase, x, y) }
    }

    func setRenderPaused(_ paused: Bool) {
        if let h = handle { sxd_embed_set_render_paused(h, paused ? 1 : 0) }
    }

    func trimMemory() {
        if let h = handle { sxd_embed_trim_memory(h) }
    }

    func status() -> Int32 {
        guard let h = handle else { return -1 }
        return sxd_embed_status(h)
    }

    func frameCount() -> UInt64 {
        guard let h = handle else { return 0 }
        return sxd_embed_frame_count(h)
    }

    func externalCall(name: String, argsJson: String) -> String {
        guard let h = handle else { return "null" }
        return name.withCString { n in
            argsJson.withCString { a in
                guard let res = sxd_embed_external_call(h, n, a) else { return "null" }
                defer { sxd_free_string(res) }
                return String(cString: res)
            }
        }
    }
}
