// Make a QR code PNG with macOS's own generator, then read it back to prove
// it scans:  swift marketing/slides/tools/qr.swift <url> <out.png>
import CoreImage
import Foundation
import AppKit

let args = CommandLine.arguments
guard args.count == 3 else { print("usage: qr.swift <url> <out.png>"); exit(2) }
let filter = CIFilter(name: "CIQRCodeGenerator")!
filter.setValue(args[1].data(using: .utf8), forKey: "inputMessage")
filter.setValue("M", forKey: "inputCorrectionLevel")
let image = filter.outputImage!.transformed(by: CGAffineTransform(scaleX: 16, y: 16))
let context = CIContext()
let cg = context.createCGImage(image, from: image.extent)!
let rep = NSBitmapImageRep(cgImage: cg)
try rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: args[2]))
let detector = CIDetector(ofType: CIDetectorTypeQRCode, context: context, options: nil)!
let found = detector.features(in: CIImage(cgImage: cg)).compactMap { ($0 as? CIQRCodeFeature)?.messageString }
print(found.first == args[1] ? "ok: scans as \(args[1])" : "does not scan back")
exit(found.first == args[1] ? 0 : 1)
