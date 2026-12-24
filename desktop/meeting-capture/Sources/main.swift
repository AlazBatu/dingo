import AVFoundation
import CoreAudio
import CoreMedia
import Foundation
import ScreenCaptureKit

// Streams mono signed 16-bit LE PCM @ 16 kHz to stdout.
// Never writes audio files to disk.
// Exit codes: 0 ok, 2 unsupported macOS, 4 bad args, 5 runtime error, 6 permission denied,
// 7 no microphone connected.
private let targetRate: Double = 16_000
private let outFormat = AVAudioFormat(
    commonFormat: .pcmFormatInt16,
    sampleRate: targetRate,
    channels: 1,
    interleaved: true
)!

private func writePCM(_ buffer: AVAudioPCMBuffer) -> Bool {
    guard let channel = buffer.int16ChannelData else { return true }
    let byteCount = Int(buffer.frameLength) * MemoryLayout<Int16>.size
    if byteCount == 0 { return true }
    let data = Data(bytes: channel[0], count: byteCount)
    do {
        try FileHandle.standardOutput.write(contentsOf: data)
        return true
    } catch {
        return false
    }
}

private func convertAndWrite(buffer: AVAudioPCMBuffer, converter: inout AVAudioConverter?, onBrokenPipe: () -> Void) {
    if converter == nil || converter?.inputFormat != buffer.format {
        converter = AVAudioConverter(from: buffer.format, to: outFormat)
    }
    guard let conv = converter else { return }
    let ratio = targetRate / buffer.format.sampleRate
    let capacity = max(1, AVAudioFrameCount(Double(buffer.frameLength) * ratio) + 64)
    guard let outBuf = AVAudioPCMBuffer(pcmFormat: outFormat, frameCapacity: capacity) else { return }
    var consumed = false
    var error: NSError?
    let status = conv.convert(to: outBuf, error: &error) { _, outStatus in
        if consumed {
            outStatus.pointee = .noDataNow
            return nil
        }
        consumed = true
        outStatus.pointee = .haveData
        return buffer
    }
    if error == nil && (status == .haveData || status == .inputRanDry) {
        if !writePCM(outBuf) {
            onBrokenPipe()
        }
    }
}

/// Waits asynchronously until SIGTERM, SIGINT, or an explicit trigger fires.
/// Cancels both DispatchSources cleanly on every exit path (no leaks).
final class StopSignal {
    private let lock = NSLock()
    private var triggered = false
    private var continuation: CheckedContinuation<Void, Never>?
    private var sources: [DispatchSourceSignal] = []

    init() {
        signal(SIGTERM, SIG_IGN)
        signal(SIGINT, SIG_IGN)
        let term = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .global())
        let intr = DispatchSource.makeSignalSource(signal: SIGINT, queue: .global())
        term.setEventHandler { [weak self] in self?.fire() }
        intr.setEventHandler { [weak self] in self?.fire() }
        sources = [term, intr]
        term.resume()
        intr.resume()
    }

    deinit {
        fire()
    }

    var isTriggered: Bool {
        lock.lock()
        defer { lock.unlock() }
        return triggered
    }

    func fire() {
        lock.lock()
        if triggered {
            lock.unlock()
            return
        }
        triggered = true
        let cont = continuation
        continuation = nil
        let active = sources
        sources = []
        lock.unlock()
        for src in active { src.cancel() }
        cont?.resume()
    }

    func wait() async {
        await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
            lock.lock()
            if triggered {
                lock.unlock()
                cont.resume()
                return
            }
            continuation = cont
            lock.unlock()
        }
    }
}

/// Returns true only when macOS default output is the built-in Mac speakers (`ispk`).
/// Keeps Voice Processing AEC off for Bluetooth/wired headphones so audio quality is never degraded.
private func isBuiltInSpeakerOutput() -> Bool {
    var deviceID = AudioDeviceID(0)
    var size = UInt32(MemoryLayout<AudioDeviceID>.size)
    var addr = AudioObjectPropertyAddress(
        mSelector: kAudioHardwarePropertyDefaultOutputDevice,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain
    )
    guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &addr, 0, nil, &size, &deviceID) == noErr,
          deviceID != kAudioObjectUnknown
    else { return false }

    var transport: UInt32 = 0
    size = UInt32(MemoryLayout<UInt32>.size)
    addr = AudioObjectPropertyAddress(
        mSelector: kAudioDevicePropertyTransportType,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain
    )
    guard AudioObjectGetPropertyData(deviceID, &addr, 0, nil, &size, &transport) == noErr,
          transport == kAudioDeviceTransportTypeBuiltIn
    else { return false }

    var source: UInt32 = 0
    size = UInt32(MemoryLayout<UInt32>.size)
    addr = AudioObjectPropertyAddress(
        mSelector: kAudioDevicePropertyDataSource,
        mScope: kAudioDevicePropertyScopeOutput,
        mElement: kAudioObjectPropertyElementMain
    )
    if AudioObjectGetPropertyData(deviceID, &addr, 0, nil, &size, &source) == noErr {
        let internalSpeakers: UInt32 = 0x6973_706B // 'ispk'
        return source == internalSpeakers
    }
    return true
}

private func hasInputDevice() -> Bool {
    var deviceID = AudioDeviceID(kAudioObjectUnknown)
    var size = UInt32(MemoryLayout<AudioDeviceID>.size)
    var addr = AudioObjectPropertyAddress(
        mSelector: kAudioHardwarePropertyDefaultInputDevice,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain
    )
    return AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &addr, 0, nil, &size, &deviceID) == noErr
        && deviceID != kAudioObjectUnknown
}

private func runMic(stop: StopSignal) async throws {
    // Without a device, AVAudioEngine reports a made-up format and installTap aborts the process.
    guard hasInputDevice() else { exit(7) }
    let status = AVCaptureDevice.authorizationStatus(for: .audio)
    if status == .denied || status == .restricted {
        exit(6)
    }
    if status == .notDetermined {
        let granted = await withCheckedContinuation { (cont: CheckedContinuation<Bool, Never>) in
            AVCaptureDevice.requestAccess(for: .audio) { ok in cont.resume(returning: ok) }
        }
        if !granted { exit(6) }
    }
    if stop.isTriggered { return }

    let engine = AVAudioEngine()
    let input = engine.inputNode
    if isBuiltInSpeakerOutput() {
        try? input.setVoiceProcessingEnabled(true)
    }
    let format = input.outputFormat(forBus: 0)
    guard format.sampleRate > 0 && format.channelCount > 0 else { exit(5) }
    var converter: AVAudioConverter?
    input.installTap(onBus: 0, bufferSize: 2048, format: format) { buffer, _ in
        convertAndWrite(buffer: buffer, converter: &converter) { stop.fire() }
    }
    engine.prepare()
    try engine.start()

    await stop.wait()
    input.removeTap(onBus: 0)
    engine.stop()
}

@available(macOS 13.0, *)
final class SystemAudioDelegate: NSObject, SCStreamOutput, SCStreamDelegate {
    private var converter: AVAudioConverter?
    private let stop: StopSignal

    init(stop: StopSignal) {
        self.stop = stop
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .audio, sampleBuffer.isValid else { return }
        guard let desc = CMSampleBufferGetFormatDescription(sampleBuffer),
              let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(desc)?.pointee,
              let fmt = AVAudioFormat(streamDescription: [asbd].withUnsafeBufferPointer { $0.baseAddress! })
        else { return }
        let frames = CMSampleBufferGetNumSamples(sampleBuffer)
        guard frames > 0,
              let pcm = AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: AVAudioFrameCount(frames))
        else { return }
        pcm.frameLength = AVAudioFrameCount(frames)
        let status = CMSampleBufferCopyPCMDataIntoAudioBufferList(
            sampleBuffer, at: 0, frameCount: Int32(frames), into: pcm.mutableAudioBufferList
        )
        guard status == noErr else { return }
        convertAndWrite(buffer: pcm, converter: &converter) { [weak self] in self?.stop.fire() }
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        stop.fire()
    }
}

@available(macOS 13.0, *)
private func runSystem(stop: StopSignal) async throws {
    let content: SCShareableContent
    do {
        content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
    } catch {
        exit(6)
    }
    if stop.isTriggered { return }
    guard let display = content.displays.first else { exit(5) }
    let filter = SCContentFilter(display: display, excludingApplications: [], exceptingWindows: [])
    let config = SCStreamConfiguration()
    config.capturesAudio = true
    config.excludesCurrentProcessAudio = true
    config.sampleRate = 48_000
    config.channelCount = 2
    // Minimal video dimensions because ScreenCaptureKit requires non-zero frame size.
    config.width = 2
    config.height = 2
    config.minimumFrameInterval = CMTime(value: 1, timescale: 1)

    let delegate = SystemAudioDelegate(stop: stop)
    let queue = DispatchQueue(label: "dingo.meeting.system-audio")
    let stream = SCStream(filter: filter, configuration: config, delegate: delegate)
    try stream.addStreamOutput(delegate, type: .audio, sampleHandlerQueue: queue)
    try await stream.startCapture()

    await stop.wait()
    try? await stream.stopCapture()
}

@main
struct MeetingCapture {
    static func main() async {
        signal(SIGPIPE, SIG_IGN)
        guard #available(macOS 13.0, *) else { exit(2) }
        let args = Array(CommandLine.arguments.dropFirst())
        if args.first == "--check" { return }
        guard args.count >= 2, args[0] == "--mode" else { exit(4) }
        let stop = StopSignal()
        do {
            switch args[1] {
            case "mic":
                try await runMic(stop: stop)
            case "system":
                try await runSystem(stop: stop)
            default:
                exit(4)
            }
        } catch {
            exit(5)
        }
        stop.fire()
    }
}
