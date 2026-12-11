import Foundation
import ImageIO
import MattermostSwift
import SwiftUI

struct FilePreview: Sendable {
    let name: String
    let image: CGImage?
}

/// One cache per authenticated workspace. Images are decoded at display size on this actor.
actor AttachmentPreviews {
    private final class Entry {
        let value: FilePreview
        init(_ value: FilePreview) { self.value = value }
    }
    private let cache = NSCache<NSString, Entry>()
    private let client: MattermostClient
    private let connection: PostSender

    init(client: MattermostClient, connection: PostSender) {
        self.client = client
        self.connection = connection
        cache.totalCostLimit = 12 * 1_048_576
        cache.countLimit = 160
    }

    func preview(id: String) async throws -> FilePreview {
        if let hit = cache.object(forKey: id as NSString) { return hit.value }
        let info = try await client.fileInfo(id: id)
        try Task.checkCancellation()
        var image: CGImage?
        if info.mimeType?.hasPrefix("image/") == true {
            var request = URLRequest(url: connection.server.appending(path: "api/v4/files/\(id)/thumbnail"))
            request.setValue("Bearer " + connection.token, forHTTPHeaderField: "Authorization")
            if let (url, response) = try? await connection.transport.download(for: request) {
                defer { try? FileManager.default.removeItem(at: url) }
                if (response as? HTTPURLResponse)?.statusCode == 200,
                   let size = try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize, size < 4 * 1_048_576,
                   let source = CGImageSourceCreateWithURL(url as CFURL, nil) {
                    let options: [CFString: Any] = [kCGImageSourceCreateThumbnailFromImageAlways: true,
                        kCGImageSourceCreateThumbnailWithTransform: true, kCGImageSourceThumbnailMaxPixelSize: 360,
                        kCGImageSourceShouldCacheImmediately: true]
                    image = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary)
                }
            }
        }
        let result = FilePreview(name: info.name, image: image)
        cache.setObject(Entry(result), forKey: id as NSString, cost: (image?.bytesPerRow ?? 0) * (image?.height ?? 0))
        return result
    }
}

struct AttachmentButton: View {
    let id: String
    let previews: AttachmentPreviews?
    let download: () -> Void
    @State private var value: FilePreview?

    var body: some View {
        Button(action: download) {
            HStack(spacing: 8) {
                if let image = value?.image {
                    Image(decorative: image, scale: 2).resizable().scaledToFit()
                        .frame(maxWidth: 140, maxHeight: 80).clipShape(RoundedRectangle(cornerRadius: 5))
                } else { Image(systemName: "doc") }
                Text(value?.name ?? "Download attachment").lineLimit(1)
                Image(systemName: "arrow.down.circle")
            }
        }
        .buttonStyle(.link)
        .task(id: id) {
            value = nil
            let loaded = try? await previews?.preview(id: id)
            if !Task.isCancelled { value = loaded }
        }
    }
}
