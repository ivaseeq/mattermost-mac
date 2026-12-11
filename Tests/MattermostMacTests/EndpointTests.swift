import Foundation
import Testing
@testable import MattermostMac

@Test func loginAndLinksRemainScopedToTheInstallation() throws {
    let site = try Account.normalize("CHAT.example.test:443/work")
    #expect(site.host == "chat.example.test")
    #expect(throws: (any Error).self) { try Account.normalize("http://chat.example.test") }
    #expect(DeepLink(URL(string: "mattermostmac://chat.example.test.evil.test/work/main/pl/abc")!, server: site) == nil)
    #expect(DeepLink(URL(string: "mattermostmac://chat.example.test/other/main/pl/abc")!, server: site) == nil)
}
