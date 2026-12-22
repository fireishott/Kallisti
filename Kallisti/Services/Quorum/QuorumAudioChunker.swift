import Foundation

/// A slice of a meeting's audio, ready to send for transcription.
struct QuorumAudioChunk: Sendable, Equatable {
    /// Position in the meeting, from zero.
    let index: Int
    /// Seconds from the start of the recording to the first sample in this chunk.
    let startOffset: TimeInterval
    /// Seconds of audio in this chunk.
    let duration: TimeInterval
    /// A complete WAV file: 16 kHz, mono, 16-bit PCM.
    let wavData: Data
}

/// Cuts a continuous stream of microphone samples into WAV chunks.
///
/// A meeting is far longer than the daemon will take in one request, and an hour of
/// audio sent at the end would mean an hour of waiting before the first line of
/// transcript. So the audio is cut as it arrives, a chunk every `chunkSeconds`, and each
/// chunk is a self-contained file the daemon can transcribe on its own.
///
/// This is a value type with no audio framework in it on purpose: the cutting, the
/// resampling and the file layout are what a test can prove without a microphone.
struct QuorumAudioChunker: Sendable {
    /// What the chunks are encoded at. Speech engines take this rate without complaint, and
    /// it keeps a 20 second chunk near 640 kB.
    static let outputSampleRate: Double = 16_000

    /// The daemon accepts 32 MB. A chunk that large would be thirty minutes of waiting, so
    /// the ceiling here is far lower and is enforced, not hoped for.
    static let maxChunkBytes = 8 * 1024 * 1024

    /// Seconds of audio per chunk. Clamped so a chunk can never reach `maxChunkBytes`.
    let chunkSeconds: TimeInterval

    private let inputSampleRate: Double
    private var pending: [Float] = []
    private var emittedFrames = 0
    private var nextIndex = 0

    /// - Parameter startOffset: seconds already recorded before this chunker took over, so
    ///   a recorder that rebuilds its audio engine mid-meeting keeps one continuous timeline.
    init(inputSampleRate: Double, chunkSeconds: TimeInterval = 20, startOffset: TimeInterval = 0) {
        precondition(inputSampleRate > 0, "a chunker needs a real sample rate")
        let bytesPerSecond = Self.outputSampleRate * 2
        let ceilingSeconds = Double(Self.maxChunkBytes - 44) / bytesPerSecond
        self.inputSampleRate = inputSampleRate
        self.chunkSeconds = min(max(chunkSeconds, 1), ceilingSeconds * 0.9)
        self.emittedFrames = Int(max(0, startOffset) * inputSampleRate)
    }

    private var framesPerChunk: Int {
        max(1, Int(chunkSeconds * inputSampleRate))
    }

    /// Seconds from the start of the meeting to the end of the audio this chunker has been
    /// given, including anything still pending or later dropped as too short to send.
    var totalSeconds: TimeInterval {
        Double(emittedFrames + pending.count) / inputSampleRate
    }

    /// Seconds of audio held back, not yet part of any chunk.
    var pendingSeconds: TimeInterval {
        Double(pending.count) / inputSampleRate
    }

    /// Add mono samples at the input rate. Returns every chunk that is now complete.
    mutating func append(_ samples: [Float]) -> [QuorumAudioChunk] {
        pending.append(contentsOf: samples)
        var chunks: [QuorumAudioChunk] = []
        while pending.count >= framesPerChunk {
            let slice = Array(pending.prefix(framesPerChunk))
            pending.removeFirst(framesPerChunk)
            chunks.append(makeChunk(from: slice))
        }
        return chunks
    }

    /// The audio left over when the recording stops, or nil if there is none worth sending.
    ///
    /// Anything under a quarter of a second is dropped: it cannot hold a word, and an empty
    /// clip is what the daemon refuses as `stt_empty`.
    mutating func flush() -> QuorumAudioChunk? {
        guard Double(pending.count) / inputSampleRate >= 0.25 else {
            pending.removeAll()
            return nil
        }
        let slice = pending
        pending.removeAll()
        return makeChunk(from: slice)
    }

    private mutating func makeChunk(from samples: [Float]) -> QuorumAudioChunk {
        let start = Double(emittedFrames) / inputSampleRate
        let duration = Double(samples.count) / inputSampleRate
        emittedFrames += samples.count
        let pcm = Self.resampleToPCM16(samples, from: inputSampleRate)
        let chunk = QuorumAudioChunk(
            index: nextIndex,
            startOffset: start,
            duration: duration,
            wavData: QuorumWAV.encode(pcm16: pcm, sampleRate: Int(Self.outputSampleRate))
        )
        nextIndex += 1
        return chunk
    }

    /// Linear-interpolation resample to the output rate, float to 16-bit.
    static func resampleToPCM16(_ samples: [Float], from inputRate: Double) -> [Int16] {
        guard !samples.isEmpty, inputRate > 0 else { return [] }
        let ratio = outputSampleRate / inputRate
        let outputCount = max(1, Int((Double(samples.count) * ratio).rounded()))
        var output = [Int16](repeating: 0, count: outputCount)
        let last = samples.count - 1
        for i in 0..<outputCount {
            let position = Double(i) / ratio
            let lower = min(Int(position), last)
            let upper = min(lower + 1, last)
            let fraction = Float(position - Double(lower))
            let value = samples[lower] + (samples[upper] - samples[lower]) * fraction
            let clamped = max(-1, min(1, value))
            output[i] = Int16(clamped * 32767)
        }
        return output
    }
}

/// A 44-byte RIFF header and PCM, written by hand.
///
/// Written manually rather than through `AVAudioFile`: the extended audio file path asserts
/// on format mismatches (the voice stack's capture class records seven crashes from it), and
/// a 44-byte header is all a speech engine needs.
enum QuorumWAV {
    static func encode(pcm16: [Int16], sampleRate: Int) -> Data {
        let dataSize = pcm16.count * MemoryLayout<Int16>.stride
        var wav = Data(capacity: 44 + dataSize)
        func put32(_ value: UInt32) { var le = value.littleEndian; wav.append(Data(bytes: &le, count: 4)) }
        func put16(_ value: UInt16) { var le = value.littleEndian; wav.append(Data(bytes: &le, count: 2)) }
        wav.append(contentsOf: "RIFF".utf8)
        put32(UInt32(36 + dataSize))
        wav.append(contentsOf: "WAVE".utf8)
        wav.append(contentsOf: "fmt ".utf8)
        put32(16)
        put16(1)                                   // PCM
        put16(1)                                   // mono
        put32(UInt32(sampleRate))
        put32(UInt32(sampleRate * 2))              // byte rate
        put16(2)                                   // block align
        put16(16)                                  // bits per sample
        wav.append(contentsOf: "data".utf8)
        put32(UInt32(dataSize))
        if dataSize > 0 {
            pcm16.withUnsafeBufferPointer { buffer in
                buffer.withMemoryRebound(to: UInt8.self) { bytes in
                    if let base = bytes.baseAddress { wav.append(base, count: dataSize) }
                }
            }
        }
        return wav
    }

    /// The seconds of audio a WAV produced by `encode` holds, or nil if it is not one.
    static func duration(of wav: Data) -> TimeInterval? {
        guard wav.count >= 44, wav.prefix(4) == Data("RIFF".utf8) else { return nil }
        let rate = wav.subdata(in: 24..<28).withUnsafeBytes { $0.loadUnaligned(as: UInt32.self) }.littleEndian
        let size = wav.subdata(in: 40..<44).withUnsafeBytes { $0.loadUnaligned(as: UInt32.self) }.littleEndian
        guard rate > 0 else { return nil }
        return Double(size) / 2.0 / Double(rate)
    }
}
