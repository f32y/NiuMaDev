import Foundation
import SwiftUI
import UIKit

import NiuMaDevCore

/// Two-tier RAM (40 images) + 50 MiB disk LRU cache for remote chat image blobs.
final class BlobImageCache: @unchecked Sendable {
    static let shared = BlobImageCache()

    private let memory = NSCache<NSString, UIImage>()
    private let diskDir: URL
    private let maxDiskBytes: UInt64 = 50 * 1024 * 1024
    private let ioQueue = DispatchQueue(label: "io.f32.niumadev.blob-cache")

    private init() {
        memory.countLimit = 40

        let caches = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory

        diskDir = caches.appendingPathComponent("NiuMaDevBlobs", isDirectory: true)

        try? FileManager.default.createDirectory(at: diskDir, withIntermediateDirectories: true)
    }

    func image(hostId: String, blobId: String, core: MobileCore?) async -> UIImage? {
        let key = "\(hostId)_\(blobId)" as NSString

        if let cached = memory.object(forKey: key) {
            return cached
        }

        let fileURL = diskURL(for: blobId)

        if let diskImage = await readDisk(fileURL) {
            memory.setObject(diskImage, forKey: key)

            return diskImage
        }

        guard let core else { return nil }

        let downloaded: Data? = await Task.detached(priority: .utility) {
            try? core.downloadBlob(hostId: hostId, blobId: blobId).bytes
        }.value

        guard let data = downloaded, let image = UIImage(data: data) else {
            return nil
        }

        memory.setObject(image, forKey: key)

        writeDisk(data: data, to: fileURL)

        return image
    }

    /// Downscales picked photos to at most 2048px on the longest edge and compresses
    /// as JPEG <= 4 MiB off the main actor before uploading as a remote blob.
    static func prepareImageForUpload(rawData: Data) async -> (data: Data, mediaType: String)? {
        await Task.detached(priority: .userInitiated) {
            guard let source = UIImage(data: rawData) else { return nil }

            let maxDim: CGFloat = 2048
            let size = source.size
            let longest = max(size.width, size.height)
            let resized: UIImage

            if longest > maxDim {
                let scale = maxDim / longest
                let target = CGSize(width: floor(size.width * scale), height: floor(size.height * scale))
                let format = UIGraphicsImageRendererFormat()

                format.scale = 1

                resized = UIGraphicsImageRenderer(size: target, format: format).image { _ in
                    source.draw(in: CGRect(origin: .zero, size: target))
                }
            } else {
                resized = source
            }

            let maxBytes = 4 * 1024 * 1024

            for quality in [0.85, 0.72, 0.58, 0.42] as [CGFloat] {
                if let jpeg = resized.jpegData(compressionQuality: quality), jpeg.count <= maxBytes {
                    return (jpeg, "image/jpeg")
                }
            }

            if let fallback = resized.jpegData(compressionQuality: 0.3) {
                return (fallback, "image/jpeg")
            }

            return nil
        }.value
    }

    private func diskURL(for blobId: String) -> URL {
        let safe = blobId.filter { $0.isLetter || $0.isNumber || $0 == "_" || $0 == "-" }

        return diskDir.appendingPathComponent(safe.isEmpty ? "blob" : safe)
    }

    private func readDisk(_ url: URL) async -> UIImage? {
        await withCheckedContinuation { cont in
            ioQueue.async {
                guard let data = try? Data(contentsOf: url), let img = UIImage(data: data) else {
                    cont.resume(returning: nil)

                    return
                }

                try? FileManager.default.setAttributes(
                    [.modificationDate: Date()],
                    ofItemAtPath: url.path
                )

                cont.resume(returning: img)
            }
        }
    }

    private func writeDisk(data: Data, to url: URL) {
        ioQueue.async { [diskDir, maxDiskBytes] in
            try? data.write(to: url, options: .atomic)

            guard let files = try? FileManager.default.contentsOfDirectory(
                at: diskDir,
                includingPropertiesForKeys: [.fileSizeKey, .contentModificationDateKey]
            ) else { return }

            var entries: [(url: URL, size: UInt64, date: Date)] = []
            var total: UInt64 = 0

            for file in files {
                let values = try? file.resourceValues(forKeys: [.fileSizeKey, .contentModificationDateKey])
                let size = UInt64(values?.fileSize ?? 0)
                let date = values?.contentModificationDate ?? .distantPast

                total += size

                entries.append((file, size, date))
            }

            guard total > maxDiskBytes else { return }

            entries.sort { $0.date < $1.date }

            for entry in entries {
                try? FileManager.default.removeItem(at: entry.url)

                total = total > entry.size ? total - entry.size : 0

                if total <= maxDiskBytes {
                    break
                }
            }
        }
    }
}

struct RemoteBlobImageView: View {
    let hostId: String
    let blob: BlobRefPayload
    let core: MobileCore?
    let onTap: (UIImage) -> Void

    @State private var loadedImage: UIImage?
    @State private var failed = false

    var body: some View {
        Group {
            if let loadedImage {
                Button {
                    onTap(loadedImage)
                } label: {
                    Image(uiImage: loadedImage)
                        .resizable()
                        .scaledToFit()
                        .frame(width: 92, height: 92)
                        .background(Theme.fill)
                        .clipShape(RoundedRectangle(cornerRadius: 10))
                        .overlay(
                            RoundedRectangle(cornerRadius: 10)
                                .stroke(Theme.rule, lineWidth: 0.5)
                        )
                }
                .buttonStyle(.plain)
            } else if failed {
                RoundedRectangle(cornerRadius: 10)
                    .fill(Theme.fill)
                    .frame(width: 92, height: 92)
                    .overlay {
                        Image(systemName: "photo.badge.exclamationmark")
                            .foregroundStyle(Theme.secondary)
                    }
            } else {
                RoundedRectangle(cornerRadius: 10)
                    .fill(Theme.fill)
                    .frame(width: 92, height: 92)
                    .overlay {
                        ProgressView()
                            .controlSize(.small)
                    }
            }
        }
        .task(id: blob.blobId) {
            let img = await BlobImageCache.shared.image(
                hostId: hostId,
                blobId: blob.blobId,
                core: core
            )

            if let img {
                loadedImage = img
            } else {
                failed = true
            }
        }
    }
}

struct PreviewImageItem: Identifiable {
    let id = UUID()
    let image: UIImage
}

struct ImagePreviewSheet: View {
    let item: PreviewImageItem
    @Environment(\.dismiss) private var dismiss

    @State private var scale: CGFloat = 1

    var body: some View {
        NavigationStack {
            ZStack {
                Color.black.ignoresSafeArea()

                Image(uiImage: item.image)
                    .resizable()
                    .scaledToFit()
                    .scaleEffect(scale)
                    .gesture(
                        MagnifyGesture()
                            .onChanged { value in
                                scale = max(1, min(4, value.magnification))
                            }
                            .onEnded { _ in
                                if scale < 1.1 {
                                    withAnimation(.snappy) {
                                        scale = 1
                                    }
                                }
                            }
                    )
                    .onTapGesture(count: 2) {
                        withAnimation(.snappy) {
                            scale = scale > 1.2 ? 1 : 2.2
                        }
                    }
            }
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(tr("Done")) {
                        dismiss()
                    }
                    .foregroundStyle(.white)
                }
            }
            .toolbarBackground(.hidden, for: .navigationBar)
        }
    }
}
