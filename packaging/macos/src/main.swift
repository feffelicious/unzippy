import AppKit
import Foundation
import UniformTypeIdentifiers

private func formatBytes(_ bytes: Double) -> String {
    let gib = 1024.0 * 1024.0 * 1024.0
    let mib = 1024.0 * 1024.0
    let kib = 1024.0
    if bytes >= gib { return String(format: "%.2f GiB", bytes / gib) }
    if bytes >= mib { return String(format: "%.1f MiB", bytes / mib) }
    if bytes >= kib { return String(format: "%.0f KiB", bytes / kib) }
    return String(format: "%.0f B", bytes)
}

private func formatRate(_ bps: Double) -> String {
    let gib = 1024.0 * 1024.0 * 1024.0
    let mib = 1024.0 * 1024.0
    if bps >= gib { return String(format: "%.2f GiB/s", bps / gib) }
    return String(format: "%.1f MiB/s", bps / mib)
}

final class ProgressPanelController: NSObject, NSWindowDelegate {
    let panel: NSPanel
    private let headerLabel: NSTextField
    private let destLabel: NSTextField
    private let bar: NSProgressIndicator
    private let statsLabel: NSTextField
    private let revealCheckbox: NSButton
    private let cancelButton: NSButton
    var onCancel: (() -> Void)?
    var revealWhenDone: Bool { revealCheckbox.state == .on }

    override init() {
        let rect = NSRect(x: 0, y: 0, width: 460, height: 170)
        panel = NSPanel(
            contentRect: rect,
            styleMask: [.titled, .closable, .utilityWindow],
            backing: .buffered,
            defer: true
        )
        panel.title = "Unzippy"
        panel.isReleasedWhenClosed = false
        panel.isFloatingPanel = false
        panel.hidesOnDeactivate = false
        panel.center()

        headerLabel = NSTextField(labelWithString: "Preparing…")
        headerLabel.font = NSFont.systemFont(ofSize: 13, weight: .semibold)
        headerLabel.lineBreakMode = .byTruncatingMiddle
        headerLabel.frame = NSRect(x: 20, y: 132, width: 420, height: 22)

        destLabel = NSTextField(labelWithString: "")
        destLabel.font = NSFont.systemFont(ofSize: 11)
        destLabel.textColor = .secondaryLabelColor
        destLabel.lineBreakMode = .byTruncatingMiddle
        destLabel.frame = NSRect(x: 20, y: 110, width: 420, height: 18)

        bar = NSProgressIndicator(frame: NSRect(x: 20, y: 80, width: 420, height: 18))
        bar.isIndeterminate = false
        bar.minValue = 0
        bar.maxValue = 100
        bar.doubleValue = 0

        statsLabel = NSTextField(labelWithString: "Starting…")
        statsLabel.font = NSFont.monospacedDigitSystemFont(ofSize: 11, weight: .regular)
        statsLabel.textColor = .secondaryLabelColor
        statsLabel.frame = NSRect(x: 20, y: 54, width: 420, height: 18)

        revealCheckbox = NSButton(checkboxWithTitle: "Reveal in Finder when done", target: nil, action: nil)
        revealCheckbox.state = .on
        revealCheckbox.frame = NSRect(x: 18, y: 18, width: 240, height: 22)

        cancelButton = NSButton(title: "Cancel", target: nil, action: nil)
        cancelButton.bezelStyle = .rounded
        cancelButton.keyEquivalent = "\u{1b}"
        cancelButton.frame = NSRect(x: 356, y: 14, width: 84, height: 28)

        super.init()
        panel.delegate = self
        cancelButton.target = self
        cancelButton.action = #selector(cancelTapped)

        if let content = panel.contentView {
            content.addSubview(headerLabel)
            content.addSubview(destLabel)
            content.addSubview(bar)
            content.addSubview(statsLabel)
            content.addSubview(revealCheckbox)
            content.addSubview(cancelButton)
        }
    }

    func prepare(header: String, dest: String) {
        headerLabel.stringValue = header
        destLabel.stringValue = "To: \(dest)"
        bar.doubleValue = 0
        statsLabel.stringValue = "Preparing…"
        cancelButton.title = "Cancel"
        cancelButton.isEnabled = true
    }

    func update(bytesDone: Double, totalBytes: Double, filesDone: Int64, totalFiles: Int64, elapsedMs: Double) {
        let pct = totalBytes > 0 ? min(100.0, (bytesDone / totalBytes) * 100.0) : 0.0
        bar.doubleValue = pct
        let secs = elapsedMs / 1000.0
        let bps = secs > 0.05 ? bytesDone / secs : 0.0
        var eta = ""
        if bps > 1.0 && totalBytes > bytesDone {
            let rem = Int(ceil((totalBytes - bytesDone) / bps))
            eta = "  •  ~\(rem)s left"
        }
        statsLabel.stringValue = String(
            format: "%.1f%%  •  %@ / %@  •  %@%@  •  %lld / %lld files",
            pct,
            formatBytes(bytesDone),
            formatBytes(totalBytes),
            formatRate(bps),
            eta,
            filesDone,
            totalFiles
        )
    }

    func show() {
        panel.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
    }

    func hide() {
        panel.orderOut(nil)
    }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        cancelTapped()
        return false
    }

    @objc private func cancelTapped() {
        cancelButton.title = "Cancelling…"
        cancelButton.isEnabled = false
        onCancel?()
    }
}

final class DropView: NSView {
    var onDropFiles: (([URL]) -> Void)?

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        registerForDraggedTypes([.fileURL])
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override func draggingEntered(_ sender: NSDraggingInfo) -> NSDragOperation {
        return .copy
    }

    override func performDragOperation(_ sender: NSDraggingInfo) -> Bool {
        guard let urls = sender.draggingPasteboard.readObjects(forClasses: [NSURL.self]) as? [URL] else {
            return false
        }
        let zips = urls.filter { $0.pathExtension.lowercased() == "zip" }
        if !zips.isEmpty {
            onDropFiles?(zips)
            return true
        }
        return false
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    private var launcherWindow: NSWindow?
    private lazy var progressController = ProgressPanelController()
    private var launchedWithFiles = false
    private var isProcessing = false
    private var queue: [(URL, URL?)] = []
    private var currentProcess: Process?
    private var didCancelCurrent = false

    private func cliURL() -> URL {
        let exeDir = Bundle.main.executableURL!.deletingLastPathComponent()
        let bundled = exeDir.appendingPathComponent("unzippy-cli")
        if FileManager.default.isExecutableFile(atPath: bundled.path) {
            return bundled
        }
        return URL(fileURLWithPath: "/usr/local/bin/unzippy")
    }

    private func setupMainMenu() {
        let mainMenu = NSMenu()

        let appMenuItem = NSMenuItem()
        mainMenu.addItem(appMenuItem)
        let appMenu = NSMenu()
        appMenu.addItem(
            withTitle: "Quit Unzippy",
            action: #selector(NSApplication.terminate(_:)),
            keyEquivalent: "q"
        )
        appMenuItem.submenu = appMenu

        let fileMenuItem = NSMenuItem()
        mainMenu.addItem(fileMenuItem)
        let fileMenu = NSMenu(title: "File")
        fileMenu.addItem(
            withTitle: "Close Window",
            action: #selector(NSWindow.performClose(_:)),
            keyEquivalent: "w"
        )
        fileMenuItem.submenu = fileMenu

        NSApp.mainMenu = mainMenu
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        setupMainMenu()
        NSApp.servicesProvider = self
        NSUpdateDynamicServices()
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) {
            if !self.launchedWithFiles && !self.isProcessing && self.queue.isEmpty {
                self.showLauncher()
            }
        }
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if !flag && !isProcessing {
            showLauncher()
        }
        return true
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        launchedWithFiles = true
        let zips = urls.filter { $0.isFileURL }
        if !zips.isEmpty {
            enqueue(zips, parentOverride: nil)
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        return false
    }

    func applicationWillTerminate(_ notification: Notification) {
        currentProcess?.interrupt()
        NSApp.servicesProvider = nil
        launcherWindow = nil
    }

    @objc func extractWithUnzippy(
        _ pboard: NSPasteboard,
        userData: String,
        error: AutoreleasingUnsafeMutablePointer<NSString?>
    ) {
        guard let paths = pboard.propertyList(forType: .init("NSFilenamesPboardType")) as? [String] else {
            return
        }
        let urls = paths.map { URL(fileURLWithPath: $0) }
        launchedWithFiles = true
        enqueue(urls, parentOverride: nil)
    }

    @objc func extractToFolderWithUnzippy(
        _ pboard: NSPasteboard,
        userData: String,
        error: AutoreleasingUnsafeMutablePointer<NSString?>
    ) {
        guard let paths = pboard.propertyList(forType: .init("NSFilenamesPboardType")) as? [String] else {
            return
        }
        let urls = paths.map { URL(fileURLWithPath: $0) }
        launchedWithFiles = true
        if let dest = chooseDestinationFolder() {
            enqueue(urls, parentOverride: dest)
        }
    }

    private func showLauncher() {
        if let w = launcherWindow {
            w.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)
            return
        }
        let rect = NSRect(x: 0, y: 0, width: 420, height: 220)
        let win = NSWindow(
            contentRect: rect,
            styleMask: [.titled, .closable, .miniaturizable],
            backing: .buffered,
            defer: false
        )
        win.title = "Unzippy"
        win.isReleasedWhenClosed = false
        win.center()

        let drop = DropView(frame: rect)
        drop.onDropFiles = { [weak self] urls in
            self?.enqueue(urls, parentOverride: nil)
        }

        let title = NSTextField(labelWithString: "Drop .zip files here to extract")
        title.font = NSFont.systemFont(ofSize: 16, weight: .semibold)
        title.alignment = .center
        title.frame = NSRect(x: 20, y: 150, width: 380, height: 28)

        let tip = NSTextField(wrappingLabelWithString: "Tip: To make Unzippy your default .zip extractor, select any .zip in Finder, press ⌘I, choose Unzippy under \"Open with\", and click \"Change All…\".")
        tip.font = NSFont.systemFont(ofSize: 11)
        tip.textColor = .secondaryLabelColor
        tip.alignment = .center
        tip.frame = NSRect(x: 32, y: 88, width: 356, height: 48)

        let chooseBtn = NSButton(title: "Choose .zip…", target: self, action: #selector(chooseZipTapped))
        chooseBtn.bezelStyle = .rounded
        chooseBtn.keyEquivalent = "\r"
        chooseBtn.frame = NSRect(x: 68, y: 34, width: 136, height: 32)

        let cliBtn = NSButton(title: "Install CLI Link", target: self, action: #selector(installCLITapped))
        cliBtn.bezelStyle = .rounded
        cliBtn.frame = NSRect(x: 216, y: 34, width: 136, height: 32)

        drop.addSubview(title)
        drop.addSubview(tip)
        drop.addSubview(chooseBtn)
        drop.addSubview(cliBtn)
        win.contentView = drop
        launcherWindow = win
        win.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
    }

    private func chooseDestinationFolder() -> URL? {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.canCreateDirectories = true
        panel.prompt = "Extract Here"
        panel.title = "Choose destination folder"
        return panel.runModal() == .OK ? panel.url : nil
    }

    @objc private func chooseZipTapped() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = true
        panel.allowedContentTypes = [.zip]
        if panel.runModal() == .OK && !panel.urls.isEmpty {
            enqueue(panel.urls, parentOverride: nil)
        }
    }

    @objc private func installCLITapped() {
        let src = cliURL()
        let dst = "/usr/local/bin/unzippy"
        let alert = NSAlert()
        alert.messageText = "Install unzippy CLI"
        let escapedSrc = src.path.replacingOccurrences(of: "'", with: "'\\''")
        let escapedDst = dst.replacingOccurrences(of: "'", with: "'\\''")
        let script = "do shell script \"mkdir -p /usr/local/bin && ln -sf '\(escapedSrc)' '\(escapedDst)'\" with administrator privileges"
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/usr/bin/osascript")
        proc.arguments = ["-e", script]
        do {
            try proc.run()
            proc.waitUntilExit()
            if proc.terminationStatus == 0 {
                alert.informativeText = "Linked \(dst) -> \(src.path)"
            } else {
                alert.alertStyle = .warning
                alert.informativeText = "Could not create symlink (cancelled or permission denied)."
            }
        } catch {
            alert.alertStyle = .warning
            alert.informativeText = error.localizedDescription
        }
        alert.runModal()
    }

    private func enqueue(_ urls: [URL], parentOverride: URL?) {
        for u in urls {
            queue.append((u, parentOverride))
        }
        if !isProcessing {
            processNext()
        }
    }

    private func processNext() {
        guard !queue.isEmpty else {
            isProcessing = false
            progressController.hide()
            if launchedWithFiles && launcherWindow == nil {
                NSApp.terminate(nil)
            }
            return
        }
        isProcessing = true
        let (archiveURL, parentOverride) = queue.removeFirst()
        let parentURL = parentOverride ?? archiveURL.deletingLastPathComponent()
        runArchive(archiveURL, parentURL: parentURL, autoRename: false, overwrite: false, password: nil)
    }

    private func askPassword(archiveName: String, retry: Bool) -> String? {
        let alert = NSAlert()
        alert.messageText = retry ? "Wrong Password" : "Password Required"
        alert.informativeText = retry
            ? "The password for \"\(archiveName)\" was incorrect. Please try again."
            : "Enter the password to extract \"\(archiveName)\":"
        let input = NSSecureTextField(frame: NSRect(x: 0, y: 0, width: 280, height: 24))
        alert.accessoryView = input
        alert.addButton(withTitle: "Unlock")
        alert.addButton(withTitle: "Cancel")
        alert.window.initialFirstResponder = input
        let resp = alert.runModal()
        if resp == .alertFirstButtonReturn {
            return input.stringValue
        }
        return nil
    }

    private func runArchive(_ archiveURL: URL, parentURL: URL, autoRename: Bool, overwrite: Bool, password: String?) {
        let name = archiveURL.lastPathComponent
        let stem = archiveURL.deletingPathExtension().lastPathComponent
        progressController.prepare(header: "Extracting \(name)…", dest: parentURL.path)
        didCancelCurrent = false

        var args = [
            archiveURL.path,
            "-d", parentURL.path,
            "--smart-dest",
            "--progress-json",
        ]
        if autoRename { args.append("--auto-rename") }
        if overwrite { args.append("-f") }

        let proc = Process()
        proc.executableURL = cliURL()
        proc.arguments = args
        if let pw = password, !pw.isEmpty {
            var env = ProcessInfo.processInfo.environment
            env["UNZIPPY_PASSWORD"] = pw
            proc.environment = env
        }
        let outPipe = Pipe()
        let errPipe = Pipe()
        proc.standardOutput = outPipe
        proc.standardError = errPipe
        currentProcess = proc

        progressController.onCancel = { [weak self] in
            self?.didCancelCurrent = true
            self?.currentProcess?.interrupt()
        }

        let start = Date()
        var shown = false
        let showTimer = Timer.scheduledTimer(withTimeInterval: 0.30, repeats: false) { [weak self] _ in
            guard let self = self, self.currentProcess === proc else { return }
            shown = true
            self.progressController.show()
        }

        let parseLock = NSLock()
        var lineBuf = Data()
        var revealPath: String?
        var jsonErrorMsg: String?

        let consumeChunk: (Data) -> Void = { [weak self] chunk in
            if chunk.isEmpty { return }
            parseLock.lock()
            lineBuf.append(chunk)
            var lines: [Data] = []
            while let nl = lineBuf.firstIndex(of: 0x0A) {
                lines.append(Data(lineBuf.prefix(upTo: nl)))
                lineBuf.removeSubrange(...nl)
            }
            parseLock.unlock()
            for line in lines {
                guard let obj = try? JSONSerialization.jsonObject(with: line) as? [String: Any],
                      let event = obj["event"] as? String else { continue }
                DispatchQueue.main.async {
                    guard let self = self else { return }
                    switch event {
                    case "start":
                        if let rev = obj["reveal"] as? String { revealPath = rev }
                    case "progress":
                        let bDone = (obj["bytes_done"] as? NSNumber)?.doubleValue ?? 0
                        let bTot = (obj["total_bytes"] as? NSNumber)?.doubleValue ?? 0
                        let fDone = (obj["files_done"] as? NSNumber)?.int64Value ?? 0
                        let fTot = (obj["total_files"] as? NSNumber)?.int64Value ?? 0
                        let ms = (obj["elapsed_ms"] as? NSNumber)?.doubleValue ?? Date().timeIntervalSince(start) * 1000
                        self.progressController.update(bytesDone: bDone, totalBytes: bTot, filesDone: fDone, totalFiles: fTot, elapsedMs: ms)
                    case "done":
                        if let rev = obj["reveal"] as? String { revealPath = rev }
                    case "error":
                        jsonErrorMsg = obj["message"] as? String
                    default:
                        break
                    }
                }
            }
        }

        outPipe.fileHandleForReading.readabilityHandler = { fh in
            let chunk = fh.availableData
            if chunk.isEmpty {
                fh.readabilityHandler = nil
                return
            }
            consumeChunk(chunk)
        }

        proc.terminationHandler = { [weak self] finished in
            outPipe.fileHandleForReading.readabilityHandler = nil
            let tail = outPipe.fileHandleForReading.readDataToEndOfFile()
            if !tail.isEmpty {
                consumeChunk(tail)
            }
            let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
            let errText = String(data: errData, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            DispatchQueue.main.async {
                guard let self = self else { return }
                showTimer.invalidate()
                if self.currentProcess === finished {
                    self.currentProcess = nil
                }
                if self.didCancelCurrent {
                    self.progressController.hide()
                    self.queue.removeAll()
                    self.processNext()
                    return
                }
                if finished.terminationStatus == 0 {
                    if shown { self.progressController.hide() }
                    if self.progressController.revealWhenDone, let rev = revealPath, !rev.isEmpty {
                        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: rev)])
                    }
                    self.processNext()
                    return
                }
                self.progressController.hide()
                let message = jsonErrorMsg ?? (errText.isEmpty ? "Extraction failed (exit \(finished.terminationStatus))." : errText)
                if message.contains("password required") || message.contains("wrong password") {
                    let retry = message.contains("wrong password")
                    if let pw = self.askPassword(archiveName: name, retry: retry), !pw.isEmpty {
                        self.runArchive(archiveURL, parentURL: parentURL, autoRename: autoRename, overwrite: overwrite, password: pw)
                        return
                    }
                    self.queue.removeAll()
                    self.processNext()
                    return
                }
                if !autoRename && !overwrite && message.contains("already exists") {
                    let alert = NSAlert()
                    alert.messageText = "Destination Already Exists"
                    alert.informativeText = "Some files for \"\(name)\" already exist."
                    alert.addButton(withTitle: "Extract as \"\(stem) (2)\"")
                    alert.addButton(withTitle: "Overwrite")
                    alert.addButton(withTitle: "Cancel")
                    let resp = alert.runModal()
                    if resp == .alertFirstButtonReturn {
                        self.runArchive(archiveURL, parentURL: parentURL, autoRename: true, overwrite: false, password: password)
                        return
                    } else if resp == .alertSecondButtonReturn {
                        self.runArchive(archiveURL, parentURL: parentURL, autoRename: false, overwrite: true, password: password)
                        return
                    }
                    self.queue.removeAll()
                    self.processNext()
                    return
                }
                let alert = NSAlert()
                alert.alertStyle = .critical
                alert.messageText = "Could not extract \"\(name)\""
                alert.informativeText = message
                alert.runModal()
                self.queue.removeAll()
                self.processNext()
            }
        }

        do {
            try proc.run()
        } catch {
            showTimer.invalidate()
            currentProcess = nil
            let alert = NSAlert()
            alert.alertStyle = .critical
            alert.messageText = "Could not launch unzippy"
            alert.informativeText = error.localizedDescription
            alert.runModal()
            queue.removeAll()
            processNext()
        }
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let delegate = AppDelegate()
app.delegate = delegate
withExtendedLifetime(delegate) {
    app.run()
}
