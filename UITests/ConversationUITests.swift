import Foundation
import XCTest

@MainActor
final class ConversationUITests: XCTestCase {
    private func required(_ name: String) throws -> String {
        try XCTUnwrap(ProcessInfo.processInfo.environment[name], "Load the disposable fixture before running UI tests.")
    }

    private func request(_ path: String, body: [String: String]? = nil, tokenKey: String = "MM_TEST_TOKEN_B") async throws -> [String: Any] {
        let address = try required("MM_TEST_URL")
        let server = try XCTUnwrap(URL(string: address))
        guard server.scheme == "http", server.host == "127.0.0.1" else {
            throw NSError(domain: "ConversationUITests", code: 1)
        }
        var request = URLRequest(url: server.appending(path: "api/v4/" + path))
        request.setValue("Bearer " + (try required(tokenKey)), forHTTPHeaderField: "Authorization")
        if let body {
            request.httpMethod = "POST"
            request.httpBody = try JSONEncoder().encode(body)
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        let (data, response) = try await URLSession.shared.data(for: request)
        let status = try XCTUnwrap((response as? HTTPURLResponse)?.statusCode)
        XCTAssertTrue(200..<300 ~= status, "HTTP \(status) on the test server")
        return try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
    }

    private func unreadCount(in channel: String) async throws -> Int {
        let result = try await request("users/me/channels/\(channel)/unread", tokenKey: "MM_TEST_TOKEN_A")
        return try XCTUnwrap(result["msg_count"] as? Int)
    }

    private func waitUntilRead(_ channel: String) async throws {
        for _ in 0..<40 {
            if try await unreadCount(in: channel) == 0 { return }
            try await Task.sleep(for: .milliseconds(250))
        }
        XCTFail("An unobstructed conversation at the bottom should become read")
    }

    func testConversationAcrossTwoUsersAndRelaunch() async throws {
        continueAfterFailure = false
        let app = XCUIApplication()
        app.launch()

        let address = app.textFields["serverAddress"]
        XCTAssertTrue(address.waitForExistence(timeout: 12), "Run in a fresh test account.")
        address.click()
        address.typeText(try required("MM_TEST_URL"))
        app.textFields["loginUser"].click()
        app.textFields["loginUser"].typeText(try required("MM_TEST_USER_A"))
        app.secureTextFields["loginPassword"].click()
        app.secureTextFields["loginPassword"].typeText(try required("MM_TEST_PASSWORD_A"))
        app.buttons["Sign In"].click()

        let channel = try required("MM_TEST_CHANNEL")
        let room = app.descendants(matching: .any).matching(identifier: "room-" + channel).firstMatch
        XCTAssertTrue(room.waitForExistence(timeout: 25))
        room.click()
        let writer = app.textViews["Channel message"]
        XCTAssertTrue(writer.waitForExistence(timeout: 15))

        let nonce = UUID().uuidString.prefix(8)
        let outbound = "Window send \(nonce)"
        writer.click()
        writer.typeText(outbound)
        app.buttons["send-channel"].click()

        var confirmed = false
        for _ in 0..<30 {
            let page = try await request("channels/\(channel)/posts")
            let posts = page["posts"] as? [String: [String: Any]] ?? [:]
            if posts.values.contains(where: { $0["message"] as? String == outbound }) {
                confirmed = true
                break
            }
            try await Task.sleep(for: .milliseconds(250))
        }
        XCTAssertTrue(confirmed, "The second user should see the post sent through the composer")

        let inbound = "Live reply \(nonce)"
        let inboundPost = try await request("posts", body: ["channel_id": channel, "message": inbound])
        let inboundID = try XCTUnwrap(inboundPost["id"] as? String)
        let inboundCreated = try XCTUnwrap(inboundPost["create_at"] as? Int64)
        let liveRow = app.staticTexts[inbound].firstMatch
        XCTAssertTrue(liveRow.waitForExistence(timeout: 15), "WebSocket delivery to the open window")

        try await waitUntilRead(channel)
        app.buttons["Pinned Messages"].click()
        let closeSheet = app.sheets.buttons["Close"]
        XCTAssertTrue(closeSheet.waitForExistence(timeout: 5))
        _ = try await request("posts", body: ["channel_id": channel, "message": "Behind sheet \(nonce)"])
        try await Task.sleep(for: .seconds(1))
        let behindSheet = try await unreadCount(in: channel)
        XCTAssertGreaterThan(behindSheet, 0, "A conversation covered by its sheet must stay unread")
        closeSheet.click()
        try await waitUntilRead(channel)

        writer.click()
        let draft = "Draft \(nonce)"
        writer.typeText(draft)

        let me = try await request("users/me", tokenKey: "MM_TEST_TOKEN_A")
        let userID = try XCTUnwrap(me["id"] as? String)
        let actions = app.descendants(matching: .any).matching(identifier: "message-actions-" + inboundID).firstMatch
        XCTAssertTrue(actions.waitForExistence(timeout: 5))
        actions.click()
        app.menuItems["Mark as Unread"].click()

        let memberPath = "channels/\(channel)/members/" + userID
        func lastViewed() async throws -> Int64 {
            let member = try await request(memberPath, tokenKey: "MM_TEST_TOKEN_A")
            return try XCTUnwrap(member["last_viewed_at"] as? Int64)
        }
        var marker: Int64?
        for _ in 0..<40 {
            marker = try await lastViewed()
            if marker == inboundCreated - 1 { break }
            try await Task.sleep(for: .milliseconds(250))
        }
        XCTAssertEqual(marker, inboundCreated - 1, "Mattermost moved the read marker before the selected post")
        let markedCount = try await unreadCount(in: channel)
        XCTAssertEqual(markedCount, 2)
        app.radioButtons["Unread"].click()
        XCTAssertTrue(room.exists, "The marked conversation appears in the unread sidebar")
        XCTAssertFalse(app.staticTexts["Current conversation"].exists)

        app.terminate()
        app.launch()
        XCTAssertTrue(app.staticTexts[inbound].firstMatch.waitForExistence(timeout: 20))
        XCTAssertEqual(app.textViews["Channel message"].value as? String, draft)
        try await Task.sleep(for: .seconds(1))
        let restoredMarker = try await lastViewed()
        XCTAssertEqual(restoredMarker, marker, "Restoring the open conversation must preserve the explicit marker")
        let restoredCount = try await unreadCount(in: channel)
        XCTAssertEqual(restoredCount, markedCount)

        let channelInfo = try await request("channels/" + channel)
        let teamID = try XCTUnwrap(channelInfo["team_id"] as? String)
        let otherChannel = try await request("teams/\(teamID)/channels/name/off-topic")
        let otherID = try XCTUnwrap(otherChannel["id"] as? String)
        app.descendants(matching: .any).matching(identifier: "room-" + otherID).firstMatch.click()
        room.click()
        try await waitUntilRead(channel)
    }
}
