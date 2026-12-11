// Render a resolution-independent application icon using the native graphics stack.
import AppKit

let url = URL(fileURLWithPath: CommandLine.arguments[1])
let size = NSSize(width: 1024, height: 1024)
let canvas = NSImage(size: size, flipped: false) { _ in
    let frame = NSRect(x: 94, y: 78, width: 836, height: 856)
    let background = NSBezierPath(roundedRect: frame, xRadius: 193, yRadius: 193)
    let deep = NSColor(srgbRed: 0.055, green: 0.18, blue: 0.24, alpha: 1)
    let teal = NSColor(srgbRed: 0.075, green: 0.44, blue: 0.46, alpha: 1)
    NSGradient(starting: deep, ending: teal)?.draw(in: background, angle: 58)
    let pale = NSColor(srgbRed: 0.72, green: 0.96, blue: 0.89, alpha: 1)
    pale.setFill()
    let body = NSBezierPath(roundedRect: NSRect(x: 245, y: 368, width: 534, height: 332),
                            xRadius: 104, yRadius: 104)
    body.fill()
    let tail = NSBezierPath()
    tail.move(to: NSPoint(x: 334, y: 422))
    tail.line(to: NSPoint(x: 334, y: 278))
    tail.line(to: NSPoint(x: 498, y: 404))
    tail.close()
    tail.fill()
    deep.setFill()
    for (y, width) in [(542, 308), (464, 202)] {
        NSBezierPath(roundedRect: NSRect(x: 336, y: y, width: width, height: 35),
                     xRadius: 17, yRadius: 17).fill()
    }
    return true
}
guard let tiff = canvas.tiffRepresentation,
      let bitmap = NSBitmapImageRep(data: tiff),
      let png = bitmap.representation(using: .png, properties: [:]) else {
    fatalError("Could not render application icon")
}
try png.write(to: url)
