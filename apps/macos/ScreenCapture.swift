// MIT. Native macOS capture helper and Launch Services host. No authority is logged.
import AppKit
import ScreenCaptureKit
import CoreMedia
import CoreVideo
import CoreAudio
import CoreServices
import Darwin

struct Request: Decodable {
    let action: String
    var kind: String?; var id: UInt32?; var width: Int?; var height: Int?; var fps: Int?
    var application: String?; var pid: Int32?; var created: UInt64?; var exclusions: [String]?
}
struct Item: Encodable {
    let kind: String; let id: UInt32; let label: String; let width: Int; let height: Int; let pid: Int32
}
struct Application: Encodable { let id: String; let label: String }
func processInfo(_ pid: Int32) -> (ppid: Int32, started: UInt64)? {
    guard pid > 1 else { return nil }
    var info = proc_bsdinfo()
    let count = proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, Int32(MemoryLayout<proc_bsdinfo>.size))
    guard count == MemoryLayout<proc_bsdinfo>.size, info.pbi_start_tvsec > 0 else { return nil }
    return (Int32(info.pbi_ppid), info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}
func birth(_ app: NSRunningApplication) -> UInt64 {
    processInfo(app.processIdentifier)?.started ?? 0
}
func isInProcessTree(_ pid: Int32, rootPid: Int32, rootCreated: UInt64) -> Bool {
    guard pid > 1, rootPid > 1, rootCreated > 0 else { return false }
    var current = pid
    var visited = Set<Int32>()
    for _ in 0..<32 {
        guard current > 1, visited.insert(current).inserted, let info = processInfo(current) else { return false }
        if current == rootPid { return info.started == rootCreated }
        current = info.ppid
    }
    return false
}
func hasAncestor(_ pid: Int32, in targets: Set<Int32>) -> Bool {
    guard pid > 1, !targets.isEmpty else { return false }
    var current = pid
    var visited = Set<Int32>()
    for _ in 0..<32 {
        guard current > 1, visited.insert(current).inserted else { return false }
        if targets.contains(current) { return true }
        guard let info = processInfo(current) else { return false }
        current = info.ppid
    }
    return false
}
func isProtectedRoot(_ app: SCRunningApplication, exclusions: Set<String>) -> Bool {
    let bundle = app.bundleIdentifier.lowercased()
    let name = app.applicationName.lowercased()
    return bundle.hasPrefix("app.podetelar.")
        || bundle.contains("discord")
        || name.contains("discord")
        || exclusions.contains(app.bundleIdentifier)
}
func protectedApps(in content: SCShareableContent, exclusions: Set<String>) -> Set<Int32> {
    var rootPids = Set<Int32>()
    for app in content.applications where isProtectedRoot(app, exclusions: exclusions) {
        rootPids.insert(app.processID)
    }
    var protectedPids = rootPids
    protectedPids.insert(ProcessInfo.processInfo.processIdentifier)
    protectedPids.insert(getppid())
    for app in content.applications where hasAncestor(app.processID, in: rootPids) {
        protectedPids.insert(app.processID)
    }
    return protectedPids
}
func displayLabel(_ displayID: CGDirectDisplayID, index: Int, width: Int, height: Int) -> String {
    let key = NSDeviceDescriptionKey("NSScreenNumber")
    if let screen = NSScreen.screens.first(where: { ($0.deviceDescription[key] as? NSNumber)?.uint32Value == displayID }) {
        let name = screen.localizedName.trimmingCharacters(in: .whitespacesAndNewlines)
        if !name.isEmpty { return "\(name) · \(width)×\(height)" }
    }
    return "Monitor \(index + 1) · \(width)×\(height)"
}
func windowLabel(_ window: SCWindow) -> String {
    let appName = (window.owningApplication?.applicationName ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
    let title = (window.title ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
    if !appName.isEmpty && !title.isEmpty && title != appName { return "\(appName) — \(title)" }
    if !title.isEmpty { return title }
    if !appName.isEmpty { return appName }
    return "Window"
}
func emit<T: Encodable>(_ value: T) throws { try FileHandle.standardOutput.write(contentsOf: JSONEncoder().encode(value)) }
func fail(line: UInt = #line) -> Never {
    FileHandle.standardError.write(Data("macOS capture stopped at source line \(line)\n".utf8)); exit(1)
}

final class Capture: NSObject, SCStreamOutput, SCStreamDelegate {
    var stream: SCStream?
    var audioProcesses: [Int32] = []
    var targetWidth = 0
    var targetHeight = 0
    let audio: Bool
    init(audio: Bool) { self.audio = audio }
    func stream(_ stream: SCStream, didStopWithError error: Error) {
        FileHandle.standardError.write(Data("macOS stream stopped with code \((error as NSError).code)\n".utf8)); fail()
    }
    func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer, of type: SCStreamOutputType) {
        guard sample.isValid else { return }
        var data = Data()
        if type == .screen && !audio {
            guard let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
                  let status = attachments.first?[.status] as? Int,
                  status == SCFrameStatus.complete.rawValue,
                  let image = sample.imageBuffer else { return }
            CVPixelBufferLockBaseAddress(image, .readOnly)
            defer { CVPixelBufferUnlockBaseAddress(image, .readOnly) }
            guard CVPixelBufferGetPixelFormatType(image) == kCVPixelFormatType_32BGRA,
                  let base = CVPixelBufferGetBaseAddress(image) else { fail() }
            let width = CVPixelBufferGetWidth(image), height = CVPixelBufferGetHeight(image)
            let stride = CVPixelBufferGetBytesPerRow(image)
            guard width == targetWidth, height == targetHeight, width * 4 <= stride else { return }
            let rect = (attachments.first?[.contentRect] as? NSDictionary).flatMap { CGRect(dictionaryRepresentation: $0) }
            let scale = (attachments.first?[.scaleFactor] as? CGFloat) ?? 1.0
            let contentWidth = rect.map { min(width, max(0, Int(($0.width * scale).rounded()))) } ?? width
            let contentHeight = rect.map { min(height, max(0, Int(($0.height * scale).rounded()))) } ?? height
            if rect?.origin == .zero, contentWidth > 0, contentHeight > 0, (contentWidth < width || contentHeight < height) {
                let padX = (width - contentWidth) / 2
                let padY = (height - contentHeight) / 2
                data = Data(count: width * height * 4)
                data.withUnsafeMutableBytes { dst in
                    guard let out = dst.baseAddress else { return }
                    for row in 0..<contentHeight {
                        let srcRow = base.advanced(by: row * stride)
                        let dstRow = out.advanced(by: ((padY + row) * width + padX) * 4)
                        memcpy(dstRow, srcRow, contentWidth * 4)
                    }
                }
            } else {
                for row in 0..<height { data.append(base.advanced(by: row * stride).assumingMemoryBound(to: UInt8.self), count: width * 4) }
            }
        } else if type == .audio && audio {
            // ScreenCaptureKit supplies 48 kHz planar Float32. Interleave S16 stereo
            // for the existing transport. Never open a microphone or input device.
            guard let description = sample.formatDescription,
                  let format = CMAudioFormatDescriptionGetStreamBasicDescription(description)?.pointee,
                  format.mSampleRate == 48000, format.mChannelsPerFrame == 2,
                  format.mFormatID == kAudioFormatLinearPCM,
                  format.mFormatFlags & kAudioFormatFlagIsFloat != 0,
                  format.mBitsPerChannel == 32 else { fail() }
            var needed = 0
            var block: CMBlockBuffer?
            CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(sample, bufferListSizeNeededOut: &needed,
                bufferListOut: nil, bufferListSize: 0, blockBufferAllocator: nil, blockBufferMemoryAllocator: nil,
                flags: 0, blockBufferOut: &block)
            let storage = UnsafeMutableRawPointer.allocate(byteCount: needed, alignment: 16)
            defer { storage.deallocate() }
            let list = storage.assumingMemoryBound(to: AudioBufferList.self)
            guard CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(sample, bufferListSizeNeededOut: nil,
                bufferListOut: list, bufferListSize: needed, blockBufferAllocator: nil, blockBufferMemoryAllocator: nil,
                flags: 0, blockBufferOut: &block) == noErr else { fail() }
            let buffers = UnsafeMutableAudioBufferListPointer(list)
            let frames = CMSampleBufferGetNumSamples(sample)
            let planar = format.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0
            guard frames > 0 && frames <= 48000 && buffers.count == (planar ? 2 : 1) else { fail() }
            for frame in 0..<frames {
                for channel in 0..<2 {
                    let buffer = buffers[planar ? channel : 0]
                    guard let pointer = buffer.mData?.assumingMemoryBound(to: Float.self) else { fail() }
                    let index = planar ? frame : frame * 2 + channel
                    guard (index + 1) * 4 <= buffer.mDataByteSize else { fail() }
                    let sample = pointer[index]
                    var value = Int16(max(-32768, min(32767, (sample.isFinite ? sample : 0) * 32767))).littleEndian
                    withUnsafeBytes(of: &value) { data.append(contentsOf: $0) }
                }
            }
        } else { return }
        guard data.count <= 3840 * 2160 * 4 else { fail() }
        var size = UInt32(data.count).littleEndian
        do {
            try withUnsafeBytes(of: &size) { try FileHandle.standardOutput.write(contentsOf: Data($0)) }
            try FileHandle.standardOutput.write(contentsOf: data)
        } catch { fail() }
    }
    @MainActor func audioFilter(_ request: Request, _ content: SCShareableContent) -> (SCContentFilter, [Int32]) {
        guard let display = content.displays.first else { fail() }
        let exclusions = Set(request.exclusions ?? [])
        let protectedPids = protectedApps(in: content, exclusions: exclusions)
        let chosen: [SCRunningApplication]
        if let id = request.application {
            chosen = content.applications.filter { $0.bundleIdentifier == id && !protectedPids.contains($0.processID) }
        } else if let pid = request.pid, let created = request.created {
            guard let app = NSRunningApplication(processIdentifier: pid),
                  processInfo(pid)?.started == created,
                  let selected = content.applications.first(where: { $0.processID == pid }), !protectedPids.contains(selected.processID),
                  (app.bundleIdentifier ?? "") == selected.bundleIdentifier else { fail() }
            // Include descendant processes (e.g. browser/Electron/game helpers) while
            // keeping protected descendants out of the mix.
            chosen = content.applications.filter { candidate in
                !protectedPids.contains(candidate.processID)
                    && (candidate.processID == pid || isInProcessTree(candidate.processID, rootPid: pid, rootCreated: created))
            }
        } else {
            // Positive membership prevents newly launched excluded applications
            // from leaking audio before the next inventory refresh.
            chosen = content.applications.filter { !protectedPids.contains($0.processID) }
        }
        return (SCContentFilter(display: display, including: chosen, exceptingWindows: []), chosen.map(\.processID).sorted())
    }
    @MainActor func refreshAudio(_ request: Request) async throws {
        guard audio, let stream else { return }
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: false)
        let (filter, processes) = audioFilter(request, content)
        if processes != audioProcesses {
            try await stream.updateContentFilter(filter)
            audioProcesses = processes
        }
    }
    @MainActor func start(_ request: Request) async throws {
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: false)
        let filter: SCContentFilter
        if audio {
            (filter, audioProcesses) = audioFilter(request, content)
        } else if request.kind == "window" {
            guard let window = content.windows.first(where: {
                $0.windowID == request.id
                    && (request.pid == nil || $0.owningApplication?.processID == request.pid)
            }) else { fail() }
            filter = SCContentFilter(desktopIndependentWindow: window)
        } else {
            guard let display = content.displays.first(where: { $0.displayID == request.id }) else { fail() }
            filter = SCContentFilter(display: display, excludingWindows: [])
        }
        let config = SCStreamConfiguration()
        targetWidth = audio ? 16 : max(2, min(3840, request.width ?? 1920))
        targetHeight = audio ? 16 : max(2, min(2160, request.height ?? 1080))
        config.width = targetWidth
        config.height = targetHeight
        config.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(audio ? 1 : max(1, min(120, request.fps ?? 60))))
        config.pixelFormat = kCVPixelFormatType_32BGRA
        config.queueDepth = 3
        config.showsCursor = !audio
        if !audio {
            config.scalesToFit = true
            config.preservesAspectRatio = true
        }
        config.capturesAudio = audio
        config.excludesCurrentProcessAudio = true
        config.sampleRate = 48000
        config.channelCount = 2
        let capture = SCStream(filter: filter, configuration: config, delegate: self)
        try capture.addStreamOutput(self, type: audio ? .audio : .screen, sampleHandlerQueue: DispatchQueue(label: "app.podetelar.capture"))
        stream = capture
        try await capture.startCapture()
    }
}

@MainActor func command(_ action: String) async throws {
    if action == "output" {
        var address = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyDefaultOutputDevice, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
        var device = AudioDeviceID(0), size = UInt32(MemoryLayout<AudioDeviceID>.size)
        guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &address, 0, nil, &size, &device) == noErr else { fail() }
        if device == 0 { try emit(""); return }
        address.mSelector = kAudioDevicePropertyDeviceUID
        var uid: Unmanaged<CFString>?
        size = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
        guard AudioObjectGetPropertyData(device, &address, 0, nil, &size, &uid) == noErr, let uid else { fail() }
        try emit(uid.takeUnretainedValue() as String)
        return
    }
    let request = try JSONDecoder().decode(Request.self, from: FileHandle.standardInput.readDataToEndOfFile())
    if action == "enumerate" || action == "applications" {
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: action == "enumerate")
        if action == "applications" {
            let protectedPids = protectedApps(in: content, exclusions: [])
            let apps = content.applications.filter {
                !$0.bundleIdentifier.isEmpty && !protectedPids.contains($0.processID)
            }
            var seen = Set<String>()
            try emit(apps.filter { seen.insert($0.bundleIdentifier).inserted }.map { Application(id: $0.bundleIdentifier, label: $0.applicationName) })
        } else {
            var items = content.displays.enumerated().map { index, display in
                let filter = SCContentFilter(display: display, excludingWindows: [])
                let width = Int(ceil(filter.contentRect.width * CGFloat(filter.pointPixelScale)))
                let height = Int(ceil(filter.contentRect.height * CGFloat(filter.pointPixelScale)))
                return Item(kind: "monitor", id: display.displayID, label: displayLabel(display.displayID, index: index, width: width, height: height), width: width, height: height, pid: 0)
            }
            items += content.windows.compactMap { window -> Item? in
                guard window.windowLayer == 0,
                      let owningApp = window.owningApplication,
                      !owningApp.bundleIdentifier.hasPrefix("app.podetelar.") else { return nil }
                let filter = SCContentFilter(desktopIndependentWindow: window)
                let width = Int(ceil(filter.contentRect.width * CGFloat(filter.pointPixelScale)))
                let height = Int(ceil(filter.contentRect.height * CGFloat(filter.pointPixelScale)))
                guard width >= 144, height >= 128 else { return nil }
                return Item(kind: "window", id: window.windowID, label: windowLabel(window), width: width, height: height, pid: owningApp.processID)
            }
            try emit(items)
        }
    } else if action == "validate" {
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: false)
        let valid: Bool
        if request.kind == "window", let id = request.id, let pid = request.pid, pid > 0 {
            valid = content.windows.contains { window in
                window.windowID == id
                    && window.owningApplication?.processID == pid
            }
        } else if request.kind == "monitor", let id = request.id {
            valid = content.displays.contains { $0.displayID == id }
        } else {
            valid = false
        }
        try emit(valid)
    } else if action == "identity" {
        guard let app = NSRunningApplication(processIdentifier: Int32(request.id ?? 0)) else { fail() }
        try emit(birth(app))
    } else {
        let capture = Capture(audio: action == "audio")
        try await capture.start(request)
        while getppid() != 1 {
            try await Task.sleep(nanoseconds: 1_000_000_000)
            try await capture.refreshAudio(request)
            withExtendedLifetime(capture) {}
        }
    }
}

// The app host receives Launch Services URL events, leaving invitations out of
// Velopack startup logging. Secondary bootstraps forward through authenticated IPC.
final class Host: NSObject, NSApplicationDelegate {
    var child: Process?
    var pending: URL?
    func application(_ application: NSApplication, open urls: [URL]) {
        guard urls.count == 1, let url = urls.first, url.scheme == "podetelar", url.absoluteString.utf8.count <= 4096 else { return }
        if child == nil { pending = url } else { launch(url, primary: false) }
    }
    func applicationDidFinishLaunching(_ notification: Notification) {
        // Refresh this bundle's URL claims after an upgrade removes an old scheme.
        LSRegisterURL(Bundle.main.bundleURL as CFURL, true)
        DispatchQueue.main.async { self.launch(self.pending, primary: true) }
    }
    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        // Closing the media UI owns graceful shutdown. Do not kill it mid-capture.
        if child != nil { return .terminateCancel }
        return .terminateNow
    }
    func launch(_ link: URL?, primary: Bool) {
        let process = Process()
        process.executableURL = Bundle.main.executableURL!.deletingLastPathComponent().appendingPathComponent("PodeTelarInstalled")
        process.arguments = link.map { ["--browser-link", $0.absoluteString] } ?? []
        process.standardOutput = FileHandle.nullDevice; process.standardError = FileHandle.nullDevice
        if primary {
            child = process
            process.terminationHandler = { _ in DispatchQueue.main.async { self.child = nil; NSApplication.shared.terminate(nil) } }
        }
        do { try process.run() } catch { if primary { child = nil; NSApplication.shared.terminate(nil) } }
    }
}
if CommandLine.arguments.count > 1 {
    let action = CommandLine.arguments[1]
    let app = NSApplication.shared
    app.setActivationPolicy(.prohibited)
    Task { @MainActor in do { try await command(action); exit(0) } catch {
        let code = (error as NSError).code
        FileHandle.standardError.write(Data("macOS capture error code: \(code)\n".utf8)); fail()
    } }
    app.run()
} else {
    let app = NSApplication.shared
    let host = Host()
    app.setActivationPolicy(.accessory)
    app.delegate = host
    app.run()
}
