import UIKit
import WebKit

final class BrowserViewController: UIViewController, WKNavigationDelegate, WKUIDelegate, WKScriptMessageHandler {

    private var webView: WKWebView!
    private let chrome = UIView()
    private let toolbar = UIView()
    private let urlField = UITextField()
    private let progressView = UIProgressView(progressViewStyle: .bar)
    private let revealStrip = UIButton(type: .custom)
    private var chromeHeight: NSLayoutConstraint?
    private let defaultURL = "http://s1520.sxd.zhizhuyx.3fangyuan.com/"

    private var toolbarVisible = true
    private var hideTimer: Timer?
    private var embedView: FlashEmbedView?
    private var lastMemoryWarning = Date.distantPast
    private var embedCloseButton: UIButton?
    private var embedMapButton: UIButton?   // 0.1.27 映射菜单
    private var progressObservation: NSKeyValueObservation?
    private var embedCSSRect: CGRect?
    private var cssViewportWidth: CGFloat = 980
    private var embedFullscreen = true
    // 0.1.16：进内嵌时把网页卸掉（about:blank）释放 WebKit 内存；关闭时再载回。
    private var savedPageURL: URL?
    private var webPageBlanked = false
    private var suppressAutoOpenUntil = Date.distantPast

    // 设置（UserDefaults，默认值与 Android 端一致）
    private var autoHideToolbar: Bool {
        return (UserDefaults.standard.object(forKey: "auto_hide_toolbar") as? Bool ?? true)
    }
    private var immersiveMode: Bool {
        return UserDefaults.standard.bool(forKey: "immersive_mode")
    }

    override var prefersStatusBarHidden: Bool { return immersiveMode }

    // MARK: - Lifecycle

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .systemBackground
        setupWebView()
        setupChrome()
        addObservers()
        loadInitialURL()
    }

    deinit {
        NotificationCenter.default.removeObserver(self)
        progressObservation?.invalidate()
        hideTimer?.invalidate()
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        applyEmbedFrame()
    }

    // MARK: - WebView

    private func setupWebView() {
        let config = WKWebViewConfiguration()
        config.allowsInlineMediaPlayback = true
        config.mediaTypesRequiringUserActionForPlayback = []
        let ucc = config.userContentController
        ucc.add(self, name: "sxdffle")
        ucc.addUserScript(WKUserScript(source: Self.bridgeScript(), injectionTime: .atDocumentStart, forMainFrameOnly: false))
        if let spoof = Self.loadResource("sxdffle_flash_spoof") {
            ucc.addUserScript(WKUserScript(source: spoof, injectionTime: .atDocumentStart, forMainFrameOnly: false))
        }
        if let inject = Self.loadResource("sxdffle_inject") {
            ucc.addUserScript(WKUserScript(source: inject, injectionTime: .atDocumentEnd, forMainFrameOnly: false))
        }

        webView = WKWebView(frame: .zero, configuration: config)
        webView.translatesAutoresizingMaskIntoConstraints = false
        webView.navigationDelegate = self
        webView.uiDelegate = self
        webView.allowsBackForwardNavigationGestures = true
        view.addSubview(webView)
    }

    private func setupChrome() {
        chrome.translatesAutoresizingMaskIntoConstraints = false
        chrome.backgroundColor = .secondarySystemBackground
        chrome.clipsToBounds = true
        view.addSubview(chrome)

        toolbar.translatesAutoresizingMaskIntoConstraints = false
        chrome.addSubview(toolbar)

        let back = UIButton(type: .system)
        back.setTitle("◀", for: .normal)
        back.titleLabel?.font = .systemFont(ofSize: 18)
        back.addTarget(self, action: #selector(goBack), for: .touchUpInside)

        let forward = UIButton(type: .system)
        forward.setTitle("▶", for: .normal)
        forward.titleLabel?.font = .systemFont(ofSize: 18)
        forward.addTarget(self, action: #selector(goForward), for: .touchUpInside)

        let reload = UIButton(type: .system)
        reload.setTitle("⟳", for: .normal)
        reload.titleLabel?.font = .systemFont(ofSize: 20)
        reload.addTarget(self, action: #selector(reloadPage), for: .touchUpInside)

        urlField.translatesAutoresizingMaskIntoConstraints = false
        urlField.borderStyle = .roundedRect
        urlField.keyboardType = .URL
        urlField.autocapitalizationType = .none
        urlField.autocorrectionType = .no
        urlField.returnKeyType = .go
        urlField.delegate = self
        urlField.placeholder = "输入网址"

        let go = UIButton(type: .system)
        go.setTitle("前往", for: .normal)
        go.addTarget(self, action: #selector(goPressed), for: .touchUpInside)

        let settings = UIButton(type: .system)
        settings.setTitle("⚙", for: .normal)
        settings.titleLabel?.font = .systemFont(ofSize: 20)
        settings.addTarget(self, action: #selector(openSettings), for: .touchUpInside)

        let stack = UIStackView(arrangedSubviews: [back, forward, reload, urlField, go, settings])
        stack.axis = .horizontal
        stack.spacing = 6
        stack.alignment = .center
        stack.translatesAutoresizingMaskIntoConstraints = false
        toolbar.addSubview(stack)

        progressView.translatesAutoresizingMaskIntoConstraints = false
        chrome.addSubview(progressView)

        revealStrip.translatesAutoresizingMaskIntoConstraints = false
        revealStrip.backgroundColor = .clear
        revealStrip.addTarget(self, action: #selector(showChromeTapped), for: .touchUpInside)
        view.addSubview(revealStrip)
        revealStrip.isHidden = true

        let ch = chrome.heightAnchor.constraint(equalToConstant: 46)
        chromeHeight = ch
        let guide = view.safeAreaLayoutGuide
        NSLayoutConstraint.activate([
            chrome.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            chrome.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            chrome.topAnchor.constraint(equalTo: guide.topAnchor),
            ch,
            toolbar.leadingAnchor.constraint(equalTo: chrome.leadingAnchor),
            toolbar.trailingAnchor.constraint(equalTo: chrome.trailingAnchor),
            toolbar.topAnchor.constraint(equalTo: chrome.topAnchor),
            toolbar.heightAnchor.constraint(equalToConstant: 44),
            stack.leadingAnchor.constraint(equalTo: toolbar.leadingAnchor, constant: 6),
            stack.trailingAnchor.constraint(equalTo: toolbar.trailingAnchor, constant: -6),
            stack.centerYAnchor.constraint(equalTo: toolbar.centerYAnchor),
            urlField.widthAnchor.constraint(greaterThanOrEqualToConstant: 160),
            progressView.leadingAnchor.constraint(equalTo: chrome.leadingAnchor),
            progressView.trailingAnchor.constraint(equalTo: chrome.trailingAnchor),
            progressView.topAnchor.constraint(equalTo: toolbar.bottomAnchor),
            progressView.heightAnchor.constraint(equalToConstant: 2),
            webView.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            webView.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            webView.topAnchor.constraint(equalTo: chrome.bottomAnchor),
            webView.bottomAnchor.constraint(equalTo: view.bottomAnchor),
            revealStrip.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            revealStrip.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            revealStrip.topAnchor.constraint(equalTo: guide.topAnchor),
            revealStrip.heightAnchor.constraint(equalToConstant: 28),
        ])

        progressObservation = webView.observe(\.estimatedProgress, options: [.new]) { [weak self] wv, _ in
            DispatchQueue.main.async {
                guard let self = self else { return }
                self.progressView.progress = Float(wv.estimatedProgress)
                self.progressView.isHidden = wv.estimatedProgress >= 1.0
            }
        }
        scheduleHide()
    }

    // MARK: - 顶栏显隐（对齐 Android：3 秒自动收起 / 顶部下拉唤出）

    private func showChrome(animated: Bool) {
        guard !toolbarVisible else { scheduleHide(); return }
        toolbarVisible = true
        chrome.alpha = 1
        chromeHeight?.constant = 46
        revealStrip.isHidden = true
        if animated {
            UIView.animate(withDuration: 0.2) { self.view.layoutIfNeeded() }
        } else {
            view.layoutIfNeeded()
        }
        scheduleHide()
    }

    private func hideChrome(animated: Bool) {
        guard toolbarVisible, embedView == nil else { return }
        toolbarVisible = false
        urlField.resignFirstResponder()
        chromeHeight?.constant = 0
        revealStrip.isHidden = false
        view.bringSubviewToFront(revealStrip)
        if animated {
            UIView.animate(withDuration: 0.25, animations: {
                self.view.layoutIfNeeded()
            }, completion: { _ in
                if !self.toolbarVisible { self.chrome.alpha = 0 }
            })
        } else {
            view.layoutIfNeeded()
            chrome.alpha = 0
        }
    }

    private func scheduleHide() {
        hideTimer?.invalidate()
        guard autoHideToolbar, embedView == nil, toolbarVisible else { return }
        hideTimer = Timer.scheduledTimer(withTimeInterval: 3.0, repeats: false) { [weak self] _ in
            self?.hideChrome(animated: true)
        }
    }

    private func cancelHide() {
        hideTimer?.invalidate()
        hideTimer = nil
    }

    @objc private func showChromeTapped() {
        showChrome(animated: true)
    }

    // MARK: - 设置

    @objc private func openSettings() {
        let vc = SettingsViewController(onPCChange: { [weak self] _ in
            self?.reloadPage()
        }, onReload: { [weak self] in
            self?.reloadPage()
        })
        let nav = UINavigationController(rootViewController: vc)
        nav.modalPresentationStyle = .formSheet
        present(nav, animated: true)
    }

    @objc private func settingsChanged() {
        if autoHideToolbar { scheduleHide() } else { cancelHide(); showChrome(animated: false) }
        setNeedsStatusBarAppearanceUpdate()
    }

    // MARK: - 资源

    private static func loadResource(_ name: String) -> String? {
        guard let url = Bundle.main.url(forResource: name, withExtension: "js"),
              let text = try? String(contentsOf: url, encoding: .utf8) else { return nil }
        return text
    }

    private static func bridgeScript() -> String {
        return #"""
(function () {
    function send(type, payload) {
        try {
            var msg = { type: type };
            for (var k in payload) { msg[k] = payload[k]; }
            window.webkit.messageHandlers.sxdffle.postMessage(JSON.stringify(msg));
        } catch (e) { }
    }
    window.SxdffleBridge = {
        report: function (u, p, n) { send("report", { url: String(u || ""), page: String(p || ""), count: Number(n) || 0 }); },
        open: function (u, p, x, y, fv) { send("open", { url: String(u || ""), page: String(p || ""), x: Number(x) || 0, y: Number(y) || 0, flashVars: String(fv || "") }); },
        openEmbed: function (u, p, x, y, w, h, fv, inFrame, auto) { send("openEmbed", { url: String(u || ""), page: String(p || ""), x: Number(x) || 0, y: Number(y) || 0, w: Number(w) || 0, h: Number(h) || 0, flashVars: String(fv || ""), inFrame: Number(inFrame) || 0, auto: auto ? 1 : 0 }); },
        embedRect: function (x, y, w, h) { send("embedRect", { x: Number(x) || 0, y: Number(y) || 0, w: Number(w) || 0, h: Number(h) || 0 }); },
        externalCall: function (name, args) { return ""; },
        promoteEntry: function (u, reason) { send("promoteEntry", { url: String(u || ""), reason: String(reason || "") }); },
        debug: function (m) { send("debug", { msg: String(m || "") }); }
    };
})();
"""#
    }

    // MARK: - 地址栏

    private func loadInitialURL() {
        let last = UserDefaults.standard.string(forKey: "last_url")
        let start = (last?.isEmpty == false) ? last! : defaultURL
        loadURL(start)
    }

    private func loadURL(_ text: String) {
        var s = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if s.isEmpty { return }
        if !s.contains("://") { s = "http://" + s }
        guard let url = URL(string: s) else { return }
        webView.load(URLRequest(url: url))
    }

    @objc private func goPressed() {
        urlField.resignFirstResponder()
        loadURL(urlField.text ?? "")
    }

    @objc private func goBack() {
        if webView.canGoBack { webView.goBack() }
    }

    @objc private func goForward() {
        if webView.canGoForward { webView.goForward() }
    }

    @objc private func reloadPage() {
        webView.reload()
    }

    // MARK: - WKNavigationDelegate

    func webView(_ webView: WKWebView, decidePolicyFor navigationAction: WKNavigationAction, preferences: WKWebpagePreferences, decisionHandler: @escaping (WKNavigationActionPolicy, WKWebpagePreferences) -> Void) {
        preferences.preferredContentMode = UserDefaults.standard.bool(forKey: "desktop_mode") ? .desktop : .mobile
        decisionHandler(.allow, preferences)
    }

    func webView(_ webView: WKWebView, didStartProvisionalNavigation navigation: WKNavigation!) {
        progressView.isHidden = false
    }

    func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
        if let url = webView.url {
            urlField.text = url.absoluteString
            UserDefaults.standard.set(url.absoluteString, forKey: "last_url")
        }
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        scheduleHide()
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        progressView.isHidden = true
        NSLog("SXDffle: 页面加载失败 %@", error.localizedDescription)
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        progressView.isHidden = true
        NSLog("SXDffle: 页面加载失败 %@", error.localizedDescription)
    }

    // MARK: - WKUIDelegate

    func webView(_ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration, for navigationAction: WKNavigationAction, windowFeatures: WKWindowFeatures) -> WKWebView? {
        if navigationAction.targetFrame == nil, let url = navigationAction.request.url {
            webView.load(URLRequest(url: url))
        }
        return nil
    }

    // MARK: - JS 桥

    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
        guard message.name == "sxdffle" else { return }
        var dict: [String: Any] = [:]
        if let s = message.body as? String, let data = s.data(using: .utf8),
           let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
            dict = obj
        } else if let obj = message.body as? [String: Any] {
            dict = obj
        }
        guard let type = dict["type"] as? String else { return }
        switch type {
        case "debug":
            NSLog("SXDffle [JS] %@", dict["msg"] as? String ?? "")
        case "promoteEntry":
            if let u = dict["url"] as? String { loadURL(u) }
        case "embedRect":
            let x = CGFloat((dict["x"] as? NSNumber)?.doubleValue ?? 0)
            let y = CGFloat((dict["y"] as? NSNumber)?.doubleValue ?? 0)
            let w = CGFloat((dict["w"] as? NSNumber)?.doubleValue ?? 0)
            let h = CGFloat((dict["h"] as? NSNumber)?.doubleValue ?? 0)
            if embedView != nil, !embedFullscreen, w > 1, h > 1 {
                embedCSSRect = CGRect(x: x, y: y, width: w, height: h)
                applyEmbedFrame()
            }
        case "openEmbed", "open":
            let autoOpen = ((dict["auto"] as? NSNumber)?.intValue ?? 0) != 0
            if autoOpen && Date() < suppressAutoOpenUntil { return }
            let swf = dict["url"] as? String ?? ""
            let page = dict["page"] as? String ?? (webView.url?.absoluteString ?? "")
            let fv = dict["flashVars"] as? String ?? ""
            let x = CGFloat((dict["x"] as? NSNumber)?.doubleValue ?? 0)
            let y = CGFloat((dict["y"] as? NSNumber)?.doubleValue ?? 0)
            let w = CGFloat((dict["w"] as? NSNumber)?.doubleValue ?? 0)
            let h = CGFloat((dict["h"] as? NSNumber)?.doubleValue ?? 0)
            let inFrame = ((dict["inFrame"] as? NSNumber)?.intValue ?? 0) != 0
            openEmbed(swfUrl: swf, referer: page, flashVars: fv, x: x, y: y, w: w, h: h, inFrame: inFrame)
        default:
            break
        }
    }

    // MARK: - 内嵌 Flash

    private func openEmbed(swfUrl: String, referer: String, flashVars: String, x: CGFloat, y: CGFloat, w: CGFloat, h: CGFloat, inFrame: Bool) {
        NSLog("SXDffle: openEmbed url=%@ rect=%.0f,%.0f %.0fx%.0f inFrame=%d", swfUrl, x, y, w, h, inFrame ? 1 : 0)
        guard !swfUrl.isEmpty, embedView == nil else { return }
        webView.evaluateJavaScript("window.innerWidth") { [weak self] result, _ in
            let cssWidth = CGFloat((result as? NSNumber)?.doubleValue ?? 980.0)
            WKWebsiteDataStore.default().httpCookieStore.getAllCookies { cookies in
                let cookie = cookies.map { "\($0.name)=\($0.value)" }.joined(separator: "; ")
                DispatchQueue.main.async {
                    let full = inFrame || w < 1 || h < 1
                    let rect = full ? nil : CGRect(x: x, y: y, width: w, height: h)
                    self?.presentEmbed(swfUrl: swfUrl, referer: referer, flashVars: flashVars, cookie: cookie, cssRect: rect, cssWidth: max(1, cssWidth))
                }
            }
        }
    }

    private func presentEmbed(swfUrl: String, referer: String, flashVars: String, cookie: String, cssRect: CGRect?, cssWidth: CGFloat) {
        guard embedView == nil else { return }
        NSLog("SXDffle: presentEmbed cookie=%ld rect=%@", cookie.count, cssRect == nil ? "fullscreen" : "rect")
        if let rect = cssRect {
            embedFullscreen = false
            embedCSSRect = rect
            cssViewportWidth = cssWidth
        } else {
            embedFullscreen = true
            embedCSSRect = nil
        }

        cancelHide()
        saveAndBlankWebPage()
        let embed = FlashEmbedView(frame: .zero)
        embed.configure(params: FlashEmbedParams(swfUrl: swfUrl, referer: referer, flashVars: flashVars), cookie: cookie)
        view.addSubview(embed)
        if embedFullscreen {
            embed.translatesAutoresizingMaskIntoConstraints = false
            NSLayoutConstraint.activate([
                embed.leadingAnchor.constraint(equalTo: view.leadingAnchor),
                embed.trailingAnchor.constraint(equalTo: view.trailingAnchor),
                embed.topAnchor.constraint(equalTo: view.topAnchor),
                embed.bottomAnchor.constraint(equalTo: view.bottomAnchor),
            ])
        } else {
            embed.translatesAutoresizingMaskIntoConstraints = true
        }

        let close = UIButton(type: .system)
        close.setTitle("返回网页", for: .normal)
        close.setTitleColor(.white, for: .normal)
        close.titleLabel?.font = .systemFont(ofSize: 14, weight: .semibold)
        close.backgroundColor = UIColor(white: 0.0, alpha: 0.55)
        close.layer.cornerRadius = 8
        close.contentEdgeInsets = UIEdgeInsets(top: 8, left: 14, bottom: 8, right: 14)
        close.addTarget(self, action: #selector(closeEmbed), for: .touchUpInside)
        view.addSubview(close)

        // 0.1.27：画面映射菜单（放大/缩小/旋转/复位/画面锁定/渲染分辨率）
        let map = UIButton(type: .system)
        map.setTitle("映射 ⚙", for: .normal)
        map.setTitleColor(.white, for: .normal)
        map.titleLabel?.font = .systemFont(ofSize: 14, weight: .semibold)
        map.backgroundColor = UIColor(white: 0.0, alpha: 0.55)
        map.layer.cornerRadius = 8
        map.contentEdgeInsets = UIEdgeInsets(top: 8, left: 14, bottom: 8, right: 14)
        map.addTarget(self, action: #selector(showMappingMenu), for: .touchUpInside)
        view.addSubview(map)

        embedView = embed
        embedCloseButton = close
        embedMapButton = map
        if embedFullscreen {
            close.translatesAutoresizingMaskIntoConstraints = false
            NSLayoutConstraint.activate([
                close.leadingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.leadingAnchor, constant: 12),
                close.topAnchor.constraint(equalTo: view.safeAreaLayoutGuide.topAnchor, constant: 12),
            ])
        } else {
            close.translatesAutoresizingMaskIntoConstraints = true
        }
        if embedFullscreen {
            map.translatesAutoresizingMaskIntoConstraints = false
            NSLayoutConstraint.activate([
                map.trailingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.trailingAnchor, constant: -12),
                map.topAnchor.constraint(equalTo: view.safeAreaLayoutGuide.topAnchor, constant: 12),
            ])
        } else {
            map.sizeToFit()
            map.frame = CGRect(x: view.bounds.width - map.bounds.width - 8, y: 8, width: map.bounds.width, height: map.bounds.height)
        }

        // 隐藏浏览器顶栏（内嵌期间）
        toolbarVisible = false
        chromeHeight?.constant = 0
        chrome.alpha = 0
        revealStrip.isHidden = true
        view.layoutIfNeeded()
        applyEmbedFrame()
    }

    private func applyEmbedFrame() {
        guard let embed = embedView, !embedFullscreen, let cssRect = embedCSSRect, cssViewportWidth > 1 else { return }
        let scale = webView.bounds.width / cssViewportWidth
        let wx = webView.frame.minX + cssRect.minX * scale
        let wy = webView.frame.minY + cssRect.minY * scale
        let frame = CGRect(x: wx, y: wy, width: cssRect.width * scale, height: cssRect.height * scale)
        embed.frame = frame
        if let close = embedCloseButton {
            close.sizeToFit()
            var cf = close.frame
            cf.origin.x = frame.minX + 6
            cf.origin.y = frame.minY + 6
            close.frame = cf
        }
        if let map = embedMapButton {
            map.sizeToFit()
            var mf = map.frame
            mf.origin.x = frame.maxX - mf.width - 6
            mf.origin.y = frame.minY + 6
            map.frame = mf
        }
    }

    // MARK: - 0.1.27 画面映射（移植 Android EmbedFlashView / BrowserActivity 的映射层）

    @objc private func showMappingMenu() {
        guard let e = embedView else { return }
        let sheet = UIAlertController(title: nil, message: "画面映射：" + e.describeTransform(), preferredStyle: .actionSheet)
        sheet.addAction(UIAlertAction(title: "放大 ×1.25", style: .default) { _ in e.zoomIn() })
        sheet.addAction(UIAlertAction(title: "缩小 ÷1.25", style: .default) { _ in e.zoomOut() })
        sheet.addAction(UIAlertAction(title: "旋转 90°", style: .default) { _ in e.rotate90() })
        sheet.addAction(UIAlertAction(title: "复位缩放/平移", style: .default) { _ in e.resetTransform() })
        sheet.addAction(UIAlertAction(title: e.locked ? "解锁画面（可拖动/缩放）" : "锁定画面（操作直达游戏）", style: .default) { _ in
            e.toggleLock()
            NSLog("SXDffle: 画面锁定 = %d", e.locked ? 1 : 0)
        })
        sheet.addAction(UIAlertAction(title: "渲染分辨率…（当前 \(self.stageSizeLabel())）", style: .default) { [weak self] _ in
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.35) { self?.showStageSizeMenu() }
        })
        sheet.addAction(UIAlertAction(title: "取消", style: .cancel))
        if let pop = sheet.popoverPresentationController {
            let src: UIView = embedMapButton ?? self.view
            pop.sourceView = src
            let r = src.bounds
            pop.sourceRect = CGRect(x: r.midX, y: r.midY, width: 1, height: 1)
        }
        present(sheet, animated: true)
    }

    private func stageSizeLabel() -> String {
        let w = UserDefaults.standard.integer(forKey: "stage_w")
        let h = UserDefaults.standard.integer(forKey: "stage_h")
        return (w > 0 && h > 0) ? "\(w) × \(h)" : "自动（SWF 原生）"
    }

    private func showStageSizeMenu() {
        let options: [(String, Int, Int)] = [
            ("自动（SWF 原生）", 0, 0), ("1360 × 768", 1360, 768), ("1600 × 900", 1600, 900),
            ("1920 × 1080", 1920, 1080), ("2560 × 1440", 2560, 1440),
        ]
        let a = UIAlertController(title: "渲染分辨率", message: "当前：" + stageSizeLabel() + "。修改后需重新进入内嵌生效。", preferredStyle: .alert)
        for o in options {
            a.addAction(UIAlertAction(title: o.0, style: .default) { [weak self] _ in self?.applyStageSize(o.1, o.2) })
        }
        a.addAction(UIAlertAction(title: "取消", style: .cancel))
        present(a, animated: true)
    }

    private func applyStageSize(_ w: Int, _ h: Int) {
        let curW = UserDefaults.standard.integer(forKey: "stage_w")
        let curH = UserDefaults.standard.integer(forKey: "stage_h")
        if curW == w && curH == h { return }   // 0.1.28 S5：选同一档不无谓关内嵌
        UserDefaults.standard.set(w, forKey: "stage_w")
        UserDefaults.standard.set(h, forKey: "stage_h")
        NSLog("SXDffle: 渲染分辨率 → %d×%d", w, h)
        if embedView != nil { closeEmbed() }
    }

    @objc private func closeEmbed() {
        embedView?.shutdown()
        embedCloseButton?.removeFromSuperview()
        embedMapButton?.removeFromSuperview()
        embedMapButton = nil
        embedView?.removeFromSuperview()
        embedCloseButton = nil
        embedView = nil
        embedCSSRect = nil
        embedFullscreen = true
        chrome.alpha = 1
        chromeHeight?.constant = 46
        toolbarVisible = true
        view.layoutIfNeeded()
        scheduleHide()
        restoreWebPage()
    }

    // MARK: - 网页卸载（0.1.16）

    /// 进入内嵌前把 WKWebView 的页面换成 about:blank。
    /// 崩溃报告里本进程有 192MB 的 WebKit Malloc；WebContent 进程也常驻上百 MB。
    /// 页面 JS→SWF 的桥本来就只返回空串（SxdffleBridge.externalCall 是桩），
    /// 不会切断任何正在工作的通道；SWF→JS 的 ExternalInterface 在 Rust 引擎内部处理。
    private func saveAndBlankWebPage() {
        guard !webPageBlanked else { return }
        if let u = webView.url, !u.absoluteString.hasPrefix("about:blank") {
            savedPageURL = u
            webPageBlanked = true
            webView.stopLoading()
            webView.load(URLRequest(url: URL(string: "about:blank")!))
            NSLog("SXDffle: 进入内嵌 → 网页卸载(about:blank)，保存 %@", u.absoluteString)
        }
    }

    /// 关闭内嵌后载回原页面；短时间内忽略页面脚本的自动 openEmbed（避免立刻又进内嵌），
    /// 用户点遮罩手动打开仍然有效。
    private func restoreWebPage() {
        guard webPageBlanked else { return }
        webPageBlanked = false
        suppressAutoOpenUntil = Date().addingTimeInterval(8)
        if let u = savedPageURL {
            webView.load(URLRequest(url: u))
            NSLog("SXDffle: 关闭内嵌 → 恢复网页 %@", u.absoluteString)
        }
        savedPageURL = nil
    }

    // MARK: - 前后台 / 内存

    private func addObservers() {
        let center = NotificationCenter.default
        center.addObserver(self, selector: #selector(appDidEnterBackground), name: UIApplication.didEnterBackgroundNotification, object: nil)
        center.addObserver(self, selector: #selector(appWillEnterForeground), name: UIApplication.willEnterForegroundNotification, object: nil)
        center.addObserver(self, selector: #selector(settingsChanged), name: Notification.Name("sxd_settings_changed"), object: nil)
    }

    @objc private func appDidEnterBackground() {
        embedView?.pause(true)
    }

    @objc private func appWillEnterForeground() {
        embedView?.pause(false)
    }

    override func didReceiveMemoryWarning() {
        // 0.1.12：iOS 会在几秒内连发多次内存警告，每次 trim 都跑整堆 GC + mi_collect，
        // 日志里见过 3 秒 5 次、0.42 秒 4 次，大量是空转。2 秒内只处理第一次。
        let now = Date()
        if now.timeIntervalSince(lastMemoryWarning) >= 2.0 {
            lastMemoryWarning = now
            embedView?.trimMemory()
        }
        super.didReceiveMemoryWarning()
    }
}

extension BrowserViewController: UITextFieldDelegate {
    func textFieldShouldReturn(_ textField: UITextField) -> Bool {
        textField.resignFirstResponder()
        loadURL(textField.text ?? "")
        return true
    }
}
