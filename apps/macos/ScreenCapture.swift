// MIT. Native macOS capture helper and Launch Services host. No authority is logged.
import AppKit
import ScreenCaptureKit
import CoreMedia
import CoreVideo
import CoreAudio
import CoreServices
import Darwin
import os

struct Request: Decodable {
    let action: String
    var kind: String?; var id: UInt32?; var width: Int?; var height: Int?; var fps: Int?
    var application: String?; var pid: Int32?; var created: UInt64?; var exclusions: [String]?
    var ownerPid: Int32?; var ownerCreated: UInt64?; var audioControl: Bool?
}
struct Item: Encodable {
    let kind: String; let id: UInt32; let label: String; let width: Int; let height: Int; let pid: Int32
}
struct Application: Encodable { let id: String; let label: String }
struct WindowIdentity: Encodable { let created: UInt64; let protected: Bool }
struct ProcessIdentity: Equatable, Comparable, Hashable {
    let pid: Int32
    let started: UInt64
    static func < (lhs: ProcessIdentity, rhs: ProcessIdentity) -> Bool {
        lhs.pid != rhs.pid ? lhs.pid < rhs.pid : lhs.started < rhs.started
    }
}
enum AncestryStatus { case protected, allowed, unknown }
func processInfo(_ pid: Int32) -> (ppid: Int32, started: UInt64)? {
    guard pid > 1 else { return nil }
    var info = proc_bsdinfo()
    let count = proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, Int32(MemoryLayout<proc_bsdinfo>.size))
    guard count == MemoryLayout<proc_bsdinfo>.size, info.pbi_start_tvsec > 0 else { return nil }
    return (Int32(info.pbi_ppid), info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}
func processPath(_ pid: Int32) -> String? {
    guard pid > 1 else { return nil }
    var buffer = [CChar](repeating: 0, count: 4096)
    let length = proc_pidpath(pid, &buffer, UInt32(buffer.count))
    guard length > 0 else { return nil }
    return String(cString: buffer)
}
func bundleInfo(forExecutablePath path: String) -> (bundleId: String?, appName: String?) {
    var url = URL(fileURLWithPath: path)
    for _ in 0..<8 {
        if url.pathExtension.lowercased() == "app" {
            let bundle = Bundle(url: url)
            let name = url.deletingPathExtension().lastPathComponent
            return (bundle?.bundleIdentifier, name)
        }
        let parent = url.deletingLastPathComponent()
        if parent.path == url.path { break }
        url = parent
    }
    return (nil, nil)
}
func isProtectedIdentifiers(bundleId: String?, name: String?, executableName: String?, exclusions: Set<String>) -> Bool {
    if let raw = bundleId, !raw.isEmpty {
        let lower = raw.lowercased()
        if lower.hasPrefix("app.podetelar.") || lower.contains("discord") || exclusions.contains(raw) {
            return true
        }
    }
    if let name = name?.lowercased(), !name.isEmpty {
        if name == "podetelar" || name.contains("discord") { return true }
    }
    if let exe = executableName?.lowercased(), !exe.isEmpty {
        if exe == "podetelar" || exe == "podetelar-publisher" || exe == "podetelarinstalled" || exe.contains("discord") {
            return true
        }
    }
    return false
}
func nodeStatus(
    _ pid: Int32,
    started: UInt64,
    ownerPid: Int32?,
    ownerCreated: UInt64?,
    exclusions: Set<String>,
    appsByPid: [Int32: SCRunningApplication]
) -> AncestryStatus {
    if pid == ProcessInfo.processInfo.processIdentifier { return .protected }
    if let ownerPid, pid == ownerPid, ownerCreated == nil || ownerCreated == started { return .protected }
    var identified = false
    if let app = appsByPid[pid] {
        if !app.bundleIdentifier.isEmpty || !app.applicationName.isEmpty { identified = true }
        if isProtectedIdentifiers(bundleId: app.bundleIdentifier, name: app.applicationName, executableName: nil, exclusions: exclusions) {
            return .protected
        }
    }
    if let running = NSRunningApplication(processIdentifier: pid) {
        if !(running.bundleIdentifier ?? "").isEmpty || !(running.localizedName ?? "").isEmpty || running.executableURL != nil {
            identified = true
        }
        if isProtectedIdentifiers(bundleId: running.bundleIdentifier, name: running.localizedName, executableName: running.executableURL?.lastPathComponent, exclusions: exclusions) {
            return .protected
        }
    }
    if let path = processPath(pid), !path.isEmpty {
        identified = true
        let exe = URL(fileURLWithPath: path).lastPathComponent
        let (bundleId, appName) = bundleInfo(forExecutablePath: path)
        if isProtectedIdentifiers(bundleId: bundleId, name: appName, executableName: exe, exclusions: exclusions) {
            return .protected
        }
    }
    // Fail closed when an ancestor has no readable identifying metadata.
    return identified ? .allowed : .unknown
}
enum InventoryError: Error { case incomplete }

// A PPID of 1 can mean either a launchd job or a reparented helper. Only the
// former has a live job in the user's launchd domain. Never log job labels.
func launchRoots() throws -> Set<ProcessIdentity> {
    let task = Process()
    let pipe = Pipe()
    task.executableURL = URL(fileURLWithPath: "/bin/launchctl")
    task.arguments = ["list"]
    task.standardInput = FileHandle.nullDevice
    task.standardError = FileHandle.nullDevice
    task.standardOutput = pipe
    let before = Date().timeIntervalSince1970 * 1_000_000
    try task.run()
    let timeout = DispatchWorkItem { if task.isRunning { task.terminate() } }
    DispatchQueue.global().asyncAfter(deadline: .now() + 1, execute: timeout)
    defer { timeout.cancel() }
    let bytes = pipe.fileHandleForReading.readDataToEndOfFile()
    task.waitUntilExit()
    guard task.terminationStatus == 0 else { throw InventoryError.incomplete }
    let roots = String(decoding: bytes, as: UTF8.self).split(whereSeparator: { $0.isNewline }).compactMap { line -> ProcessIdentity? in
        guard let field = line.split(whereSeparator: { $0.isWhitespace }).first,
              let pid = Int32(field), let info = processInfo(pid),
              info.ppid == 1, Double(info.started) < before else { return nil }
        return ProcessIdentity(pid: pid, started: info.started)
    }
    guard !roots.isEmpty else { throw InventoryError.incomplete }
    return Set(roots)
}

// Exact CoreAudio objects, not application-wide ScreenCaptureKit groups.
// Keep registered but idle clients in the tap so short sounds are captured.
struct Renderer: Hashable {
    let owner: ProcessIdentity
    let object: AudioObjectID

    func hasOutput() -> Bool {
        var property = AudioObjectPropertyAddress(mSelector: kAudioProcessPropertyIsRunningOutput,
            mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
        var active: UInt32 = 0
        var length = UInt32(MemoryLayout.size(ofValue: active))
        return AudioObjectGetPropertyData(object, &property, 0, nil, &length, &active) == noErr && active != 0
    }

    func isCurrent() -> Bool {
        var property = AudioObjectPropertyAddress(mSelector: kAudioProcessPropertyPID,
            mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
        var pid: Int32 = 0
        var length = UInt32(MemoryLayout.size(ofValue: pid))
        return AudioObjectGetPropertyData(object, &property, 0, nil, &length, &pid) == noErr
            && pid == owner.pid && processInfo(pid)?.started == owner.started
    }
}

func audioClients() throws -> Set<Renderer> {
    guard #available(macOS 14.2, *) else { return [] }
    var property = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyProcessObjectList,
        mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
    let system = AudioObjectID(kAudioObjectSystemObject)
    var size: UInt32 = 0
    let stride = UInt32(MemoryLayout<AudioObjectID>.stride)
    guard AudioObjectGetPropertyDataSize(system, &property, 0, nil, &size) == noErr,
          size.isMultiple(of: stride), size <= 1024 * 1024 else { throw InventoryError.incomplete }
    guard size > 0 else { return [] }
    var processes = [AudioObjectID](repeating: 0, count: Int(size / stride))
    guard processes.withUnsafeMutableBytes({
        AudioObjectGetPropertyData(system, &property, 0, nil, &size, $0.baseAddress!)
    }) == noErr else { throw InventoryError.incomplete }
    property.mSelector = kAudioProcessPropertyPID
    var result = Set<Renderer>()
    for object in processes.prefix(Int(size / stride)) {
        var length = UInt32(MemoryLayout<Int32>.size)
        var pid: Int32 = 0
        if AudioObjectGetPropertyData(object, &property, 0, nil, &length, &pid) == noErr,
           let info = processInfo(pid) {
            result.insert(Renderer(owner: ProcessIdentity(pid: pid, started: info.started), object: object))
        }
    }
    return result
}

// The private aggregate has only a stereo process tap. It never contains a
// physical input device. Release all resources on replacement or failed setup.
final class OutputTap {
    private var tap = AudioObjectID(0)
    private var device = AudioObjectID(0)
    private var callback: AudioDeviceIOProcID?
    private let queue = DispatchQueue(label: "app.podetelar.output-tap")

    // A format notification permanently retires this tap. Even a quick
    // 48 -> 44.1 -> 48 kHz transition invalidates all its queued packets.
    private let retired = OSAllocatedUnfairLock(initialState: false)
    private var listeners: [(AudioObjectPropertyAddress, AudioObjectPropertyListenerBlock)] = []

    private func monitorFormat(_ address: AudioObjectPropertyAddress, onRetire: @escaping () -> Void) throws {
        var property = address
        let listener: AudioObjectPropertyListenerBlock = { [retired] _, _ in
            let first = retired.withLock { invalid in
                defer { invalid = true }
                return !invalid
            }
            if first { onRetire() }
        }
        guard AudioObjectAddPropertyListenerBlock(device, &property, nil, listener) == noErr else {
            throw InventoryError.incomplete
        }
        listeners.append((address, listener))
    }

    deinit {
        for (address, listener) in listeners {
            var property = address
            AudioObjectRemovePropertyListenerBlock(device, &property, nil, listener)
        }
        if let callback {
            AudioDeviceStop(device, callback)
            AudioDeviceDestroyIOProcID(device, callback)
        }
        if device != 0 { AudioHardwareDestroyAggregateDevice(device) }
        if #available(macOS 14.2, *), tap != 0 { AudioHardwareDestroyProcessTap(tap) }
    }

    // Read on the delivery queue, never in the device I/O callback. A route
    // change can renegotiate the aggregate without changing process IDs.
    func validFormat() -> Bool {
        guard !retired.withLock({ $0 }) else { return false }
        var rate: Float64 = 0
        var size = UInt32(MemoryLayout.size(ofValue: rate))
        var property = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyNominalSampleRate,
            mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
        guard AudioObjectGetPropertyData(device, &property, 0, nil, &size, &rate) == noErr,
              rate == 48000 else { return false }
        var format = AudioStreamBasicDescription()
        size = UInt32(MemoryLayout.size(ofValue: format))
        property.mSelector = kAudioDevicePropertyStreamFormat
        property.mScope = kAudioObjectPropertyScopeInput
        return AudioObjectGetPropertyData(device, &property, 0, nil, &size, &format) == noErr
            && format.mFormatID == kAudioFormatLinearPCM && format.mSampleRate == 48000
            && format.mChannelsPerFrame == 2 && format.mBitsPerChannel == 32
            && format.mBytesPerFrame == 8 && format.mFormatFlags & kAudioFormatFlagIsFloat != 0
    }

    func start(_ members: Set<Renderer>, samples: DispatchQueue, onRetire: @escaping () -> Void, consume: @escaping (Data) -> Void) throws {
        guard #available(macOS 14.2, *), !members.isEmpty,
              members.allSatisfy({ $0.isCurrent() }) else { throw InventoryError.incomplete }
        let description = CATapDescription(stereoMixdownOfProcesses: members.map { $0.object })
        description.isPrivate = true
        #if compiler(>=6.2)
        if #available(macOS 26.0, *) { description.isProcessRestoreEnabled = false }
        #endif
        guard AudioHardwareCreateProcessTap(description, &tap) == noErr else { throw InventoryError.incomplete }
        let config: [String: Any] = [
            kAudioAggregateDeviceNameKey: "PodeTelar",
            kAudioAggregateDeviceUIDKey: UUID().uuidString,
            kAudioAggregateDeviceIsPrivateKey: true,
            kAudioAggregateDeviceTapAutoStartKey: true,
            kAudioAggregateDeviceTapListKey: [[kAudioSubTapUIDKey: description.uuid.uuidString]]
        ]
        guard AudioHardwareCreateAggregateDevice(config as CFDictionary, &device) == noErr else {
            throw InventoryError.incomplete
        }
        // Request the transport rate on our private tap-only aggregate. Never
        // change the physical device's format.
        var rate = Float64(48000)
        var rateProperty = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyNominalSampleRate,
            mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
        if !validFormat() {
            // CoreAudio applies a new rate asynchronously. Let our own change
            // settle before arming the permanent format listeners.
            let applied = DispatchSemaphore(value: 0)
            let listener: AudioObjectPropertyListenerBlock = { _, _ in applied.signal() }
            guard AudioObjectAddPropertyListenerBlock(device, &rateProperty, nil, listener) == noErr else {
                throw InventoryError.incomplete
            }
            defer { AudioObjectRemovePropertyListenerBlock(device, &rateProperty, nil, listener) }
            guard AudioObjectSetPropertyData(device, &rateProperty, 0, nil,
                      UInt32(MemoryLayout.size(ofValue: rate)), &rate) == noErr else { throw InventoryError.incomplete }
            _ = applied.wait(timeout: .now() + 1)
        }
        try monitorFormat(rateProperty, onRetire: onRetire)
        try monitorFormat(AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyStreamFormat,
            mScope: kAudioObjectPropertyScopeInput, mElement: kAudioObjectPropertyElementMain), onRetire: onRetire)
        guard validFormat() else { throw InventoryError.incomplete }

        // Copy only bounded blocks out of the I/O callback. Never wait on the
        // publisher pipe here, including during shutdown and tap replacement.
        let slots = DispatchSemaphore(value: 8)
        let result = AudioDeviceCreateIOProcIDWithBlock(&callback, device, queue) { [retired] _, input, _, _, _ in
            guard !retired.withLock({ $0 }) else { return }
            let buffers = UnsafeMutableAudioBufferListPointer(UnsafeMutablePointer(mutating: input))
            guard buffers.count == 1, let buffer = buffers.first, buffer.mNumberChannels == 2,
                  let bytes = buffer.mData, buffer.mDataByteSize > 0, buffer.mDataByteSize <= 384000,
                  buffer.mDataByteSize.isMultiple(of: 8), slots.wait(timeout: .now()) == .success else { return }
            let block = Data(bytes: bytes, count: Int(buffer.mDataByteSize))
            samples.async {
                defer { slots.signal() }
                guard !retired.withLock({ $0 }) else { return }
                var pcm = Data(count: block.count / 2)
                pcm.withUnsafeMutableBytes { output in
                    let out = output.bindMemory(to: Int16.self)
                    block.withUnsafeBytes { input in
                        for (index, value) in input.bindMemory(to: Float.self).enumerated() {
                            out[index] = Int16(max(-32768, min(32767, (value.isFinite ? value : 0) * 32767))).littleEndian
                        }
                    }
                }
                consume(pcm)
            }
        }
        guard result == noErr, let callback, AudioDeviceStart(device, callback) == noErr,
              members.allSatisfy({ $0.isCurrent() }) else { throw InventoryError.incomplete }
    }
}

func evaluateAncestry(
    for pid: Int32,
    initialInfo: (ppid: Int32, started: UInt64),
    ownerPid: Int32?,
    ownerCreated: UInt64?,
    exclusions: Set<String>,
    appsByPid: [Int32: SCRunningApplication],
    roots: Set<ProcessIdentity>,
    excludedIdentities: Set<ProcessIdentity> = [],
    requiredRoot: ProcessIdentity? = nil
) -> (status: AncestryStatus, inRequiredTree: Bool) {
    if pid == ProcessInfo.processInfo.processIdentifier || pid == getppid() {
        return (.protected, false)
    }
    var current = pid
    var info = initialInfo
    var visited = Set<Int32>()
    var inTree = false
    for _ in 0..<32 {
        guard current > 1, visited.insert(current).inserted else { return (.unknown, false) }
        if excludedIdentities.contains(ProcessIdentity(pid: current, started: info.started)) {
            return (.protected, false)
        }
        if let root = requiredRoot, current == root.pid, info.started == root.started {
            inTree = true
        }
        let status = nodeStatus(
            current,
            started: info.started,
            ownerPid: ownerPid,
            ownerCreated: ownerCreated,
            exclusions: exclusions,
            appsByPid: appsByPid
        )
        // Re-verify this node's generation after reading metadata so two PID
        // generations cannot be mixed at any ancestor hop.
        guard processInfo(current)?.started == info.started else { return (.unknown, false) }
        if status != .allowed { return (status, false) }
        let parentPid = info.ppid
        if parentPid <= 1 {
            guard roots.contains(ProcessIdentity(pid: current, started: info.started)),
                  processInfo(pid)?.started == initialInfo.started else { return (.unknown, false) }
            return (.allowed, inTree)
        }
        guard let parentInfo = processInfo(parentPid), parentInfo.started <= info.started else {
            return (.unknown, false)
        }
        current = parentPid
        info = parentInfo
    }
    return (.unknown, false)
}
func displayBaseName(_ displayID: CGDirectDisplayID, index: Int) -> String {
    let key = NSDeviceDescriptionKey("NSScreenNumber")
    if let screen = NSScreen.screens.first(where: { ($0.deviceDescription[key] as? NSNumber)?.uint32Value == displayID }) {
        let name = screen.localizedName.trimmingCharacters(in: .whitespacesAndNewlines)
        if !name.isEmpty { return name }
    }
    return "Monitor \(index + 1)"
}
func displayLabels(for displays: [SCDisplay]) -> [String] {
    let baseNames = displays.enumerated().map { index, display in
        displayBaseName(display.displayID, index: index)
    }
    var counts: [String: Int] = [:]
    for name in baseNames { counts[name, default: 0] += 1 }
    var seen: [String: Int] = [:]
    return zip(displays, baseNames).map { display, base in
        let filter = SCContentFilter(display: display, excludingWindows: [])
        let width = Int(ceil(filter.contentRect.width * CGFloat(filter.pointPixelScale)))
        let height = Int(ceil(filter.contentRect.height * CGFloat(filter.pointPixelScale)))
        let label: String
        if (counts[base] ?? 0) > 1 {
            let ordinal = seen[base, default: 0] + 1
            seen[base] = ordinal
            label = "\(base) \(ordinal)"
        } else {
            label = base
        }
        return "\(label) · \(width)×\(height)"
    }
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
    private let samples = DispatchQueue(label: "app.podetelar.capture")
    private var muted = false
    private var emptyMix = false
    private var verifying = false
    private var receivedAudio = false
    private var heldPCM: [Data] = []
    @MainActor private var interrupted = false
    @MainActor private var restarting = false
    @MainActor private var restarts = 0
    private var audioControl = false
    private var output: OutputTap?
    private var formatChanged = false
    @MainActor private var retryTapAfter = DispatchTime.now()
    @MainActor private var missedCallbacks = 0
    private var audioProcesses = Set<Renderer>()
    var excludedIdentities = Set<ProcessIdentity>()
    var consecutiveRefreshErrors = 0
    var pinnedOwnerCreated: UInt64?
    var targetWidth = 0
    var targetHeight = 0
    let audio: Bool
    init(audio: Bool) { self.audio = audio }
    func stream(_ stream: SCStream, didStopWithError error: Error) {
        // Minimizing a window can interrupt the WindowServer connection.
        // Never restart user-stopped, revoked, or otherwise failed captures.
        let reason = error as NSError
        guard !audio, reason.domain == SCStreamErrorDomain, reason.code == -3805 else { fail() }
        Task { @MainActor in
            guard self.stream === stream else { return }
            self.interrupted = true
        }
    }

    @MainActor func recoverWindow(_ request: Request) async throws {
        guard interrupted || restarting else { return }
        guard request.kind == "window", let pid = request.pid, let id = request.id else { fail() }
        let timeout = DispatchWorkItem { fail() }
        DispatchQueue.global().asyncAfter(deadline: .now() + 3, execute: timeout)
        defer { timeout.cancel() }
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: false)
        guard let window = content.windows.first(where: {
            $0.windowID == id && $0.owningApplication?.processID == pid
        }) else { fail() }
        guard window.isOnScreen else {
            restarts = 0
            return
        }
        if restarting && !interrupted {
            if samples.sync(execute: { deliveredFrame }) {
                restarting = false
                restarts = 0
                return
            }
            if restarts >= 3 { fail() }
            restarts += 1
            return
        }
        guard restarts < 3 else { fail() }
        restarts += 1
        interrupted = false
        restarting = true
        samples.sync { deliveredFrame = false }
        do {
            try await start(request)
        } catch let error as NSError where error.domain == SCStreamErrorDomain && error.code == -3805 {
            // The replacement stream can itself be interrupted while the
            // window finishes restoring. Charge this to the same retry budget.
            interrupted = true
            if restarts >= 3 { throw error }
        }
    }

    private var deliveredFrame = false
    func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer, of type: SCStreamOutputType) {
        guard sample.isValid else { return }
        var data = Data()
        if type == .screen && !audio {
            guard let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
                  let status = attachments.first?[.status] as? Int,
                  status == SCFrameStatus.complete.rawValue,
                  let image = sample.imageBuffer else { return }
            guard CVPixelBufferLockBaseAddress(image, .readOnly) == kCVReturnSuccess else { fail() }
            defer { CVPixelBufferUnlockBaseAddress(image, .readOnly) }
            guard CVPixelBufferGetPixelFormatType(image) == kCVPixelFormatType_32BGRA,
                  let base = CVPixelBufferGetBaseAddress(image) else { fail() }
            let width = CVPixelBufferGetWidth(image), height = CVPixelBufferGetHeight(image)
            let stride = CVPixelBufferGetBytesPerRow(image)
            guard width == targetWidth, height == targetHeight, width * 4 <= stride else { return }
            var copyRect: (x: Int, y: Int, w: Int, h: Int)?
            if let rect = (attachments.first?[.contentRect] as? NSDictionary).flatMap({ CGRect(dictionaryRepresentation: $0) }) {
                let rawScale = (attachments.first?[.scaleFactor] as? CGFloat) ?? 1.0
                if rawScale.isFinite, rawScale > 0,
                   rect.origin.x.isFinite, rect.origin.y.isFinite,
                   rect.size.width.isFinite, rect.size.height.isFinite,
                   rect.size.width > 0, rect.size.height > 0 {
                    let minX = (rect.origin.x * rawScale).rounded()
                    let minY = (rect.origin.y * rawScale).rounded()
                    let maxX = ((rect.origin.x + rect.size.width) * rawScale).rounded()
                    let maxY = ((rect.origin.y + rect.size.height) * rawScale).rounded()
                    if minX.isFinite, minY.isFinite, maxX.isFinite, maxY.isFinite {
                        let clampedMinX = Int(max(0, min(CGFloat(width), minX)))
                        let clampedMinY = Int(max(0, min(CGFloat(height), minY)))
                        let clampedMaxX = Int(max(0, min(CGFloat(width), maxX)))
                        let clampedMaxY = Int(max(0, min(CGFloat(height), maxY)))
                        let cw = clampedMaxX - clampedMinX
                        let ch = clampedMaxY - clampedMinY
                        if cw > 0, ch > 0, (cw < width || ch < height || clampedMinX != 0 || clampedMinY != 0) {
                            copyRect = (clampedMinX, clampedMinY, cw, ch)
                        }
                    }
                }
            }
            if let region = copyRect {
                let padX = (width - region.w) / 2
                let padY = (height - region.h) / 2
                data = Data(count: width * height * 4)
                data.withUnsafeMutableBytes { dst in
                    guard let out = dst.baseAddress else { return }
                    for row in 0..<region.h {
                        let srcRow = base.advanced(by: (region.y + row) * stride + region.x * 4)
                        let dstRow = out.advanced(by: ((padY + row) * width + padX) * 4)
                        memcpy(dstRow, srcRow, region.w * 4)
                    }
                }
            } else {
                for row in 0..<height { data.append(base.advanced(by: row * stride).assumingMemoryBound(to: UInt8.self), count: width * 4) }
            }
        } else { return }
        guard data.count <= 3840 * 2160 * 4 else { fail() }
        deliveredFrame = true
        writePacket(data)
    }

    // Run on the writer queue, including when no more PCM callbacks arrive.
    // The boundary invalidates the publisher's appsrc and WebRTC buffers.
    private func retireAudio(_ tap: OutputTap) {
        guard output === tap, !formatChanged else { return }
        formatChanged = true
        heldPCM.removeAll(keepingCapacity: true)
        writeAudioControl(nil)
    }

    private func consumeAudio(_ data: Data) {
        guard !muted && !emptyMix else { return }
        receivedAudio = true
        if verifying {
            // Bound the hold to a few normal 10 ms packets. Never publish
            // unverified PCM during a slow or stalled inventory query.
            if heldPCM.count < 12 && data.count <= 8192 { heldPCM.append(data) }
            return
        }
        writePacket(data)
    }
    private func writePacket(_ data: Data) {
        var size = UInt32(data.count).littleEndian
        do {
            try withUnsafeBytes(of: &size) { try FileHandle.standardOutput.write(contentsOf: Data($0)) }
            try FileHandle.standardOutput.write(contentsOf: data)
        } catch { fail() }
    }
    // Serialize filter transitions with PCM writes. The high bit distinguishes
    // an inventory boundary from the bounded payload length. Legacy standalone
    // audio probes receive only PCM packets.
    @MainActor func setAudioGate(_ count: Int?) {
        samples.sync {
            verifying = false
            heldPCM.removeAll(keepingCapacity: true)
            muted = count == nil
            emptyMix = count == 0
            writeAudioControl(count)
        }
    }
    private func writeAudioControl(_ count: Int?) {
        guard audioControl else { return }
        var header = (count.map { 0x80000000 | UInt32($0) } ?? UInt32.max).littleEndian
        do {
            try withUnsafeBytes(of: &header) { try FileHandle.standardOutput.write(contentsOf: Data($0)) }
        } catch { fail() }
    }
    @MainActor func audioFilter(_ request: Request, _ content: SCShareableContent) throws -> Set<Renderer> {
        guard #available(macOS 14.2, *) else { return [] }
        guard let roots = try? launchRoots() else { return [] }
        let exclusions = Set(request.exclusions ?? [])
        let ownerCreated = request.ownerCreated ?? pinnedOwnerCreated
        let appsByPid = Dictionary(content.applications.map { ($0.processID, $0) }, uniquingKeysWith: { first, _ in first })
        // Prune exited processes from remembered exclusions while keeping surviving reparented children excluded.
        excludedIdentities = excludedIdentities.filter { identity in
            if let current = processInfo(identity.pid) { return current.started == identity.started }
            return kill(identity.pid, 0) == 0 || errno != ESRCH
        }
        func eligible(_ identity: ProcessIdentity, root: ProcessIdentity? = nil) -> Bool {
            let pid = identity.pid
            guard let info = processInfo(pid), info.started == identity.started else { return false }
            let evaluated = evaluateAncestry(
                for: pid, initialInfo: info, ownerPid: request.ownerPid, ownerCreated: ownerCreated,
                exclusions: exclusions, appsByPid: appsByPid, roots: roots,
                excludedIdentities: excludedIdentities, requiredRoot: root
            )
            if evaluated.status == .protected { excludedIdentities.insert(identity) }
            guard evaluated.status == .allowed, root == nil || evaluated.inRequiredTree else { return false }
            if let app = appsByPid[pid], let running = NSRunningApplication(processIdentifier: pid),
               (running.bundleIdentifier ?? "") != app.bundleIdentifier { return false }
            return processInfo(pid)?.started == identity.started
        }

        var root: ProcessIdentity?
        if let pid = request.pid, let created = request.created {
            let selected = ProcessIdentity(pid: pid, started: created)
            guard appsByPid[pid] != nil, eligible(selected) else {
                if excludedIdentities.contains(selected) { fail() }
                throw InventoryError.incomplete
            }
            root = selected
        }
        // A window's audio renderer may not have any windows of its own.
        // Desktop capture remains restricted to attributable applications.
        let clients = (try? audioClients()) ?? []
        return clients.filter { client in
            let app = appsByPid[client.owner.pid]
            if let id = request.application, app?.bundleIdentifier != id { return false }
            guard root != nil || app != nil else { return false }
            return eligible(client.owner, root: root)
        }
    }

    // Only inventory queries have a short deadline. Starting CoreAudio may
    // show an authorization dialog with no upper bound on response time.
    @MainActor func currentRenderers(_ request: Request) async throws -> Set<Renderer> {
        let timeout = DispatchWorkItem { fail() }
        DispatchQueue.global().asyncAfter(deadline: .now() + 2, execute: timeout)
        defer { timeout.cancel() }
        if let pid = request.pid, let created = request.created {
            guard let info = processInfo(pid) else {
                if kill(pid, 0) != 0 && errno == ESRCH { fail() }
                throw InventoryError.incomplete
            }
            if info.started != created { fail() }
        }
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: false)
        return try audioFilter(request, content)
    }

    @MainActor func installAudio(_ members: Set<Renderer>, request: Request) async throws {
        setAudioGate(nil)
        samples.sync {
            output = nil
            formatChanged = false
            receivedAudio = false
        }
        audioProcesses = []
        missedCallbacks = 0
        guard !members.isEmpty, DispatchTime.now() >= retryTapAfter else {
            setAudioGate(0)
            return
        }

        // No tap is authorized to forward PCM while permission is pending.
        // Keep the publisher's muted watchdog alive independently of CoreAudio.
        let heartbeat = DispatchSource.makeTimerSource(queue: samples)
        heartbeat.schedule(deadline: .now() + 1, repeating: 1)
        heartbeat.setEventHandler { [weak self] in
            guard let self, self.muted else { return }
            if getppid() == 1 { fail() }
            self.writeAudioControl(nil)
        }
        heartbeat.resume()
        defer { heartbeat.cancel() }
        let tap = OutputTap()
        let started = await withCheckedContinuation { continuation in
            let setup = DispatchWorkItem { [self, tap] in
                do {
                    let boundary = DispatchWorkItem { [weak self, weak tap] in
                        if let tap { self?.retireAudio(tap) }
                    }
                    try tap.start(members, samples: samples, onRetire: { [samples] in
                        samples.async(execute: boundary)
                    }) { [weak self, weak tap] data in
                        guard let self, let tap, self.output === tap, !self.formatChanged else { return }
                        guard tap.validFormat() else {
                            self.retireAudio(tap)
                            return
                        }
                        self.consumeAudio(data)
                    }
                    continuation.resume(returning: true)
                } catch { continuation.resume(returning: false) }
            }
            DispatchQueue.global(qos: .userInitiated).async(execute: setup)
        }
        guard started else {
            // Permission denied or device unavailable. Keep the video and
            // retry quietly in case access or the output route changes.
            retryTapAfter = .now() + 10
            setAudioGate(0)
            return
        }
        // Never activate a stale selection after a long permission prompt.
        guard try await currentRenderers(request) == members else {
            setAudioGate(0)
            return
        }
        samples.sync {
            guard tap.validFormat() else { return }
            output = tap
            muted = false
            emptyMix = false
            audioProcesses = members
            writeAudioControl(members.count)
        }
    }

    @MainActor func refreshAudio(_ request: Request) async throws {
        guard audio else { return }
        let received = samples.sync { () -> Bool in
            verifying = true
            defer { receivedAudio = false }
            return receivedAudio
        }
        do {
            let processes = try await currentRenderers(request)
            let active = processes.contains(where: { $0.hasOutput() })
            missedCallbacks = !received && active ? missedCallbacks + 1 : 0
            let invalid = samples.sync { formatChanged || output?.validFormat() == false }
            if processes != audioProcesses || consecutiveRefreshErrors != 0 || invalid || missedCallbacks >= 2 {
                try await installAudio(processes, request: request)
            } else {
                samples.sync {
                    verifying = false
                    defer { heldPCM.removeAll(keepingCapacity: true) }
                    guard !formatChanged else { return }
                    for packet in heldPCM {
                        guard output?.validFormat() == true else { return }
                        writePacket(packet)
                    }
                    // Idle clients and devices waiting for authorization may
                    // not produce callbacks. A missing active tap is rebuilt.
                    if !received && !receivedAudio { writeAudioControl(processes.count) }
                }
            }
            consecutiveRefreshErrors = 0
        } catch {
            setAudioGate(nil)
            consecutiveRefreshErrors += 1
            if consecutiveRefreshErrors >= 5 { throw error }
        }
    }
    @MainActor func start(_ request: Request) async throws {
        if let ownerPid = request.ownerPid {
            pinnedOwnerCreated = request.ownerCreated ?? processInfo(ownerPid)?.started
            guard pinnedOwnerCreated != nil else { fail() }
        }
        if audio {
            audioControl = request.audioControl == true
            setAudioGate(0)
            try await refreshAudio(request)
            return
        }
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: false)
        let filter: SCContentFilter
        if request.kind == "window" {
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
        // Match the publisher's orientation-independent 4K envelope. A silent
        // clamp changes the packet length and breaks the fixed-size BGRA pipe.
        targetWidth = request.width ?? 1920
        targetHeight = request.height ?? 1080
        guard (2...3840).contains(max(targetWidth, targetHeight)),
              (2...2160).contains(min(targetWidth, targetHeight)) else { fail() }
        config.width = targetWidth
        config.height = targetHeight
        config.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(max(1, min(120, request.fps ?? 60))))
        config.pixelFormat = kCVPixelFormatType_32BGRA
        config.queueDepth = 3
        config.showsCursor = true
        config.scalesToFit = true
        config.preservesAspectRatio = true
        config.capturesAudio = false
        let capture = SCStream(filter: filter, configuration: config, delegate: self)
        try capture.addStreamOutput(self, type: .screen, sampleHandlerQueue: samples)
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
    // Check in the process that actually uses ScreenCaptureKit. Enumerating
    // shareable content can itself present a system prompt. EX_NOPERM is
    // distinct from transient service failures in the publisher protocol.
    guard CGPreflightScreenCaptureAccess() else { exit(EX_NOPERM) }
    if action == "enumerate" || action == "applications" {
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: action == "enumerate")
        if action == "applications" {
            let appsByPid = Dictionary(content.applications.map { ($0.processID, $0) }, uniquingKeysWith: { first, _ in first })
            let ownerCreated = request.ownerCreated ?? request.ownerPid.flatMap { processInfo($0)?.started }
            let roots = try launchRoots()
            let apps = content.applications.filter { candidate in
                guard !candidate.bundleIdentifier.isEmpty, let info = processInfo(candidate.processID) else { return false }
                return evaluateAncestry(
                    for: candidate.processID,
                    initialInfo: info,
                    ownerPid: request.ownerPid,
                    ownerCreated: ownerCreated,
                    exclusions: [],
                    appsByPid: appsByPid,
                    roots: roots
                ).status == .allowed
            }
            var seen = Set<String>()
            try emit(apps.filter { seen.insert($0.bundleIdentifier).inserted }.map { Application(id: $0.bundleIdentifier, label: $0.applicationName) })
        } else {
            let labels = displayLabels(for: content.displays)
            var items = zip(content.displays, labels).map { display, label in
                let filter = SCContentFilter(display: display, excludingWindows: [])
                let width = Int(ceil(filter.contentRect.width * CGFloat(filter.pointPixelScale)))
                let height = Int(ceil(filter.contentRect.height * CGFloat(filter.pointPixelScale)))
                return Item(kind: "monitor", id: display.displayID, label: label, width: width, height: height, pid: 0)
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
        let pid = Int32(request.id ?? 0)
        guard let info = processInfo(pid) else { fail() }
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: false)
        let appsByPid = Dictionary(content.applications.map { ($0.processID, $0) }, uniquingKeysWith: { first, _ in first })
        let exclusions = Set(request.exclusions ?? [])
        let ownerCreated = request.ownerCreated ?? request.ownerPid.flatMap { processInfo($0)?.started }
        let evaluated = evaluateAncestry(
            for: pid,
            initialInfo: info,
            ownerPid: request.ownerPid,
            ownerCreated: ownerCreated,
            exclusions: exclusions,
            appsByPid: appsByPid,
            roots: try launchRoots()
        )
        try emit(WindowIdentity(created: info.started, protected: evaluated.status != .allowed))
    } else {
        let capture = Capture(audio: action == "audio")
        try await capture.start(request)
        while getppid() != 1 {
            try await Task.sleep(nanoseconds: 1_000_000_000)
            try await capture.refreshAudio(request)
            try await capture.recoverWindow(request)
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
        if (error as NSError).domain == SCStreamErrorDomain && code == SCStreamError.Code.userDeclined.rawValue {
            exit(EX_NOPERM)
        }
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
