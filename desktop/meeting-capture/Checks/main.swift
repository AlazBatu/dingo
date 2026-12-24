// Checks `toMono` with made-up sound, without a microphone or Xcode:
//   swiftc Sources/Sound.swift Checks/main.swift -o /tmp/sound-check && /tmp/sound-check
import AVFoundation

let speech = AVAudioFormat(commonFormat: .pcmFormatInt16, sampleRate: 16_000, channels: 1, interleaved: true)!

/// Level of a tone of level 0.21 after the conversion, when only the channels in `live` carry it.
func level(channels: Int, live: Set<Int>, interleaved: Bool) -> Double {
    let layout = AVAudioChannelLayout(layoutTag: kAudioChannelLayoutTag_DiscreteInOrder | UInt32(channels))!
    let format = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: 48_000, interleaved: interleaved, channelLayout: layout)
    var converter: AVAudioConverter?
    var (sum, count, time) = (0.0, 0, 0.0)
    for _ in 0..<20 {
        let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: 4_800)!
        buffer.frameLength = 4_800
        for frame in 0..<4_800 {
            let value = Float(sin(time * 2 * .pi * 300) * 0.3)
            time += 1 / 48_000
            for channel in 0..<channels {
                let sound = live.contains(channel) ? value : 0
                if interleaved {
                    buffer.floatChannelData![0][frame * channels + channel] = sound
                } else {
                    buffer.floatChannelData![channel][frame] = sound
                }
            }
        }
        guard let output = toMono(buffer, format: speech, converter: &converter) else { continue }
        for frame in 0..<Int(output.frameLength) {
            let value = Double(output.int16ChannelData![0][frame]) / 32_768
            sum += value * value
        }
        count += Int(output.frameLength)
    }
    return count == 0 ? 0 : (sum / Double(count)).squareRoot()
}

var failed = false
for channels in [1, 2, 3, 4, 9] {
    for interleaved in [false, true] {
        for live in [Set(0..<channels), [channels - 1]] {
            let result = level(channels: channels, live: live, interleaved: interleaved)
            // Two channels are mixed, so one of them alone has half the level.
            let expected = channels == 2 && live.count == 1 ? 0.106 : 0.212
            let ok = abs(result - expected) < 0.01
            failed = failed || !ok
            print("\(ok ? "ok  " : "FAIL")  \(channels) channels, sound on \(live.count), interleaved \(interleaved): \(String(format: "%.3f", result))")
        }
    }
}
exit(failed ? 1 : 0)
