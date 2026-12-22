import Foundation
import WhisperKit

// One short utterance per process. No sound files, download or microphone access.
@main
struct Dictation {
    static func main() async {
        alarm(180)
        guard #available(macOS 13, *) else { exit(2) }
        let support = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Application Support")
        let variant = "openai_whisper-large-v3-v20240930_turbo"
        let relative = "models/argmaxinc/whisperkit-coreml/\(variant)"
        let roots = ["Dingo/Models", "ToplantiNotu/Modeller"].map { support.appendingPathComponent($0) }
        guard let root = roots.first(where: { base in
            ["\(relative)/AudioEncoder.mlmodelc", "\(relative)/TextDecoder.mlmodelc",
             "\(relative)/MelSpectrogram.mlmodelc", "models/openai/whisper-large-v3/tokenizer.json",
             "models/openai/whisper-large-v3/tokenizer_config.json"].allSatisfy {
                FileManager.default.fileExists(atPath: base.appendingPathComponent($0).path)
            }
        }) else { exit(3) }
        if CommandLine.arguments.dropFirst().first == "--check" { return }
        let data = FileHandle.standardInput.readDataToEndOfFile()
        guard (3200...960000).contains(data.count), data.count.isMultiple(of: 2) else { exit(4) }
        let samples = data.withUnsafeBytes { bytes in
            bytes.bindMemory(to: Int16.self).map { Float(Int16(littleEndian: $0)) / 32768 }
        }
        guard samples.contains(where: { abs($0) > 0.003 }) else { exit(4) }
        do {
            let kit = try await WhisperKit(WhisperKitConfig(
                modelFolder: root.appendingPathComponent(relative).path,
                tokenizerFolder: root, verbose: false, logLevel: .error, download: false
            ))
            let options = DecodingOptions(language: nil, detectLanguage: true, skipSpecialTokens: true)
            let results = try await kit.transcribe(audioArray: samples, decodeOptions: options)
            let text = results.map(\.text).joined(separator: " ").trimmingCharacters(in: .whitespacesAndNewlines)
            guard !text.isEmpty else { exit(4) }
            FileHandle.standardOutput.write(try JSONEncoder().encode(["text": text]))
        } catch { exit(5) }
    }
}
