// MIT. Explicit local audio/window qualification fixture; never packaged.
import AppKit
import AVFoundation
// Exit before the first audio inventory, leaving a helper with PPID 1.
// Limit the helper's lifetime even if the qualification script is interrupted.
if CommandLine.arguments.count == 3 && CommandLine.arguments[1] == "--orphan" {
    let child = Process()
    child.executableURL = URL(fileURLWithPath: CommandLine.arguments[2])
    child.arguments = ["--short-lived"]
    child.standardOutput = FileHandle.nullDevice
    child.standardError = FileHandle.nullDevice
    try child.run()
    print(child.processIdentifier)
    exit(0)
}
if CommandLine.arguments.contains("--short-lived") {
    DispatchQueue.global().asyncAfter(deadline: .now() + 12) { exit(0) }
}
let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let window = NSWindow(contentRect: NSRect(x:80,y:80,width:640,height:360), styleMask:[.titled,.closable], backing:.buffered, defer:false)
// Keep the test window selectable if the active Space changes between
// discovery and publication, including between hardware codec runs.
window.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
window.title = "PodeTelar qualification"
let view = NSView(frame:NSRect(x:0,y:0,width:640,height:360))
view.wantsLayer = true
view.layer?.backgroundColor = NSColor.systemBlue.cgColor
window.contentView = view
window.orderFrontRegardless()
var light = false
let timer = Timer.scheduledTimer(withTimeInterval:0.25,repeats:true) { _ in
    light.toggle(); view.layer?.backgroundColor = (light ? NSColor.white : NSColor.systemBlue).cgColor
}
let engine = AVAudioEngine()
let format = AVAudioFormat(standardFormatWithSampleRate:48000,channels:2)!
let frequency = Double(ProcessInfo.processInfo.environment["PODETELAR_TEST_FREQUENCY"] ?? "440") ?? 440
let volume = Double(ProcessInfo.processInfo.environment["PODETELAR_TEST_VOLUME"] ?? "0.005") ?? 0.005
guard frequency >= 100 && frequency <= 4000 && volume > 0 && volume <= 0.02 else { exit(1) }
var clock = 0.0
let source = AVAudioSourceNode(format:format) { _,_,count,list in
    let buffers = UnsafeMutableAudioBufferListPointer(list)
    for frame in 0..<Int(count) {
        for channel in 0..<min(2,buffers.count) {
            buffers[channel].mData?.assumingMemoryBound(to:Float.self)[frame] = Float(sin(clock * 2 * .pi * frequency * (channel == 0 ? 1 : 2) / 48000) * volume)
        }
        clock += 1
    }
    return noErr
}
engine.attach(source)
engine.connect(source,to:engine.mainMixerNode,format:format)
do { try engine.start() } catch { exit(1) }
if CommandLine.arguments.contains("--burst") {
    engine.pause()
    DispatchQueue.global().async {
        guard readLine() != nil else { exit(1) }
        DispatchQueue.main.async {
            do { try engine.start() } catch { exit(1) }
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.18) { engine.pause() }
        }
    }
}
FileHandle.standardOutput.write(Data("ready\n".utf8))
app.run()
