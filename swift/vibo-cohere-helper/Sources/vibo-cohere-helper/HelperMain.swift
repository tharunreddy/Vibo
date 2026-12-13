import CohereMetal
import Darwin
import Foundation

/// Buffered POSIX stdin reader that cleanly mixes newline-delimited JSON headers
/// with exact-length raw binary PCM payloads on the same pipe without byte loss
/// or intermediate Data copies.
final class StdinReader {
    private var buffer = Data()
    private var offset = 0
    private var eof = false
    private var scratch = [UInt8](repeating: 0, count: 65_536)

    private func compactIfEmpty() {
        if offset >= buffer.count {
            buffer.removeAll(keepingCapacity: true)
            offset = 0
        }
    }

    private func fillOnce() -> Bool {
        if eof { return false }
        compactIfEmpty()
        while true {
            let n = scratch.withUnsafeMutableBytes { ptr in
                Darwin.read(STDIN_FILENO, ptr.baseAddress, ptr.count)
            }
            if n > 0 {
                buffer.append(scratch, count: n)
                return true
            } else if n == 0 {
                eof = true
                return false
            } else if errno == EINTR {
                continue
            } else {
                eof = true
                return false
            }
        }
    }

    func readLineData() -> Data? {
        while true {
            if offset < buffer.count, let nlIndex = buffer[offset..<buffer.count].firstIndex(of: 0x0A) {
                let line = buffer.subdata(in: offset..<nlIndex)
                offset = nlIndex + 1
                compactIfEmpty()
                return line
            }
            if !fillOnce() {
                if offset >= buffer.count { return nil }
                let rest = buffer.subdata(in: offset..<buffer.count)
                buffer.removeAll(keepingCapacity: true)
                offset = 0
                return rest
            }
        }
    }

    /// Reads `sampleCount` little-endian `Float` samples directly from `STDIN_FILENO` into
    /// an uninitialized `[Float]` buffer (zero-fill avoided; no intermediate `Data` copies).
    func readExactFloats(_ sampleCount: Int) -> [Float]? {
        if sampleCount == 0 { return [] }
        let byteCount = sampleCount * MemoryLayout<Float>.size
        var ok = true
        let samples = [Float](unsafeUninitializedCapacity: sampleCount) { dstBuf, initializedCount in
            guard let rawBase = dstBuf.baseAddress else {
                ok = false
                initializedCount = 0
                return
            }
            let dstBytes = UnsafeMutableRawPointer(rawBase)
            var filled = 0

            let buffered = buffer.count - offset
            if buffered > 0 {
                let take = min(buffered, byteCount)
                buffer.withUnsafeBytes { src in
                    if let srcBase = src.baseAddress {
                        memcpy(dstBytes, srcBase.advanced(by: offset), take)
                    }
                }
                offset += take
                filled += take
                compactIfEmpty()
            }

            while filled < byteCount {
                if eof {
                    ok = false
                    break
                }
                let n = Darwin.read(STDIN_FILENO, dstBytes.advanced(by: filled), byteCount - filled)
                if n > 0 {
                    filled += n
                } else if n == 0 {
                    eof = true
                    ok = false
                    break
                } else if errno == EINTR {
                    continue
                } else {
                    eof = true
                    ok = false
                    break
                }
            }
            initializedCount = ok ? sampleCount : 0
        }
        return ok ? samples : nil
    }
}

private struct Request: Decodable {
    let cmd: String
    let model_dir: String?
    let samples: Int?
    let mode: String?
    let language: String?
}

private func finiteDouble(_ value: Double?) -> Double? {
    value.flatMap { $0.isFinite ? $0 : nil }
}

private struct Response: Encodable {
    let ok: Bool
    let error: String?
    let loaded: Bool?
    let already_loaded: Bool?
    let load_ms: Double?
    let text: String?
    let asr_ms: Double?
    let mel_ms: Double?
    let encoder_ms: Double?
    let decoder_ms: Double?
    let tokens: Int?

    static func ok(
        loaded: Bool? = nil,
        alreadyLoaded: Bool? = nil,
        loadMs: Double? = nil,
        text: String? = nil,
        asrMs: Double? = nil,
        melMs: Double? = nil,
        encoderMs: Double? = nil,
        decoderMs: Double? = nil,
        tokens: Int? = nil
    ) -> Response {
        Response(
            ok: true,
            error: nil,
            loaded: loaded,
            already_loaded: alreadyLoaded,
            load_ms: finiteDouble(loadMs),
            text: text,
            asr_ms: finiteDouble(asrMs),
            mel_ms: finiteDouble(melMs),
            encoder_ms: finiteDouble(encoderMs),
            decoder_ms: finiteDouble(decoderMs),
            tokens: tokens
        )
    }

    static func fail(_ message: String) -> Response {
        Response(
            ok: false,
            error: message,
            loaded: nil,
            already_loaded: nil,
            load_ms: nil,
            text: nil,
            asr_ms: nil,
            mel_ms: nil,
            encoder_ms: nil,
            decoder_ms: nil,
            tokens: nil
        )
    }
}

private func logStderr(_ message: String) {
    let line = "[vibo-cohere-helper] \(message)\n"
    if let data = line.data(using: .utf8) {
        data.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return }
            var remaining = raw.count
            var offset = 0
            while remaining > 0 {
                let written = Darwin.write(STDERR_FILENO, base.advanced(by: offset), remaining)
                if written > 0 {
                    remaining -= written
                    offset += written
                } else if written < 0 && errno == EINTR {
                    continue
                } else {
                    break
                }
            }
        }
    }
}

private let responseEncoder = JSONEncoder()

private func writeResponse(_ response: Response) {
    var data: Data
    do {
        data = try responseEncoder.encode(response)
    } catch {
        logStderr("failed to encode response JSON: \(error.localizedDescription)")
        data = Data(#"{"ok":false,"error":"Failed to encode helper response"}"#.utf8)
    }
    data.append(0x0A)
    data.withUnsafeBytes { raw in
        guard let base = raw.baseAddress else { return }
        var remaining = raw.count
        var offset = 0
        while remaining > 0 {
            let written = Darwin.write(STDOUT_FILENO, base.advanced(by: offset), remaining)
            if written > 0 {
                remaining -= written
                offset += written
            } else if written < 0 && errno == EINTR {
                continue
            } else {
                break
            }
        }
    }
}

private let decoderPrecision: Engine.DecoderPrecision = .int8

private func resolveFolder(_ raw: String?) -> URL {
    if let raw, !raw.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
        let expanded = NSString(string: raw.trimmingCharacters(in: .whitespacesAndNewlines))
            .expandingTildeInPath
        return URL(fileURLWithPath: expanded, isDirectory: true)
    }
    return Model.defaultFolder
}

@main
struct HelperMain {
    static func main() async {
        // Ignore SIGPIPE so a dropped parent pipe terminates cleanly via EOF/write error.
        signal(SIGPIPE, SIG_IGN)
        logStderr("started pid=\(getpid())")

        let reader = StdinReader()
        let decoder = JSONDecoder()

        var transcriber: CohereTranscriber?
        var loadedFolderPath: String?

        readLoop: while let lineData = reader.readLineData() {
            if lineData.isEmpty { continue }

            let req: Request
            do {
                req = try decoder.decode(Request.self, from: lineData)
            } catch {
                writeResponse(.fail("Invalid request JSON: \(error.localizedDescription)"))
                continue
            }

            switch req.cmd {
            case "ping":
                let loaded: Bool
                if let t = transcriber {
                    loaded = await t.isLoaded
                } else {
                    loaded = false
                }
                writeResponse(.ok(loaded: loaded))

            case "load":
                let folder = resolveFolder(req.model_dir)
                if let existing = transcriber, loadedFolderPath == folder.path, await existing.isLoaded {
                    writeResponse(.ok(loaded: true, alreadyLoaded: true, loadMs: 0.0))
                    continue
                }
                if let existing = transcriber {
                    await existing.unload()
                    transcriber = nil
                    loadedFolderPath = nil
                }
                let t0 = CFAbsoluteTimeGetCurrent()
                do {
                    let created = try CohereTranscriber(
                        folder: folder,
                        int4: decoderPrecision.int4Roles,
                        preload: true
                    )
                    let loadMs = (CFAbsoluteTimeGetCurrent() - t0) * 1000.0
                    transcriber = created
                    loadedFolderPath = folder.path
                    logStderr(String(format: "loaded model from %@ (decoder=%@) in %.1f ms", folder.path, decoderPrecision.rawValue, loadMs))
                    writeResponse(.ok(loaded: true, alreadyLoaded: false, loadMs: loadMs))
                } catch {
                    logStderr("load failed: \(error.localizedDescription)")
                    writeResponse(.fail(error.localizedDescription))
                }

            case "unload":
                if let existing = transcriber {
                    await existing.unload()
                    transcriber = nil
                    loadedFolderPath = nil
                    logStderr("unloaded model")
                }
                writeResponse(.ok(loaded: false))

            case "keep_warm_start":
                if let existing = transcriber, await existing.isLoaded {
                    await existing.startKeepingWarm(interval: .milliseconds(500))
                }
                writeResponse(.ok())

            case "keep_warm_stop":
                if let existing = transcriber {
                    await existing.stopKeepingWarm()
                }
                writeResponse(.ok())

            case "transcribe":
                let sampleCount = req.samples ?? 0
                let maxSamples = 16_000 * 3_600
                if sampleCount < 0 || sampleCount > maxSamples {
                    writeResponse(.fail("Invalid sample count: \(sampleCount)"))
                    logStderr("invalid sample count \(sampleCount); exiting to preserve framing")
                    break readLoop
                }
                let (byteCount, overflow) = sampleCount.multipliedReportingOverflow(by: MemoryLayout<Float>.size)
                if overflow {
                    writeResponse(.fail("Sample count overflow: \(sampleCount)"))
                    logStderr("sample count overflow \(sampleCount); exiting to preserve framing")
                    break readLoop
                }
                guard let audio = reader.readExactFloats(sampleCount) else {
                    logStderr("EOF while reading \(byteCount) PCM bytes; exiting")
                    break readLoop
                }
                if sampleCount == 0 {
                    writeResponse(.ok(alreadyLoaded: transcriber != nil, text: "", asrMs: 0.0))
                    continue
                }

                let folder = resolveFolder(req.model_dir)
                let alreadyLoaded: Bool
                if let existing = transcriber, loadedFolderPath == folder.path, await existing.isLoaded {
                    alreadyLoaded = true
                } else {
                    alreadyLoaded = false
                    if let existing = transcriber {
                        await existing.unload()
                        transcriber = nil
                        loadedFolderPath = nil
                    }
                    do {
                        let created = try CohereTranscriber(
                            folder: folder,
                            int4: decoderPrecision.int4Roles,
                            preload: true
                        )
                        transcriber = created
                        loadedFolderPath = folder.path
                    } catch {
                        logStderr("lazy load failed: \(error.localizedDescription)")
                        writeResponse(.fail(error.localizedDescription))
                        continue
                    }
                }

                guard let active = transcriber else {
                    writeResponse(.fail("Cohere transcriber is not loaded"))
                    continue
                }
                await active.stopKeepingWarm()

                let engineMode: Engine.Mode = (req.mode?.lowercased() == "verbatim") ? .verbatim : .clean
                let language = (req.language?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased())
                    .flatMap { $0.isEmpty ? nil : $0 } ?? "en"

                let t0 = CFAbsoluteTimeGetCurrent()
                do {
                    let result = try await active.transcribe(
                        audio,
                        mode: engineMode,
                        language: language,
                        timestamps: false
                    )
                    let wallMs = (CFAbsoluteTimeGetCurrent() - t0) * 1000.0
                    let t = result.timing
                    writeResponse(
                        .ok(
                            loaded: true,
                            alreadyLoaded: alreadyLoaded,
                            text: result.text,
                            asrMs: wallMs,
                            melMs: t.mel * 1000.0,
                            encoderMs: t.encoder * 1000.0,
                            decoderMs: t.decoder * 1000.0,
                            tokens: t.tokens
                        )
                    )
                } catch {
                    logStderr("transcribe failed: \(error.localizedDescription)")
                    writeResponse(.fail(error.localizedDescription))
                }

            case "quit":
                if let existing = transcriber {
                    await existing.unload()
                }
                writeResponse(.ok(loaded: false))
                logStderr("exiting on quit command")
                return

            default:
                writeResponse(.fail("Unknown command: \(req.cmd)"))
            }
        }

        if let existing = transcriber {
            await existing.unload()
        }
        logStderr("exiting on stdin EOF")
    }
}
