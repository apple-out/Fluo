import Foundation

#if canImport(LiteRTLM)
import LiteRTLM

final class LiteRTLMRuntime: TranslationRuntime {
    let kind: RuntimeKind = .liteRTLM

    private let stateLock = NSLock()
    private var engine: Engine?
    private var conversation: Conversation?
    private var activeSystemPrompt: String?
    private var activeSamplerSignature: String?
    private(set) var loadedModelURL: URL?
    private(set) var loadedContextLength: Int = 1024

    /// Last measured decode token count and duration for telemetry.
    private(set) var lastDecodeTokens: Int = 0
    private(set) var lastDecodeSeconds: Double = 0

    var isLoaded: Bool {
        stateLock.lock()
        defer { stateLock.unlock() }
        return engine != nil
    }

    private static var persistentCacheDir: URL {
        let base = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first!
        let dir = base.appendingPathComponent("LiteRTCache", isDirectory: true)
        if !FileManager.default.fileExists(atPath: dir.path) {
            try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        }
        var res = URLResourceValues()
        res.isExcludedFromBackup = true
        var mutable = dir
        try? mutable.setResourceValues(res)
        return dir
    }

    func load(modelURL: URL, contextLength: Int) async throws {
        let resolvedCtx = max(512, min(contextLength, 2048))
        stateLock.lock()
        if loadedModelURL == modelURL && loadedContextLength == resolvedCtx && engine != nil {
            stateLock.unlock()
            return
        }
        stateLock.unlock()

        // Strict Jetsam safety: always release any previous conversation and engine before loading.
        await unload()

        let cachePath = Self.persistentCacheDir.path
        // Primary path: GPU (Metal via ML Drift). Text-only: visionBackend and audioBackend stay nil.
        let gpuConfig = try EngineConfig(
            modelPath: modelURL.path,
            backend: .gpu,
            visionBackend: nil,
            audioBackend: nil,
            maxNumTokens: resolvedCtx,
            cacheDir: cachePath
        )
        let candidateEngine = Engine(engineConfig: gpuConfig)
        do {
            try await candidateEngine.initialize()
            stateLock.lock()
            engine = candidateEngine
            loadedModelURL = modelURL
            loadedContextLength = resolvedCtx
            stateLock.unlock()
        } catch {
            // Safe fallback to CPU on unsupported GPU environments (e.g., Simulator).
            let cpuConfig = try EngineConfig(
                modelPath: modelURL.path,
                backend: .cpu(),
                visionBackend: nil,
                audioBackend: nil,
                maxNumTokens: resolvedCtx,
                cacheDir: cachePath
            )
            let cpuEngine = Engine(engineConfig: cpuConfig)
            try await cpuEngine.initialize()
            stateLock.lock()
            engine = cpuEngine
            loadedModelURL = modelURL
            loadedContextLength = resolvedCtx
            stateLock.unlock()
        }
    }

    func unload() async {
        let convToClose: Conversation?
        stateLock.lock()
        convToClose = conversation
        conversation = nil
        activeSystemPrompt = nil
        activeSamplerSignature = nil
        engine = nil
        loadedModelURL = nil
        stateLock.unlock()

        if let convToClose {
            try? convToClose.cancel()
            convToClose.close()
        }
    }

    private func closeConversationLocked() {
        let old = conversation
        conversation = nil
        activeSystemPrompt = nil
        activeSamplerSignature = nil
        old?.close()
    }

    func resetConversation() async {
        let convToClose: Conversation?
        stateLock.lock()
        convToClose = conversation
        conversation = nil
        activeSystemPrompt = nil
        activeSamplerSignature = nil
        stateLock.unlock()

        if let convToClose {
            try? convToClose.cancel()
            convToClose.close()
        }
    }

    func notifyBatchCompleted() async {
        await resetConversation()
    }

    func cancelCurrent() async {
        let conv: Conversation?
        stateLock.lock()
        conv = conversation
        conversation = nil
        activeSystemPrompt = nil
        activeSamplerSignature = nil
        stateLock.unlock()

        if let conv {
            // Per LiteRT-LM v0.21.0 contract: cancel() marks conversation dead; close() releases resources.
            try? conv.cancel()
            conv.close()
        }
    }

    private func ensureConversation(
        systemPrompt: String,
        options: RuntimeGenerationOptions
    ) async throws -> Conversation {
        let samplerSig = "\(options.topK)|\(options.topP)|\(options.temperature)"
        let currentEngine: Engine
        let staleConv: Conversation?

        stateLock.lock()
        guard let loadedEngine = engine else {
            stateLock.unlock()
            throw NSError(
                domain: "FluoLiteRT",
                code: -2,
                userInfo: [NSLocalizedDescriptionKey: "LiteRT-LM engine is not loaded."]
            )
        }
        currentEngine = loadedEngine
        let ctxLimit = loadedContextLength
        var shouldReset = false
        if let existing = conversation {
            if !existing.isAlive
                || activeSystemPrompt != systemPrompt
                || activeSamplerSignature != samplerSig
            {
                shouldReset = true
            } else if let tokCount = try? existing.getTokenCount(),
                      tokCount >= Int(Double(ctxLimit) * 0.70)
            {
                shouldReset = true
            }
            if !shouldReset {
                stateLock.unlock()
                return existing
            }
            staleConv = existing
            conversation = nil
            activeSystemPrompt = nil
            activeSamplerSignature = nil
        } else {
            staleConv = nil
        }
        stateLock.unlock()

        if let staleConv {
            try? staleConv.cancel()
            staleConv.close()
        }

        // Message("") triggers precondition trap in LiteRT-LM v0.21.0 — pass nil when empty.
        let trimmedSys = systemPrompt.trimmingCharacters(in: .whitespacesAndNewlines)
        let sysMsg: Message? = trimmedSys.isEmpty ? nil : Message(trimmedSys, role: .system)
        let sampler = try SamplerConfig(
            topK: options.topK,
            topP: options.topP,
            temperature: options.temperature,
            seed: 42
        )
        let thinkingOff = ThinkingConfig(enableThinking: false, thinkingTokenBudget: 0)
        let convConfig = ConversationConfig(
            systemMessage: sysMsg,
            initialMessages: [],
            tools: [],
            samplerConfig: sampler,
            thinkingConfig: thinkingOff,
            automaticToolCalling: false
        )
        let created = try await currentEngine.createConversation(with: convConfig)

        stateLock.lock()
        conversation = created
        activeSystemPrompt = systemPrompt
        activeSamplerSignature = samplerSig
        stateLock.unlock()
        return created
    }

    func generate(
        systemPrompt: String,
        userPrompt: String,
        options: RuntimeGenerationOptions,
        onToken: ((String) -> Void)?
    ) async throws -> String {
        let conv = try await ensureConversation(systemPrompt: systemPrompt, options: options)
        let thinkingOff = ThinkingConfig(enableThinking: false, thinkingTokenBudget: 0)
        let repPenalty = RepetitionPenaltyConfig(
            repetitionPenalty: options.repeatPenalty,
            windowSize: 64
        )
        let start = CFAbsoluteTimeGetCurrent()
        var output = ""
        var chunkCount = 0

        let stream = conv.sendMessageStream(
            Message(userPrompt),
            repetitionPenaltyConfig: repPenalty,
            maxOutputTokens: options.maxOutputTokens,
            thinkingConfig: thinkingOff
        )

        do {
            for try await chunk in stream {
                try Task.checkCancellation()
                let delta = chunk.contents.compactMap { content -> String? in
                    if case .text(let s) = content { return s }
                    return nil
                }.joined()
                if !delta.isEmpty {
                    output.append(delta)
                    chunkCount += 1
                    onToken?(delta)
                }
                if chunk.finishReason != nil {
                    break
                }
            }
        } catch {
            if error is CancellationError || Task.isCancelled {
                await cancelCurrent()
                throw CancellationError()
            }
            await resetConversation()
            throw error
        }

        let elapsed = max(0.001, CFAbsoluteTimeGetCurrent() - start)
        lastDecodeTokens = max(chunkCount, max(1, output.count / 3))
        lastDecodeSeconds = elapsed

        if let tokCount = try? conv.getTokenCount(),
           tokCount >= Int(Double(loadedContextLength) * 0.70)
        {
            await resetConversation()
        }
        return output
    }
}

#else

/// Compile-safe stub when the LiteRTLM SPM package is not linked in the current toolchain.
final class LiteRTLMRuntime: TranslationRuntime {
    let kind: RuntimeKind = .liteRTLM
    private(set) var loadedModelURL: URL?
    private(set) var loadedContextLength: Int = 1024
    private(set) var lastDecodeTokens: Int = 0
    private(set) var lastDecodeSeconds: Double = 0

    var isLoaded: Bool { false }

    func load(modelURL: URL, contextLength: Int) async throws {
        throw NSError(
            domain: "FluoLiteRT",
            code: -200,
            userInfo: [
                NSLocalizedDescriptionKey:
                    "LiteRTLM Swift package is not linked in this build environment."
            ]
        )
    }

    func unload() async {
        loadedModelURL = nil
    }

    func generate(
        systemPrompt: String,
        userPrompt: String,
        options: RuntimeGenerationOptions,
        onToken: ((String) -> Void)?
    ) async throws -> String {
        throw NSError(
            domain: "FluoLiteRT",
            code: -201,
            userInfo: [
                NSLocalizedDescriptionKey:
                    "LiteRTLM Swift package is not linked in this build environment."
            ]
        )
    }

    func cancelCurrent() async {}
    func resetConversation() async {}
}

#endif
