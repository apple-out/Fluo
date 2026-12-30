import CryptoKit
import Foundation

struct HyModelSpec: Identifiable, Hashable {
    let id: String
    let displayName: String
    let repo: String
    let expectedBytes: Int64
    let sha256: String
    let subtitle: String
    let recommendedForFreeSigning: Bool
    var family: String = "hy-mt2"
    var ramTier: String = "6gb"
    var experimentalWarning: String? = nil
    var runtimeKind: RuntimeKind = .llamaCpp
    var requiresNPURuntime: Bool = false

    var downloadURL: URL {
        URL(string: "https://huggingface.co/\(repo)/resolve/main/\(id)?download=true")!
    }
}

@MainActor
final class ModelCatalog: NSObject, ObservableObject {
    static let shared = ModelCatalog()

    static var isSixGBOrLessDevice: Bool {
        ProcessInfo.processInfo.physicalMemory < 7_200_000_000
    }

    static var deviceRAMGB: Double {
        Double(ProcessInfo.processInfo.physicalMemory) / 1_073_741_824.0
    }

    static let specs: [HyModelSpec] = [
        HyModelSpec(
            id: "Hy-MT2-1.8B-Q4_K_M.gguf",
            displayName: "Hy-MT2 1.8B (Q4_K_M · Recommended 6GB)",
            repo: "tencent/Hy-MT2-1.8B-GGUF",
            expectedBytes: 1_133_080_448,
            sha256: "dc5f44fcf1fa496ee7ad725982c0c8c553a4de00259b53af84c4b89fb0c06699",
            subtitle: "~1.05 GB · llama.cpp Metal · Balanced speed & high translation accuracy",
            recommendedForFreeSigning: true,
            family: "hy-mt2",
            ramTier: "6gb",
            runtimeKind: .llamaCpp
        ),
        HyModelSpec(
            id: "gemma-4-E2B-it.litertlm",
            displayName: "Gemma 4 E2B-it (LiteRT-LM GPU · Primary)",
            repo: "litert-community/gemma-4-E2B-it-litert-lm",
            expectedBytes: 2_481_831_936,
            sha256: "3bbd6af6e175fec302cf1a0ebbbf13a0dd15a446215e20abec980042d9f27415",
            subtitle: "~2.31 GB · LiteRT-LM Metal GPU · Text-only, thinking OFF (iPhone 17 Pro ~56.5 tok/s)",
            recommendedForFreeSigning: true,
            family: "gemma4",
            ramTier: "8gb",
            experimentalWarning: "Gemma 4 E2B는 PLE 임베딩 포함 (~1.45 GB 상주) · 6GB 기기에서는 멀티탭 시 Jetsam 주의",
            runtimeKind: .liteRTLM
        ),
        HyModelSpec(
            id: "gemma-4-E2B-it_coreai_4k.litertlm",
            displayName: "Gemma 4 E2B-it (CoreAI ANE 4K · 대기)",
            repo: "litert-community/gemma-4-E2B-it-litert-lm",
            expectedBytes: 3_193_123_456,
            sha256: "b2fd0e7f8e1c13ff99b4046b1d6184595e8ad607c71ad8dba1b46f08c858293e",
            subtitle: "~2.97 GB · CoreAI NPU 4K (상류 LiteRT-LM Swift SDK Backend.npu 지원 대기)",
            recommendedForFreeSigning: false,
            family: "gemma4",
            ramTier: "8gb",
            experimentalWarning: "상류 LiteRT-LM iOS Swift SDK에 Backend.npu 노출 후 활성화 예정 (현재는 GPU 버전 사용)",
            runtimeKind: .liteRTLM,
            requiresNPURuntime: true
        ),
        HyModelSpec(
            id: "Hy-MT2-1.8B-Q6_K.gguf",
            displayName: "Hy-MT2 1.8B (Q6_K · High Precision)",
            repo: "tencent/Hy-MT2-1.8B-GGUF",
            expectedBytes: 1_474_785_120,
            sha256: "d98fe604dec1f28f58f80d7d560f7177e584d3b8e5835862687660e5ff97cb40",
            subtitle: "~1.37 GB · Standard GGUF · Highest nuance accuracy (recommended for 8 GB Pro iPhones)",
            recommendedForFreeSigning: false,
            family: "hy-mt2",
            ramTier: "8gb"
        ),
        HyModelSpec(
            id: "Hy-MT3-1.8B-Q4_K_M.gguf",
            displayName: "Hy-MT3 1.8B (Q4_K_M · Next-Gen Translation)",
            repo: "tencent/Hy-MT3-1.8B-GGUF",
            expectedBytes: 1_348_432_160,
            sha256: "bae6e591103654ff43ef0de7d1492f6e6df1f955505f6bb2cc52e86fc399a942",
            subtitle: "~1.26 GB · 6GB/8GB iPhone · Next-gen Tencent Hy-MT3 translation model",
            recommendedForFreeSigning: true,
            family: "hy-mt3",
            ramTier: "6gb"
        ),
        HyModelSpec(
            id: "Hy-MT3-1.8B-Q8_0.gguf",
            displayName: "Hy-MT3 1.8B (Q8_0 · 8GB High Precision)",
            repo: "tencent/Hy-MT3-1.8B-GGUF",
            expectedBytes: 1_908_528_448,
            sha256: "03e246991a57d31fe01ac203331e032eabd327ffd0098e570411b811f6119af8",
            subtitle: "~1.78 GB · 8GB iPhone · Near-lossless Hy-MT3 quantization",
            recommendedForFreeSigning: false,
            family: "hy-mt3",
            ramTier: "8gb"
        ),
        HyModelSpec(
            id: "Qwen3.5-0.8B-Q4_K_M.gguf",
            displayName: "Qwen 3.5 0.8B (Q4_K_M · Ultra-Light)",
            repo: "unsloth/Qwen3.5-0.8B-GGUF",
            expectedBytes: 532_517_120,
            sha256: "bd258782e35f7f458f8aced1adc053e6e92e89bc735ba3be89d38a06121dc517",
            subtitle: "~0.50 GB · 6GB iPhone · Lowest thermal load & max Jetsam safety margin (text-only)",
            recommendedForFreeSigning: true,
            family: "qwen35",
            ramTier: "6gb"
        ),
        HyModelSpec(
            id: "Qwen3.5-0.8B-Q8_0.gguf",
            displayName: "Qwen 3.5 0.8B (Q8_0 · Light High Precision)",
            repo: "unsloth/Qwen3.5-0.8B-GGUF",
            expectedBytes: 811_843_840,
            sha256: "0ad885ffd4bb022fc4f0d33a3308fa108ef8613159d3b3a67e23abca056b7a6c",
            subtitle: "~0.76 GB · 6GB iPhone · High precision ultra-light Qwen 3.5 (text-only)",
            recommendedForFreeSigning: true,
            family: "qwen35",
            ramTier: "6gb"
        ),
        HyModelSpec(
            id: "Qwen3.5-2B-IQ4_XS.gguf",
            displayName: "Qwen 3.5 2B (IQ4_XS · Compact 6GB)",
            repo: "unsloth/Qwen3.5-2B-GGUF",
            expectedBytes: 1_172_996_352,
            sha256: "3639f34b5ca22aa1c51f3616566eae8c355111554f6924ad97ee2652ed11c1cd",
            subtitle: "~1.09 GB · 6GB iPhone · Compact Qwen 3.5 2B with non-thinking prefill (text-only)",
            recommendedForFreeSigning: true,
            family: "qwen35",
            ramTier: "6gb"
        ),
        HyModelSpec(
            id: "Qwen3.5-2B-Q4_K_M.gguf",
            displayName: "Qwen 3.5 2B (Q4_K_M · Balanced)",
            repo: "unsloth/Qwen3.5-2B-GGUF",
            expectedBytes: 1_280_835_840,
            sha256: "aaf42c8b7c3cab2bf3d69c355048d4a0ee9973d48f16c731c0520ee914699223",
            subtitle: "~1.19 GB · 6GB/8GB iPhone · Balanced Qwen 3.5 2B (text-only, F16 clean KV)",
            recommendedForFreeSigning: true,
            family: "qwen35",
            ramTier: "6gb"
        ),
        HyModelSpec(
            id: "Qwen3.5-2B-Q6_K.gguf",
            displayName: "Qwen 3.5 2B (Q6_K · 8GB Precision)",
            repo: "unsloth/Qwen3.5-2B-GGUF",
            expectedBytes: 1_574_961_408,
            sha256: "fc90339420b4298887aafb307a4291c55440b730133bbffe6ba9630503dcb548",
            subtitle: "~1.47 GB · 8GB iPhone · High precision Qwen 3.5 2B (text-only)",
            recommendedForFreeSigning: false,
            family: "qwen35",
            ramTier: "8gb"
        ),
        HyModelSpec(
            id: "Qwen3.5-4B-Q3_K_M.gguf",
            displayName: "Qwen 3.5 4B (Q3_K_M · 8GB Experimental)",
            repo: "unsloth/Qwen3.5-4B-GGUF",
            expectedBytes: 2_293_388_448,
            sha256: "d6981ab4d77ba712b48ef69d69042d75b5e39b9dce5fb5a5b054fd08e06afb95",
            subtitle: "~2.14 GB · 8GB iPhone 상한선 테스트 · Text-only Qwen 3.5 4B",
            recommendedForFreeSigning: false,
            family: "qwen35",
            ramTier: "8gb",
            experimentalWarning: "8GB iPhone 상한선 테스트용 · 멀티탭 시 Jetsam 주의"
        ),
        HyModelSpec(
            id: "Qwen3.5-4B-IQ4_XS.gguf",
            displayName: "Qwen 3.5 4B (IQ4_XS · 8GB Experimental)",
            repo: "unsloth/Qwen3.5-4B-GGUF",
            expectedBytes: 2_477_053_088,
            sha256: "658a9e7e406deb06d0179755e3c14f6a82915a4be4962a2f92a64d948d2e572f",
            subtitle: "~2.31 GB · 8GB iPhone 상한선 테스트 · Text-only Qwen 3.5 4B",
            recommendedForFreeSigning: false,
            family: "qwen35",
            ramTier: "8gb",
            experimentalWarning: "8GB iPhone 상한선 테스트용 · 멀티탭 시 Jetsam 주의"
        ),
        HyModelSpec(
            id: "gemma-4-E2B-it-qat-UD-Q2_K_XL.gguf",
            displayName: "Gemma 4 E2B-it (QAT UD-Q2_K_XL · 8GB Experimental)",
            repo: "unsloth/gemma-4-E2B-it-qat-mobile-GGUF",
            expectedBytes: 2_186_186_784,
            sha256: "0a5bbc20f91f92da96ab4870fa71b356c45b8500a7b8b9c3e0eb48359b72da28",
            subtitle: "~2.04 GB · 8GB iPhone 실험용 · Mobile QAT · Text-only (no mmproj)",
            recommendedForFreeSigning: false,
            family: "gemma4",
            ramTier: "8gb",
            experimentalWarning: "Gemma 4 PLE 메모리 상주 · 8GB iPhone 실험용 (텍스트 전용)"
        ),
        HyModelSpec(
            id: "gemma-4-E2B-it-Q3_K_M.gguf",
            displayName: "Gemma 4 E2B-it (Q3_K_M · 8GB Experimental)",
            repo: "unsloth/gemma-4-E2B-it-GGUF",
            expectedBytes: 2_536_786_016,
            sha256: "086e2f5ba85057f8f19712e3160a644728f74f323c9feeac4cd73fab11b43085",
            subtitle: "~2.36 GB · 8GB iPhone 실험용 · Text-only (no mmproj)",
            recommendedForFreeSigning: false,
            family: "gemma4",
            ramTier: "8gb",
            experimentalWarning: "Gemma 4 PLE 메모리 상주 · 8GB iPhone 실험용 (텍스트 전용)"
        ),
        HyModelSpec(
            id: "gemma-4-E2B-it-IQ4_XS.gguf",
            displayName: "Gemma 4 E2B-it (IQ4_XS · 8GB Upper-Bound Experimental)",
            repo: "unsloth/gemma-4-E2B-it-GGUF",
            expectedBytes: 2_983_944_288,
            sha256: "c149620926221669c4941ae6dac259953cc729c48e4a4edb69e9807b782fd1e3",
            subtitle: "~2.78 GB · 8GB iPhone 상한선 실험용 · Text-only (no mmproj)",
            recommendedForFreeSigning: false,
            family: "gemma4",
            ramTier: "8gb",
            experimentalWarning: "Gemma 4 PLE 메모리 상주 · 8GB iPhone 상한선 실험용 (텍스트 전용)"
        ),
    ]

    @Published var downloadProgress: [String: Double] = [:]
    @Published var statusError: String?

    private var activeTasks: [String: URLSessionDataTask] = [:]
    private var taskModelIds: [Int: String] = [:]
    private var fileHandles: [String: FileHandle] = [:]
    private var bytesWrittenMap: [String: Int64] = [:]
    private var expectedTotalMap: [String: Int64] = [:]
    private lazy var session: URLSession = {
        let config = URLSessionConfiguration.default
        config.timeoutIntervalForRequest = 60
        config.timeoutIntervalForResource = 3600
        return URLSession(configuration: config, delegate: self, delegateQueue: nil)
    }()

    var modelsDirectory: URL {
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first!
        let dir = base.appendingPathComponent("FluoModels", isDirectory: true)
        if !FileManager.default.fileExists(atPath: dir.path) {
            try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        }
        var res = URLResourceValues()
        res.isExcludedFromBackup = true
        var mutableDir = dir
        try? mutableDir.setResourceValues(res)
        return dir
    }

    func filePath(for id: String) -> URL {
        modelsDirectory.appendingPathComponent(id)
    }

    private func partialFilePath(for id: String) -> URL {
        modelsDirectory.appendingPathComponent(id + ".part")
    }

    static func spec(for id: String) -> HyModelSpec? {
        specs.first(where: { $0.id == id })
    }

    func isInstalled(_ id: String) -> Bool {
        FileManager.default.fileExists(atPath: filePath(for: id).path)
    }

    func partialBytes(for id: String) -> Int64 {
        let partURL = partialFilePath(for: id)
        let attrs = try? FileManager.default.attributesOfItem(atPath: partURL.path)
        return (attrs?[.size] as? Int64) ?? 0
    }

    func startDownload(_ spec: HyModelSpec) {
        guard !spec.requiresNPURuntime else {
            statusError = "NPU 백엔드는 현재 LiteRT-LM iOS Swift SDK 지원 대기 중입니다."
            return
        }
        guard activeTasks[spec.id] == nil else { return }
        statusError = nil

        let partURL = partialFilePath(for: spec.id)
        var existingBytes: Int64 = 0
        if FileManager.default.fileExists(atPath: partURL.path) {
            let attrs = try? FileManager.default.attributesOfItem(atPath: partURL.path)
            existingBytes = (attrs?[.size] as? Int64) ?? 0
            if existingBytes > spec.expectedBytes {
                try? FileManager.default.removeItem(at: partURL)
                existingBytes = 0
            }
        }
        var req = URLRequest(url: spec.downloadURL)
        if existingBytes > 0 {
            req.setValue("bytes=\(existingBytes)-", forHTTPHeaderField: "Range")
        }
        bytesWrittenMap[spec.id] = existingBytes
        expectedTotalMap[spec.id] = spec.expectedBytes
        downloadProgress[spec.id] = max(0.01, min(0.99, Double(existingBytes) / Double(max(1, spec.expectedBytes))))

        let task = session.dataTask(with: req)
        activeTasks[spec.id] = task
        taskModelIds[task.taskIdentifier] = spec.id
        task.resume()
    }

    func cancelDownload(_ id: String) {
        activeTasks[id]?.cancel()
        activeTasks.removeValue(forKey: id)
        if let handle = fileHandles.removeValue(forKey: id) {
            try? handle.close()
        }
        downloadProgress.removeValue(forKey: id)
    }

    func deleteModel(_ id: String) {
        if id == TranslationEngine.shared.activeLocalModelPath?.lastPathComponent {
            Task { await TranslationEngine.shared.unloadOnDeviceModelAsync() }
        }
        try? FileManager.default.removeItem(at: filePath(for: id))
        try? FileManager.default.removeItem(at: partialFilePath(for: id))
        objectWillChange.send()
    }
}

extension ModelCatalog: URLSessionDataDelegate {
    nonisolated func urlSession(
        _ session: URLSession,
        dataTask: URLSessionDataTask,
        didReceive response: URLResponse,
        completionHandler: @escaping (URLSession.ResponseDisposition) -> Void
    ) {
        let taskId = dataTask.taskIdentifier
        guard let http = response as? HTTPURLResponse else {
            completionHandler(.allow)
            return
        }
        if http.statusCode == 416 {
            // Invalid Range offset (e.g. corrupt/oversized .part) — clean up and abort cleanly.
            Task { @MainActor in
                if let id = taskModelIds.removeValue(forKey: taskId) {
                    activeTasks.removeValue(forKey: id)
                    if let handle = fileHandles.removeValue(forKey: id) {
                        try? handle.close()
                    }
                    try? FileManager.default.removeItem(at: partialFilePath(for: id))
                    downloadProgress.removeValue(forKey: id)
                    statusError = "Partial download reset (HTTP 416). Please tap Download again."
                }
            }
            completionHandler(.cancel)
            return
        }
        guard (200..<300).contains(http.statusCode) else {
            Task { @MainActor in
                if let id = taskModelIds.removeValue(forKey: taskId) {
                    activeTasks.removeValue(forKey: id)
                    downloadProgress.removeValue(forKey: id)
                }
                statusError = "Model download failed (HTTP \(http.statusCode))"
            }
            completionHandler(.cancel)
            return
        }
        let isPartial = (http.statusCode == 206)
        Task { @MainActor in
            guard let id = taskModelIds[taskId] else {
                completionHandler(.cancel)
                return
            }
            let partURL = partialFilePath(for: id)
            if !isPartial {
                try? FileManager.default.removeItem(at: partURL)
                FileManager.default.createFile(atPath: partURL.path, contents: nil)
                bytesWrittenMap[id] = 0
            } else if !FileManager.default.fileExists(atPath: partURL.path) {
                FileManager.default.createFile(atPath: partURL.path, contents: nil)
                bytesWrittenMap[id] = 0
            }
            if let handle = try? FileHandle(forWritingTo: partURL) {
                if isPartial {
                    _ = try? handle.seekToEnd()
                }
                fileHandles[id] = handle
            }
            if response.expectedContentLength > 0 {
                let base = isPartial ? (bytesWrittenMap[id] ?? 0) : 0
                expectedTotalMap[id] = base + response.expectedContentLength
            }
            completionHandler(.allow)
        }
    }

    nonisolated func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        let taskId = dataTask.taskIdentifier
        Task { @MainActor in
            guard let id = taskModelIds[taskId],
                  let handle = fileHandles[id] else { return }
            do {
                try handle.write(contentsOf: data)
            } catch {
                dataTask.cancel()
                try? handle.close()
                fileHandles.removeValue(forKey: id)
                activeTasks.removeValue(forKey: id)
                downloadProgress.removeValue(forKey: id)
                statusError = error.localizedDescription
                return
            }
            let written = (bytesWrittenMap[id] ?? 0) + Int64(data.count)
            bytesWrittenMap[id] = written
            let expected = expectedTotalMap[id]
                ?? Self.specs.first(where: { $0.id == id })?.expectedBytes
                ?? 1
            downloadProgress[id] = min(0.99, Double(written) / Double(max(1, expected)))
        }
    }

    nonisolated func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        let taskId = task.taskIdentifier
        Task { @MainActor in
            guard let id = taskModelIds.removeValue(forKey: taskId) else { return }
            activeTasks.removeValue(forKey: id)
            if let handle = fileHandles.removeValue(forKey: id) {
                try? handle.close()
            }
            if let error {
                let nsErr = error as NSError
                downloadProgress.removeValue(forKey: id)
                if nsErr.domain == NSURLErrorDomain && nsErr.code == NSURLErrorCancelled {
                    // Keep .part file for resumable Range continuation.
                    return
                }
                statusError = error.localizedDescription
                return
            }

            guard let spec = Self.specs.first(where: { $0.id == id }) else {
                downloadProgress.removeValue(forKey: id)
                return
            }
            let partURL = partialFilePath(for: id)
            let actualBytes = partialBytes(for: id)
            guard actualBytes == spec.expectedBytes else {
                try? FileManager.default.removeItem(at: partURL)
                downloadProgress.removeValue(forKey: id)
                statusError = "File size mismatch for \(spec.id) (\(actualBytes) != \(spec.expectedBytes)). Removed corrupt partial file."
                return
            }

            // Stream SHA-256 verification on background utility queue
            let verified = await Task.detached(priority: .utility) { () -> Bool in
                guard let handle = try? FileHandle(forReadingFrom: partURL) else { return false }
                defer { try? handle.close() }
                var hasher = SHA256()
                while true {
                    let chunk = handle.readData(ofLength: 1024 * 1024)
                    if chunk.isEmpty { break }
                    hasher.update(data: chunk)
                }
                let digest = hasher.finalize().map { String(format: "%02x", $0) }.joined()
                return digest.lowercased() == spec.sha256.lowercased()
            }.value

            defer {
                downloadProgress.removeValue(forKey: id)
                bytesWrittenMap.removeValue(forKey: id)
                expectedTotalMap.removeValue(forKey: id)
            }

            guard verified else {
                try? FileManager.default.removeItem(at: partURL)
                statusError = "SHA-256 checksum mismatch for \(spec.id). Removed corrupt file."
                return
            }

            let dest = filePath(for: spec.id)
            try? FileManager.default.removeItem(at: dest)
            do {
                try FileManager.default.moveItem(at: partURL, to: dest)
                UserDefaults.standard.set(spec.id, forKey: "fluo.selectedModel")
                objectWillChange.send()
            } catch {
                try? FileManager.default.removeItem(at: partURL)
                statusError = error.localizedDescription
            }
        }
    }
}
