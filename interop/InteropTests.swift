import Foundation
import Testing
@testable import ShareThingCore

// Copied into the macOS app's tests by scripts/interop-test.sh.

/// The Rust version, running as `core/examples/headless.rs`.
@MainActor final class RustPeer {
    struct Message: Decodable, Equatable {
        let mine: Bool
        let text: String
        let file: String?
        let complete: Bool
        let edited: Bool
    }
    struct State: Decodable {
        var port: UInt16?
        var status: String?
        var messages: [Message] = []
    }

    private(set) var state = State()
    private let process = Process()
    private let input = Pipe()

    init(folder: URL, port: UInt16 = 0) throws {
        let output = Pipe()
        process.executableURL = URL(fileURLWithPath: try #require(ProcessInfo.processInfo.environment["HEADLESS"]))
        process.arguments = [folder.path, String(port)]
        process.standardInput = input
        process.standardOutput = output
        try process.run()
        Task {
            for try await line in output.fileHandleForReading.bytes.lines {
                state = try JSONDecoder().decode(State.self, from: Data(line.utf8))
            }
        }
    }

    func run(_ command: String) throws {
        try input.fileHandleForWriting.write(contentsOf: Data((command + "\n").utf8))
    }

    func stop() {
        process.terminate()
        process.waitUntilExit()
    }

    var texts: [String] { state.messages.map(\.text) }
    var isSettled: Bool { state.messages.allSatisfy(\.complete) }
}

@MainActor @Suite(.serialized) struct InteropTests {
    private func makeMac(folder: URL? = nil) async throws -> ShareNode {
        let mac = try ShareNode(dataFolder: folder ?? temporaryFolder(), port: 0)
        mac.start()
        try await eventually("the Mac to listen") { mac.listeningPort != nil }
        return mac
    }

    private func texts(_ mac: ShareNode, _ contact: UUID) -> [String] {
        mac.messages(with: contact).map {
            switch $0.body {
            case .text(let text): text
            case .file(let info): info.name
            }
        }
    }

    private func isSettled(_ mac: ShareNode, _ contact: UUID) -> Bool {
        mac.messages(with: contact).allSatisfy { $0.state == .complete }
    }

    /// Everything that can happen in a conversation, in both directions.
    private func converse(_ mac: ShareNode, _ linux: RustPeer, _ contact: UUID) async throws {
        let isSame = {
            self.texts(mac, contact) == linux.texts && self.isSettled(mac, contact) && linux.isSettled
        }
        let folder = try temporaryFolder()
        // More than one chunk, and more than the network buffers hold.
        let large = Data((0..<9_000_000).map { UInt8(truncatingIfNeeded: $0 &* 31 >> 3) })
        let (fromMac, fromLinux) = (folder.appendingPathComponent("mac é.bin"), folder.appendingPathComponent("linux.bin"))
        try large.write(to: fromMac)
        try large.write(to: fromLinux)
        try Data().write(to: folder.appendingPathComponent("empty.txt"))

        let message = UUID()
        try mac.sendText("Hello, \"Linux\" / 👋\nSecond line", to: contact, in: message)
        try await mac.sendFile(at: fromMac, to: contact, in: message)
        try linux.run("both \(fromLinux.path) Hello, \"Mac\" / 👋 \\n")
        try linux.run("file \(folder.path)/empty.txt")
        try await eventually("everything to arrive", timeout: .seconds(40)) { linux.texts.count == 5 && isSame() }
        for file in linux.state.messages.compactMap(\.file) where !file.hasSuffix("empty.txt") {
            #expect(try Data(contentsOf: URL(fileURLWithPath: file)) == large)
        }
        for message in mac.messages(with: contact) {
            guard case .file(let info) = message.body, info.size > 0 else { continue }
            #expect(try Data(contentsOf: #require(mac.fileURL(of: message, with: contact))) == large)
        }

        // The Mac edits: other text, without the file, and with a new one.
        let parts = mac.parts(of: message, with: contact)
        try await mac.editMessage(
            message, with: contact, text: "Changed on the Mac", removing: [parts[1].id],
            adding: [folder.appendingPathComponent("empty.txt")])
        try await eventually("the Mac's edit") {
            linux.texts.contains("Changed on the Mac") && !linux.texts.contains("mac é.bin") && isSame()
        }
        #expect(linux.state.messages.filter { $0.edited && !$0.mine }.count == 1)

        // Linux edits and deletes.
        try linux.run("text Typo")
        try await eventually("a text") { linux.texts.contains("Typo") && isSame() }
        try linux.run("edit Changed on Linux")
        try await eventually("the edit from Linux") { linux.texts.contains("Changed on Linux") && isSame() }
        #expect(mac.messages(with: contact).filter { $0.isEdited && !$0.isMine }.count == 1)
        try linux.run("delete")
        try await eventually("the deletion from Linux") { !linux.texts.contains("Changed on Linux") && isSame() }
        mac.deleteMessage(message, with: contact)
        try await eventually("the Mac's deletion") { !linux.texts.contains("Changed on the Mac") && isSame() }
        #expect(!linux.texts.isEmpty)
    }

    @Test func theMacConnectsToLinux() async throws {
        let (mac, linux) = (try await makeMac(), try RustPeer(folder: temporaryFolder()))
        defer { mac.stop(); linux.stop() }
        try await eventually("Linux to listen") { linux.state.port != nil }
        let contact = mac.addContact(
            name: "Linux", address: PeerAddress(host: "127.0.0.1", port: try #require(linux.state.port))).id
        try await eventually("both online") { mac.status(of: contact) == .online && linux.state.status == "Online" }
        #expect(mac.acceptsChanges(contact) == true)
        try await converse(mac, linux, contact)
    }

    @Test func linuxConnectsToTheMac() async throws {
        let (mac, linux) = (try await makeMac(), try RustPeer(folder: temporaryFolder()))
        defer { mac.stop(); linux.stop() }
        try linux.run("add 127.0.0.1:\(try #require(mac.listeningPort))")
        try await eventually("a request") { !mac.requests.isEmpty }
        #expect(mac.requests[0].name == "Linux")
        let contact = try #require(mac.acceptRequest(mac.requests[0].peerID)).id
        try await eventually("both online") { mac.status(of: contact) == .online && linux.state.status == "Online" }
        try await converse(mac, linux, contact)
    }

    /// Both apps keep the same files on disk, so each can continue what the other started.
    @Test func continuesWithDataFromTheMac() async throws {
        let folder = try temporaryFolder()
        let first = try await makeMac(folder: folder)
        let other = try await makeMac()
        defer { other.stop() }
        let toOther = first.addContact(
            name: "Other", address: PeerAddress(host: "127.0.0.1", port: try #require(other.listeningPort))).id
        try await eventually("a request") { !other.requests.isEmpty }
        let toFirst = try #require(other.acceptRequest(first.peerID)).id
        try first.sendText("from the Mac", to: toOther)
        try await eventually("delivery") { isSettled(first, toOther) && texts(other, toFirst).count == 1 }
        first.stop()

        let linux = try RustPeer(folder: folder)
        defer { linux.stop() }
        try linux.run("text from Linux")
        try await eventually("the rest") { texts(other, toFirst) == ["from the Mac", "from Linux"] }
        #expect(linux.texts == ["from the Mac", "from Linux"])
    }
}
