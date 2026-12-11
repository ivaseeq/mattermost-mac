import Foundation
import Network

/// RFC 8252 loopback redirect. The listener binds IPv4 loopback before opening the browser.
@MainActor
final class OAuthReceiver {
    private var listener: NWListener?
    private var connections: [ObjectIdentifier: NWConnection] = [:]
    private var waiting: CheckedContinuation<String, any Error>?
    private var timeout: Task<Void, Never>?

    func receive(_ request: OAuthRequest, ready: @escaping @MainActor () throws -> Void) async throws -> String {
        let parameters = NWParameters.tcp
        parameters.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: 47673)
        let listener = try NWListener(using: parameters)
        self.listener = listener
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                waiting = continuation
                listener.stateUpdateHandler = { [weak self] state in
                    MainActor.assumeIsolated {
                        guard let self, self.waiting != nil else { return }
                        switch state {
                        case .ready:
                            do { try ready() } catch { self.finish(.failure(error)) }
                        case .failed(let error): self.finish(.failure(error))
                        default: break
                        }
                    }
                }
                listener.newConnectionHandler = { [weak self] connection in
                    MainActor.assumeIsolated {
                        guard let self, self.waiting != nil, self.connections.count < 8 else {
                            connection.cancel()
                            return
                        }
                        self.connections[ObjectIdentifier(connection)] = connection
                        connection.start(queue: .main)
                        self.read(connection, request: request, buffer: Data())
                    }
                }
                listener.start(queue: .main)
                timeout = Task {
                    do { try await Task.sleep(for: .seconds(180)) } catch { return }
                    finish(.failure(ClientError("Browser sign-in timed out. Start a new sign-in request.")))
                }
                if Task.isCancelled { cancel() }
            }
        } onCancel: { Task { @MainActor in self.cancel() } }
    }

    private func read(_ connection: NWConnection, request: OAuthRequest, buffer: Data) {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 4096) { [weak self] data, _, eof, error in
            MainActor.assumeIsolated {
                guard let self, self.waiting != nil else { connection.cancel(); return }
                var bytes = buffer
                if let data { bytes.append(data) }
                guard bytes.count <= 12_288, error == nil else { self.close(connection); return }
                guard bytes.range(of: Data("\r\n\r\n".utf8)) != nil else {
                    if eof { self.close(connection) } else { self.read(connection, request: request, buffer: bytes) }
                    return
                }
                let line = String(decoding: bytes.prefix(while: { $0 != 13 }), as: UTF8.self)
                let fields = line.split(separator: " ")
                var code: String?
                if fields.count == 3, fields[0] == "GET", fields[1].hasPrefix("/oauth/callback?"),
                   let url = URL(string: "http://127.0.0.1:47673" + fields[1]) {
                    code = try? request.code(from: url)
                }
                let body = code == nil ? "This callback does not match the current sign-in." : "You can return to Mattermost Mac."
                let status = code == nil ? "400 Bad Request" : "200 OK"
                let response = "HTTP/1.1 \(status)\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\n" +
                    "Connection: close\r\nContent-Length: \(body.utf8.count)\r\n\r\n" + body
                let receivedCode = code
                connection.send(content: Data(response.utf8), completion: .contentProcessed { [weak self] _ in
                    MainActor.assumeIsolated {
                        self?.close(connection)
                        if let receivedCode { self?.finish(.success(receivedCode)) }
                    }
                })
            }
        }
    }

    func cancel() { finish(.failure(CancellationError())) }
    private func close(_ connection: NWConnection) {
        connections.removeValue(forKey: ObjectIdentifier(connection))
        connection.cancel()
    }
    private func finish(_ result: Result<String, any Error>) {
        guard let continuation = waiting else { return }
        waiting = nil
        timeout?.cancel()
        timeout = nil
        listener?.cancel()
        listener = nil
        for connection in connections.values { connection.cancel() }
        connections.removeAll()
        continuation.resume(with: result)
    }
}
