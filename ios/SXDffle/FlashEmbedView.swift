import UIKit
import QuartzCore

/// 承载 wgpu(Metal) 渲染的视图：layerClass 换成 CAMetalLayer，直接交给 Rust 引擎。
final class FlashEmbedView: UIView {
    override class var layerClass: AnyClass { CAMetalLayer.self }
    var metalLayer: CAMetalLayer { layer as! CAMetalLayer }

    private let controller = FlashEmbedController()
    private let memLabel = UILabel()
    private var memTimer: Timer?
    private var started = false
    private var params: FlashEmbedParams?
    private var cookie: String = ""

    override init(frame: CGRect) {
        super.init(frame: frame)
        backgroundColor = .black
        isMultipleTouchEnabled = false
        metalLayer.contentsScale = UIScreen.main.scale

        // 0.1.5：内存 HUD（对齐 Android 浏览器底部的 1.4G / 3.6G）
        memLabel.font = .monospacedDigitSystemFont(ofSize: 11, weight: .medium)
        memLabel.textColor = .white
        memLabel.backgroundColor = UIColor(white: 0, alpha: 0.45)
        memLabel.layer.cornerRadius = 5
        memLabel.layer.masksToBounds = true
        memLabel.textAlignment = .center
        memLabel.alpha = 0
        memLabel.translatesAutoresizingMaskIntoConstraints = false
        addSubview(memLabel)
        NSLayoutConstraint.activate([
            memLabel.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 8),
            memLabel.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -8),
            memLabel.widthAnchor.constraint(greaterThanOrEqualToConstant: 170),
        ])
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    func configure(params: FlashEmbedParams, cookie: String) {
        self.params = params
        self.cookie = cookie
    }

    override func didMoveToWindow() {
        super.didMoveToWindow()
        if window != nil { startIfNeeded() }
    }

    private func startIfNeeded() {
        guard !started else { return }
        guard let params = params, window != nil, bounds.width > 1, bounds.height > 1 else { return }
        started = true
        layoutMetalLayer()
        let scale = UIScreen.main.scale
        let w = UInt32(max(1, bounds.width * scale))
        let h = UInt32(max(1, bounds.height * scale))
        NSLog("SXDffle: embed start %ux%u scale=%.1f", w, h, scale)
        controller.start(params: params, cookie: cookie, layer: metalLayer, width: w, height: h, vpScale: scale)
        memTimer?.invalidate()
        memTimer = Timer.scheduledTimer(withTimeInterval: 2.0, repeats: true) { [weak self] _ in
            self?.updateMemoryHud()
        }
        updateMemoryHud()
    }

    private func updateMemoryHud() {
        // 0.1.14：渲染线程 panic/失败后（多数是内存耗尽后 wgpu 报 Buffer invalid），
        // 引擎已隔离、画面不会再动；这里把 HUD 直接换成提示，让人知道点 × 重进而不是干等。
        if controller.status() == 2 {
            memLabel.alpha = 1
            memLabel.text = " 游戏已停止（内存不足）· 点 × 重进 "
            memLabel.backgroundColor = UIColor(red: 0.75, green: 0.1, blue: 0.1, alpha: 0.92)
            return
        }
        var rss: UInt32 = 0
        var avail: UInt32 = 0
        _ = sxd_embed_memory(&rss, &avail)
        guard rss > 0 else { return }
        memLabel.alpha = 1
        memLabel.text = " 内存 \(rss)MB · 可用 \(avail)MB "
        if avail < 100 {
            memLabel.backgroundColor = UIColor(red: 0.75, green: 0.1, blue: 0.1, alpha: 0.75)
        } else if avail < 200 {
            memLabel.backgroundColor = UIColor(red: 0.75, green: 0.45, blue: 0.0, alpha: 0.75)
        } else {
            memLabel.backgroundColor = UIColor(white: 0, alpha: 0.45)
        }
    }

    private func layoutMetalLayer() {
        let scale = UIScreen.main.scale
        metalLayer.contentsScale = scale
        metalLayer.frame = bounds
        metalLayer.drawableSize = CGSize(width: max(1, bounds.width * scale), height: max(1, bounds.height * scale))
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        layoutMetalLayer()
        // 0.1.1：didMoveToWindow 时约束还没走完，bounds 可能是 0；
        // 首次拿到有效尺寸必须在这里补一次启动，否则视图永远停在黑屏。
        startIfNeeded()
        if started {
            let scale = UIScreen.main.scale
            controller.resize(width: UInt32(max(1, bounds.width * scale)), height: UInt32(max(1, bounds.height * scale)))
        }
    }

    private enum TouchPhase: UInt32 { case down = 0, move = 1, up = 2 }

    private func send(_ phase: TouchPhase, _ touch: UITouch) {
        let scale = UIScreen.main.scale
        let p = touch.location(in: self)
        controller.touch(phase: phase.rawValue, x: Float(p.x * scale), y: Float(p.y * scale))
    }

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent?) {
        if let t = touches.first { send(.down, t) }
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
        if let t = touches.first { send(.move, t) }
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
        if let t = touches.first { send(.up, t) }
    }

    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent?) {
        if let t = touches.first { send(.up, t) }
    }

    func pause(_ paused: Bool) { controller.setRenderPaused(paused) }
    func trimMemory() { controller.trimMemory() }

    func shutdown() {
        memTimer?.invalidate()
        memTimer = nil
        controller.stopAsync()
        started = false
    }

    deinit {
        memTimer?.invalidate()
        memTimer = nil
        controller.stopAsync()
    }
}
