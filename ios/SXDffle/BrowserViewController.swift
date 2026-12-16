import UIKit
import WebKit

final class BrowserViewController: UIViewController, WKNavigationDelegate, WKUIDelegate, WKScriptMessageHandler {

    private var webView: WKWebView!
    private let urlField = UITextField()
    private let progressView = UIProgressView(progressViewStyle: .bar)
    private let defaultURL = "http://s1520.sxd.zhizhuyx.3fangyuan.com/"

    private var embedView: FlashEmbedView?
    private var embedCloseButton: UIButton?
    private var progressObservation: NSKeyValueObservation?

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
    }

    // MARK: - WebView

    private func setupWebView() {
        let config = WKWebViewConfiguration()
        config.allowsInlineMediaPlayback = true
        config.mediaTypesRequiringUserActionForPlayback = []
        if #available(iOS 14.0, *) {
            config.defaultWebpagePreferences.allowsContentJavaScript = true
        }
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
        let toolbar = UIView()
        toolbar.translatesAutoresizingMaskIntoConstraints = false
        toolbar.backgroundColor = .secondarySystemBackground
        view.addSubview(toolbar)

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

        let stack = UIStackView(arrangedSubviews: [back, forward, reload, urlField, go])
        stack.axis = .horizontal
        stack.spacing = 6
        stack.alignment = .center
        stack.translatesAutoresizingMaskIntoConstraints = false
        toolbar.addSubview(stack)

        progressView.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(progressView)

        let guide = view.safeAreaLayoutGuide
        NSLayoutConstraint.activate([
            toolbar.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            toolbar.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            toolbar.topAnchor.constraint(equalTo: guide.topAnchor),
            toolbar.heightAnchor.constraint(equalToConstant: 44),

            stack.leadingAnchor.constraint(equalTo: toolbar.leadingAnchor, constant: 6),
            stack.trailingAnchor.constraint(equalTo: toolbar.trailingAnchor, constant: -6),
            stack.centerYAnchor.constraint(equalTo: toolbar.centerYAnchor),
            urlField.widthAnchor.constraint(greaterThanOrEqualToConstant: 160),

            progressView.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            progressView.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            progressView.topAnchor.constraint(equalTo: toolbar.bottomAnchor),
            progressView.heightAnchor.constraint(equalToConstant: 2),

            webView.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            webView.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            webView.topAnchor.constraint(equalTo: progressView.bottomAnchor),
            webView.bottomAnchor.constraint(equalTo: view.bottomAnchor),
        ])

        progressObservation = webView.observe(\.estimatedProgress, options: [.new]) { [weak self] wv, _ in
            DispatchQueue.main.async {
                guard let self = self else { return }
                self.progressView.progress = Float(wv.estimatedProgress)
                self.progressView.isHidden = wv.estimatedProgress >= 1.0
            }
        }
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
        openEmbed: function (u, p, x, y, w, h, fv, inFrame) { send("openEmbed", { url: String(u || ""), page: String(p || ""), x: Number(x) || 0, y: Number(y) || 0, w: Number(w) || 0, h: Number(h) || 0, flashVars: String(fv || ""), inFrame: Number(inFrame) || 0 }); },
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

    func webView(_ webView: WKWebView, didStartProvisionalNavigation navigation: WKNavigation!) {
        progressView.isHidden = false
    }

    func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
        if let url = webView.url {
            urlField.text = url.absoluteString
            UserDefaults.standard.set(url.absoluteString, forKey: "last_url")
        }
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
        case "openEmbed", "open":
            let swf = dict["url"] as? String ?? ""
            let page = dict["page"] as? String ?? (webView.url?.absoluteString ?? "")
            let fv = dict["flashVars"] as? String ?? ""
            openEmbed(swfUrl: swf, referer: page, flashVars: fv)
        default:
            break
        }
    }

    // MARK: - 内嵌 Flash

    private func openEmbed(swfUrl: String, referer: String, flashVars: String) {
        NSLog("SXDffle: openEmbed url=%@ referer=%@ fv=%ld", swfUrl, referer, flashVars.count)
        guard !swfUrl.isEmpty, embedView == nil else { return }
        WKWebsiteDataStore.default().httpCookieStore.getAllCookies { [weak self] cookies in
            let cookie = cookies.map { "\($0.name)=\($0.value)" }.joined(separator: "; ")
            DispatchQueue.main.async {
                self?.presentEmbed(swfUrl: swfUrl, referer: referer, flashVars: flashVars, cookie: cookie)
            }
        }
    }

    private func presentEmbed(swfUrl: String, referer: String, flashVars: String, cookie: String) {
        guard embedView == nil else { return }
        NSLog("SXDffle: presentEmbed cookie=%ld", cookie.count)
        let embed = FlashEmbedView(frame: .zero)
        embed.translatesAutoresizingMaskIntoConstraints = false
        embed.configure(params: FlashEmbedParams(swfUrl: swfUrl, referer: referer, flashVars: flashVars), cookie: cookie)
        view.addSubview(embed)
        NSLayoutConstraint.activate([
            embed.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            embed.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            embed.topAnchor.constraint(equalTo: view.topAnchor),
            embed.bottomAnchor.constraint(equalTo: view.bottomAnchor),
        ])

        let close = UIButton(type: .system)
        close.setTitle("返回网页", for: .normal)
        close.setTitleColor(.white, for: .normal)
        close.titleLabel?.font = .systemFont(ofSize: 14, weight: .semibold)
        close.backgroundColor = UIColor(white: 0.0, alpha: 0.55)
        close.layer.cornerRadius = 8
        close.contentEdgeInsets = UIEdgeInsets(top: 8, left: 14, bottom: 8, right: 14)
        close.translatesAutoresizingMaskIntoConstraints = false
        close.addTarget(self, action: #selector(closeEmbed), for: .touchUpInside)
        view.addSubview(close)
        NSLayoutConstraint.activate([
            close.leadingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.leadingAnchor, constant: 12),
            close.topAnchor.constraint(equalTo: view.safeAreaLayoutGuide.topAnchor, constant: 12),
        ])

        embedView = embed
        embedCloseButton = close
    }

    @objc private func closeEmbed() {
        embedView?.shutdown()
        embedCloseButton?.removeFromSuperview()
        embedView?.removeFromSuperview()
        embedCloseButton = nil
        embedView = nil
    }

    // MARK: - 前后台 / 内存

    private func addObservers() {
        let center = NotificationCenter.default
        center.addObserver(self, selector: #selector(appDidEnterBackground), name: UIApplication.didEnterBackgroundNotification, object: nil)
        center.addObserver(self, selector: #selector(appWillEnterForeground), name: UIApplication.willEnterForegroundNotification, object: nil)
    }

    @objc private func appDidEnterBackground() {
        embedView?.pause(true)
    }

    @objc private func appWillEnterForeground() {
        embedView?.pause(false)
    }

    override func didReceiveMemoryWarning() {
        embedView?.trimMemory()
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
