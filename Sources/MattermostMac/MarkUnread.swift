import Foundation
import MattermostSwift

extension PostSender {
    func markUnread(postID: String, userID: String) async throws {
        let url = server.appending(path: "api/v4/users/\(userID)/posts/\(postID)/set_unread")
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
        // The native timeline counts thread replies as channel messages.
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = Data(#"{"collapsed_threads_supported":false}"#.utf8)
        let (data, response) = try await transport.data(for: request)
        guard let http = response as? HTTPURLResponse else { throw MattermostError.invalidHTTPResponse }
        guard (200..<300).contains(http.statusCode) else {
            struct Failure: Decodable { let message: String? }
            throw MattermostError.httpStatus(code: http.statusCode,
                message: (try? JSONDecoder().decode(Failure.self, from: data))?.message)
        }
    }
}
