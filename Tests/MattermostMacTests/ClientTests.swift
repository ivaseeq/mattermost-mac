import Foundation
import MattermostSwift
import Testing
@testable import MattermostMac

struct ClientTests {
    @Test func channelAddressSupportsInternationalTitlesAndAnExplicitOverride() {
        var draft = ChannelDraft(title: "Équipe de café")
        #expect(draft.name == "equipe-de-cafe" && draft.validation == nil)
        draft.address = "support_europe"
        #expect(draft.name == "support_europe" && draft.validation == nil)
        draft.address = "support/europe"
        #expect(draft.validation != nil)
        draft.address = ""
        draft.title = "🌎"
        #expect(draft.validation != nil)
        draft.address = "earth"
        #expect(draft.validation == nil)
    }

    @Test func normalizedServerAndAccountIsolation() throws {
        let canonical = try Account.normalize("HTTPS://Chat.Example:443/work/api/v4/")
        #expect(canonical.absoluteString == "https://chat.example/work")
        let one = Account(server: canonical, userID: "a", username: "river")
        let same = Account(server: try Account.normalize("chat.example/work/"), userID: "a", username: "renamed")
        let two = Account(server: canonical, userID: "b", username: "river")
        let other = Account(server: try Account.normalize("chat.example/other"), userID: "a", username: "river")
        #expect(one.scope == same.scope)
        #expect(Set([one.scope, two.scope, other.scope]).count == 3)
        #expect(throws: (any Error).self) { try Account.normalize("https://user:pass@chat.example") }
        #expect(throws: (any Error).self) { try Account.normalize("http://chat.example") }
    }

    @Test func diskStoreRoundTripsAndErasesOnlyItsAccount() throws {
        let root = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: root) }
        let url = try Account.normalize("https://example.org")
        let first = LocalStore(account: Account(server: url, userID: "a", username: "a"), root: root)
        let second = LocalStore(account: Account(server: url, userID: "b", username: "b"), root: root)
        try first.save(["channel": "original draft"], key: "drafts")
        try second.save(["channel": "another draft"], key: "drafts")
        #expect(first.load([String: String].self, key: "drafts")?["channel"] == "original draft")
        try first.erase()
        #expect(first.load([String: String].self, key: "drafts") == nil)
        #expect(second.load([String: String].self, key: "drafts")?["channel"] == "another draft")
    }

    private func message(_ id: String, created: Int64, updated: Int64, body: String) -> Message {
        Message(MattermostPost(id: id, createAt: created, updateAt: updated, editAt: updated, deleteAt: 0,
                               userId: "river", channelId: "canal", rootId: "", originalId: nil, message: body,
                               type: "", hashtags: nil, pendingPostId: nil, fileIds: ["f"], hasReactions: false))
    }

    @Test func historyMergesOverlappingPagesEventsAndTombstones() {
        let a = message("a", created: 1, updated: 1, body: "Initial")
        let b = message("b", created: 1, updated: 1, body: "Other")
        let edited = message("a", created: 1, updated: 2, body: "Revised")
        let merged = Message.merge([b], [edited, a, b])
        #expect(merged == [edited, b])
        let tombstone = edited.tombstone()
        #expect(Message.merge(merged, [tombstone, edited]) == [tombstone, b])
        #expect(tombstone.body.isEmpty && tombstone.files.isEmpty)
    }

    @Test func linksCanOnlyNavigateWithinTheAccountInstallation() throws {
        let server = try Account.normalize("https://example.org/chat")
        func route(_ string: String) throws -> DeepLink? {
            DeepLink(try #require(URL(string: string)), server: server)
        }
        #expect(try route("mattermostmac://example.org/chat/test/pl/xyz") == .post("xyz"))
        #expect(try route("https://example.org/chat/test/channels/town-square") == .channel("test", "town-square"))
        #expect(try route("https://example.org:444/chat/test/pl/id") == nil)
        #expect(try route("https://external.example/chat/test/pl/id") == nil)
        #expect(try route("https://example.org/chat-two/test/pl/id") == nil)
        #expect(try route("https://user@example.org/chat/test/pl/id") == nil)
    }

    @Test func browserAuthBindsCodeToCallbackAndPKCE() throws {
        let oauth = OAuthRequest(server: try Account.normalize("https://example.org/chat"), clientID: "native")
        let parts = try #require(URLComponents(url: oauth.authorizationURL, resolvingAgainstBaseURL: false))
        let params = try #require(parts.queryItems)
        #expect(parts.path == "/chat/oauth/authorize")
        #expect(params.contains(.init(name: "code_challenge_method", value: "S256")))
        #expect(params.contains(.init(name: "redirect_uri", value: OAuthRequest.callback)))
        #expect(!oauth.authorizationURL.absoluteString.contains(oauth.verifier))
        let callback = try #require(URL(string: OAuthRequest.callback)?.appending(queryItems: [
            .init(name: "code", value: "exchange"), .init(name: "state", value: oauth.state)]))
        #expect(try oauth.code(from: callback) == "exchange")
        let duplicate = callback.appending(queryItems: [.init(name: "state", value: "wrong")])
        #expect(throws: ClientError.self) { try oauth.code(from: duplicate) }
        let other = OAuthRequest(server: oauth.server, clientID: oauth.clientID)
        #expect(throws: ClientError.self) { try other.code(from: callback) }
    }
}
