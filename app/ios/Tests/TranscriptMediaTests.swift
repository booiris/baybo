import Foundation
import Testing
import UIKit

@testable import Baybo

@Suite @MainActor
struct TranscriptMediaTests {
    private static let blobId = "sha256:avatar.tok"

    @Test func aFailedDownloadRetriesOnOneTapWithoutReadingTheWholeFile() async {
        let client = FakeBayboClient()
        let sink = BlobSink()
        let media = TranscriptMedia(client: client)
        media.attach(sink)
        media.downloadFile(blobId: Self.blobId)
        media.downloadFile(blobId: Self.blobId)
        #expect(await waitUntil { sink.states.last == "failed" })
        #expect(client.fileDownloadCalls == [Self.blobId])

        client.downloadableBlobs[Self.blobId] = Data("remote file".utf8)
        media.downloadFile(blobId: Self.blobId)
        #expect(await waitUntil { sink.states.last == "ready" })
        #expect(sink.states == ["loading", "failed", "loading", "ready"])
        #expect(client.fileDownloadCalls == [Self.blobId, Self.blobId])
        #expect(client.blobDownloadCalls.isEmpty)
        #expect(client.blobCachedReadCalls.isEmpty)
    }

    @Test func aPosterNeverReadsOrDownloadsTheMovie() async throws {
        let client = FakeBayboClient()
        let format = UIGraphicsImageRendererFormat.default()
        format.scale = 1
        let jpeg = UIGraphicsImageRenderer(size: CGSize(width: 32, height: 16), format: format)
            .jpegData(withCompressionQuality: 0.8) { ctx in
                UIColor.blue.setFill()
                ctx.fill(CGRect(x: 0, y: 0, width: 32, height: 16))
            }
        client.videoPosters[Self.blobId] = jpeg
        let sink = BlobSink()
        let media = TranscriptMedia(client: client)
        media.attach(sink)
        media.requestVideoPoster(id: 1, blobId: Self.blobId, filename: "clip.mp4", mimeType: "video/mp4")
        #expect(await waitUntil { sink.poster != nil })
        #expect(sink.poster?.data == jpeg.base64EncodedString())
        #expect(sink.poster?.width == 32)
        #expect(sink.poster?.height == 16)
        #expect(client.blobCachedReadCalls.isEmpty)
        #expect(client.blobDownloadCalls.isEmpty)
    }

    @Test func aCachedDisplayBlobNeverTouchesTheDownloadPath() async throws {
        let client = FakeBayboClient()
        let bytes = Data("cached avatar".utf8)
        client.cachedBlobs[Self.blobId] = bytes
        let sink = BlobSink()
        let media = TranscriptMedia(client: client)
        media.attach(sink)

        media.requestBlob(id: 7, blobId: Self.blobId)

        #expect(await waitUntil { sink.replies.count == 1 })
        let reply = try #require(sink.replies.first)
        #expect(reply.dataBase64 == bytes.base64EncodedString())
        #expect(client.blobCachedReadCalls == [Self.blobId])
        #expect(client.blobDownloadCalls.isEmpty)
    }

    @Test func anImageThatFinishesOffscreenIsRequestedAgainOnlyOnce() async {
        let client = FakeBayboClient()
        client.cachedBlobs[Self.blobId] = Data("cached image".utf8)
        let sink = BlobSink()
        let media = TranscriptMedia(client: client)
        media.attach(sink)
        media.requestBlob(id: 7, blobId: Self.blobId)
        media.detach(sink)

        #expect(await waitUntil {
            media.attach(sink)
            media.detach(sink)
            return !sink.retries.isEmpty
        })
        media.attach(sink)
        #expect(sink.retries == [7])
        #expect(sink.replies.isEmpty)
        #expect(client.blobCachedReadCalls == [Self.blobId])
    }

    @Test func aCacheMissFallsBackToTheDownloadPath() async throws {
        let client = FakeBayboClient()
        let bytes = Data("remote avatar".utf8)
        client.downloadableBlobs[Self.blobId] = bytes
        let sink = BlobSink()
        let media = TranscriptMedia(client: client)
        media.attach(sink)

        media.requestBlob(id: 8, blobId: Self.blobId)

        #expect(await waitUntil { sink.replies.count == 1 })
        let reply = try #require(sink.replies.first)
        #expect(reply.dataBase64 == bytes.base64EncodedString())
        #expect(client.blobCachedReadCalls == [Self.blobId])
        #expect(client.blobDownloadCalls == [Self.blobId])
    }
}

@MainActor
private final class BlobSink: WebMediaSink {
    struct Reply {
        let id: Int
        let dataBase64: String?
        let mimeType: String
        let error: String?
    }

    private(set) var replies: [Reply] = []
    private(set) var retries: [Int] = []

    func retryBlob(id: Int) {
        retries.append(id)
    }

    func blobResult(id: Int, dataBase64: String?, mimeType: String, error: String?) {
        replies.append(
            Reply(id: id, dataBase64: dataBase64, mimeType: mimeType, error: error))
    }

    private(set) var states: [String] = []

    func fileState(
        blobId: String, state: String, loaded: UInt64?, total: UInt64?, error: String?
    ) {
        states.append(state)
    }

    func audioState(blobId: String, state: String, position: Double, duration: Double) {}

    private(set) var poster: (data: String?, width: Int, height: Int)?

    func videoPoster(
        id: Int, dataBase64: String?, width: Int, height: Int, durationMs: Int, error: String?
    ) {
        poster = (dataBase64, width, height)
    }
}
