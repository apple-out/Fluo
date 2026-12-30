import Foundation

public enum RuntimeKind: String, Codable, CaseIterable, Sendable {
    case liteRTLM      // Primary target (Gemma 4 E2B via Google LiteRT-LM Swift SDK)
    case llamaCpp      // Existing GGUF fallback / A/B benchmark runtime
    case coreMLANE     // Plan B reserved (Core ML ANE runtime placeholder)

    public var displayName: String {
        switch self {
        case .liteRTLM: return "LiteRT-LM (GPU)"
        case .llamaCpp: return "llama.cpp (Metal)"
        case .coreMLANE: return "Core ML (ANE · Plan B)"
        }
    }
}

public struct RuntimeGenerationOptions: Sendable {
    public let maxOutputTokens: Int
    public let temperature: Float
    public let topP: Float
    public let topK: Int
    public let repeatPenalty: Float

    public init(
        maxOutputTokens: Int,
        temperature: Float,
        topP: Float,
        topK: Int,
        repeatPenalty: Float = 1.05
    ) {
        self.maxOutputTokens = max(16, maxOutputTokens)
        self.temperature = max(0.0, temperature)
        self.topP = min(max(0.0, topP), 1.0)
        self.topK = max(1, topK)
        self.repeatPenalty = max(1.0, repeatPenalty)
    }
}

public protocol TranslationRuntime: AnyObject {
    var kind: RuntimeKind { get }
    var isLoaded: Bool { get }
    var loadedModelURL: URL? { get }
    var loadedContextLength: Int { get }

    func load(modelURL: URL, contextLength: Int) async throws
    func unload() async
    func generate(
        systemPrompt: String,
        userPrompt: String,
        options: RuntimeGenerationOptions,
        onToken: ((String) -> Void)?
    ) async throws -> String
    func cancelCurrent() async
    func notifyBatchCompleted() async
}

public extension TranslationRuntime {
    func notifyBatchCompleted() async {}
}
