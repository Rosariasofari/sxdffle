import UIKit
import QuartzCore

/// 承载 wgpu(Metal) 渲染的视图。
///
/// 0.1.27：移植 Android EmbedFlashView 的「映射层」——
///   · 引擎分辨率（surface 像素尺寸）启动后恒定，不再随容器变化而 resize；
///   · 缩放 / 旋转 / 平移只作用在 CAMetalLayer 的显示变换上（setAffineTransform + position）；
///   · 触摸坐标按同一组变换反算回引擎像素坐标（toSurface）；
///   · 双指捏合缩放、单指拖动平移（画面移动）、长按 450ms 进入游戏拖拽、轻点转发点击、
///     「画面锁定」时所有单指点按直达游戏（不做平移/缩放）。
/// 与 Android 版一致：渲染分辨率（stage_w/stage_h）启动时从 UserDefaults 读取。
final class FlashEmbedView: UIView {
    private let metalLayer = CAMetalLayer()

    private let controller = FlashEmbedController()
    private let memLabel = UILabel()
    private var memTimer: Timer?
    private var started = false
    private var params: FlashEmbedParams?
    private var cookie: String = ""

    // ---- 0.1.27 映射层状态（对齐 Android EmbedFlashView）----
    private static let zoomMin: CGFloat = 0.4
    private static let zoomMax: CGFloat = 4.0
    private static let longPressSeconds: TimeInterval = 0.45
    private static let tapSlop: CGFloat = 18

    private(set) var zoom: CGFloat = 1.0
    private(set) var rotationDeg: CGFloat = 0
    private var panX: CGFloat = 0
    private var panY: CGFloat = 0
    var locked: Bool = false
    private var hasCustomStage = false
    /// 0.1.28：锁定模式只认一根主触摸（Android 只认第一根指）
    private weak var lockedTouch: UITouch?

    /// 引擎视口像素尺寸：启动后不再改变（Android 类注释第 1 条）
    private var surfaceW: CGFloat = 0
    private var surfaceH: CGFloat = 0
    /// 视口像素 / UIKit 点。默认 = UIScreen.main.scale；自定义渲染分辨率时 = 1.0
    private var vpScale: CGFloat = UIScreen.main.scale

    // 手势状态
    private var downPoint: CGPoint = .zero
    private var lastMovePoint: CGPoint = .zero
    private var moved = false
    private var multiTouch = false
    private var gripMode = false
    private var pinchStartDistance: CGFloat = 0
    private var pinchStartZoom: CGFloat = 1
    private var longPressTimer: Timer?

    override init(frame: CGRect) {
        super.init(frame: frame)
        backgroundColor = .black
        clipsToBounds = true   // 0.1.28 S3：缩放后的 sublayer 不溢出 embed 矩形
        isMultipleTouchEnabled = true
        metalLayer.contentsScale = UIScreen.main.scale
        metalLayer.isHidden = true
        layer.addSublayer(metalLayer)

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
        let scale = UIScreen.main.scale
        let sw = UserDefaults.standard.integer(forKey: "stage_w")
        let sh = UserDefaults.standard.integer(forKey: "stage_h")
        if sw > 0 && sh > 0 {
            hasCustomStage = true
            // 0.1.27：自定义渲染分辨率 —— 物理（像素）尺寸 = 目标分辨率，vpScale = 1.0（NoScale）。
            // 引擎的 Stage.stageWidth 就是 sw；显示时再由 applyTransform 等比缩进容器。
            surfaceW = CGFloat(sw)
            surfaceH = CGFloat(sh)
            vpScale = 1.0
        } else {
            vpScale = scale
            surfaceW = max(1, bounds.width * scale)
            surfaceH = max(1, bounds.height * scale)
        }
        let pts = surfacePointSize()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        metalLayer.contentsScale = vpScale
        metalLayer.bounds = CGRect(origin: .zero, size: pts)
        metalLayer.position = CGPoint(x: bounds.midX, y: bounds.midY)
        metalLayer.drawableSize = CGSize(width: surfaceW, height: surfaceH)
        metalLayer.isHidden = false
        CATransaction.commit()
        applyTransform()
        NSLog("SXDffle: embed start %ux%u vpScale=%.1f pts=%.0fx%.0f stage=%dx%d",
              UInt32(surfaceW), UInt32(surfaceH), vpScale, pts.width, pts.height, sw, sh)
        controller.start(params: params, cookie: cookie, layer: metalLayer,
                         width: UInt32(surfaceW), height: UInt32(surfaceH), vpScale: vpScale,
                         stageW: UInt32(max(0, sw)), stageH: UInt32(max(0, sh)))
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

    // MARK: - 0.1.27 显示变换（映射层）

    private func surfacePointSize() -> CGSize {
        if vpScale <= 0 { return .zero }
        return CGSize(width: surfaceW / vpScale, height: surfaceH / vpScale)
    }

    private func cosDeg(_ deg: CGFloat) -> CGFloat { return CGFloat(cos(Double(deg) * .pi / 180)) }
    private func sinDeg(_ deg: CGFloat) -> CGFloat { return CGFloat(sin(Double(deg) * .pi / 180)) }

    /// 当前应使用的显示缩放（含 base 适配与用户 zoom）。
    /// 横屏（容器宽 > 高）铺满、竖屏完整（对齐 Android displayScale）。
    private func displayScale() -> CGFloat {
        let cw = bounds.width, ch = bounds.height
        if cw <= 0 || ch <= 0 { return 1 }
        let pts = surfacePointSize()
        let rad = Double(rotationDeg) * .pi / 180
        let c = CGFloat(abs(cos(rad))), s = CGFloat(abs(sin(rad)))
        let boxW = pts.width * c + pts.height * s
        let boxH = pts.width * s + pts.height * c
        if boxW <= 0 || boxH <= 0 { return 1 }
        // 0.1.28（审阅 B4b）：自动分辨率下设备旋转会改容器朝向、但 surface 方向没变（引擎分辨率恒定）。
        // 只有表面与容器同为横向（或自定义 stage）才铺满，否则完整显示，避免旋屏后放大 2.17× 裁掉大半。
        let fill = cw > ch && (hasCustomStage || pts.width > pts.height)
        let base = fill ? max(cw / boxW, ch / boxH) : min(cw / boxW, ch / boxH)
        return base * zoom
    }

    private func applyTransform() {
        guard surfaceW > 0, surfaceH > 0 else { return }
        let cw = bounds.width, ch = bounds.height
        if cw <= 0 || ch <= 0 { return }
        let scale = displayScale()
        let pts = surfacePointSize()
        let rad0 = Double(rotationDeg) * .pi / 180
        let c0 = CGFloat(abs(cos(rad0))), s0 = CGFloat(abs(sin(rad0)))
        // 0.1.28（审阅 S2）：用旋转后的包围盒钳 pan（Android 公式在 90/270° 时算错）
        let shownW = (pts.width * c0 + pts.height * s0) * scale
        let shownH = (pts.width * s0 + pts.height * c0) * scale
        let maxX = max(0, (shownW - cw) / 2) + cw * 0.25
        let maxY = max(0, (shownH - ch) / 2) + ch * 0.25
        panX = min(max(panX, -maxX), maxX)
        panY = min(max(panY, -maxY), maxY)
        let rad = CGFloat(Double(rotationDeg) * .pi / 180)
        CATransaction.begin()
        CATransaction.setDisableActions(true)   // 0.1.28 B3：独立 CAMetalLayer 默认有 0.25s 隐式动画 → 跟手迟滞 & 点不准
        metalLayer.setAffineTransform(CGAffineTransform(rotationAngle: rad).scaledBy(x: scale, y: scale))
        metalLayer.position = CGPoint(x: bounds.midX + panX, y: bounds.midY + panY)
        CATransaction.commit()
    }

    /// 容器坐标（UIKit 点）→ 引擎视口像素坐标。顺序与 applyTransform 相反。
    private func toSurface(_ p: CGPoint) -> CGPoint {
        guard surfaceW > 0, surfaceH > 0 else { return p }
        let cw = bounds.width, ch = bounds.height
        let pts = surfacePointSize()
        let scale = displayScale()
        if scale <= 0 { return p }
        let dx = p.x - cw / 2 - panX
        let dy = p.y - ch / 2 - panY
        let ir = Double(-rotationDeg) * .pi / 180
        let ic = CGFloat(cos(ir)), isin = CGFloat(sin(ir))
        let rx = dx * ic - dy * isin
        let ry = dx * isin + dy * ic
        let sx = rx / scale + pts.width / 2
        let sy = ry / scale + pts.height / 2
        return CGPoint(x: sx * vpScale, y: sy * vpScale)
    }

    func zoomIn() { setZoom(zoom * 1.25) }
    func zoomOut() { setZoom(zoom / 1.25) }

    private func setZoom(_ z: CGFloat) {
        let nz = min(max(z, FlashEmbedView.zoomMin), FlashEmbedView.zoomMax)
        if abs(nz - zoom) < 0.005 { return }
        zoom = nz
        applyTransform()
    }

    /// 旋转 90° 并清零平移（Android rotate）。
    func rotate90() {
        rotationDeg = (rotationDeg + 90).truncatingRemainder(dividingBy: 360)
        panX = 0
        panY = 0
        applyTransform()
    }

    /// 复位缩放与平移（旋转保持不变）。
    func resetTransform() {
        zoom = 1.0
        panX = 0
        panY = 0
        applyTransform()
    }

    func toggleLock() { locked.toggle() }

    func describeTransform() -> String {
        var parts: [String] = ["缩放 \(Int((zoom * 100).rounded()))%"]
        if rotationDeg != 0 { parts.append("旋转 \(Int(rotationDeg))°") }
        if abs(panX) > 1 || abs(panY) > 1 { parts.append("已平移") }
        if locked { parts.append("已锁定") }
        return parts.joined(separator: " / ")
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        // 0.1.1：didMoveToWindow 时约束还没走完，bounds 可能是 0；
        // 首次拿到有效尺寸必须在这里补一次启动，否则视图永远停在黑屏。
        startIfNeeded()
        // 0.1.27：不再随容器 resize 引擎（引擎分辨率恒定，Android 约束第 1/2 条）。
        if started { applyTransform() }
    }

    // MARK: - 触摸（0.1.27：手势与坐标映射移植自 Android EmbedFlashView）

    private enum TouchPhase: UInt32 { case down = 0, move = 1, up = 2 }

    private func sendTouch(_ phase: TouchPhase, _ p: CGPoint) {
        let s = toSurface(p)
        controller.touch(phase: phase.rawValue, x: Float(s.x), y: Float(s.y))
    }

    private func activeTouches(_ event: UIEvent?) -> [UITouch] {
        return (event?.allTouches ?? []).filter { $0.phase != .ended && $0.phase != .cancelled }
    }

    private func cancelLongPress() {
        longPressTimer?.invalidate()
        longPressTimer = nil
    }

    private func scheduleLongPress() {
        cancelLongPress()
        longPressTimer = Timer.scheduledTimer(withTimeInterval: FlashEmbedView.longPressSeconds, repeats: false) { [weak self] _ in
            guard let self = self, self.started, !self.locked, !self.multiTouch, !self.moved else { return }
            self.gripMode = true
            self.sendTouch(.down, self.downPoint)
            NSLog("SXDffle: 长按 → 进入游戏拖拽模式")
        }
    }

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent?) {
        guard started else { return }
        if locked {
            guard lockedTouch == nil, let t = touches.first else { return }
            lockedTouch = t
            sendTouch(.down, t.location(in: self))
            return
        }
        let active = activeTouches(event)
        if touches.count == 1 && active.count <= 1 {
            // 单指落下：先不转发；等确认是点击 / 拖拽 / 长按拖拽
            let p = touches.first!.location(in: self)
            downPoint = p
            lastMovePoint = p
            moved = false
            multiTouch = false
            gripMode = false
            scheduleLongPress()
        } else if !multiTouch {
            // 第二指落下 → 本次手势彻底转为画面操作（缩放），不再影响游戏
            multiTouch = true
            moved = true
            cancelLongPress()
            let ps = active.prefix(2).map { $0.location(in: self) }
            if ps.count == 2 {
                pinchStartDistance = CGFloat(hypot(Double(ps[0].x - ps[1].x), Double(ps[0].y - ps[1].y)))
                pinchStartZoom = zoom
            }
            if gripMode {
                sendTouch(.up, downPoint)
                gripMode = false
            }
        }
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
        guard started else { return }
        guard let t = touches.first else { return }
        let p = t.location(in: self)
        if locked {
            guard let lt = lockedTouch, touches.contains(lt) else { return }
            sendTouch(.move, lt.location(in: self))
            return
        }
        let active = activeTouches(event)
        if multiTouch {
            if active.count >= 2 {
                let ps = active.prefix(2).map { $0.location(in: self) }
                if ps.count == 2 {
                    let d = CGFloat(hypot(Double(ps[0].x - ps[1].x), Double(ps[0].y - ps[1].y)))
                    // 0.1.28 S1：捏合中抬起一指后再放回 → 重新锚定，否则直到全抬都不能再缩放
                    if pinchStartDistance <= 0 { pinchStartDistance = d; pinchStartZoom = zoom }
                    else if d > 0 { setZoom(pinchStartZoom * d / pinchStartDistance) }
                }
            }
            return
        }
        if gripMode {
            lastMovePoint = p
            sendTouch(.move, p)
            return
        }
        // 普通拖动 → 平移画面
        if CGFloat(hypot(Double(p.x - downPoint.x), Double(p.y - downPoint.y))) > FlashEmbedView.tapSlop {
            moved = true
            cancelLongPress()
        }
        panX += p.x - lastMovePoint.x
        panY += p.y - lastMovePoint.y
        lastMovePoint = p
        applyTransform()
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
        guard started else { return }
        if locked {
            guard let t = lockedTouch, touches.contains(t) else { return }
            sendTouch(.up, t.location(in: self))
            lockedTouch = nil
            return
        }
        let active = activeTouches(event)
        if !active.isEmpty {
            // 还有手指在屏上（捏合结束了一根）→ 只清 pinch 起点
            pinchStartDistance = 0
            return
        }
        cancelLongPress()
        pinchStartDistance = 0
        if gripMode {
            if let t = touches.first { sendTouch(.up, t.location(in: self)) }
        } else if !multiTouch && !moved {
            // 短按未移动 → 点击：补发一对按下/抬起
            sendTouch(.down, downPoint)
            sendTouch(.up, downPoint)
        }
        gripMode = false
        moved = false
        multiTouch = false
    }

    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent?) {
        guard started else { return }
        if locked {
            if let t = lockedTouch, touches.contains(t) { sendTouch(.up, t.location(in: self)) }
            lockedTouch = nil
            return
        }
        cancelLongPress()
        pinchStartDistance = 0
        if gripMode, let t = touches.first { sendTouch(.up, t.location(in: self)) }
        gripMode = false
        moved = false
        multiTouch = false
    }

    func pause(_ paused: Bool) { controller.setRenderPaused(paused) }
    func trimMemory() { controller.trimMemory() }

    func shutdown() {
        cancelLongPress()
        memTimer?.invalidate()
        memTimer = nil
        controller.stopAsync()
        started = false
    }

    deinit {
        cancelLongPress()
        memTimer?.invalidate()
        memTimer = nil
        controller.stopAsync()
    }
}
