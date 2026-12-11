#if QUALIFICATION_CGTEXT
import CoreGraphics
import CoreText
import Foundation
import SwiftUI

@MainActor
struct GraphicsTextQualificationView: View {
    private struct Result: Encodable {
        var status = "failed"
        var glyphCount = 0
        var fontName = ""
        var lineWidth = 0.0
        var inkPixels = 0
        var bitmapWidth = 192
        var bitmapHeight = 96
        var colorSample: [UInt8] = []
        var backgroundSample: [UInt8] = []
        var elapsedMilliseconds = 0.0
    }

    @State private var rendered: CGImage?
    @State private var status = "Waiting for native drawing"

    var body: some View {
        VStack(spacing: 18) {
            Text("Core Graphics and Core Text")
            if let rendered {
                Image(decorative: rendered, scale: 1)
                    .resizable()
                    .interpolation(.none)
                    .frame(width: 288, height: 144)
            }
            Text(status)
                .accessibilityIdentifier("native-graphics-text-status")
        }
        .task { exerciseDrawing() }
    }

    private func exerciseDrawing() {
        let started = ProcessInfo.processInfo.systemUptime
        var result = Result()
        let width = result.bitmapWidth
        let height = result.bitmapHeight
        let rowBytes = width * 4
        let bitmapInfo = CGImageAlphaInfo.premultipliedLast.rawValue | CGBitmapInfo.byteOrder32Big.rawValue
        if let space = CGColorSpace(name: CGColorSpace.sRGB),
           let context = CGContext(data: nil, width: width, height: height, bitsPerComponent: 8,
                                   bytesPerRow: rowBytes, space: space, bitmapInfo: bitmapInfo),
           let data = context.data {
            context.setFillColor(red: 1, green: 1, blue: 1, alpha: 1)
            context.fill(CGRect(x: 0, y: 0, width: CGFloat(width), height: CGFloat(height)))
            context.setFillColor(red: 24.0 / 255, green: 96.0 / 255, blue: 224.0 / 255, alpha: 1)
            context.fill(CGRect(x: 8, y: 0, width: 32, height: CGFloat(height)))
            let font = CTFontCreateWithName("Helvetica" as CFString, 32, nil)
            let attributes: [NSAttributedString.Key: Any] = [
                NSAttributedString.Key(rawValue: kCTFontAttributeName as String): font,
                NSAttributedString.Key(rawValue: kCTForegroundColorAttributeName as String): CGColor(gray: 0, alpha: 1),
            ]
            let attributed = NSAttributedString(string: "CI 27", attributes: attributes)
            let line = CTLineCreateWithAttributedString(attributed as CFAttributedString)
            context.textMatrix = .identity
            context.textPosition = CGPoint(x: 56, y: 35)
            CTLineDraw(line, context)
            result.glyphCount = CTLineGetGlyphCount(line)
            result.fontName = CTFontCopyPostScriptName(font) as String
            result.lineWidth = CTLineGetTypographicBounds(line, nil, nil, nil)
            let bytes = data.bindMemory(to: UInt8.self, capacity: rowBytes * height)
            let middleRow = rowBytes * (height / 2)
            result.colorSample = Array(UnsafeBufferPointer(start: bytes + middleRow + 16 * 4, count: 4))
            result.backgroundSample = Array(UnsafeBufferPointer(start: bytes + middleRow + 180 * 4, count: 4))
            for y in 0..<height {
                for x in 56..<168 {
                    let pixel = y * rowBytes + x * 4
                    if bytes[pixel] < 100 && bytes[pixel + 1] < 100 && bytes[pixel + 2] < 100 {
                        result.inkPixels += 1
                    }
                }
            }
            rendered = context.makeImage()
            if rendered != nil && result.glyphCount == 5 && (45...120).contains(result.lineWidth)
                && (100...2200).contains(result.inkPixels)
                && result.colorSample == [24, 96, 224, 255] && result.backgroundSample == [255, 255, 255, 255] {
                result.status = "passed"
            }
        }
        status = result.status == "passed" ? "Native drawing verified" : "Native drawing failed"
        result.elapsedMilliseconds = (ProcessInfo.processInfo.systemUptime - started) * 1000
        do {
            let destination = URL.documentsDirectory.appendingPathComponent("qualification-cgtext.json")
            try JSONEncoder().encode(result).write(to: destination, options: .atomic)
        } catch {
            print("Failed to persist the native drawing observation: \(error)")
        }
    }
}
#endif
