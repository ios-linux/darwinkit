#if QUALIFICATION_METAL
import Foundation
import Metal
import SwiftUI

@MainActor
struct MetalQualificationView: View {
    @State private var status = "Waiting for Metal"
    private static let expected = ["01234567", "10325476", "23016745", "32107654"]
    private static let source = """
        #include <metal_stdlib>
        using namespace metal;

        kernel void qualification_fill(device uint* output [[buffer(0)]],
                                       uint index [[thread_position_in_grid]]) {
            output[index] = 0x01234567u ^ (index * 0x11111111u);
        }
        """

    private struct Result: Encodable {
        var status = "pending"
        var stage = "device"
        var device: String?
        var values: [String] = []
        var elapsedSeconds: Double = 0
        var error: String?
    }

    var body: some View {
        VStack(spacing: 16) {
            Text("Original Metal compute")
            Text(status)
                .accessibilityIdentifier("metal-compute-status")
        }
        .task { await exerciseMetal() }
    }

    private func exerciseMetal() async {
        let start = ProcessInfo.processInfo.systemUptime
        var result = Result()
        do {
            try persist(result, since: start)
            guard let device = MTLCreateSystemDefaultDevice() else {
                throw failure("No system Metal device")
            }
            result.device = device.name
            result.stage = "compile"
            try persist(result, since: start)
            let pipeline = try makePipeline(device)
            result.stage = "encode"
            try persist(result, since: start)
            guard let queue = device.makeCommandQueue(),
                  let command = queue.makeCommandBuffer(),
                  let buffer = device.makeBuffer(length: 16, options: .storageModeShared),
                  let encoder = command.makeComputeCommandEncoder() else {
                throw failure("Could not allocate the Metal queue, buffer or encoder")
            }
            let words = buffer.contents().bindMemory(to: UInt32.self, capacity: 4)
            words.initialize(repeating: 0xFFFF_FFFF, count: 4)
            encoder.setComputePipelineState(pipeline)
            encoder.setBuffer(buffer, offset: 0, index: 0)
            encoder.dispatchThreadgroups(MTLSize(width: 1, height: 1, depth: 1),
                                         threadsPerThreadgroup: MTLSize(width: 4, height: 1, depth: 1))
            encoder.endEncoding()
            result.stage = "completion"
            try persist(result, since: start)
            await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
                command.addCompletedHandler { _ in continuation.resume() }
                command.commit()
            }
            guard command.status == .completed else {
                throw command.error ?? failure("Metal command ended in state \(command.status.rawValue)")
            }
            result.stage = "readback"
            result.values = UnsafeBufferPointer(start: words, count: 4).map { String(format: "%08x", $0) }
            guard result.values == Self.expected else {
                throw failure("Metal readback did not match the four reference words")
            }
            result.status = "passed"
            status = "Metal compute verified"
            try persist(result, since: start)
        } catch {
            result.status = "failed"
            result.error = error.localizedDescription
            status = "Metal compute failed at \(result.stage)"
            do {
                try persist(result, since: start)
            } catch {
                print("Cannot persist Metal result: \(error)")
            }
        }
    }

    private func makePipeline(_ device: any MTLDevice) throws -> any MTLComputePipelineState {
        let library = try device.makeLibrary(source: Self.source, options: nil)
        guard let function = library.makeFunction(name: "qualification_fill") else {
            throw failure("Compiled shader did not export qualification_fill")
        }
        return try device.makeComputePipelineState(function: function)
    }

    private func failure(_ description: String) -> NSError {
        NSError(domain: "QualificationMetal", code: 1, userInfo: [NSLocalizedDescriptionKey: description])
    }

    private func persist(_ result: Result, since start: Double) throws {
        var observation = result
        observation.elapsedSeconds = ProcessInfo.processInfo.systemUptime - start
        let destination = URL.documentsDirectory.appendingPathComponent("qualification-metal.json")
        try JSONEncoder().encode(observation).write(to: destination, options: .atomic)
    }
}
#endif
