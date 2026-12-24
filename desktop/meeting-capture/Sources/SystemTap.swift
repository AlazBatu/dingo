import AVFoundation
import CoreAudio

private struct CoreAudioError: Error {
    let step: String
    let status: OSStatus
}

private func check(_ step: String, _ status: OSStatus) throws {
    if status != noErr { throw CoreAudioError(step: step, status: status) }
}

/// Records what all apps play. macOS asks for "system audio recording" with an ordinary question
/// when the recording starts, unlike ScreenCaptureKit, which needs the right to record the screen.
/// Until the user agrees the tap delivers silence; no public call tells the difference.
@available(macOS 14.4, *)
func runSystemTap(stop: StopSignal) async throws {
    let description = CATapDescription(monoGlobalTapButExcludeProcesses: [])
    description.name = "Dingo meeting"
    description.isPrivate = true
    var tap = AudioObjectID(kAudioObjectUnknown)
    try check("create tap", AudioHardwareCreateProcessTap(description, &tap))
    defer { AudioHardwareDestroyProcessTap(tap) }

    // No output device in it, so that plugging in headphones does not end the recording.
    let settings: [String: Any] = [
        kAudioAggregateDeviceNameKey: "Dingo meeting",
        kAudioAggregateDeviceUIDKey: UUID().uuidString,
        kAudioAggregateDeviceIsPrivateKey: true,
        kAudioAggregateDeviceTapListKey: [
            [kAudioSubTapUIDKey: description.uuid.uuidString, kAudioSubTapDriftCompensationKey: true]
        ],
    ]
    var device = AudioObjectID(kAudioObjectUnknown)
    try check("create device", AudioHardwareCreateAggregateDevice(settings as CFDictionary, &device))
    defer { AudioHardwareDestroyAggregateDevice(device) }

    var address = AudioObjectPropertyAddress(
        mSelector: kAudioTapPropertyFormat,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain
    )
    var stream = AudioStreamBasicDescription()
    var size = UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
    try check("read format", AudioObjectGetPropertyData(tap, &address, 0, nil, &size, &stream))
    guard let format = AVAudioFormat(streamDescription: &stream) else {
        throw CoreAudioError(step: "read format", status: kAudioHardwareUnsupportedOperationError)
    }

    var converter: AVAudioConverter?
    var proc: AudioDeviceIOProcID?
    let queue = DispatchQueue(label: "dingo.meeting.system-tap")
    try check("create reader", AudioDeviceCreateIOProcIDWithBlock(&proc, device, queue) { _, input, _, _, _ in
        guard let buffer = AVAudioPCMBuffer(pcmFormat: format, bufferListNoCopy: input, deallocator: nil) else { return }
        convertAndWrite(buffer: buffer, converter: &converter) { stop.fire() }
    })
    guard let proc else { throw CoreAudioError(step: "create reader", status: kAudioHardwareUnspecifiedError) }
    defer { AudioDeviceDestroyIOProcID(device, proc) }
    try check("start", AudioDeviceStart(device, proc))
    defer { AudioDeviceStop(device, proc) }

    await stop.wait()
}
