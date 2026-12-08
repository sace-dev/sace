// Entry point of `sace-adapter-swift`: the newline-delimited JSON-RPC loop over stdin/stdout.
//
// Wire format, model types and the service interfaces live in `Protocol.swift`. This file owns
// process concerns only: stdout isolation, the read-dispatch-reply loop, method routing, and
// cleanup on stdin EOF / SIGTERM / SIGINT / SIGHUP.

import Foundation
#if canImport(Glibc)
import Glibc
#elseif canImport(Musl)
import Musl
#elseif canImport(Darwin)
import Darwin
#endif

@main
enum SaceAdapterSwiftMain {
    /// Kept alive for the life of the process (a released `DispatchSource` stops firing).
    private static var signalSources: [DispatchSourceSignal] = []

    static func main() {
        let stream = ProtocolStream()
        installSignalHandlers()
        let dispatcher = Dispatcher(services: .live())
        logStderr("ready (parser: \(SaceSwift.parserBackend))")

        while let line = readLine(strippingNewline: true) {
            if line.utf8.allSatisfy({ $0 == 0x20 || $0 == 0x09 || $0 == 0x0D }) { continue }
            stream.send(dispatcher.handle(line: Data(line.utf8)))
        }

        // stdin EOF: the core dropped its `StdioAdapter` (it closes stdin first, then waits
        // ~150 ms before SIGKILL), so clean up promptly and exit 0.
        Lifecycle.shared.shutdown()
        exit(0)
    }

    /// SIGTERM / SIGINT / SIGHUP run the shutdown hooks and exit `128 + signal`. SIGPIPE is ignored
    /// so a vanished core surfaces as a write error (handled in `ProtocolStream.send`).
    ///
    /// The signals are set to `SIG_IGN` so `DispatchSource` receives them instead of the default
    /// action. `Foundation.Process` restores default dispositions in spawned children
    /// (`POSIX_SPAWN_SETSIGDEF`); services spawning children by other means must do the same.
    private static func installSignalHandlers() {
        signal(SIGPIPE, SIG_IGN)
        for sig in [SIGTERM, SIGINT, SIGHUP] {
            signal(sig, SIG_IGN)
            let source = DispatchSource.makeSignalSource(signal: sig, queue: .global())
            source.setEventHandler {
                Lifecycle.shared.shutdown()
                exit(128 + sig)
            }
            source.resume()
            signalSources.append(source)
        }
    }
}

// MARK: - stdout isolation

/// The protocol channel. On creation it moves the real stdout to a private close-on-exec file
/// descriptor and points fd 1 at stderr, so a stray `print`, a library log line or a child
/// process (`swiftc`, `swift build`) can never corrupt the JSON stream or hold the core's pipe
/// open after this process exits.
final class ProtocolStream {
    private let fd: Int32

    init() {
        fflush(stdout)
        let saved = dup(STDOUT_FILENO)
        if saved >= 0, dup2(STDERR_FILENO, STDOUT_FILENO) >= 0 {
            _ = fcntl(saved, F_SETFD, FD_CLOEXEC)
            fd = saved
        } else {
            if saved >= 0 { close(saved) }
            logStderr("warning: could not isolate stdout; stray writes to stdout will corrupt replies")
            fd = STDOUT_FILENO
        }
    }

    /// Write one reply line. A failed write means the core is gone: clean up and exit.
    func send(_ payload: Data) {
        var line = payload
        line.append(0x0A)
        let written: Bool = line.withUnsafeBytes { raw -> Bool in
            guard let base = raw.baseAddress else { return true }
            var offset = 0
            while offset < raw.count {
                let n = write(fd, base + offset, raw.count - offset)
                if n < 0 {
                    if errno == EINTR { continue }
                    return false
                }
                offset += n
            }
            return true
        }
        if !written {
            logStderr("stdout write failed (errno \(errno)); exiting")
            Lifecycle.shared.shutdown()
            exit(1)
        }
    }
}

// MARK: - Dispatch

/// Routes one request line to the owning service and encodes exactly one reply line. Never
/// throws: every failure becomes an `ok: false` reply carrying the request `id`.
struct Dispatcher {
    let services: AdapterServices

    private let decoder = WireJSON.decoder()
    private let encoder = WireJSON.encoder()

    /// Methods whose failure the core silently maps to an empty / `Unknown` result: log them so
    /// the failure is visible somewhere.
    private static let softFailMethods: Set<AdapterMethod> = [
        .impacted, .classifyCompat, .computeDerivedWrites,
    ]

    init(services: AdapterServices) {
        self.services = services
    }

    func handle(line: Data) -> Data {
        let header: RequestHeader
        do {
            header = try decoder.decode(RequestHeader.self, from: line)
        } catch {
            return failure(id: 0, AdapterError.invalidRequest(describe(error)))
        }
        guard let method = AdapterMethod(rawValue: header.method) else {
            return failure(id: header.id, AdapterError.unknownMethod(header.method))
        }
        do {
            return try route(method, id: header.id, line: line)
        } catch {
            if Self.softFailMethods.contains(method) {
                logStderr("\(method.rawValue) failed (the core treats this as an empty result): \(describe(error))")
            }
            return failure(id: header.id, error)
        }
    }

    private func route(_ method: AdapterMethod, id: UInt64, line: Data) throws -> Data {
        switch method {
        case .initialize:
            return try success(id, InitializeResult())

        case .importRepo:
            let p = try params(ImportRepoParams.self, method, line)
            // Remember the root so `validate_scoped` finds the SwiftPM packages on disk without
            // `SACE_REPO_ROOT`.
            Check.noteRepoRoot(p.repoRoot)
            return try success(id, services.extract.importRepo(repoRoot: p.repoRoot, files: p.files))

        case .importFiles:
            let p = try params(ImportFilesParams.self, method, line)
            Check.noteRepoRoot(p.repoRoot)
            return try success(id, services.extract.importFiles(repoRoot: p.repoRoot, files: p.files, workspaceFiles: p.workspaceFiles))

        case .parseSymbol:
            let p = try params(ParseSymbolParams.self, method, line)
            return try success(id, services.extract.parseSymbol(body: p.body))

        case .analyzeSymbol:
            let p = try params(AnalyzeSymbolParams.self, method, line)
            var snapshot = p.snapshot
            if let symbol = p.symbol {
                snapshot.symbols[symbol.symbolId] = symbol
            }
            guard snapshot.symbols[p.symbolId] != nil else {
                throw AdapterError.symbolNotFound(p.symbolId)
            }
            var analysis = try services.refs.analyzeSymbol(snapshot: snapshot, symbolId: p.symbolId)
            analysis.refs = Array(Set(analysis.refs)).sorted()
            return try success(id, analysis)

        case .projectContainer:
            let p = try params(ProjectContainerParams.self, method, line)
            guard p.snapshot.containers[p.containerId] != nil else {
                throw AdapterError.containerNotFound(p.containerId)
            }
            return try success(
                id, services.project.projectContainer(snapshot: p.snapshot, containerId: p.containerId)
            )

        case .validateScoped:
            let p = try params(ValidateScopedParams.self, method, line)
            let diagnostics = try services.check.validateScoped(snapshot: p.snapshot, toCheck: p.toCheck)
            return try success(
                id, ValidateScopedResult(diagnostics: diagnostics, engine: services.check.engineName)
            )

        case .impacted:
            let p = try params(ImpactedParams.self, method, line)
            let hits = try services.refs.impacted(snapshot: p.snapshot, target: p.target)
            return try success(id, ImpactedResult(impacted: Array(Set(hits)).sorted(by: utf8Less)))

        case .computeDerivedWrites:
            let p = try params(ComputeDerivedWritesParams.self, method, line)
            let derived = try services.refs.computeDerivedWrites(snapshot: p.snapshot, writes: p.writes)
            return try success(id, DerivedWritesResult(derivedWrites: derived))

        case .classifyCompat:
            let p = try params(ClassifyCompatParams.self, method, line)
            let compat: CompatClass =
                p.old.language == p.new.language && p.old.surface == p.new.surface
                ? .identical
                : services.contracts.classifyCompat(old: p.old, new: p.new)
            return try success(id, CompatResult(compat: compat))

        case .renameSymbolBody:
            let p = try params(RenameRequest.self, method, line)
            return try success(id, services.rename.renameSymbolBody(p))

        case .planMoveContainers:
            let p = try params(PlanMoveContainersParams.self, method, line)
            return try success(
                id, services.rename.planMoveContainers(snapshot: p.snapshot, moves: p.moves)
            )
        }
    }

    /// Decode `params` of `line` as `P` (a second, typed pass over the same bytes: the snapshot is
    /// decoded once, straight into model structs, never via an intermediate JSON tree).
    private func params<P: Decodable>(_ type: P.Type, _ method: AdapterMethod, _ line: Data) throws -> P {
        do {
            return try decoder.decode(RequestParams<P>.self, from: line).params
        } catch {
            throw AdapterError.invalidParams(method: method.rawValue, detail: describe(error))
        }
    }

    private func success<R: Encodable>(_ id: UInt64, _ result: R) throws -> Data {
        do {
            return try encoder.encode(SuccessEnvelope(id: id, result: result))
        } catch {
            throw AdapterError.failed("unserializable result: \(describe(error))")
        }
    }

    private func failure(id: UInt64, _ error: Error) -> Data {
        let message = describe(error)
        if let data = try? encoder.encode(FailureEnvelope(id: id, error: message)) {
            return data
        }
        return Data(#"{"error":"sace-adapter-swift: unencodable error","id":\#(id),"ok":false}"#.utf8)
    }
}

/// Human-readable error text, with the JSON path for decoding errors.
func describe(_ error: Error) -> String {
    func path(_ keys: [CodingKey]) -> String {
        keys.isEmpty ? "<root>" : keys.map { $0.intValue.map { "[\($0)]" } ?? ".\($0.stringValue)" }.joined()
    }
    switch error {
    case let e as AdapterError:
        return e.description
    case DecodingError.keyNotFound(let key, let ctx):
        return "missing `\(key.stringValue)` at \(path(ctx.codingPath))"
    case DecodingError.typeMismatch(_, let ctx), DecodingError.valueNotFound(_, let ctx):
        return "\(ctx.debugDescription) at \(path(ctx.codingPath))"
    case DecodingError.dataCorrupted(let ctx):
        return "malformed JSON: \(ctx.debugDescription) at \(path(ctx.codingPath))"
    case let e as CustomStringConvertible:
        return e.description
    default:
        return String(describing: error)
    }
}

// MARK: - Service wiring

extension AdapterServices {
    /// The production services, one per agent-owned file (`Extract.swift` ... `Rename.swift`).
    static func live() -> AdapterServices {
        AdapterServices(
            extract: Extract(),
            contracts: Contracts(),
            refs: Refs(),
            check: Check(),
            project: Project(),
            rename: Rename()
        )
    }
}

#if SACE_SWIFT_SCAFFOLD
// Fail-closed stand-ins compiled only by `SACE_SWIFT_SCAFFOLD=1 swift build` (Package.swift then
// excludes the real service files). They let the protocol loop be built and tested on its own.

struct Extract: ExtractService {
    func importRepo(repoRoot: String, files: [String]?) throws -> Snapshot {
        throw AdapterError.notImplemented(AdapterMethod.importRepo.rawValue)
    }

    func importFiles(repoRoot: String, files: [String], workspaceFiles: [String]?) throws -> Snapshot {
        throw AdapterError.notImplemented(AdapterMethod.importFiles.rawValue)
    }

    func parseSymbol(body: String) throws -> ParsedSymbol {
        throw AdapterError.notImplemented(AdapterMethod.parseSymbol.rawValue)
    }
}

struct Contracts: ContractsService {
    func contract(forBody body: String) throws -> Contract {
        throw AdapterError.notImplemented("contract(forBody:)")
    }

    func classifyCompat(old: Contract, new: Contract) -> CompatClass { .unknown }
}

struct Refs: RefsService {
    func analyzeSymbol(snapshot: Snapshot, symbolId: SymbolId) throws -> SymbolAnalysis {
        throw AdapterError.notImplemented(AdapterMethod.analyzeSymbol.rawValue)
    }

    func impacted(snapshot: Snapshot, target: SymbolId) throws -> [SymbolId] {
        throw AdapterError.notImplemented(AdapterMethod.impacted.rawValue)
    }

    func computeDerivedWrites(
        snapshot: Snapshot,
        writes: [SymbolId: SymbolVersion]
    ) throws -> [SymbolId: SymbolVersion] {
        [:]
    }
}

struct Check: CheckService {
    var engineName: String { "scaffold" }

    static func noteRepoRoot(_ path: String) {}

    func validateScoped(snapshot: Snapshot, toCheck: [SymbolId]) throws -> [Diagnostic] {
        throw AdapterError.notImplemented(AdapterMethod.validateScoped.rawValue)
    }
}

struct Project: ProjectService {
    func projectContainer(snapshot: Snapshot, containerId: ContainerId) throws -> ProjectedContainer {
        throw AdapterError.notImplemented(AdapterMethod.projectContainer.rawValue)
    }
}

struct Rename: RenameService {
    func renameSymbolBody(_ request: RenameRequest) throws -> RenameResult {
        throw AdapterError.notImplemented(AdapterMethod.renameSymbolBody.rawValue)
    }

    func planMoveContainers(snapshot: Snapshot, moves: [ContainerMoveRequest]) throws -> MovePlan {
        throw AdapterError.notImplemented(AdapterMethod.planMoveContainers.rawValue)
    }
}
#endif
