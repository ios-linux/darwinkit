import CoreGraphics
import Foundation
import ImageIO

guard
    CommandLine.arguments.count == 2,
    let source = CGImageSourceCreateWithURL(URL(fileURLWithPath: CommandLine.arguments[1]) as CFURL, nil),
    let image = CGImageSourceCreateImageAtIndex(source, 0, nil),
    let space = CGColorSpace(name: CGColorSpace.sRGB)
else {
    fatalError("Could not read the simulator screenshot")
}

let size = 20
var rgba = [UInt8](repeating: 0, count: size * size * 4)
let matchingPixels = rgba.withUnsafeMutableBytes { (pixels: UnsafeMutableRawBufferPointer) -> Int in
    guard let context = CGContext(
        data: pixels.baseAddress, width: size, height: size,
        bitsPerComponent: 8, bytesPerRow: size * 4,
        space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    ) else {
        fatalError("Could not create the screenshot sampling context")
    }
    context.interpolationQuality = .low
    context.draw(image, in: CGRect(x: 0, y: 0, width: size, height: size))
    var matches = 0
    for offset in stride(from: 0, to: pixels.count, by: 4) {
        let red = abs(Int(pixels[offset]) - 133)
        let green = abs(Int(pixels[offset + 1]) - 209)
        let blue = abs(Int(pixels[offset + 2]) - 178)
        if red <= 12 && green <= 12 && blue <= 12 {
            matches += 1
        }
    }
    return matches
}
print("compose_background_matches=\(matchingPixels)/\(size * size)")
if matchingPixels < size * size * 3 / 5 {
    exit(1)
}
