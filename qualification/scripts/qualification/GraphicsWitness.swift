import CoreGraphics
import Foundation
import ImageIO

guard
    CommandLine.arguments.count == 2,
    let source = CGImageSourceCreateWithURL(URL(fileURLWithPath: CommandLine.arguments[1]) as CFURL, nil),
    let image = CGImageSourceCreateImageAtIndex(source, 0, nil),
    let space = CGColorSpace(name: CGColorSpace.sRGB)
else {
    fatalError("Could not read the native screenshot")
}

// This matches the normalized region used by the Ubuntu screenshot verifier.
let region = CGRect(x: Double(image.width) * 0.69, y: Double(image.height) * 0.045,
                    width: Double(image.width) * 0.27, height: Double(image.height) * 0.12)
guard let crop = image.cropping(to: region.integral) else { fatalError("Missing tap witness region") }
let width = 27
let height = 24
var rgba = [UInt8](repeating: 0, count: width * height * 4)
let (red, green) = rgba.withUnsafeMutableBytes { (pixels: UnsafeMutableRawBufferPointer) -> (Int, Int) in
    guard let context = CGContext(
        data: pixels.baseAddress, width: width, height: height, bitsPerComponent: 8, bytesPerRow: width * 4,
        space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    ) else { fatalError("Could not sample the tap witness region") }
    context.interpolationQuality = .low
    context.draw(crop, in: CGRect(x: 0, y: 0, width: width, height: height))
    var red = 0
    var green = 0
    for offset in stride(from: 0, to: pixels.count, by: 4) {
        let r = pixels[offset], g = pixels[offset + 1], b = pixels[offset + 2]
        if r > 175 && g < 65 && b > 10 && b < 112 { red += 1 }
        if g > 150 && r < 85 && b > 20 && b < 150 { green += 1 }
    }
    return (red, green)
}
print("\(red) \(green)")
