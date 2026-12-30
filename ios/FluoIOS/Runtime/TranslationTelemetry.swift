import Darwin
import Foundation
import os
import SwiftUI
import UIKit

@MainActor
final class TranslationTelemetry: ObservableObject {
    static let shared = TranslationTelemetry()

    @Published var activeRuntime: String = "Idle"
    @Published var activeModelId: String = "-"
    @Published var contextLength: Int = 0
    @Published var modelLoadTimeSec: Double = 0
    @Published var firstViewportCompletionSec: Double = 0
    @Published var avgDecodeTokensPerSec: Double = 0
    @Published var currentPhysFootprintMB: Double = 0
    @Published var peakPhysFootprintMB: Double = 0
    @Published var currentAvailableMemoryMB: Double = 0
    @Published var minAvailableMemoryMB: Double = 0
    @Published var currentThermalState: String = "nominal"
    @Published var thermalHistory: [String] = []

    @Published var batchAttempts: Int = 0
    @Published var batchSuccesses: Int = 0
    @Published var singleFallbackCount: Int = 0
    @Published var cacheHits: Int = 0
    @Published var cacheLookups: Int = 0

    private var totalDecodeTokens: Int = 0
    private var totalDecodeSec: Double = 0
    private var thermalObserver: NSObjectProtocol?

    var batchSuccessRate: Double {
        guard batchAttempts > 0 else { return 0 }
        return Double(batchSuccesses) / Double(batchAttempts) * 100.0
    }

    var cacheHitRate: Double {
        guard cacheLookups > 0 else { return 0 }
        return Double(cacheHits) / Double(cacheLookups) * 100.0
    }

    private init() {
        let initial = Self.thermalLabel(ProcessInfo.processInfo.thermalState)
        currentThermalState = initial
        thermalHistory = [initial]
        refreshMemorySample()
        thermalObserver = NotificationCenter.default.addObserver(
            forName: ProcessInfo.thermalStateDidChangeNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor in
                self?.recordThermalStateChange()
            }
        }
    }

    deinit {
        if let thermalObserver {
            NotificationCenter.default.removeObserver(thermalObserver)
        }
    }

    static func thermalLabel(_ state: ProcessInfo.ThermalState) -> String {
        switch state {
        case .nominal: return "nominal"
        case .fair: return "fair"
        case .serious: return "serious"
        case .critical: return "critical"
        @unknown default: return "unknown"
        }
    }

    nonisolated static func sampleMemoryMB() -> (physMB: Double, availMB: Double) {
        var physMB = 0.0
        var info = task_vm_info_data_t()
        var count = mach_msg_type_number_t(MemoryLayout<task_vm_info_data_t>.size / MemoryLayout<integer_t>.size)
        let kr = withUnsafeMutablePointer(to: &info) { ptr in
            ptr.withMemoryRebound(to: integer_t.self, capacity: Int(count)) { intPtr in
                task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), intPtr, &count)
            }
        }
        if kr == KERN_SUCCESS {
            physMB = Double(info.phys_footprint) / 1_048_576.0
        }
        #if os(iOS)
        let availMB = Double(os_proc_available_memory()) / 1_048_576.0
        #else
        let availMB = 0.0
        #endif
        return (physMB, availMB)
    }

    func refreshMemorySample() {
        let sample = Self.sampleMemoryMB()
        currentPhysFootprintMB = sample.physMB
        if sample.physMB > peakPhysFootprintMB {
            peakPhysFootprintMB = sample.physMB
        }
        currentAvailableMemoryMB = sample.availMB
        if sample.availMB > 0 && (minAvailableMemoryMB == 0 || sample.availMB < minAvailableMemoryMB) {
            minAvailableMemoryMB = sample.availMB
        }
    }

    func recordThermalStateChange() {
        let label = Self.thermalLabel(ProcessInfo.processInfo.thermalState)
        currentThermalState = label
        if thermalHistory.last != label {
            thermalHistory.append(label)
            if thermalHistory.count > 24 {
                thermalHistory.removeFirst(thermalHistory.count - 24)
            }
        }
    }

    func recordModelLoaded(runtime: String, modelId: String, contextLength: Int, loadTimeSec: Double) {
        activeRuntime = runtime
        activeModelId = modelId
        self.contextLength = contextLength
        modelLoadTimeSec = loadTimeSec
        refreshMemorySample()
    }

    func recordFirstViewport(elapsedSec: Double) {
        firstViewportCompletionSec = elapsedSec
        refreshMemorySample()
    }

    func recordDecode(tokens: Int, seconds: Double) {
        guard tokens > 0, seconds > 0 else { return }
        totalDecodeTokens += tokens
        totalDecodeSec += seconds
        avgDecodeTokensPerSec = Double(totalDecodeTokens) / max(0.001, totalDecodeSec)
        refreshMemorySample()
    }

    func recordCacheLookup(hit: Bool) {
        cacheLookups += 1
        if hit { cacheHits += 1 }
    }

    func recordBatchAttempt(succeeded: Bool) {
        batchAttempts += 1
        if succeeded {
            batchSuccesses += 1
        } else {
            singleFallbackCount += 1
        }
    }

    func resetSessionMetrics() {
        modelLoadTimeSec = 0
        firstViewportCompletionSec = 0
        totalDecodeTokens = 0
        totalDecodeSec = 0
        avgDecodeTokensPerSec = 0
        peakPhysFootprintMB = 0
        minAvailableMemoryMB = 0
        batchAttempts = 0
        batchSuccesses = 0
        singleFallbackCount = 0
        cacheHits = 0
        cacheLookups = 0
        let label = Self.thermalLabel(ProcessInfo.processInfo.thermalState)
        currentThermalState = label
        thermalHistory = [label]
        refreshMemorySample()
    }

    func exportReportString() -> String {
        refreshMemorySample()
        let ramGB = String(format: "%.1f", ModelCatalog.deviceRAMGB)
        let loadStr = String(format: "%.2f", modelLoadTimeSec)
        let vpStr = String(format: "%.2f", firstViewportCompletionSec)
        let tokStr = String(format: "%.1f", avgDecodeTokensPerSec)
        let physStr = String(format: "%.0f", currentPhysFootprintMB)
        let peakStr = String(format: "%.0f", peakPhysFootprintMB)
        let availStr = String(format: "%.0f", currentAvailableMemoryMB)
        let minAvailStr = String(format: "%.0f", minAvailableMemoryMB)
        let batchPct = String(format: "%.0f", batchSuccessRate)
        let cachePct = String(format: "%.0f", cacheHitRate)
        let thermSeq = thermalHistory.joined(separator: " -> ")
        return """
        [Fluo iOS On-Device Telemetry Report]
        Device RAM: \(ramGB) GB
        Runtime: \(activeRuntime)
        Model: \(activeModelId) (n_ctx=\(contextLength))
        Model Load Time: \(loadStr) s
        First Viewport Time: \(vpStr) s
        Avg Decode Speed: \(tokStr) tok/s
        Memory phys_footprint: \(physStr) MB (peak \(peakStr) MB)
        Available Memory: \(availStr) MB (min \(minAvailStr) MB)
        Thermal State: \(currentThermalState) [\(thermSeq)]
        Batch Success: \(batchSuccesses)/\(batchAttempts) (\(batchPct)%) · Single Fallbacks: \(singleFallbackCount)
        Cache Hit Rate: \(cacheHits)/\(cacheLookups) (\(cachePct)%)
        """
    }
}

struct TelemetryHUDOverlay: View {
    @ObservedObject private var telemetry = TranslationTelemetry.shared
    @State private var collapsed = false
    @State private var copiedBadge = false

    private var thermalColor: Color {
        switch telemetry.currentThermalState {
        case "nominal": return .green
        case "fair": return .yellow
        case "serious": return .orange
        case "critical": return .red
        default: return .secondary
        }
    }

    var body: some View {
        Group {
            if collapsed {
                Button {
                    collapsed = false
                } label: {
                    HStack(spacing: 4) {
                        Circle().fill(thermalColor).frame(width: 7, height: 7)
                        Text(String(format: "%.0fMB", telemetry.currentPhysFootprintMB))
                            .font(.caption2.monospacedDigit().weight(.semibold))
                    }
                    .padding(.horizontal, 8)
                    .padding(.vertical, 5)
                    .background(.ultraThinMaterial, in: Capsule())
                }
                .buttonStyle(.plain)
            } else {
                VStack(alignment: .leading, spacing: 3) {
                    HStack(spacing: 6) {
                        Circle().fill(thermalColor).frame(width: 7, height: 7)
                        Text(telemetry.activeRuntime)
                            .font(.caption2.weight(.bold))
                            .lineLimit(1)
                        Spacer(minLength: 4)
                        Button {
                            collapsed = true
                        } label: {
                            Image(systemName: "minus.circle.fill")
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                    }
                    Text("\(telemetry.activeModelId) · ctx \(telemetry.contextLength)")
                        .font(.system(size: 10).monospaced())
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                    Text(String(format: "Load %.2fs · 1stVP %.2fs · %.1f tok/s", telemetry.modelLoadTimeSec, telemetry.firstViewportCompletionSec, telemetry.avgDecodeTokensPerSec))
                        .font(.system(size: 10).monospacedDigit())
                    Text(String(format: "Mem %.0f/%.0fMB · Avail %.0fMB", telemetry.currentPhysFootprintMB, telemetry.peakPhysFootprintMB, telemetry.currentAvailableMemoryMB))
                        .font(.system(size: 10).monospacedDigit())
                    Text(String(format: "Heat %@ · Batch %.0f%% (fb %d) · Cache %.0f%%", telemetry.currentThermalState, telemetry.batchSuccessRate, telemetry.singleFallbackCount, telemetry.cacheHitRate))
                        .font(.system(size: 10).monospacedDigit())
                    HStack(spacing: 8) {
                        Button(copiedBadge ? "Copied" : "Copy") {
                            UIPasteboard.general.string = telemetry.exportReportString()
                            copiedBadge = true
                            DispatchQueue.main.asyncAfter(deadline: .now() + 1.2) {
                                copiedBadge = false
                            }
                        }
                        .font(.system(size: 10, weight: .semibold))
                        .buttonStyle(.borderless)
                        Button("Reset") {
                            telemetry.resetSessionMetrics()
                        }
                        .font(.system(size: 10, weight: .medium))
                        .foregroundStyle(.secondary)
                        .buttonStyle(.borderless)
                    }
                    .padding(.top, 2)
                }
                .padding(8)
                .frame(maxWidth: 235, alignment: .leading)
                .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                        .strokeBorder(Color.white.opacity(0.22), lineWidth: 0.5)
                )
                .shadow(color: .black.opacity(0.18), radius: 8, y: 3)
            }
        }
    }
}
