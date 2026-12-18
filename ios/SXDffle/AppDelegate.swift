import UIKit
import AVFoundation
import CoreText

@main
class AppDelegate: UIResponder, UIApplicationDelegate {
    var window: UIWindow?

    func application(_ application: UIApplication, didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]?) -> Bool {
        // 让 Flash 音频在静音开关打开时也能播放（按媒体应用处理）
        try? AVAudioSession.sharedInstance().setCategory(.playback, options: [.mixWithOthers])
        try? AVAudioSession.sharedInstance().setActive(true)

        // 0.1.3：把系统字体的真实文件路径写给引擎（iPadOS 18 的 PingFang/Heiti 不在
        // /System/Library/Fonts 可扫描目录里，Rust 侧靠这份清单加载中文设备字体）
        Self.exportSystemFontPaths()

        let window = UIWindow(frame: UIScreen.main.bounds)
        window.backgroundColor = .black
        window.rootViewController = BrowserViewController()
        window.makeKeyAndVisible()
        self.window = window
        return true
    }

    /// 用 CoreText 解析中文字体家族的真实文件路径，写到 Documents/fonts.txt
    static func exportSystemFontPaths() {
        let names = [
            "PingFang SC", "PingFang HK", "PingFang TC",
            "Hiragino Sans GB", "Hiragino Sans", "Hiragino Mincho ProN",
            "Heiti SC", "STHeiti", "Songti SC", "STSong",
            "Arial Unicode MS", "Microsoft YaHei", "SimSun", "Tahoma",
        ]
        var lines: [String] = []
        for name in names {
            let font = CTFontCreateWithName(name as CFString, 16, nil)
            let family = CTFontCopyFamilyName(font) as String
            guard family.caseInsensitiveCompare(name) == .orderedSame else {
                lines.append("#\(name)\tfallback=\(family)")
                continue
            }
            if let url = CTFontCopyAttribute(font, kCTFontURLAttribute) as? URL {
                lines.append("\(name)\t\(url.path)")
            } else {
                lines.append("#\(name)\tno-url")
            }
        }
        if let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first {
            let file = docs.appendingPathComponent("fonts.txt")
            try? lines.joined(separator: "\n").write(to: file, atomically: true, encoding: .utf8)
        }
    }
}
