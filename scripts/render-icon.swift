// Renders the 1024x1024 macOS app icon for Meowoo (Catppuccin Mauve squircle + M mark).
//
// Usage:
//   swift scripts/render-icon.swift <out.png>

import AppKit
import CoreGraphics
import Foundation

let canvas = 1024
let tile = 824.0
let exponent = 5.0 // Continuous superellipse matching the macOS app icon grid.

func squircle(in rect: CGRect) -> CGPath {
    let path = CGMutablePath()
    let steps = 720
    let a = rect.width / 2.0
    let b = rect.height / 2.0
    for i in 0...steps {
        let t = Double(i) / Double(steps) * 2.0 * Double.pi
        let c = cos(t)
        let s = sin(t)
        let x = rect.midX + a * (c < 0 ? -1.0 : 1.0) * pow(abs(c), 2.0 / exponent)
        let y = rect.midY + b * (s < 0 ? -1.0 : 1.0) * pow(abs(s), 2.0 / exponent)
        if i == 0 {
            path.move(to: CGPoint(x: x, y: y))
        } else {
            path.addLine(to: CGPoint(x: x, y: y))
        }
    }
    path.closeSubpath()
    return path
}

func srgbColor(_ r: CGFloat, _ g: CGFloat, _ b: CGFloat, _ a: CGFloat = 1.0) -> CGColor {
    CGColor(
        colorSpace: CGColorSpace(name: CGColorSpace.sRGB)!,
        components: [r / 255.0, g / 255.0, b / 255.0, a]
    )!
}

let args = CommandLine.arguments
guard args.count == 2 else {
    FileHandle.standardError.write(Data("usage: render-icon.swift <out.png>\n".utf8))
    exit(1)
}
let outPath = args[1]

let colorSpace = CGColorSpace(name: CGColorSpace.sRGB)!
guard let ctx = CGContext(
    data: nil,
    width: canvas,
    height: canvas,
    bitsPerComponent: 8,
    bytesPerRow: 0,
    space: colorSpace,
    bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
) else {
    FileHandle.standardError.write(Data("failed to create CGContext\n".utf8))
    exit(1)
}

let rect = CGRect(
    x: (Double(canvas) - tile) / 2.0,
    y: (Double(canvas) - tile) / 2.0,
    width: tile,
    height: tile
)
let tilePath = squircle(in: rect)

// Soft drop shadow matching macOS icon elevation (Catppuccin Mocha Crust).
ctx.saveGState()
ctx.setShadow(
    offset: CGSize(width: 0, height: -10),
    blur: 24,
    color: srgbColor(0x11, 0x11, 0x1b, 0.34)
)
ctx.addPath(tilePath)
ctx.setFillColor(srgbColor(0xcb, 0xa6, 0xf7))
ctx.fillPath()
ctx.restoreGState()

// Catppuccin Lavender -> Mauve 160deg gradient clipped to the squircle.
ctx.saveGState()
ctx.addPath(tilePath)
ctx.clip()

let gradientColors = [
    srgbColor(0xb4, 0xbe, 0xfe),
    srgbColor(0xcb, 0xa6, 0xf7),
    srgbColor(0x9e, 0x72, 0xe8),
] as CFArray
let locations: [CGFloat] = [0.0, 0.55, 1.0]
let gradient = CGGradient(colorsSpace: colorSpace, colors: gradientColors, locations: locations)!
// CoreGraphics origin is bottom-left; 160deg CSS runs from top-left-ish down to bottom-right-ish.
let startPt = CGPoint(x: rect.minX + rect.width * 0.25, y: rect.maxY)
let endPt = CGPoint(x: rect.minX + rect.width * 0.75, y: rect.minY)
ctx.drawLinearGradient(gradient, start: startPt, end: endPt, options: [.drawsBeforeStartLocation, .drawsAfterEndLocation])

let sheenColors = [
    srgbColor(255, 255, 255, 0.24),
    srgbColor(255, 255, 255, 0.0),
] as CFArray
let sheen = CGGradient(colorsSpace: colorSpace, colors: sheenColors, locations: [0.0, 1.0])!
ctx.drawLinearGradient(
    sheen,
    start: CGPoint(x: rect.midX, y: rect.maxY),
    end: CGPoint(x: rect.midX, y: rect.midY + rect.height * 0.08),
    options: []
)

ctx.addPath(tilePath)
ctx.setStrokeColor(srgbColor(255, 255, 255, 0.30))
ctx.setLineWidth(6.0)
ctx.strokePath()
ctx.restoreGState()

// Geometric M stroke matching `BRAND_M` in `icons.rs` (24x24 viewBox, optically centered).
let markSize = tile * 0.68
let markOriginX = rect.midX - markSize / 2.0
let markOriginY = rect.midY - markSize / 2.0
func mapPoint(_ x: CGFloat, _ y: CGFloat) -> CGPoint {
    let nx = x / 24.0
    let ny = 1.0 - ((y - 0.5) / 24.0)
    return CGPoint(x: markOriginX + nx * markSize, y: markOriginY + ny * markSize)
}

let mPath = CGMutablePath()
mPath.move(to: mapPoint(5.0, 18.0))
mPath.addLine(to: mapPoint(5.0, 7.0))
mPath.addLine(to: mapPoint(9.5, 11.5))
mPath.addLine(to: mapPoint(12.0, 8.0))
mPath.addLine(to: mapPoint(14.5, 11.5))
mPath.addLine(to: mapPoint(19.0, 7.0))
mPath.addLine(to: mapPoint(19.0, 18.0))

ctx.saveGState()
ctx.setLineCap(.round)
ctx.setLineJoin(.round)
ctx.setLineWidth(markSize * (2.35 / 24.0))
ctx.setShadow(
    offset: CGSize(width: 0, height: -4),
    blur: 10,
    color: srgbColor(0xcd, 0xd6, 0xf4, 0.32)
)
ctx.addPath(mPath)
ctx.setStrokeColor(srgbColor(0x11, 0x11, 0x1b))
ctx.strokePath()
ctx.restoreGState()

guard let img = ctx.makeImage(),
      let pngData = NSBitmapImageRep(cgImage: img).representation(using: .png, properties: [:]) else {
    FileHandle.standardError.write(Data("failed to encode PNG\n".utf8))
    exit(1)
}

try pngData.write(to: URL(fileURLWithPath: outPath))
