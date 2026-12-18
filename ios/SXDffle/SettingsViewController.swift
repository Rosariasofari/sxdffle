import UIKit

/// 0.1.4：设置页（对齐 Android 端设置面板的一部分）
final class SettingsViewController: UIViewController, UITableViewDataSource, UITableViewDelegate {

    private let tableView = UITableView(frame: .zero, style: .grouped)
    private let onPCChange: (Bool) -> Void
    private let onReload: () -> Void

    init(onPCChange: @escaping (Bool) -> Void, onReload: @escaping () -> Void) {
        self.onPCChange = onPCChange
        self.onReload = onReload
        super.init(nibName: nil, bundle: nil)
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    override func viewDidLoad() {
        super.viewDidLoad()
        title = "设置"
        view.backgroundColor = .systemGroupedBackground
        navigationItem.rightBarButtonItem = UIBarButtonItem(title: "关闭", style: .done, target: self, action: #selector(close))
        tableView.frame = view.bounds
        tableView.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        tableView.dataSource = self
        tableView.delegate = self
        view.addSubview(tableView)
    }

    @objc private func close() { dismiss(animated: true) }

    private func boolValue(_ key: String, _ def: Bool) -> Bool {
        return (UserDefaults.standard.object(forKey: key) as? Bool) ?? def
    }

    private func makeSwitch(_ on: Bool, action: Selector) -> UISwitch {
        let sw = UISwitch()
        sw.isOn = on
        sw.addTarget(self, action: action, for: .valueChanged)
        return sw
    }

    func numberOfSections(in tableView: UITableView) -> Int { return 4 }

    func tableView(_ tableView: UITableView, numberOfRowsInSection section: Int) -> Int {
        if section == 2 { return 1 }
        if section == 3 { return 2 }
        return 2
    }

    func tableView(_ tableView: UITableView, titleForHeaderInSection section: Int) -> String? {
        switch section {
        case 0: return "浏览"
        case 1: return "界面"
        case 2: return "页面"
        default: return "关于"
        }
    }

    func tableView(_ tableView: UITableView, cellForRowAt indexPath: IndexPath) -> UITableViewCell {
        let cell = UITableViewCell(style: indexPath.section == 3 ? .value1 : .default, reuseIdentifier: nil)
        cell.selectionStyle = .none
        if indexPath.section == 0 && indexPath.row == 0 {
            cell.textLabel?.text = "PC 浏览（按 1280 宽排版）"
            cell.accessoryView = makeSwitch(boolValue("desktop_mode", false), action: #selector(pcChanged(_:)))
        } else if indexPath.section == 0 && indexPath.row == 1 {
            cell.textLabel?.text = "音频"
            cell.accessoryView = makeSwitch(boolValue("audio_enabled", true), action: #selector(audioChanged(_:)))
        } else if indexPath.section == 1 && indexPath.row == 0 {
            cell.textLabel?.text = "顶部栏 3 秒自动收起（下拉唤出）"
            cell.accessoryView = makeSwitch(boolValue("auto_hide_toolbar", true), action: #selector(autoHideChanged(_:)))
        } else if indexPath.section == 1 && indexPath.row == 1 {
            cell.textLabel?.text = "沉浸模式（隐藏状态栏）"
            cell.accessoryView = makeSwitch(boolValue("immersive_mode", false), action: #selector(immersiveChanged(_:)))
        } else if indexPath.section == 2 {
            cell.textLabel?.text = "重新加载页面"
            cell.textLabel?.textColor = .systemBlue
            cell.selectionStyle = .default
        } else if indexPath.row == 0 {
            cell.textLabel?.text = "App 版本"
            cell.detailTextLabel?.text = (Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "?")
                + " (" + (Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "?") + ")"
        } else {
            cell.textLabel?.text = "引擎版本"
            cell.detailTextLabel?.text = String(cString: sxd_build_tag())
        }
        return cell
    }

    func tableView(_ tableView: UITableView, didSelectRowAt indexPath: IndexPath) {
        tableView.deselectRow(at: indexPath, animated: true)
        if indexPath.section == 2 {
            dismiss(animated: true) { [onReload] in onReload() }
        }
    }

    @objc private func pcChanged(_ sw: UISwitch) {
        UserDefaults.standard.set(sw.isOn, forKey: "desktop_mode")
        onPCChange(sw.isOn)
    }

    @objc private func audioChanged(_ sw: UISwitch) {
        UserDefaults.standard.set(sw.isOn, forKey: "audio_enabled")
    }

    @objc private func autoHideChanged(_ sw: UISwitch) {
        UserDefaults.standard.set(sw.isOn, forKey: "auto_hide_toolbar")
        NotificationCenter.default.post(name: Notification.Name("sxd_settings_changed"), object: nil)
    }

    @objc private func immersiveChanged(_ sw: UISwitch) {
        UserDefaults.standard.set(sw.isOn, forKey: "immersive_mode")
        NotificationCenter.default.post(name: Notification.Name("sxd_settings_changed"), object: nil)
    }
}
