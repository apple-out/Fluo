import CryptoKit
import Foundation

enum AiProviderKind: String, CaseIterable, Identifiable, Codable {
    case hyMt2 = "hyMt2"
    case googleGemini = "googleGemini"
    case openAiCompatible = "openAiCompatible"

    var id: String { rawValue }
}

final class TranslationEngine {
    static let shared = TranslationEngine()
    static let promptVersion = "fluo-ios-v15"

    private let runtimeLock = NSLock()
    private let cacheLock = NSLock()
    private let historyLock = NSLock()

    private let liteRTRuntime = LiteRTLMRuntime()
    private let llamaRuntime = LlamaCppRuntime()
    private let coreMLStub = CoreMLANERuntime()
    private var activeRuntime: TranslationRuntime?

    private(set) var activeLocalModelPath: URL?
    private(set) var activeRuntimeKind: RuntimeKind?
    private(set) var activeContextLength: Int = 1024
    private(set) var needsAutoReloadAfterMemoryWarning = false

    private var memoryCache: [String: String] = [:]
    private var cacheLoaded = false
    /// Clean-only per-page context history for LiteRT-LM / Gemma 4 consistency (never polluted).
    private var pageHistory: [(source: String, translation: String)] = []
    private var pageHistoryKey: String = ""

    private static var cacheFileURL: URL {
        let base = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first!
        return base.appendingPathComponent("fluo_segment_cache.json")
    }

    private func ensureCacheLoadedLocked() {
        guard !cacheLoaded else { return }
        cacheLoaded = true
        if let data = try? Data(contentsOf: Self.cacheFileURL),
           let dict = try? JSONDecoder().decode([String: String].self, from: data) {
            memoryCache = dict
        }
    }

    static func detectSourceLangTag(_ text: String) -> String {
        var hasKana = false
        var hasHangul = false
        var hasHanzi = false
        var hasCyrillic = false
        var hasArabic = false
        var hasLatin = false
        for scalar in text.unicodeScalars {
            let v = scalar.value
            if (0x3040...0x30FF).contains(v) || (0xFF66...0xFF9F).contains(v) {
                hasKana = true
            } else if (0xAC00...0xD7A3).contains(v) || (0x3131...0x318E).contains(v) {
                hasHangul = true
            } else if (0x4E00...0x9FFF).contains(v) || (0x3400...0x4DBF).contains(v) {
                hasHanzi = true
            } else if (0x0400...0x04FF).contains(v) {
                hasCyrillic = true
            } else if (0x0600...0x06FF).contains(v) {
                hasArabic = true
            } else if (0x41...0x5A).contains(v) || (0x61...0x7A).contains(v) {
                hasLatin = true
            }
        }
        if hasKana { return "ja" }
        if hasHangul { return "ko" }
        if hasHanzi { return "zh" }
        if hasCyrillic { return "ru" }
        if hasArabic { return "ar" }
        if hasLatin { return "en" }
        return "auto"
    }

    private static func sha256Hex(_ input: String) -> String {
        let digest = SHA256.hash(data: Data(input.utf8))
        return digest.map { String(format: "%02x", $0) }.joined()
    }

    static func runtimeId(for provider: AiProviderKind, modelId: String) -> String {
        switch provider {
        case .hyMt2:
            if modelId.lowercased().hasSuffix(".litertlm") {
                return RuntimeKind.liteRTLM.rawValue
            }
            return RuntimeKind.llamaCpp.rawValue
        case .googleGemini:
            return "gemini-cloud"
        case .openAiCompatible:
            return "openai-compat"
        }
    }

    static func preferredContextLength(for runtimeKind: RuntimeKind, prefer2048On8GB: Bool) -> Int {
        switch runtimeKind {
        case .liteRTLM, .coreMLANE:
            let is8GBPlus = ProcessInfo.processInfo.physicalMemory >= 7_200_000_000
            return (is8GBPlus && prefer2048On8GB) ? 2048 : 1024
        case .llamaCpp:
            let is8GBPlus = ProcessInfo.processInfo.physicalMemory >= 7_200_000_000
            return is8GBPlus ? 2048 : 1536
        }
    }

    private func makeCacheKey(
        source: String,
        modelId: String,
        runtimeId: String,
        targetLanguage: String,
        style: String,
        glossaryHash: String = ""
    ) -> String {
        let trimmed = source.trimmingCharacters(in: .whitespacesAndNewlines)
        let sourceHash = Self.sha256Hex(trimmed)
        let sourceLang = Self.detectSourceLangTag(trimmed)
        let joined = [
            "ckv2",
            sourceHash,
            runtimeId.trimmingCharacters(in: .whitespacesAndNewlines),
            modelId.trimmingCharacters(in: .whitespacesAndNewlines),
            Self.promptVersion,
            sourceLang,
            targetLanguage.lowercased(),
            style.lowercased(),
            glossaryHash,
        ].joined(separator: "\u{1f}")
        return Self.sha256Hex(joined)
    }

    static func glossaryHash(for source: String, glossary: [GlossaryItem]) -> String {
        let matched = matchedGlossaryItems(for: source, glossary: glossary)
        guard !matched.isEmpty else { return "" }
        let sig = matched.map { "\($0.source)=\($0.target):\($0.doNotTranslate)" }.joined(separator: "|")
        return sha256Hex(sig)
    }

    func cachedTranslation(
        for source: String,
        modelId: String = "",
        runtimeId: String = RuntimeKind.llamaCpp.rawValue,
        targetLanguage: String,
        style: String,
        glossaryHash: String = ""
    ) -> String? {
        let key = makeCacheKey(
            source: source,
            modelId: modelId,
            runtimeId: runtimeId,
            targetLanguage: targetLanguage,
            style: style,
            glossaryHash: glossaryHash
        )
        cacheLock.lock()
        ensureCacheLoadedLocked()
        let hit = memoryCache[key]
        cacheLock.unlock()
        Task { @MainActor in
            TranslationTelemetry.shared.recordCacheLookup(hit: hit != nil)
        }
        return hit
    }

    func storeCachedTranslation(
        _ translation: String,
        for source: String,
        modelId: String = "",
        runtimeId: String = RuntimeKind.llamaCpp.rawValue,
        targetLanguage: String,
        style: String,
        glossaryHash: String = ""
    ) {
        let clean = translation.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !clean.isEmpty else { return }
        let key = makeCacheKey(
            source: source,
            modelId: modelId,
            runtimeId: runtimeId,
            targetLanguage: targetLanguage,
            style: style,
            glossaryHash: glossaryHash
        )
        cacheLock.lock()
        ensureCacheLoadedLocked()
        if memoryCache.count >= 1600 {
            for k in memoryCache.keys.prefix(400) {
                memoryCache.removeValue(forKey: k)
            }
        }
        memoryCache[key] = clean
        let snapshot = memoryCache
        cacheLock.unlock()
        DispatchQueue.global(qos: .utility).async {
            if let data = try? JSONEncoder().encode(snapshot) {
                try? data.write(to: Self.cacheFileURL, options: [.atomic])
            }
        }
    }

    func pruneMemoryCache() {
        cacheLock.lock()
        if memoryCache.count > 200 {
            for k in memoryCache.keys.prefix(memoryCache.count - 200) {
                memoryCache.removeValue(forKey: k)
            }
        }
        cacheLock.unlock()
    }

    func clearTranslationCache() {
        cacheLock.lock()
        memoryCache.removeAll()
        cacheLoaded = true
        cacheLock.unlock()
        try? FileManager.default.removeItem(at: Self.cacheFileURL)
    }

    func resetPageHistory(for pageKey: String) {
        historyLock.lock()
        if pageHistoryKey != pageKey {
            pageHistory.removeAll()
            pageHistoryKey = pageKey
        }
        historyLock.unlock()
    }

    private func currentHistorySnapshot() -> [[String: String]] {
        historyLock.lock()
        defer { historyLock.unlock() }
        return pageHistory.suffix(2).map { ["source": $0.source, "translation": $0.translation] }
    }

    private func appendCleanHistory(source: String, translation: String) {
        let s = source.trimmingCharacters(in: .whitespacesAndNewlines)
        let t = translation.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !s.isEmpty, !t.isEmpty else { return }
        historyLock.lock()
        pageHistory.append((source: s, translation: t))
        if pageHistory.count > 16 {
            pageHistory.removeFirst(pageHistory.count - 16)
        }
        historyLock.unlock()
    }

    private func runtime(for kind: RuntimeKind) -> TranslationRuntime {
        switch kind {
        case .liteRTLM: return liteRTRuntime
        case .llamaCpp: return llamaRuntime
        case .coreMLANE: return coreMLStub
        }
    }

    func cancelActiveInference() {
        fluo_cancel_translation()
        let active: TranslationRuntime?
        runtimeLock.lock()
        active = activeRuntime
        runtimeLock.unlock()
        if let active {
            Task { await active.cancelCurrent() }
        }
    }

    func notifyBatchIdle() async {
        let active: TranslationRuntime?
        runtimeLock.lock()
        active = activeRuntime
        runtimeLock.unlock()
        await active?.notifyBatchCompleted()
    }

    /// Strict Jetsam defense: always unload previous model & runtime completely before loading a new one.
    func ensureLocalModelLoaded(
        path: URL,
        runtimeKind: RuntimeKind,
        contextLength: Int
    ) async throws -> TranslationRuntime {
        let target = runtime(for: runtimeKind)
        runtimeLock.lock()
        let sameActive = (activeRuntimeKind == runtimeKind
            && activeLocalModelPath == path
            && activeContextLength == contextLength
            && target.isLoaded)
        let previous = activeRuntime
        runtimeLock.unlock()
        if sameActive {
            return target
        }

        if let previous {
            await previous.unload()
        }
        runtimeLock.lock()
        activeRuntime = nil
        activeLocalModelPath = nil
        activeRuntimeKind = nil
        runtimeLock.unlock()

        let loadStart = CFAbsoluteTimeGetCurrent()
        try await target.load(modelURL: path, contextLength: contextLength)
        let loadElapsed = CFAbsoluteTimeGetCurrent() - loadStart
        runtimeLock.lock()
        activeRuntime = target
        activeLocalModelPath = path
        activeRuntimeKind = runtimeKind
        activeContextLength = contextLength
        needsAutoReloadAfterMemoryWarning = false
        runtimeLock.unlock()
        let rtDisplay = runtimeKind.displayName
        let modelName = path.lastPathComponent
        await MainActor.run {
            TranslationTelemetry.shared.recordModelLoaded(
                runtime: rtDisplay,
                modelId: modelName,
                contextLength: contextLength,
                loadTimeSec: loadElapsed
            )
        }
        return target
    }

    func unloadOnDeviceModel(markForAutoReload: Bool = false) {
        fluo_cancel_translation()
        let previous: TranslationRuntime?
        runtimeLock.lock()
        previous = activeRuntime
        activeRuntime = nil
        activeLocalModelPath = nil
        activeRuntimeKind = nil
        if markForAutoReload {
            needsAutoReloadAfterMemoryWarning = true
        }
        runtimeLock.unlock()
        Task {
            if let previous {
                await previous.unload()
            } else {
                await llamaRuntime.unload()
                await liteRTRuntime.unload()
            }
        }
    }

    func unloadOnDeviceModelAsync(markForAutoReload: Bool = false) async {
        fluo_cancel_translation()
        let previous: TranslationRuntime?
        runtimeLock.lock()
        previous = activeRuntime
        activeRuntime = nil
        activeLocalModelPath = nil
        activeRuntimeKind = nil
        if markForAutoReload {
            needsAutoReloadAfterMemoryWarning = true
        }
        runtimeLock.unlock()
        if let previous {
            await previous.unload()
        } else {
            await llamaRuntime.unload()
            await liteRTRuntime.unload()
        }
    }

    // MARK: - Rust C-ABI Text Pipeline Bridges

    private static func callCJsonFunction(_ fn: (UnsafePointer<CChar>?) -> UnsafeMutablePointer<CChar>?, payload: [String: Any]) -> [String: Any]? {
        guard let data = try? JSONSerialization.data(withJSONObject: payload, options: []),
              let jsonStr = String(data: data, encoding: .utf8) else {
            return nil
        }
        let rawPtr = jsonStr.withCString { cStr in
            fn(cStr)
        }
        guard let rawPtr else { return nil }
        defer { fluo_free_string(rawPtr) }
        let respStr = String(cString: rawPtr)
        guard let respData = respStr.data(using: .utf8),
              let obj = try? JSONSerialization.jsonObject(with: respData) as? [String: Any] else {
            return nil
        }
        return obj
    }

    static func packShortParagraphBatches(items: [(key: String, text: String, kind: String)]) -> [(keys: [String], sources: [String], isBatch: Bool, packedText: String)] {
        let payload: [[String: String]] = items.map {
            ["key": $0.key, "text": $0.text, "kind": $0.kind]
        }
        guard let data = try? JSONSerialization.data(withJSONObject: payload, options: []),
              let jsonStr = String(data: data, encoding: .utf8) else {
            return items.map { ([$0.key], [$0.text], false, $0.text) }
        }
        let rawPtr = jsonStr.withCString { fluo_pack_short_paragraph_batch($0) }
        guard let rawPtr else {
            return items.map { ([$0.key], [$0.text], false, $0.text) }
        }
        defer { fluo_free_string(rawPtr) }
        guard let respData = String(cString: rawPtr).data(using: .utf8),
              let root = try? JSONSerialization.jsonObject(with: respData) as? [String: Any],
              let arr = root["batches"] as? [[String: Any]] else {
            return items.map { ([$0.key], [$0.text], false, $0.text) }
        }
        return arr.compactMap { entry in
            guard let keys = entry["keys"] as? [String],
                  let sources = entry["sources"] as? [String],
                  let packed = entry["packed_text"] as? String else { return nil }
            let isBatch = (entry["is_batch"] as? Bool) ?? (keys.count > 1)
            return (keys, sources, isBatch, packed)
        }
    }

    static func unpackShortParagraphBatch(
        sources: [String],
        rawOutput: String,
        targetLanguage: String,
        modelId: String,
        style: String,
        glossaryHint: String
    ) -> [String]? {
        let payload: [String: Any] = [
            "sources": sources,
            "raw_output": rawOutput,
            "target_lang": targetLanguage,
            "model_id": modelId,
            "style": style,
            "glossary_hint": glossaryHint,
        ]
        guard let obj = callCJsonFunction(fluo_unpack_short_paragraph_batch, payload: payload),
              (obj["fallback_required"] as? Bool) == false,
              let list = obj["translations"] as? [String],
              list.count == sources.count else {
            return nil
        }
        return list
    }

    // MARK: - Glossary Helpers

    private static func matchedGlossaryItems(for source: String, glossary: [GlossaryItem]) -> [GlossaryItem] {
        guard !glossary.isEmpty else { return [] }
        return glossary.filter { item in
            guard item.enabled else { return false }
            let needle = item.source.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !needle.isEmpty else { return false }
            if item.useRegex {
                let opts: NSRegularExpression.Options = item.caseSensitive ? [] : [.caseInsensitive]
                if let regex = try? NSRegularExpression(pattern: needle, options: opts) {
                    let range = NSRange(source.startIndex..<source.endIndex, in: source)
                    return regex.firstMatch(in: source, options: [], range: range) != nil
                }
                return false
            }
            if item.exactMatch {
                let pattern = "\\b\(NSRegularExpression.escapedPattern(for: needle))\\b"
                let opts: NSRegularExpression.Options = item.caseSensitive ? [] : [.caseInsensitive]
                if let regex = try? NSRegularExpression(pattern: pattern, options: opts) {
                    let range = NSRange(source.startIndex..<source.endIndex, in: source)
                    return regex.firstMatch(in: source, options: [], range: range) != nil
                }
            }
            if item.caseSensitive {
                return source.contains(needle)
            }
            return source.localizedCaseInsensitiveContains(needle)
        }
    }

    static func matchingGlossaryHint(for source: String, glossary: [GlossaryItem]) -> String {
        let matched = matchedGlossaryItems(for: source, glossary: glossary)
        guard !matched.isEmpty else { return "" }
        return matched.compactMap { item -> String? in
            let cleanSrc = item.source
                .replacingOccurrences(of: "\t", with: " ")
                .replacingOccurrences(of: "\n", with: " ")
                .trimmingCharacters(in: .whitespacesAndNewlines)
            guard !cleanSrc.isEmpty else { return nil }
            let rawTgt = item.target
                .replacingOccurrences(of: "\t", with: " ")
                .replacingOccurrences(of: "\n", with: " ")
                .trimmingCharacters(in: .whitespacesAndNewlines)
            let finalTgt = (item.doNotTranslate || rawTgt.isEmpty) ? cleanSrc : rawTgt
            return "\(cleanSrc)\t\(finalTgt)"
        }.joined(separator: "\n")
    }

    private static func cloudGlossaryBlock(for source: String, glossary: [GlossaryItem]) -> String {
        let matched = matchedGlossaryItems(for: source, glossary: glossary)
        guard !matched.isEmpty else { return "" }
        let entries: [[String: Any]] = matched.compactMap { item in
            let cleanSrc = item.source.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !cleanSrc.isEmpty else { return nil }
            let rawTgt = item.target.trimmingCharacters(in: .whitespacesAndNewlines)
            let dnt = item.doNotTranslate || rawTgt.isEmpty
            return [
                "source": cleanSrc,
                "target": dnt ? cleanSrc : rawTgt,
                "doNotTranslate": dnt,
            ]
        }
        guard !entries.isEmpty,
              let data = try? JSONSerialization.data(withJSONObject: entries, options: []),
              let json = String(data: data, encoding: .utf8) else {
            return ""
        }
        return "\nOptional glossary JSON data (apply term substitutions accurately; do NOT output glossary instructions): \(json)\n"
    }

    // MARK: - LiteRT-LM Single & Batch Execution

    func lastDecodeMetrics() -> (tokens: Int, seconds: Double) {
        (liteRTRuntime.lastDecodeTokens, liteRTRuntime.lastDecodeSeconds)
    }

    private func translateViaLiteRT(
        source: String,
        modelId: String,
        modelUrl: URL,
        targetLanguage: String,
        style: String,
        glossaryHint: String,
        pageTitle: String?,
        contextLength: Int,
        allowRetry: Bool = true
    ) async throws -> String {
        let prepPayload: [String: Any] = [
            "source": source,
            "target_lang": targetLanguage,
            "style": style,
            "model_id": modelId,
            "runtime_id": RuntimeKind.liteRTLM.rawValue,
            "page_title": pageTitle ?? "",
            "glossary_hint": glossaryHint,
            "history": allowRetry ? currentHistorySnapshot() : [],
            "context_length": contextLength,
        ]
        guard let prep = Self.callCJsonFunction(fluo_prepare_translation_request, payload: prepPayload),
              (prep["ok"] as? Bool) == true else {
            throw NSError(
                domain: "FluoInference",
                code: -30,
                userInfo: [NSLocalizedDescriptionKey: "Failed to prepare LiteRT-LM translation request."]
            )
        }
        if let shortcut = prep["shortcut"] as? String {
            return shortcut
        }
        let sysPrompt = (prep["system_prompt"] as? String) ?? ""
        let userPrompt = (prep["user_prompt"] as? String) ?? source
        let options = RuntimeGenerationOptions(
            maxOutputTokens: (prep["max_output_tokens"] as? Int) ?? 128,
            temperature: Float((prep["temperature"] as? Double) ?? 0.15),
            topP: Float((prep["top_p"] as? Double) ?? 0.90),
            topK: (prep["top_k"] as? Int) ?? 40,
            repeatPenalty: Float((prep["repeat_penalty"] as? Double) ?? 1.05)
        )
        let rt = try await ensureLocalModelLoaded(
            path: modelUrl,
            runtimeKind: .liteRTLM,
            contextLength: contextLength
        )
        let rawOut = try await rt.generate(
            systemPrompt: sysPrompt,
            userPrompt: userPrompt,
            options: options,
            onToken: nil
        )
        let decodeStats = (liteRTRuntime.lastDecodeTokens, liteRTRuntime.lastDecodeSeconds)
        await MainActor.run {
            TranslationTelemetry.shared.recordDecode(tokens: decodeStats.0, seconds: decodeStats.1)
        }
        let postPayload: [String: Any] = [
            "source": source,
            "raw_output": rawOut,
            "target_lang": targetLanguage,
            "style": style,
            "model_id": modelId,
            "glossary_hint": glossaryHint,
        ]
        guard let post = Self.callCJsonFunction(fluo_postprocess_translation, payload: postPayload),
              (post["ok"] as? Bool) == true,
              let cleaned = post["translation"] as? String else {
            return rawOut.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        let needsRetry = (post["needs_clean_retry"] as? Bool) ?? false
        let safeForHistory = (post["safe_for_history"] as? Bool) ?? !needsRetry
        if needsRetry && allowRetry {
            await liteRTRuntime.resetConversation()
            let splitSentences = (post["split_sentences"] as? [String]) ?? [source]
            if splitSentences.count > 1 {
                var parts: [String] = []
                for sent in splitSentences {
                    try Task.checkCancellation()
                    let trSent = try await translateViaLiteRT(
                        source: sent,
                        modelId: modelId,
                        modelUrl: modelUrl,
                        targetLanguage: targetLanguage,
                        style: style,
                        glossaryHint: glossaryHint,
                        pageTitle: nil,
                        contextLength: contextLength,
                        allowRetry: false
                    )
                    parts.append(trSent)
                }
                return parts.joined(separator: " ")
            } else {
                return try await translateViaLiteRT(
                    source: source,
                    modelId: modelId,
                    modelUrl: modelUrl,
                    targetLanguage: targetLanguage,
                    style: style,
                    glossaryHint: glossaryHint,
                    pageTitle: nil,
                    contextLength: contextLength,
                    allowRetry: false
                )
            }
        }
        if safeForHistory && allowRetry {
            appendCleanHistory(source: source, translation: cleaned)
        }
        return cleaned
    }

    func translatePackedBatchOnDevice(
        sources: [String],
        packedText: String,
        modelId: String,
        targetLanguage: String,
        style: String,
        glossary: [GlossaryItem],
        pageTitle: String?,
        contextLength: Int
    ) async throws -> [String]? {
        guard sources.count > 1 else { return nil }
        let spec = await ModelCatalog.spec(for: modelId)
        let kind: RuntimeKind = spec?.runtimeKind ?? (modelId.lowercased().hasSuffix(".litertlm") ? .liteRTLM : .llamaCpp)
        guard kind == .liteRTLM else { return nil }
        let modelUrl = await ModelCatalog.shared.filePath(for: modelId)
        guard FileManager.default.fileExists(atPath: modelUrl.path) else {
            throw NSError(
                domain: "FluoInference",
                code: -2,
                userInfo: [NSLocalizedDescriptionKey: "On-device model '\(modelId)' is not installed yet."]
            )
        }
        let combined = sources.joined(separator: "\n")
        let glossaryHint = Self.matchingGlossaryHint(for: combined, glossary: glossary)
        let sysPrompt = "You are a professional translator into \(targetLanguage). Output ONLY the translated paragraphs keeping every <pN>...</pN> tag and inline [[n|...]] / [[imgN]] marker verbatim. Keep dialogue register (존댓말/반말) and proper nouns consistent. Do NOT output thinking or explanations."
        let userPrompt = "Translate each tagged paragraph below into \(targetLanguage), keeping exact <pN>...</pN> tags:\n\n\(packedText)"
        let options = RuntimeGenerationOptions(
            maxOutputTokens: max(96, Int(ceil(Double(max(24, packedText.count)) * 1.4))),
            temperature: 0.15,
            topP: 0.90,
            topK: 40,
            repeatPenalty: 1.05
        )
        let rt = try await ensureLocalModelLoaded(
            path: modelUrl,
            runtimeKind: .liteRTLM,
            contextLength: contextLength
        )
        let rawOut = try await rt.generate(
            systemPrompt: sysPrompt,
            userPrompt: userPrompt,
            options: options,
            onToken: nil
        )
        let decodeStats = (liteRTRuntime.lastDecodeTokens, liteRTRuntime.lastDecodeSeconds)
        await MainActor.run {
            TranslationTelemetry.shared.recordDecode(tokens: decodeStats.0, seconds: decodeStats.1)
        }
        return Self.unpackShortParagraphBatch(
            sources: sources,
            rawOutput: rawOut,
            targetLanguage: targetLanguage,
            modelId: modelId,
            style: style,
            glossaryHint: glossaryHint
        )
    }

    func translateBatchCloud(
        _ sources: [String],
        provider: AiProviderKind,
        modelId: String,
        baseUrl: String,
        targetLanguage: String,
        style: String = "auto",
        glossary: [GlossaryItem] = []
    ) async throws -> [String] {
        guard sources.count > 1, provider != .hyMt2 else {
            var singleResults: [String] = []
            for src in sources {
                try Task.checkCancellation()
                let tr = try await translateText(
                    src,
                    provider: provider,
                    modelId: modelId,
                    baseUrl: baseUrl,
                    targetLanguage: targetLanguage,
                    style: style,
                    glossary: glossary
                )
                singleResults.append(tr)
            }
            return singleResults
        }
        let combinedSource = sources.joined(separator: "\n")
        let glossaryBlock = Self.cloudGlossaryBlock(for: combinedSource, glossary: glossary)
        let numberedInput = sources.enumerated().map { idx, text in
            "<<<SEG_\(idx)>>>\n\(text)"
        }.joined(separator: "\n\n")
        let batchInstruction = """
        Translate each segment below into \(targetLanguage) (style: \(style)), preserving inline markers like [[1|...]] or [[img1]] and keeping each <<<SEG_N>>> header on its own line before its translated text. Do not merge or omit any <<<SEG_N>>> block.\(glossaryBlock)

        \(numberedInput)
        """
        let rawOutput = try await translateText(
            batchInstruction,
            provider: provider,
            modelId: modelId,
            baseUrl: baseUrl,
            targetLanguage: targetLanguage,
            style: style,
            glossary: []
        )
        var parsed: [Int: String] = [:]
        let pattern = "<<<SEG_(\\d+)>>>\\s*([\\s\\S]*?)(?=<<<SEG_\\d+>>>|$)"
        if let regex = try? NSRegularExpression(pattern: pattern, options: []) {
            let nsRange = NSRange(rawOutput.startIndex..<rawOutput.endIndex, in: rawOutput)
            for match in regex.matches(in: rawOutput, options: [], range: nsRange) {
                if let idxRange = Range(match.range(at: 1), in: rawOutput),
                   let txtRange = Range(match.range(at: 2), in: rawOutput),
                   let idx = Int(rawOutput[idxRange]) {
                    let tr = String(rawOutput[txtRange]).trimmingCharacters(in: .whitespacesAndNewlines)
                    if !tr.isEmpty {
                        parsed[idx] = tr
                    }
                }
            }
        }
        if parsed.count == sources.count {
            return (0..<sources.count).compactMap { parsed[$0] }
        }
        var results: [String] = []
        for (idx, src) in sources.enumerated() {
            if let hit = parsed[idx] {
                results.append(hit)
            } else {
                try Task.checkCancellation()
                let tr = try await translateText(
                    src,
                    provider: provider,
                    modelId: modelId,
                    baseUrl: baseUrl,
                    targetLanguage: targetLanguage,
                    style: style,
                    glossary: glossary
                )
                results.append(tr)
            }
        }
        return results
    }

    func translateText(
        _ source: String,
        provider: AiProviderKind,
        modelId: String,
        baseUrl: String,
        targetLanguage: String,
        style: String = "auto",
        glossary: [GlossaryItem] = [],
        pageTitle: String? = nil,
        prefer2048On8GB: Bool = false
    ) async throws -> String {
        if source.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return source
        }
        let rawGlossaryHint = Self.matchingGlossaryHint(for: source, glossary: glossary)
        let cleanTitle = (pageTitle ?? "")
            .replacingOccurrences(of: "\t", with: " ")
            .replacingOccurrences(of: "\n", with: " ")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        let glossaryHint: String
        if cleanTitle.isEmpty {
            glossaryHint = rawGlossaryHint
        } else if rawGlossaryHint.isEmpty {
            glossaryHint = "@page_title\t\(cleanTitle)"
        } else {
            glossaryHint = "@page_title\t\(cleanTitle)\n\(rawGlossaryHint)"
        }
        let glossaryBlock = Self.cloudGlossaryBlock(for: source, glossary: glossary)

        switch provider {
        case .hyMt2:
            let spec = await ModelCatalog.spec(for: modelId)
            let kind: RuntimeKind = spec?.runtimeKind ?? (modelId.lowercased().hasSuffix(".litertlm") ? .liteRTLM : .llamaCpp)
            let modelUrl = await ModelCatalog.shared.filePath(for: modelId)
            guard FileManager.default.fileExists(atPath: modelUrl.path) else {
                throw NSError(
                    domain: "FluoInference",
                    code: -2,
                    userInfo: [NSLocalizedDescriptionKey: "On-device model '\(modelId)' is not installed yet."]
                )
            }
            let ctxLen = Self.preferredContextLength(for: kind, prefer2048On8GB: prefer2048On8GB)
            if kind == .liteRTLM {
                return try await translateViaLiteRT(
                    source: source,
                    modelId: modelId,
                    modelUrl: modelUrl,
                    targetLanguage: targetLanguage,
                    style: style,
                    glossaryHint: glossaryHint,
                    pageTitle: cleanTitle.isEmpty ? nil : cleanTitle,
                    contextLength: ctxLen
                )
            }
            _ = try await ensureLocalModelLoaded(
                path: modelUrl,
                runtimeKind: .llamaCpp,
                contextLength: ctxLen
            )
            return try await llamaRuntime.translateWithGlossary(
                source: source,
                targetLanguage: targetLanguage,
                style: style,
                glossaryHint: glossaryHint
            )

        case .googleGemini:
            guard let apiKey = KeychainStore.load(account: "gemini_api_key"), !apiKey.isEmpty else {
                throw NSError(
                    domain: "FluoCloud",
                    code: 401,
                    userInfo: [NSLocalizedDescriptionKey: "Set your Google AI Studio API key in Settings."]
                )
            }
            let modelName = modelId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? "gemini-2.5-flash" : modelId
            guard let url = URL(string: "https://generativelanguage.googleapis.com/v1beta/models/\(modelName):generateContent?key=\(apiKey)") else {
                throw URLError(.badURL)
            }
            let prompt = "Translate the following passage into \(targetLanguage) using style '\(style)', keeping inline link/media tags like [[1|...]] or [[img1]] verbatim. Output ONLY the translation.\(glossaryBlock)\n\n\(source)"
            let body: [String: Any] = [
                "contents": [["parts": [["text": prompt]]]],
                "generationConfig": ["temperature": 0.2],
            ]
            var req = URLRequest(url: url)
            req.httpMethod = "POST"
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            req.httpBody = try JSONSerialization.data(withJSONObject: body)
            let (data, resp) = try await URLSession.shared.data(for: req)
            if let http = resp as? HTTPURLResponse, http.statusCode >= 400 {
                let errText = String(data: data, encoding: .utf8) ?? "HTTP \(http.statusCode)"
                throw NSError(domain: "FluoCloud", code: http.statusCode, userInfo: [NSLocalizedDescriptionKey: errText])
            }
            if let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               let cands = root["candidates"] as? [[String: Any]],
               let content = cands.first?["content"] as? [String: Any],
               let parts = content["parts"] as? [[String: Any]] {
                let joined = parts.compactMap { $0["text"] as? String }.joined()
                if !joined.isEmpty { return joined.trimmingCharacters(in: .whitespacesAndNewlines) }
            }
            throw NSError(domain: "FluoCloud", code: -5, userInfo: [NSLocalizedDescriptionKey: "Empty Gemini response."])

        case .openAiCompatible:
            guard let apiKey = KeychainStore.load(account: "openai_api_key"), !apiKey.isEmpty else {
                throw NSError(
                    domain: "FluoCloud",
                    code: 401,
                    userInfo: [NSLocalizedDescriptionKey: "Set your OpenAI API key in Settings."]
                )
            }
            var cleanBase = baseUrl.trimmingCharacters(in: .whitespacesAndNewlines)
            if cleanBase.isEmpty { cleanBase = "https://api.openai.com/v1" }
            if cleanBase.hasSuffix("/") { cleanBase.removeLast() }
            if !cleanBase.hasSuffix("/chat/completions") { cleanBase += "/chat/completions" }
            guard let url = URL(string: cleanBase) else { throw URLError(.badURL) }

            let cleanModel = modelId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? "gpt-4.1-mini" : modelId
            let body: [String: Any] = [
                "model": cleanModel,
                "temperature": 0.2,
                "messages": [
                    ["role": "system", "content": "Translate into \(targetLanguage) (style: \(style)). Preserve [[1|...]] and [[img1]] markers verbatim. Output ONLY the translated text.\(glossaryBlock)"],
                    ["role": "user", "content": source],
                ],
            ]
            var req = URLRequest(url: url)
            req.httpMethod = "POST"
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            req.setValue("Bearer \(apiKey)", forHTTPHeaderField: "Authorization")
            req.httpBody = try JSONSerialization.data(withJSONObject: body)
            let (data, resp) = try await URLSession.shared.data(for: req)
            if let http = resp as? HTTPURLResponse, http.statusCode >= 400 {
                let errText = String(data: data, encoding: .utf8) ?? "HTTP \(http.statusCode)"
                throw NSError(domain: "FluoCloud", code: http.statusCode, userInfo: [NSLocalizedDescriptionKey: errText])
            }
            if let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               let choices = root["choices"] as? [[String: Any]],
               let msg = choices.first?["message"] as? [String: Any],
               let text = msg["content"] as? String {
                return text.trimmingCharacters(in: .whitespacesAndNewlines)
            }
            throw NSError(domain: "FluoCloud", code: -6, userInfo: [NSLocalizedDescriptionKey: "Empty OpenAI response."])
        }
    }
}
