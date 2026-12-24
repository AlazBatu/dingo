import AVFoundation

/// `buffer` with one channel, `nil` when it does not hold floats. AVAudioConverter turns several channels into silence when it does not
/// know them as stereo, and reports no error. The echo cancellation of macOS delivers up to nine.
/// Two channels are mixed, since each can carry another speaker. Of more, the loudest is used: they
/// carry the same sound, or belong to an audio interface with one microphone connected.
private func oneChannel(_ buffer: AVAudioPCMBuffer) -> AVAudioPCMBuffer? {
    guard let channels = buffer.floatChannelData,
          let format = AVAudioFormat(standardFormatWithSampleRate: buffer.format.sampleRate, channels: 1),
          let mono = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: max(1, buffer.frameLength)),
          let target = mono.floatChannelData
    else { return nil }
    let frames = Int(buffer.frameLength)
    // Interleaved channels lie in one block and are `stride` samples apart.
    let interleaved = buffer.format.isInterleaved
    let step = buffer.stride
    func sample(_ channel: Int, _ frame: Int) -> Float {
        interleaved ? channels[0][frame * step + channel] : channels[channel][frame * step]
    }
    mono.frameLength = buffer.frameLength
    if buffer.format.channelCount == 2 {
        for frame in 0..<frames { target[0][frame] = (sample(0, frame) + sample(1, frame)) / 2 }
        return mono
    }
    var best = 0
    var most: Float = -1
    for channel in 0..<Int(buffer.format.channelCount) {
        var energy: Float = 0
        for frame in 0..<frames { energy += sample(channel, frame) * sample(channel, frame) }
        if energy > most { (best, most) = (channel, energy) }
    }
    for frame in 0..<frames { target[0][frame] = sample(best, frame) }
    return mono
}

/// `buffer` in `format`, which has one channel. `nil` when it cannot be converted.
func toMono(_ buffer: AVAudioPCMBuffer, format: AVAudioFormat, converter: inout AVAudioConverter?) -> AVAudioPCMBuffer? {
    let input = buffer.format.channelCount > 1 ? oneChannel(buffer) ?? buffer : buffer
    if converter == nil || converter?.inputFormat != input.format {
        converter = AVAudioConverter(from: input.format, to: format)
    }
    guard let converter else { return nil }
    let ratio = format.sampleRate / input.format.sampleRate
    let capacity = max(1, AVAudioFrameCount(Double(input.frameLength) * ratio) + 64)
    guard let output = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: capacity) else { return nil }
    var consumed = false
    var error: NSError?
    let status = converter.convert(to: output, error: &error) { _, state in
        if consumed {
            state.pointee = .noDataNow
            return nil
        }
        consumed = true
        state.pointee = .haveData
        return input
    }
    return error == nil && (status == .haveData || status == .inputRanDry) ? output : nil
}
