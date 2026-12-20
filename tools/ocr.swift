// FountainDive: read all text in an image with macOS Vision.
// Prints one line per text line: "x=0.20 y=0.31 | text" (0..1, origin top-left, x/y = centre).
import Foundation
import Vision
import AppKit

guard CommandLine.arguments.count > 1,
      let image = NSImage(contentsOfFile: CommandLine.arguments[1]),
      let cg = image.cgImage(forProposedRect: nil, context: nil, hints: nil) else {
    FileHandle.standardError.write("usage: ocr <image>\n".data(using: .utf8)!)
    exit(2)
}
let request = VNRecognizeTextRequest()
request.recognitionLevel = .accurate
request.usesLanguageCorrection = true
request.automaticallyDetectsLanguage = true
let handler = VNImageRequestHandler(cgImage: cg, options: [:])
do { try handler.perform([request]) } catch {
    FileHandle.standardError.write("ocr failed: \(error)\n".data(using: .utf8)!)
    exit(1)
}
let lines = (request.results ?? []).compactMap { obs -> (Double, Double, String)? in
    guard let text = obs.topCandidates(1).first?.string else { return nil }
    let b = obs.boundingBox
    return (Double(b.midX), 1 - Double(b.midY), text)
}.sorted { abs($0.1 - $1.1) > 0.008 ? $0.1 < $1.1 : $0.0 < $1.0 }
for (x, y, text) in lines {
    print(String(format: "x=%.2f y=%.2f | ", x, y) + text)
}
