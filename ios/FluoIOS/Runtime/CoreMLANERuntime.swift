import Foundation

/// Plan B placeholder for future Apple Neural Engine (Core ML `.mlmodelc`) execution.
/// Swap in this runtime when real-device LiteRT-LM benchmarks miss speed, thermal, or memory targets.
final class CoreMLANERuntime: TranslationRuntime {
    let kind: RuntimeKind = .coreMLANE
    private(set) var loadedModelURL: URL?
    private(set) var loadedContextLength: Int = 1024

    var isLoaded: Bool {
        loadedModelURL != nil
    }

    func load(modelURL: URL, contextLength: Int) async throws {
        throw NSError(
            domain: "FluoCoreMLANE",
            code: -100,
            userInfo: [
                NSLocalizedDescriptionKey:
                    "CoreMLANERuntime (Plan B) is reserved and not yet packaged with .mlmodelc weights."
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
            domain: "FluoCoreMLANE",
            code: -101,
            userInfo: [
                NSLocalizedDescriptionKey:
                    "CoreMLANERuntime (Plan B) is not enabled in this build."
            ]
        )
    }

    func cancelCurrent() async {}
}
