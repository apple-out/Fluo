import Foundation

final class LlamaCppRuntime: TranslationRuntime {
    let kind: RuntimeKind = .llamaCpp
    private let lock = NSLock()
    private(set) var loadedModelURL: URL?
    private(set) var loadedContextLength: Int = 2048

    var isLoaded: Bool {
        lock.lock()
        defer { lock.unlock() }
        return loadedModelURL != nil
    }

    func load(modelURL: URL, contextLength: Int) async throws {
        let clampedCtx = max(1024, min(contextLength, 4096))
        try await Task.detached(priority: .userInitiated) {
            self.lock.lock()
            defer { self.lock.unlock() }
            if self.loadedModelURL == modelURL && self.loadedContextLength == clampedCtx {
                return
            }
            let code = modelURL.path.withCString { cPath in
                fluo_load_model(cPath, 99, UInt32(clampedCtx))
            }
            guard code == 0 else {
                var detail = ""
                if let errPtr = fluo_last_error() {
                    detail = String(cString: errPtr)
                    fluo_free_string(errPtr)
                }
                let suffix = detail.isEmpty ? "" : ": \(detail)"
                throw NSError(
                    domain: "FluoInference",
                    code: Int(code),
                    userInfo: [NSLocalizedDescriptionKey: "Failed to load GGUF model (code \(code))\(suffix)"]
                )
            }
            self.loadedModelURL = modelURL
            self.loadedContextLength = clampedCtx
        }.value
    }

    func unload() async {
        fluo_cancel_translation()
        await Task.detached(priority: .userInitiated) {
            self.lock.lock()
            defer { self.lock.unlock() }
            fluo_unload_model()
            self.loadedModelURL = nil
        }.value
    }

    /// Low-level raw prompt execution path is delegated through the Rust C-ABI translation helper
    /// (`translateWithGlossary`) so Hy-MT2/Hy-MT3/Qwen3.5/Gemma4 keep full token-level logit guards.
    func generate(
        systemPrompt: String,
        userPrompt: String,
        options: RuntimeGenerationOptions,
        onToken: ((String) -> Void)?
    ) async throws -> String {
        throw NSError(
            domain: "FluoInference",
            code: -10,
            userInfo: [NSLocalizedDescriptionKey: "LlamaCppRuntime executes via translateWithGlossary(...) C-ABI path."]
        )
    }

    func translateWithGlossary(
        source: String,
        targetLanguage: String,
        style: String,
        glossaryHint: String
    ) async throws -> String {
        try await Task.detached(priority: .userInitiated) {
            self.lock.lock()
            defer { self.lock.unlock() }
            let rawPtr = source.withCString { cSrc in
                targetLanguage.withCString { cTarget in
                    style.withCString { cStyle in
                        glossaryHint.withCString { cGlossary in
                            fluo_translate_with_glossary(cSrc, cTarget, cStyle, cGlossary)
                        }
                    }
                }
            }
            guard let rawPtr else {
                throw NSError(
                    domain: "FluoInference",
                    code: -1,
                    userInfo: [NSLocalizedDescriptionKey: "Null response from llama.cpp inference engine."]
                )
            }
            defer { fluo_free_string(rawPtr) }
            let jsonStr = String(cString: rawPtr)
            guard let data = jsonStr.data(using: .utf8),
                  let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
                throw NSError(
                    domain: "FluoInference",
                    code: -3,
                    userInfo: [NSLocalizedDescriptionKey: "Malformed JSON response from llama.cpp engine."]
                )
            }
            if (obj["ok"] as? Bool) == true, let tr = obj["translation"] as? String {
                return tr
            }
            let errMsg = (obj["error"] as? String) ?? "Unknown llama.cpp inference error"
            throw NSError(
                domain: "FluoInference",
                code: -4,
                userInfo: [NSLocalizedDescriptionKey: errMsg]
            )
        }.value
    }

    func cancelCurrent() async {
        fluo_cancel_translation()
    }
}
