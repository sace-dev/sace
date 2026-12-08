// Wire protocol, wire model and service interfaces of the SACE Swift adapter (Issue #11).
//
// Transport (identical to `crates/sace-adapter-stdio/src/lib.rs` and every other sidecar):
//   request  (one stdin line):  {"id": <u64>, "method": "<name>", "params": {...}}
//   response (one stdout line): {"id": <u64>, "ok": true,  "result": <value>}
//                               {"id": <u64>, "ok": false, "error": "<message>"}
// It is the SACE dialect of JSON-RPC 2.0: newline-delimited, strictly in-order request/reply, and
// `error` is a plain string (the Rust client decodes `error: Option<String>`), so no JSON-RPC
// `{code, message}` error objects. A `"jsonrpc": "2.0"` member on requests is accepted and ignored.
//
// Every type below mirrors `crates/sace-model/src/lib.rs` / `crates/sace-engine/src/adapter.rs`
// field-for-field with explicit snake_case `CodingKeys`. Never use a JSONEncoder/Decoder key
// strategy: Foundation applies it to `[String: T]` dictionary keys too, which would rewrite
// symbol and container ids.

import Foundation

/// Adapter-wide constants.
enum SaceSwift {
    /// `Contract.language` / `SymbolVersion.language` / `Container.language` of everything this
    /// adapter emits. Must match the `--adapter swift=...` key the engine registers.
    static let language = "swift"
    static let adapterName = "sace-adapter-swift"
    static let adapterVersion = "0.1.0"
    /// Source file extensions this adapter imports.
    static let fileExtensions = [".swift"]
    /// Metadata directories are never importable, including from a supplied manifest.
    static let vcsMetadata: Set<String> = [".git", ".hg", ".svn"]
    /// Package directories the standalone walk may prune. Managed imports get their paths from SACE.
    static let packageDirectories: Set<String> = ["node_modules", ".pnpm-store", "__pycache__", ".terraform", ".terragrunt-cache"]
    /// Which parser this binary was built with (see `Package.swift`).
    static var parserBackend: String {
        #if canImport(SwiftParser) && !SACE_SWIFT_ZERO_DEP
        return "swift-syntax"
        #else
        return "zero-dep"
        #endif
    }
}

// MARK: - Wire model (`sace-model`)

typealias SymbolId = String
typealias ContainerId = String

/// `sace_model::EdgeKind`. An open string type (not a closed `enum`) so an edge kind added to the
/// Rust core later never makes a whole snapshot undecodable.
struct EdgeKind: RawRepresentable, Codable, Hashable, Comparable, Sendable {
    let rawValue: String
    init(rawValue: String) { self.rawValue = rawValue }

    static let calls = EdgeKind(rawValue: "Calls")
    static let references = EdgeKind(rawValue: "References")
    static let typeRef = EdgeKind(rawValue: "TypeRef")
    static let instantiates = EdgeKind(rawValue: "Instantiates")
    static let childOf = EdgeKind(rawValue: "ChildOf")
    static let implements = EdgeKind(rawValue: "Implements")
    static let extends = EdgeKind(rawValue: "Extends")
    static let traitImpl = EdgeKind(rawValue: "TraitImpl")
    static let derivesContract = EdgeKind(rawValue: "DerivesContract")
    static let crossLangContract = EdgeKind(rawValue: "CrossLangContract")
    static let unresolved = EdgeKind(rawValue: "Unresolved")

    init(from decoder: Decoder) throws {
        rawValue = try decoder.singleValueContainer().decode(String.self)
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }

    /// Declaration order of the Rust enum (its derived `Ord`); unknown kinds sort last by name.
    private static let rustOrder = [
        "Calls", "References", "TypeRef", "Instantiates", "ChildOf", "Implements", "Extends",
        "TraitImpl", "DerivesContract", "CrossLangContract", "Unresolved", "ObservedRuntime",
    ]

    static func < (lhs: EdgeKind, rhs: EdgeKind) -> Bool {
        let l = rustOrder.firstIndex(of: lhs.rawValue) ?? rustOrder.count
        let r = rustOrder.firstIndex(of: rhs.rawValue) ?? rustOrder.count
        return l != r ? l < r : utf8Less(lhs.rawValue, rhs.rawValue)
    }
}

/// `sace_model::DependencyEdge`. `Comparable` matches the Rust derived `Ord` (`to`, then `kind`),
/// so `refs.sorted()` reproduces the core's `BTreeSet` order.
struct DependencyEdge: Codable, Hashable, Comparable, Sendable {
    var to: SymbolId
    var kind: EdgeKind

    static func < (lhs: DependencyEdge, rhs: DependencyEdge) -> Bool {
        lhs.to != rhs.to ? utf8Less(lhs.to, rhs.to) : lhs.kind < rhs.kind
    }
}

/// `sace_model::Contract`: the public face of a symbol. Build it with `Contract.make` so
/// `contract_hash` matches `Contract::new` (the core re-hashes on `analyze_symbol` /
/// `parse_symbol`, but imported snapshots are stored as sent).
struct Contract: Codable, Hashable, Sendable {
    var contractHash: String
    var language: String
    var surface: String

    enum CodingKeys: String, CodingKey {
        case contractHash = "contract_hash"
        case language
        case surface
    }

    static func make(surface: String, language: String = SaceSwift.language) -> Contract {
        Contract(
            contractHash: SHA256.hex("\(language)\u{0}\(surface)"),
            language: language,
            surface: surface
        )
    }
}

/// `sace_model::SymbolVersion`. Call `rehash()` after changing any hashed field.
struct SymbolVersion: Codable, Hashable, Sendable {
    var symbolId: SymbolId
    var alive: Bool
    var language: String
    var kind: String
    var displayName: String
    var namespace: String
    var containerId: ContainerId
    var parentId: SymbolId?
    var visibility: String
    var body: String
    var doc: String
    var contract: Contract
    /// A `BTreeSet` in Rust: keep it sorted and de-duplicated (`normalizeRefs()`).
    var refs: [DependencyEdge]
    var orderRank: UInt64
    var bodyHash: String
    var versionHash: String
    var bodyCommit: String
    var metaCommit: String
    var lastCommit: String
    var symVer: UInt64
    /// 1-based declaration line in the imported file (display metadata only, never hashed).
    var sourceLine: UInt32?

    enum CodingKeys: String, CodingKey {
        case symbolId = "symbol_id"
        case alive
        case language
        case kind
        case displayName = "display_name"
        case namespace
        case containerId = "container_id"
        case parentId = "parent_id"
        case visibility
        case body
        case doc
        case contract
        case refs
        case orderRank = "order_rank"
        case bodyHash = "body_hash"
        case versionHash = "version_hash"
        case bodyCommit = "body_commit"
        case metaCommit = "meta_commit"
        case lastCommit = "last_commit"
        case symVer = "sym_ver"
        case sourceLine = "source_line"
    }

    /// A fresh `sym_ver: 0` import record with all hashes computed.
    init(
        symbolId: SymbolId,
        kind: String,
        displayName: String,
        namespace: String,
        containerId: ContainerId,
        parentId: SymbolId? = nil,
        visibility: String,
        body: String,
        doc: String = "",
        contract: Contract,
        refs: [DependencyEdge] = [],
        orderRank: UInt64,
        sourceLine: UInt32? = nil
    ) {
        self.symbolId = symbolId
        self.alive = true
        self.language = SaceSwift.language
        self.kind = kind
        self.displayName = displayName
        self.namespace = namespace
        self.containerId = containerId
        self.parentId = parentId
        self.visibility = visibility
        self.body = body
        self.doc = doc
        self.contract = contract
        self.refs = refs
        self.orderRank = orderRank
        self.bodyHash = ""
        self.versionHash = ""
        self.bodyCommit = ""
        self.metaCommit = ""
        self.lastCommit = ""
        self.symVer = 0
        self.sourceLine = sourceLine
        normalizeRefs()
        rehash()
    }

    /// `parent_id` is always written (as `null` when absent); `source_line` is omitted when absent,
    /// exactly like serde's `skip_serializing_if = "Option::is_none"`.
    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(symbolId, forKey: .symbolId)
        try c.encode(alive, forKey: .alive)
        try c.encode(language, forKey: .language)
        try c.encode(kind, forKey: .kind)
        try c.encode(displayName, forKey: .displayName)
        try c.encode(namespace, forKey: .namespace)
        try c.encode(containerId, forKey: .containerId)
        try c.encode(parentId, forKey: .parentId)
        try c.encode(visibility, forKey: .visibility)
        try c.encode(body, forKey: .body)
        try c.encode(doc, forKey: .doc)
        try c.encode(contract, forKey: .contract)
        try c.encode(refs, forKey: .refs)
        try c.encode(orderRank, forKey: .orderRank)
        try c.encode(bodyHash, forKey: .bodyHash)
        try c.encode(versionHash, forKey: .versionHash)
        try c.encode(bodyCommit, forKey: .bodyCommit)
        try c.encode(metaCommit, forKey: .metaCommit)
        try c.encode(lastCommit, forKey: .lastCommit)
        try c.encode(symVer, forKey: .symVer)
        try c.encodeIfPresent(sourceLine, forKey: .sourceLine)
    }

    /// Sort + de-duplicate `refs` into the Rust `BTreeSet` order.
    mutating func normalizeRefs() {
        refs = Array(Set(refs)).sorted()
    }

    /// `SymbolVersion::compute_body_hash`.
    static func computeBodyHash(language: String, body: String) -> String {
        SHA256.hex("body:\(language)\u{0}\(body)")
    }

    /// `SymbolVersion::rehash`: recompute `body_hash` and `version_hash`.
    mutating func rehash() {
        bodyHash = Self.computeBodyHash(language: language, body: body)
        let fields: [String] = [
            "ver:\(symbolId)", alive ? "true" : "false", bodyHash, kind, displayName, namespace,
            containerId, parentId ?? "", visibility, doc, contract.contractHash, String(orderRank),
        ]
        versionHash = SHA256.hex(fields.joined(separator: "\u{0}"))
    }
}

/// `sace_model::DepOrderEntry`.
struct DepOrderEntry: Codable, Hashable, Sendable {
    var containerId: ContainerId
    var sideEffectOnly: Bool

    enum CodingKeys: String, CodingKey {
        case containerId = "container_id"
        case sideEffectOnly = "side_effect_only"
    }
}

/// `sace_model::Container`: one Swift source file. Call `rehash()` after any change.
struct Container: Codable, Hashable, Sendable {
    var containerId: ContainerId
    var language: String
    var kind: String
    /// Repo-relative path of the file (`/` separators).
    var pathMeta: String
    var members: [SymbolId]
    var depOrder: [DepOrderEntry]
    /// Header lines preserved verbatim (`import Foundation`, `@testable import X`, `#if os(...)`).
    var externalImports: [String]
    var orderingSensitive: Bool
    var orderVer: UInt64
    var containerHash: String

    enum CodingKeys: String, CodingKey {
        case containerId = "container_id"
        case language
        case kind
        case pathMeta = "path_meta"
        case members
        case depOrder = "dep_order"
        case externalImports = "external_imports"
        case orderingSensitive = "ordering_sensitive"
        case orderVer = "order_ver"
        case containerHash = "container_hash"
    }

    init(
        containerId: ContainerId,
        kind: String = "file",
        pathMeta: String,
        members: [SymbolId] = [],
        depOrder: [DepOrderEntry] = [],
        externalImports: [String] = [],
        orderingSensitive: Bool = false
    ) {
        self.containerId = containerId
        self.language = SaceSwift.language
        self.kind = kind
        self.pathMeta = pathMeta
        self.members = members
        self.depOrder = depOrder
        self.externalImports = externalImports
        self.orderingSensitive = orderingSensitive
        self.orderVer = 0
        self.containerHash = ""
        rehash()
    }

    /// `external_imports` is `#[serde(default)]` in Rust.
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        containerId = try c.decode(ContainerId.self, forKey: .containerId)
        language = try c.decode(String.self, forKey: .language)
        kind = try c.decode(String.self, forKey: .kind)
        pathMeta = try c.decode(String.self, forKey: .pathMeta)
        members = try c.decode([SymbolId].self, forKey: .members)
        depOrder = try c.decode([DepOrderEntry].self, forKey: .depOrder)
        externalImports = try c.decodeIfPresent([String].self, forKey: .externalImports) ?? []
        orderingSensitive = try c.decode(Bool.self, forKey: .orderingSensitive)
        orderVer = try c.decode(UInt64.self, forKey: .orderVer)
        containerHash = try c.decode(String.self, forKey: .containerHash)
    }

    /// `Container::rehash`: SHA-256 of the canonical serde_json encoding of the field tuple.
    mutating func rehash() {
        let tuple: CanonicalJSON = .array([
            .string(containerId),
            .string(language),
            .string(kind),
            .string(pathMeta),
            .array(members.map { .string($0) }),
            .array(depOrder.map {
                .object([
                    ("container_id", .string($0.containerId)),
                    ("side_effect_only", .bool($0.sideEffectOnly)),
                ])
            }),
            .array(externalImports.map { .string($0) }),
            .bool(orderingSensitive),
            .uint(orderVer),
        ])
        containerHash = SHA256.hex(tuple.encoded)
    }
}

/// `sace_model::Snapshot`.
struct Snapshot: Codable, Sendable {
    var snapshotId: String
    var symbols: [SymbolId: SymbolVersion]
    var containers: [ContainerId: Container]

    enum CodingKeys: String, CodingKey {
        case snapshotId = "snapshot_id"
        case symbols
        case containers
    }

    init(symbols: [SymbolId: SymbolVersion] = [:], containers: [ContainerId: Container] = [:]) {
        self.snapshotId = ""
        self.symbols = symbols
        self.containers = containers
        computeId()
    }

    /// `Snapshot::compute_id`: content hash of the sorted `(id, hash)` roots.
    mutating func computeId() {
        let symRoots: [CanonicalJSON] = symbols.keys.sorted(by: utf8Less).map {
            .array([.string($0), .string(symbols[$0]!.versionHash)])
        }
        let ctrRoots: [CanonicalJSON] = containers.keys.sorted(by: utf8Less).map {
            .array([.string($0), .string(containers[$0]!.containerHash)])
        }
        snapshotId = SHA256.hex(CanonicalJSON.array([.array(symRoots), .array(ctrRoots)]).encoded)
    }

    /// Live members of `containerId` in `members` order (falls back to `order_rank` for live
    /// symbols of the container that `members` does not list yet, e.g. freshly staged ones).
    func liveMembers(of containerId: ContainerId) -> [SymbolVersion] {
        guard let ctr = containers[containerId] else { return [] }
        var seen = Set<SymbolId>()
        var out: [SymbolVersion] = []
        for sid in ctr.members {
            if let sv = symbols[sid], sv.alive, seen.insert(sid).inserted { out.append(sv) }
        }
        let extra = symbols.values
            .filter { $0.alive && $0.containerId == containerId && !seen.contains($0.symbolId) }
            .sorted { ($0.orderRank, $0.symbolId) < ($1.orderRank, $1.symbolId) }
        return out + extra
    }
}

/// `sace_model::Diagnostic`: `line` is 1-based and relative to the symbol body.
struct Diagnostic: Codable, Hashable, Sendable {
    var symbolId: SymbolId
    var line: UInt32
    var message: String
    var suggestion: String?

    enum CodingKeys: String, CodingKey {
        case symbolId = "symbol_id"
        case line
        case message
        case suggestion
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(symbolId, forKey: .symbolId)
        try c.encode(line, forKey: .line)
        try c.encode(message, forKey: .message)
        try c.encode(suggestion, forKey: .suggestion)
    }
}

/// `sace_model::SymbolMapEntry`: byte range of one symbol (or non-symbol text when `symbolId` is
/// nil) inside a projected file.
struct SymbolMapEntry: Codable, Hashable, Sendable {
    var startByte: Int
    var endByte: Int
    var symbolId: SymbolId?
    var lineOffset: UInt32

    enum CodingKeys: String, CodingKey {
        case startByte = "start_byte"
        case endByte = "end_byte"
        case symbolId = "symbol_id"
        case lineOffset = "line_offset"
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(startByte, forKey: .startByte)
        try c.encode(endByte, forKey: .endByte)
        try c.encode(symbolId, forKey: .symbolId)
        try c.encode(lineOffset, forKey: .lineOffset)
    }
}

/// `sace_model::ProjectedContainer`: repo-relative path -> file text, plus its symbol map.
struct ProjectedContainer: Codable, Sendable {
    var files: [String: String]
    var maps: [String: [SymbolMapEntry]]
}

// MARK: - Wire model (`sace-engine::adapter`)

/// `sace_engine::CompatClass`.
enum CompatClass: String, Codable, Sendable {
    case identical = "Identical"
    case compatible = "Compatible"
    case breaking = "Breaking"
    case unknown = "Unknown"
}

/// `sace_engine::SyntaxError`: 1-based line within the parsed body.
struct SyntaxError: Codable, Hashable, Sendable {
    var line: UInt32
    var message: String
}

/// `sace_engine::ParsedSymbol`: result of `parse_symbol` for exactly one declaration.
struct ParsedSymbol: Codable, Sendable {
    var ok: Bool
    var kind: String?
    var namespace: String?
    var displayName: String?
    var visibility: String?
    var contract: Contract?
    var doc: String?
    var syntaxError: SyntaxError?

    enum CodingKeys: String, CodingKey {
        case ok
        case kind
        case namespace
        case displayName = "display_name"
        case visibility
        case contract
        case doc
        case syntaxError = "syntax_error"
    }

    static func failure(line: UInt32, message: String) -> ParsedSymbol {
        ParsedSymbol(ok: false, syntaxError: SyntaxError(line: line, message: message))
    }

    init(
        ok: Bool,
        kind: String? = nil,
        namespace: String? = nil,
        displayName: String? = nil,
        visibility: String? = nil,
        contract: Contract? = nil,
        doc: String? = nil,
        syntaxError: SyntaxError? = nil
    ) {
        self.ok = ok
        self.kind = kind
        self.namespace = namespace
        self.displayName = displayName
        self.visibility = visibility
        self.contract = contract
        self.doc = doc
        self.syntaxError = syntaxError
    }
}

/// `sace_engine::SymbolAnalysis`: reply of `analyze_symbol`. `doc == nil` keeps the stored doc;
/// `doc == ""` clears it.
struct SymbolAnalysis: Codable, Sendable {
    var refs: [DependencyEdge]
    var contract: Contract
    var doc: String?
}

/// `sace_engine::ContainerMoveRequest` (`fromPath` may be a directory prefix).
struct ContainerMoveRequest: Codable, Hashable, Sendable {
    var fromPath: String
    var toPath: String

    enum CodingKeys: String, CodingKey {
        case fromPath = "from_path"
        case toPath = "to_path"
    }
}

/// `sace_engine::SymbolRewrite`.
struct SymbolRewrite: Codable, Hashable, Sendable {
    var symbolId: SymbolId
    var body: String

    enum CodingKeys: String, CodingKey {
        case symbolId = "symbol_id"
        case body
    }
}

/// `sace_engine::ContainerRename`. `externalImports == nil` keeps the old header lines.
struct ContainerRename: Codable, Hashable, Sendable {
    var fromPath: String
    var toPath: String
    var externalImports: [String]?
    var symbolRewrites: [SymbolRewrite] = []

    enum CodingKeys: String, CodingKey {
        case fromPath = "from_path"
        case toPath = "to_path"
        case externalImports = "external_imports"
        case symbolRewrites = "symbol_rewrites"
    }
}

/// `sace_engine::FileRewrite`: a container that stays put but follows a move.
struct FileRewrite: Codable, Hashable, Sendable {
    var path: String
    var externalImports: [String]?
    var symbolRewrites: [SymbolRewrite] = []

    enum CodingKeys: String, CodingKey {
        case path
        case externalImports = "external_imports"
        case symbolRewrites = "symbol_rewrites"
    }
}

/// `sace_engine::ExternalFileEdit`: advisory, never staged.
struct ExternalFileEdit: Codable, Hashable, Sendable {
    var path: String
    var line: UInt32 = 0
    var before: String = ""
    var after: String = ""
    var reason: String = ""
}

/// `sace_engine::DynamicStringWarning`.
struct DynamicStringWarning: Codable, Hashable, Sendable {
    var path: String
    var line: UInt32 = 0
    var snippet: String = ""
    var reason: String = ""
}

/// `sace_engine::RuntimePersistenceWarning`.
struct RuntimePersistenceWarning: Codable, Hashable, Sendable {
    var symbol: String
    var kind: String = ""
    var reason: String = ""
    var suggestion: String = ""
}

/// `sace_engine::MovePlan`: reply of `plan_move_containers`.
struct MovePlan: Codable, Sendable {
    var containerRenames: [ContainerRename] = []
    var fileRewrites: [FileRewrite] = []
    var externalFileEdits: [ExternalFileEdit] = []
    var dynamicStringWarnings: [DynamicStringWarning] = []
    var runtimePersistenceWarnings: [RuntimePersistenceWarning] = []

    enum CodingKeys: String, CodingKey {
        case containerRenames = "container_renames"
        case fileRewrites = "file_rewrites"
        case externalFileEdits = "external_file_edits"
        case dynamicStringWarnings = "dynamic_string_warnings"
        case runtimePersistenceWarnings = "runtime_persistence_warnings"
    }
}

/// Params of `rename_symbol_body`: rename genuine identifier tokens `oldName` -> `newName` in one
/// symbol body (or import line), never inside string literals, comments or longer identifiers.
/// `isDefinition` is true when `body` is the renamed declaration itself.
struct RenameRequest: Codable, Sendable {
    var body: String
    var oldName: String
    var newName: String
    var isDefinition: Bool

    enum CodingKeys: String, CodingKey {
        case body
        case oldName = "old_name"
        case newName = "new_name"
        case isDefinition = "is_definition"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        body = try c.decode(String.self, forKey: .body)
        oldName = try c.decode(String.self, forKey: .oldName)
        newName = try c.decode(String.self, forKey: .newName)
        isDefinition = try c.decodeIfPresent(Bool.self, forKey: .isDefinition) ?? false
    }
}

/// Reply of `rename_symbol_body`.
struct RenameResult: Codable, Sendable {
    var body: String
    var replacements: UInt64
}

// MARK: - Service interfaces (implemented in the files owned by agents 11-15)
//
// `Main.swift` instantiates one value of each concrete type below with `init()` and dispatches to
// it. Concrete types are named after their file: `struct Extract: ExtractService` lives in
// `Extract.swift`, and so on. Use a `final class` (with `init()`) for services that keep state
// across requests (caches, the `Check` mirror directory). Requests are served strictly one at a
// time on one thread, so services need no locking of their own. Never write to stdout: Main
// redirects file descriptor 1 to stderr, but `logStderr(_:)` is the
// intended diagnostics channel. Throw `AdapterError` (or any `Error`) to fail a request: it
// becomes an `ok: false` reply, and the core fails closed on it.

/// `Extract.swift`: repository walk, per-file split into `Container` + `SymbolVersion`s
/// (`sym_ver: 0`, hashes via `rehash()`), doc comments and import-time refs.
protocol ExtractService {
    init()
    /// `import_repo`: return the full snapshot from the host-approved file list.
    func importRepo(repoRoot: String, files: [String]?) throws -> Snapshot
    /// `import_files`: import only `files`, using the workspace list for reference resolution.
    func importFiles(repoRoot: String, files: [String], workspaceFiles: [String]?) throws -> Snapshot
    /// `parse_symbol`: classify exactly one declaration (`ok: false` + `syntaxError` otherwise).
    func parseSymbol(body: String) throws -> ParsedSymbol
}

/// `Contracts.swift`: canonical public face of a declaration and its compatibility lattice.
protocol ContractsService {
    init()
    /// Canonical contract surface of one declaration body (signature / type / conformances,
    /// excluding the implementation body), wrapped with `Contract.make`.
    func contract(forBody body: String) throws -> Contract
    /// `classify_compat`.
    func classifyCompat(old: Contract, new: Contract) -> CompatClass
}

/// `Refs.swift`: reference resolution against an overlay snapshot.
protocol RefsService {
    init()
    /// `analyze_symbol`: re-extract `refs`, `contract` and `doc` of `symbolId` (guaranteed present
    /// in `snapshot.symbols` by the dispatcher).
    func analyzeSymbol(snapshot: Snapshot, symbolId: SymbolId) throws -> SymbolAnalysis
    /// `impacted`: every live symbol whose validity can depend on `target`'s face.
    func impacted(snapshot: Snapshot, target: SymbolId) throws -> [SymbolId]
    /// `compute_derived_writes`: extra symbol updates implied by `writes` (usually none).
    func computeDerivedWrites(
        snapshot: Snapshot,
        writes: [SymbolId: SymbolVersion]
    ) throws -> [SymbolId: SymbolVersion]
}

/// `Check.swift`: scoped validation in an isolated mirror (never mutating the repo root).
protocol CheckService {
    init()
    /// `validate_scoped`: symbol-attributed diagnostics for `toCheck` (empty = valid). Throw on
    /// toolchain / config failures so the core fails closed instead of accepting the write.
    func validateScoped(snapshot: Snapshot, toCheck: [SymbolId]) throws -> [Diagnostic]
    /// Short identifier of the checker that ran (e.g. `"swiftc -typecheck"`), reported to clients.
    var engineName: String { get }
}

/// `Project.swift`: deterministic rendering of a container back to source text.
protocol ProjectService {
    init()
    /// `project_container`: untouched members must round-trip byte-for-byte.
    func projectContainer(snapshot: Snapshot, containerId: ContainerId) throws -> ProjectedContainer
}

/// `Rename.swift`: token-aware renames and bulk container moves.
protocol RenameService {
    init()
    /// `rename_symbol_body`.
    func renameSymbolBody(_ request: RenameRequest) throws -> RenameResult
    /// `plan_move_containers`: `snapshot` is the WHOLE repo (callers anywhere may need rewrites).
    func planMoveContainers(snapshot: Snapshot, moves: [ContainerMoveRequest]) throws -> MovePlan
}

/// The six services one adapter process dispatches to. Tests can inject doubles.
struct AdapterServices {
    var extract: any ExtractService
    var contracts: any ContractsService
    var refs: any RefsService
    var check: any CheckService
    var project: any ProjectService
    var rename: any RenameService
}

/// Request failures. The message is sent verbatim as the reply's `error` string.
enum AdapterError: Error, CustomStringConvertible {
    case invalidRequest(String)
    case invalidParams(method: String, detail: String)
    case unknownMethod(String)
    case symbolNotFound(SymbolId)
    case containerNotFound(ContainerId)
    case notImplemented(String)
    case toolchain(String)
    case failed(String)

    var description: String {
        switch self {
        case .invalidRequest(let detail): return "invalid request: \(detail)"
        case .invalidParams(let method, let detail): return "invalid params for `\(method)`: \(detail)"
        case .unknownMethod(let method): return "unknown method: \(method)"
        case .symbolNotFound(let sid): return "symbol not found: \(sid)"
        case .containerNotFound(let cid): return "container not found: \(cid)"
        case .notImplemented(let method): return "sace-adapter-swift: `\(method)` is not implemented"
        case .toolchain(let detail): return "swift toolchain failure: \(detail)"
        case .failed(let detail): return detail
        }
    }
}

// MARK: - Request params (decoded per method straight from the request line)

/// The method names this adapter answers.
enum AdapterMethod: String, CaseIterable, Sendable {
    case initialize
    case importRepo = "import_repo"
    case importFiles = "import_files"
    case parseSymbol = "parse_symbol"
    case analyzeSymbol = "analyze_symbol"
    case projectContainer = "project_container"
    case validateScoped = "validate_scoped"
    case impacted
    case computeDerivedWrites = "compute_derived_writes"
    case classifyCompat = "classify_compat"
    case renameSymbolBody = "rename_symbol_body"
    case planMoveContainers = "plan_move_containers"
}

struct ImportRepoParams: Decodable {
    var repoRoot: String
    var files: [String]?
    enum CodingKeys: String, CodingKey {
        case repoRoot = "repo_root"
        case files
    }
}

struct ImportFilesParams: Decodable {
    var repoRoot: String
    var files: [String]
    var workspaceFiles: [String]?
    enum CodingKeys: String, CodingKey {
        case repoRoot = "repo_root"
        case files
        case workspaceFiles = "workspace_files"
    }
}

struct ParseSymbolParams: Decodable {
    var body: String
}

struct AnalyzeSymbolParams: Decodable {
    var snapshot: Snapshot
    var symbolId: SymbolId
    /// Optional full record to overlay first (the Rust client inserts it into `snapshot` instead).
    var symbol: SymbolVersion?
    enum CodingKeys: String, CodingKey {
        case snapshot
        case symbolId = "symbol_id"
        case symbol
    }
}

struct ProjectContainerParams: Decodable {
    var snapshot: Snapshot
    var containerId: ContainerId
    enum CodingKeys: String, CodingKey {
        case snapshot
        case containerId = "container_id"
    }
}

struct ValidateScopedParams: Decodable {
    var snapshot: Snapshot
    var toCheck: [SymbolId]
    enum CodingKeys: String, CodingKey {
        case snapshot
        case toCheck = "to_check"
    }
}

struct ImpactedParams: Decodable {
    var snapshot: Snapshot
    var target: SymbolId
}

struct ComputeDerivedWritesParams: Decodable {
    var snapshot: Snapshot
    var writes: [SymbolId: SymbolVersion]
}

struct ClassifyCompatParams: Decodable {
    var old: Contract
    var new: Contract
}

struct PlanMoveContainersParams: Decodable {
    var snapshot: Snapshot
    var moves: [ContainerMoveRequest]
}

// MARK: - Results that are not plain model types

struct InitializeResult: Encodable {
    var name = SaceSwift.adapterName
    var version = SaceSwift.adapterVersion
    var language = SaceSwift.language
    var `protocol` = "sace-stdio-jsonrpc"
    var parser = SaceSwift.parserBackend
    var fileExtensions = SaceSwift.fileExtensions
    var methods = AdapterMethod.allCases.map(\.rawValue)

    enum CodingKeys: String, CodingKey {
        case name, version, language, `protocol`, parser, methods
        case fileExtensions = "file_extensions"
    }
}

struct ValidateScopedResult: Encodable {
    var diagnostics: [Diagnostic]
    var engine: String
}

struct ImpactedResult: Encodable {
    var impacted: [SymbolId]
}

struct DerivedWritesResult: Encodable {
    var derivedWrites: [SymbolId: SymbolVersion]
    enum CodingKeys: String, CodingKey { case derivedWrites = "derived_writes" }
}

struct CompatResult: Encodable {
    var compat: CompatClass
}

// MARK: - Envelope

/// Request header, decoded first to route the line (`params` is decoded per method afterwards).
struct RequestHeader: Decodable {
    var id: UInt64
    var method: String

    enum CodingKeys: String, CodingKey { case id, method }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        // The Rust client always sends a u64; tolerate a missing / non-integer id as 0.
        id = (try? c.decodeIfPresent(UInt64.self, forKey: .id)) ?? 0
        method = try c.decode(String.self, forKey: .method)
    }
}

/// `{"params": P}` view of a request line.
struct RequestParams<P: Decodable>: Decodable {
    var params: P
}

struct SuccessEnvelope<R: Encodable>: Encodable {
    var id: UInt64
    var ok = true
    var result: R
}

struct FailureEnvelope: Encodable {
    var id: UInt64
    var ok = false
    var error: String
}

/// Single-line, deterministic JSON coder shared by the dispatcher and services. No key strategy
/// (see the header comment); `/` is not escaped.
enum WireJSON {
    static func encoder() -> JSONEncoder {
        let e = JSONEncoder()
        e.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
        return e
    }

    static func decoder() -> JSONDecoder {
        JSONDecoder()
    }
}

// MARK: - Lifecycle

/// Shutdown hooks run once on stdin EOF, SIGTERM or SIGINT (e.g. `Check` removing its temp
/// mirror, terminating child `swiftc` processes). Hooks run in reverse registration order.
final class Lifecycle: @unchecked Sendable {
    static let shared = Lifecycle()

    private let lock = NSLock()
    private var hooks: [() -> Void] = []
    private var didShutdown = false

    func onShutdown(_ hook: @escaping () -> Void) {
        lock.lock()
        defer { lock.unlock() }
        hooks.append(hook)
    }

    func shutdown() {
        lock.lock()
        if didShutdown {
            lock.unlock()
            return
        }
        didShutdown = true
        let pending = hooks.reversed()
        hooks.removeAll()
        lock.unlock()
        for hook in pending { hook() }
    }
}

/// Diagnostics channel (stderr). Never use `print` for logging: stdout is the protocol stream.
func logStderr(_ message: String) {
    FileHandle.standardError.write(Data("[\(SaceSwift.adapterName)] \(message)\n".utf8))
}

// MARK: - Hashing (bit-identical to `sace_model::sha256_hex` / `content_hash`)

/// Rust `String` / `BTreeMap` order: lexicographic over UTF-8 bytes. (Swift's `<` on `String`
/// compares by Unicode canonical equivalence, which differs.)
func utf8Less(_ a: String, _ b: String) -> Bool {
    a.utf8.lexicographicallyPrecedes(b.utf8)
}

/// The subset of JSON values `content_hash` serializes, encoded byte-for-byte like
/// `serde_json::to_vec` (compact, no escaping of `/` or non-ASCII, lowercase `\u00xx`).
indirect enum CanonicalJSON {
    case string(String)
    case bool(Bool)
    case uint(UInt64)
    case array([CanonicalJSON])
    /// Object members in declaration (struct field) order.
    case object([(String, CanonicalJSON)])

    var encoded: String {
        var out = ""
        write(into: &out)
        return out
    }

    private func write(into out: inout String) {
        switch self {
        case .string(let s):
            Self.writeString(s, into: &out)
        case .bool(let b):
            out += b ? "true" : "false"
        case .uint(let n):
            out += String(n)
        case .array(let items):
            out += "["
            for (i, item) in items.enumerated() {
                if i > 0 { out += "," }
                item.write(into: &out)
            }
            out += "]"
        case .object(let members):
            out += "{"
            for (i, (key, value)) in members.enumerated() {
                if i > 0 { out += "," }
                Self.writeString(key, into: &out)
                out += ":"
                value.write(into: &out)
            }
            out += "}"
        }
    }

    private static let hexDigits = Array("0123456789abcdef")

    private static func writeString(_ s: String, into out: inout String) {
        out += "\""
        for scalar in s.unicodeScalars {
            switch scalar {
            case "\"": out += "\\\""
            case "\\": out += "\\\\"
            case "\u{08}": out += "\\b"
            case "\u{0C}": out += "\\f"
            case "\n": out += "\\n"
            case "\r": out += "\\r"
            case "\t": out += "\\t"
            case "\u{00}"..."\u{1F}":
                let v = Int(scalar.value)
                out += "\\u00"
                out.append(hexDigits[v >> 4])
                out.append(hexDigits[v & 0xF])
            default:
                out.unicodeScalars.append(scalar)
            }
        }
        out += "\""
    }
}

/// Dependency-free SHA-256 (FIPS 180-4). Foundation on Linux has no CryptoKit, and pulling in
/// swift-crypto for a handful of content hashes is not worth a second dependency.
enum SHA256 {
    static func hex(_ string: String) -> String {
        hex(Array(string.utf8))
    }

    static func hex(_ bytes: [UInt8]) -> String {
        let digest = hash(bytes)
        var out = ""
        out.reserveCapacity(64)
        let digits = Array("0123456789abcdef")
        for word in digest {
            for shift in stride(from: 28, through: 0, by: -4) {
                out.append(digits[Int((word >> UInt32(shift)) & 0xF)])
            }
        }
        return out
    }

    private static let k: [UInt32] = [
        0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4,
        0xab1c_5ed5, 0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe,
        0x9bdc_06a7, 0xc19b_f174, 0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f,
        0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da, 0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
        0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967, 0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc,
        0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85, 0xa2bf_e8a1, 0xa81a_664b,
        0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070, 0x19a4_c116,
        0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
        0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7,
        0xc671_78f2,
    ]

    @inline(__always)
    private static func rotr(_ x: UInt32, _ n: UInt32) -> UInt32 {
        (x >> n) | (x << (32 - n))
    }

    private static func hash(_ input: [UInt8]) -> [UInt32] {
        var h: [UInt32] = [
            0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a,
            0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19,
        ]
        var message = input
        let bitLength = UInt64(input.count) &* 8
        message.append(0x80)
        while message.count % 64 != 56 { message.append(0) }
        for i in stride(from: 56, through: 0, by: -8) {
            message.append(UInt8(truncatingIfNeeded: bitLength >> UInt64(i)))
        }

        var w = [UInt32](repeating: 0, count: 64)
        for chunk in stride(from: 0, to: message.count, by: 64) {
            for t in 0..<16 {
                let b = chunk + t * 4
                let b0 = UInt32(message[b]) << 24
                let b1 = UInt32(message[b + 1]) << 16
                let b2 = UInt32(message[b + 2]) << 8
                w[t] = b0 | b1 | b2 | UInt32(message[b + 3])
            }
            for t in 16..<64 {
                let s0 = rotr(w[t - 15], 7) ^ rotr(w[t - 15], 18) ^ (w[t - 15] >> 3)
                let s1 = rotr(w[t - 2], 17) ^ rotr(w[t - 2], 19) ^ (w[t - 2] >> 10)
                w[t] = w[t - 16] &+ s0 &+ w[t - 7] &+ s1
            }
            var a = h[0], b = h[1], c = h[2], d = h[3]
            var e = h[4], f = h[5], g = h[6], hh = h[7]
            for t in 0..<64 {
                let bigS1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25)
                let ch = (e & f) ^ (~e & g)
                let t1 = hh &+ bigS1 &+ ch &+ k[t] &+ w[t]
                let bigS0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22)
                let maj = (a & b) ^ (a & c) ^ (b & c)
                let t2 = bigS0 &+ maj
                hh = g
                g = f
                f = e
                e = d &+ t1
                d = c
                c = b
                b = a
                a = t1 &+ t2
            }
            h[0] = h[0] &+ a
            h[1] = h[1] &+ b
            h[2] = h[2] &+ c
            h[3] = h[3] &+ d
            h[4] = h[4] &+ e
            h[5] = h[5] &+ f
            h[6] = h[6] &+ g
            h[7] = h[7] &+ hh
        }
        return h
    }
}
