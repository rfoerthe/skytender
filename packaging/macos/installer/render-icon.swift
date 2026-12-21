// Draws AppIcon.icns: docs/branding/skytender-app-icon.svg on the macOS icon grid (824 of 1024 pt).
// Run it again after changing the mark:
//   swift packaging/macos/installer/render-icon.swift packaging/macos/installer/AppIcon.icns
import AppKit

let out = CommandLine.arguments[1]
let set = NSTemporaryDirectory() + "Skytender-\(getpid()).iconset"
try FileManager.default.createDirectory(atPath: set, withIntermediateDirectories: true)
defer { try? FileManager.default.removeItem(atPath: set) }

func color(_ hex: UInt32) -> CGColor {
    CGColor(srgbRed: CGFloat(hex >> 16 & 255) / 255, green: CGFloat(hex >> 8 & 255) / 255, blue: CGFloat(hex & 255) / 255, alpha: 1)
}
func draw(_ px: Int) -> Data {
    let c = CGContext(data: nil, width: px, height: px, bitsPerComponent: 8, bytesPerRow: 0,
                      space: CGColorSpace(name: CGColorSpace.sRGB)!, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    // SVG coordinates: 64 × 64, y down
    let scale = CGFloat(px) * 824 / 1024 / 64, margin = CGFloat(px) * 100 / 1024
    c.translateBy(x: margin, y: CGFloat(px) - margin)
    c.scaleBy(x: scale, y: -scale)
    func rect(_ x: CGFloat, _ y: CGFloat, _ w: CGFloat, _ h: CGFloat, _ r: CGFloat, _ hex: UInt32) {
        c.addPath(CGPath(roundedRect: CGRect(x: x, y: y, width: w, height: h), cornerWidth: r, cornerHeight: r, transform: nil))
        c.setFillColor(color(hex))
        c.fillPath()
    }
    rect(0, 0, 64, 64, 14.4, 0x0f172a)
    c.translateBy(x: 9.6, y: 9.6)
    c.scaleBy(x: 0.7, y: 0.7)
    rect(22, 14, 22, 10, 5, 0x7dd3fc)
    rect(10, 27, 38, 10, 5, 0x38bdf8)
    rect(16, 40, 38, 10, 5, 0x2563eb)
    return NSBitmapImageRep(cgImage: c.makeImage()!).representation(using: .png, properties: [:])!
}
for pt in [16, 32, 128, 256, 512] {
    try draw(pt).write(to: URL(fileURLWithPath: "\(set)/icon_\(pt)x\(pt).png"))
    try draw(pt * 2).write(to: URL(fileURLWithPath: "\(set)/icon_\(pt)x\(pt)@2x.png"))
}
let p = try Process.run(URL(fileURLWithPath: "/usr/bin/iconutil"), arguments: ["-c", "icns", "-o", out, set])
p.waitUntilExit()
exit(p.terminationStatus)
