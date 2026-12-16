#if os(Windows)
import Foundation
import FoundationNetworking
import OpenAPIRuntime
import Dependencies
import HTTPTypes

public struct UnknownHTTPError: Error {}

extension HTTPClientDependencyKey: DependencyKey {
    public static let liveValue: HTTPClientProtocol = WindowsHTTPClient()
}

private struct WindowsHTTPClient: HTTPClientProtocol, ClientTransport, @unchecked Sendable {
    private let session: URLSession

    init() {
        self.session = URLSession(configuration: .ephemeral)
    }

    var asOpenAPITransport: any ClientTransport { self }

    func send(
        _ request: HTTPRequest,
        body: HTTPBody?,
        baseURL: URL,
        operationID: String
    ) async throws -> (HTTPResponse, HTTPBody?) {
        var components = URLComponents(url: baseURL, resolvingAgainstBaseURL: false) ?? URLComponents()
        if let path = request.path {
            let basePath = components.percentEncodedPath
            let joinPath: (String) -> String = { rel in
                if basePath.isEmpty || basePath == "/" {
                    return rel
                }
                let trimmedBase = basePath.hasSuffix("/") ? String(basePath.dropLast()) : basePath
                let prefixedRel = rel.hasPrefix("/") ? rel : "/" + rel
                return trimmedBase + prefixedRel
            }
            if let qIdx = path.firstIndex(of: "?") {
                components.percentEncodedPath = joinPath(String(path[..<qIdx]))
                components.percentEncodedQuery = String(path[path.index(after: qIdx)...])
            } else {
                components.percentEncodedPath = joinPath(path)
            }
        }
        guard let url = components.url else {
            throw UnknownHTTPError()
        }
        var urlRequest = URLRequest(url: url)
        urlRequest.httpMethod = request.method.rawValue
        for field in request.headerFields {
            urlRequest.addValue(field.value, forHTTPHeaderField: field.name.rawName)
        }
        if let body {
            var collected = Data()
            for try await chunk in body {
                collected.append(contentsOf: chunk)
            }
            urlRequest.httpBody = collected
        }

        let (data, rawResponse): (Data, URLResponse) = try await withCheckedThrowingContinuation { cont in
            let task = session.dataTask(with: urlRequest) { data, response, error in
                if let error {
                    cont.resume(throwing: error)
                } else if let response {
                    cont.resume(returning: (data ?? Data(), response))
                } else {
                    cont.resume(throwing: UnknownHTTPError())
                }
            }
            task.resume()
        }

        guard let http = rawResponse as? HTTPURLResponse else {
            throw UnknownHTTPError()
        }
        var headers = HTTPFields()
        for (k, v) in http.allHeaderFields {
            if let name = HTTPField.Name(String(describing: k)) {
                headers.append(HTTPField(name: name, value: String(describing: v)))
            }
        }
        let status = HTTPResponse.Status(code: http.statusCode)
        let response = HTTPResponse(status: status, headerFields: headers)
        return (response, HTTPBody(data))
    }

    func withEphemeralClient<T>(
        perform: (any HTTPClientProtocol) async throws -> T
    ) async throws -> T {
        let client = WindowsHTTPClient()
        let result = await Result { try await perform(client) }
        client.session.finishTasksAndInvalidate()
        return try result.get()
    }

    func makeWebSocket(url: URL) async throws -> any WebSocketSession {
        throw NSError(
            domain: "XKit.WindowsHTTPClient",
            code: 1,
            userInfo: [NSLocalizedDescriptionKey: "WebSocket sessions are not supported on Windows xtool builds."]
        )
    }
}
#endif
