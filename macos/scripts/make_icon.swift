#!/usr/bin/env swift
import AppKit
import Foundation

let fm = FileManager.default
let scriptURL = URL(fileURLWithPath: CommandLine.arguments[0]).standardized
let macosDir = scriptURL.deletingLastPathComponent().deletingLastPathComponent()
let resourcesDir = macosDir.appendingPathComponent("Resources")
let iconsetDir = resourcesDir.appendingPathComponent("AppIcon.iconset")
let icnsURL = resourcesDir.appendingPathComponent("AppIcon.icns")

try? fm.removeItem(at: iconsetDir)
try fm.createDirectory(at: iconsetDir, withIntermediateDirectories: true)

func renderIcon(size: Int, outputURL: URL) throws {
    let s = CGFloat(size)
    let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil,
        pixelsWide: size,
        pixelsHigh: size,
        bitsPerSample: 8,
        samplesPerPixel: 4,
        hasAlpha: true,
        isPlanar: false,
        colorSpaceName: .deviceRGB,
        bytesPerRow: 0,
        bitsPerPixel: 0
    )!

    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    guard let ctx = NSGraphicsContext.current?.cgContext else {
        fatalError("Failed to create CGContext")
    }

    ctx.clear(CGRect(x: 0, y: 0, width: s, height: s))

    // Outer squircle padding (~7.8% inset per macOS icon grid)
    let inset = s * 0.078
    let iconRect = CGRect(x: inset, y: inset, width: s - inset * 2, height: s - inset * 2)
    let cornerRadius = iconRect.width * 0.225
    let squircle = CGPath(roundedRect: iconRect, cornerWidth: cornerRadius, cornerHeight: cornerRadius, transform: nil)

    // Matte graphite base (#16181C)
    ctx.setFillColor(CGColor(srgbRed: 22.0 / 255.0, green: 24.0 / 255.0, blue: 28.0 / 255.0, alpha: 1.0))
    ctx.addPath(squircle)
    ctx.fillPath()

    // Crisp subtle inner rim (white @ 8%)
    let rimRect = iconRect.insetBy(dx: max(1, s * 0.004), dy: max(1, s * 0.004))
    let rimPath = CGPath(roundedRect: rimRect, cornerWidth: cornerRadius, cornerHeight: cornerRadius, transform: nil)
    ctx.setStrokeColor(CGColor(srgbRed: 1, green: 1, blue: 1, alpha: 0.08))
    ctx.setLineWidth(max(1, s * 0.008))
    ctx.addPath(rimPath)
    ctx.strokePath()

    // Geometric two-rail switch mark
    let railWidth = iconRect.width * 0.54
    let railHeight = max(2, iconRect.height * 0.075)
    let railX = iconRect.midX - railWidth / 2
    let topY = iconRect.midY + iconRect.height * 0.09
    let botY = iconRect.midY - iconRect.height * 0.165

    // Top rail (#ECEEF2)
    let topRail = CGPath(
        roundedRect: CGRect(x: railX, y: topY, width: railWidth, height: railHeight),
        cornerWidth: railHeight / 2,
        cornerHeight: railHeight / 2,
        transform: nil
    )
    ctx.setFillColor(CGColor(srgbRed: 236.0 / 255.0, green: 238.0 / 255.0, blue: 242.0 / 255.0, alpha: 1.0))
    ctx.addPath(topRail)
    ctx.fillPath()

    // Bottom rail (#838B98)
    let botRail = CGPath(
        roundedRect: CGRect(x: railX, y: botY, width: railWidth, height: railHeight),
        cornerWidth: railHeight / 2,
        cornerHeight: railHeight / 2,
        transform: nil
    )
    ctx.setFillColor(CGColor(srgbRed: 131.0 / 255.0, green: 139.0 / 255.0, blue: 152.0 / 255.0, alpha: 1.0))
    ctx.addPath(botRail)
    ctx.fillPath()

    // Active indicator dot (#5B8DEF) on top-right of top rail
    let dotDiameter = max(3, iconRect.height * 0.14)
    let dotX = railX + railWidth - dotDiameter
    let dotY = topY + (railHeight - dotDiameter) / 2
    ctx.setFillColor(CGColor(srgbRed: 91.0 / 255.0, green: 141.0 / 255.0, blue: 239.0 / 255.0, alpha: 1.0))
    ctx.fillEllipse(in: CGRect(x: dotX, y: dotY, width: dotDiameter, height: dotDiameter))

    // Secondary muted dot on bottom-left of bottom rail
    let dot2X = railX
    let dot2Y = botY + (railHeight - dotDiameter) / 2
    ctx.setFillColor(CGColor(srgbRed: 236.0 / 255.0, green: 238.0 / 255.0, blue: 242.0 / 255.0, alpha: 0.9))
    ctx.fillEllipse(in: CGRect(x: dot2X, y: dot2Y, width: dotDiameter, height: dotDiameter))

    NSGraphicsContext.restoreGraphicsState()

    guard let pngData = rep.representation(using: .png, properties: [:]) else {
        fatalError("Failed to encode PNG")
    }
    try pngData.write(to: outputURL)
}

let sizes: [(String, Int)] = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024),
]

for (filename, px) in sizes {
    try renderIcon(size: px, outputURL: iconsetDir.appendingPathComponent(filename))
}

let proc = Process()
proc.executableURL = URL(fileURLWithPath: "/usr/bin/iconutil")
proc.arguments = ["-c", "icns", "-o", icnsURL.path, iconsetDir.path]
try proc.run()
proc.waitUntilExit()

if proc.terminationStatus != 0 {
    fatalError("iconutil failed with status \(proc.terminationStatus)")
}
print("Generated \(icnsURL.path)")
