// `import_repo` / `import_files` / `parse_symbol` for the SACE Swift adapter (Issue #11).
//
// A Swift file becomes one `Container` (`kind: "file"`) plus one `SymbolVersion` per declaration.
// Members of `struct` / `class` / `actor` / `enum` / `protocol` / `extension` bodies (methods,
// properties, initializers, subscripts, cases, nested types, ...) are first-class child symbols:
// `parent_id` names the enclosing type symbol and `refs` carries a `ChildOf` edge to it.
//
// The extractor is a hand-written lexer + declaration scanner (no swift-syntax dependency), so it
// behaves identically in the full and the `SACE_SWIFT_ZERO_DEP` builds. When swift-syntax is
// linked, `parse_symbol` additionally runs Apple's parser to reject syntax errors with exact lines.
//
// Lossless layout: the inverse of `SwiftProjection.project` (`Project.swift`, see its header):
//
//   * File: header items (`Container.external_imports`: the leading `import`s, import-only `#if`
//     blocks, the free-floating comments / shebang before them) followed by the top-level member
//     bodies in `(order_rank, symbol_id)` order.
//   * Type: the type symbol's body is a "shell": the declaration with its member lines cut out
//     (`struct Foo {\n}`); child bodies are stored dedented by `memberIndent(forShell:)` and
//     spliced back right before the line of the final `}`. Nested types recurse. When the shell
//     alone does not reveal the member indentation (2-space or tab-indented code), the first
//     member stays inside the shell and the remaining ones are split out.
//   * Every item starts at the beginning of its first line and owns its leading comments; an
//     item whose real gap to the next item differs from the projection's default separator keeps
//     that gap as trailing whitespace. Items sharing a line (`let a = 1; let b = 2`) stay one
//     item; comments after the last item of a scope become a comment-only `statement` item.
//   * Conditional compilation: each `#if cond` / `#elseif cond` / `#else` / `#endif` line is
//     its own `ifconfig` item, so declarations inside `#if` blocks (e.g. a Swift Testing suite
//     under `#if canImport(Testing)`) are ordinary symbols. Import-only `#if` blocks at the top
//     of a file stay one header item.
//   * Every split is verified by projecting it with `SwiftProjection.project` itself: a type
//     that would not round-trip stays one symbol (no children), and a file that would not
//     round-trip (lexer error, unbalanced brackets, ...) is kept as one opaque `file` symbol.
//     The one normalisation: a final newline is added if missing.
//
// Symbol ids: `sym_swift_<path slug>__<name slug>`, salted only on collision; container ids:
// `ctr_` + the first 12 hex digits of SHA-256(path) (same scheme as the PHP / Python adapters).
// Display names are qualified (`Foo.bar(_:label:)`, `Foo.Inner.init(x:)`, `extension Foo: Bar`)
// and de-duplicated per file and namespace with a `#n` suffix.
//
// Tests: Swift Testing `@Test` functions and `XCTestCase` (in-file subclass chains, `*TestCase` /
// `*Tests` bases) `func test*()` methods get `kind: "test"` (see `ExtractedTest`).

import Foundation
#if canImport(SwiftParser) && canImport(SwiftParserDiagnostics) && !SACE_SWIFT_ZERO_DEP
import SwiftParser
import SwiftParserDiagnostics
import SwiftSyntax
#endif

// MARK: - Service

struct Extract: ExtractService {
    func importRepo(repoRoot: String, files: [String]? = nil) throws -> Snapshot {
        let root = try ExtractRepo.checkedRoot(repoRoot)
        let eligible = files.map { ExtractRepo.selectFiles(root: root, files: $0) }
            ?? ExtractRepo.collectFiles(root: root)
        return try ExtractSnapshotBuilder(root: root, allFiles: eligible).build(only: nil)
    }

    func importFiles(repoRoot: String, files: [String], workspaceFiles: [String]? = nil) throws -> Snapshot {
        let root = try ExtractRepo.checkedRoot(repoRoot)
        let all = workspaceFiles.map { ExtractRepo.selectFiles(root: root, files: $0) }
            ?? ExtractRepo.collectFiles(root: root)
        let wanted = Set(ExtractRepo.selectFiles(root: root, files: files))
        return try ExtractSnapshotBuilder(root: root, allFiles: all).build(only: wanted)
    }

    func parseSymbol(body: String) throws -> ParsedSymbol {
        #if canImport(SwiftParser) && canImport(SwiftParserDiagnostics) && !SACE_SWIFT_ZERO_DEP
        if let issue = ExtractSwiftSyntaxCheck.firstError(body) {
            return .failure(line: issue.line, message: issue.message)
        }
        #endif
        switch ExtractParser.parseSingle(body) {
        case .issue(let line, let message):
            return .failure(line: UInt32(max(1, line)), message: message)
        case .decl(let d):
            let contract = (try? Contracts().contract(forBody: body)) ?? Contract.make(surface: d.surface)
            return ParsedSymbol(
                ok: true,
                kind: d.saceKind,
                namespace: d.namespace,
                displayName: d.displayName.isEmpty ? nil : d.displayName,
                visibility: d.access.rawValue,
                contract: contract,
                doc: d.doc
            )
        }
    }

    /// Cleaned doc comment of the first declaration in `body`, with the rule `import_repo` uses
    /// (the `///` lines / `/** */` blocks directly above it). For `analyze_symbol` implementations.
    static func docComment(forBody body: String) -> String {
        if case .decl(let d) = ExtractParser.parseSingle(body, allowMany: true) { return d.doc }
        return ""
    }

    /// Full extraction of one file (layout, declarations, imports, tests, manifest) for services
    /// that need more than the snapshot (`Refs`, `Check`, `Project`).
    static func extractFile(path: String, source: String) -> ExtractedFile {
        ExtractParser.extractFile(path: path, source: source)
    }
}

// MARK: - Public extraction model

/// Swift access level, ordered from most restrictive to most visible.
enum ExtractAccess: String, Sendable, Codable, CaseIterable, Comparable {
    case `private`, `fileprivate`, `internal`, package, `public`, open

    var rank: Int { Self.allCases.firstIndex(of: self) ?? 0 }
    /// Visible outside the declaring module.
    var isExported: Bool { self >= .public }

    static func < (lhs: ExtractAccess, rhs: ExtractAccess) -> Bool { lhs.rank < rhs.rank }
}

/// Syntactic declaration kind; `rawValue` is the SACE `kind` (tests report `"test"` instead).
enum ExtractDeclKind: String, Sendable, Codable, CaseIterable {
    case structDecl = "struct", classDecl = "class", actorDecl = "actor", enumDecl = "enum"
    case protocolDecl = "protocol", extensionDecl = "extension"
    case function, method, initializer, deinitializer, subscriptDecl = "subscript"
    case property, variable, typeAlias = "typealias", associatedType = "associatedtype"
    case enumCase = "case", macro, operatorDecl = "operator", precedenceGroup = "precedencegroup"
    case importDecl = "import", ifConfig = "ifconfig", macroExpansion = "macro_expansion"
    case statement, file

    /// Kinds whose `{ ... }` body is split into child symbols.
    var hasMembers: Bool {
        switch self {
        case .structDecl, .classDecl, .actorDecl, .enumDecl, .protocolDecl, .extensionDecl: return true
        default: return false
        }
    }

    var namespace: String {
        switch self {
        case .structDecl, .classDecl, .actorDecl, .enumDecl, .protocolDecl, .typeAlias, .associatedType:
            return "type"
        case .extensionDecl: return "extension"
        case .macro: return "macro"
        case .operatorDecl: return "operator"
        case .precedenceGroup: return "precedencegroup"
        default: return "value"
        }
    }

    /// Prefix of the rank-based display name of a nameless item (`__import_3`, `__stmt_7`).
    var unnamedPrefix: String? {
        switch self {
        case .importDecl: return "__import_"
        case .ifConfig: return "__ifconfig_"
        case .macroExpansion: return "__macro_"
        case .statement: return "__stmt_"
        case .file: return "__file"
        default: return nil
        }
    }
}

struct ExtractedAttribute: Sendable, Equatable {
    /// Name without `@` (`Test`, `MainActor`, `available`, `Testing.Test`).
    var name: String
    /// Verbatim text between the parentheses, nil when the attribute has none.
    var arguments: String?
    /// Value of a leading string-literal argument (`@Test("Adds numbers")` -> `Adds numbers`).
    var firstString: String?
    var line: Int
}

enum ExtractTestFramework: String, Sendable, Codable {
    case swiftTesting = "swift-testing"
    case xctest
}

/// Test metadata of a `kind: "test"` symbol.
struct ExtractedTest: Sendable, Equatable {
    var framework: ExtractTestFramework
    /// Enclosing type (qualified, the extended type for an extension), nil for a free function.
    var suite: String?
    /// Base name (`testAdd`, `addsNumbers`).
    var function: String
    /// Swift full name (`testAdd()`, `adds(_:_:)`).
    var fullName: String
    /// `@Test("...")` display label.
    var label: String?
    /// `swift test --filter` value (`Suite/testAdd`, `Suite/adds(_:_:)`).
    var filter: String
    var isAsync: Bool
    var isThrowing: Bool
    /// `@Test(arguments: ...)`.
    var isParameterized: Bool
}

struct ExtractedImport: Sendable, Equatable {
    /// First path component (`Foundation`, `Core`).
    var module: String
    var path: [String]
    /// `struct` / `func` / ... for `import struct Foo.Bar`.
    var importKind: String?
    /// Attribute names without `@` (`testable`, `_exported`, `preconcurrency`, `_spi`).
    var attributes: [String]
    /// Access-level import (`public import X`), nil when unspecified.
    var access: ExtractAccess?
    /// Declaration tokens with normalised whitespace (`@testable import Core`).
    var text: String
    var line: Int
    var inHeader: Bool
    /// Inside a `#if` block.
    var isConditional: Bool

    var isTestable: Bool { attributes.contains("testable") }
    var isReexported: Bool { attributes.contains("_exported") }
}

/// One declaration (or top-level statement / `#if` block) with its member tree.
struct ExtractedDecl: Sendable {
    var kind: ExtractDeclKind = .statement
    /// Base name (`foo`, `init`, `Foo`, `+`, the extended type for an extension).
    var name: String = ""
    /// Qualified display name (`Outer.foo(_:)`); empty for nameless items (named on flattening).
    var displayName: String = ""
    /// Qualifier of members of the enclosing type (`Outer.Inner`), empty at top level.
    var qualifier: String = ""
    var namespace: String { kind.namespace }
    /// Effective access: the written (or Swift-implied) level, capped by the enclosing type's.
    var access: ExtractAccess = .internal
    var explicitAccess: ExtractAccess?
    /// `private(set)` / `public(set)`.
    var setterAccess: ExtractAccess?
    var modifiers: [String] = []
    var attributes: [ExtractedAttribute] = []
    var isStatic = false
    /// Bound names of a `let` / `var` / `case` (one per binding / element).
    var names: [String] = []
    /// Inheritance / conformance clause entries (`Base`, `Equatable`, `@unchecked Sendable`).
    var inheritance: [String] = []
    var extendedType: String?
    var whereClause: String?
    /// Cleaned `///` / `/** */` doc comment.
    var doc = ""
    /// 1-based line of the first attribute / modifier / keyword (leading comments excluded).
    var sourceLine = 1
    var endLine = 1
    /// Byte range of the item in the source (from its line start, without the kept gap).
    var rawRange: Range<Int> = 0..<0
    /// `SymbolVersion.body`: the item text plus its kept gap; the shell for a split type. A
    /// child's body is dedented by its parent's `SwiftProjection.memberIndent(forShell:)`.
    var body = ""
    /// Whitespace-normalised signature without implementation bodies (fallback contract surface).
    var surface = ""
    var test: ExtractedTest?
    /// Child members; non-empty only for a type whose split round-trips.
    var children: [ExtractedDecl] = []

    /// SACE `kind`.
    var saceKind: String { test != nil ? "test" : kind.rawValue }
    var isSplit: Bool { !children.isEmpty }
}

/// One flattened symbol: pre-order over the member tree (parents before children).
struct ExtractedFlatDecl: Sendable {
    /// The declaration without its children.
    var decl: ExtractedDecl
    /// Index of the parent in the flattened list.
    var parent: Int?
    var depth: Int
    /// File-unique display name (`#n` suffix on a duplicate within the namespace).
    var uniqueName: String
}

struct ExtractedFile: Sendable {
    var path: String
    /// `Container.external_imports`: header items with their kept gaps.
    var header: [String] = []
    /// Every top-level import, in source order (header imports and later ones).
    var imports: [ExtractedImport] = []
    var decls: [ExtractedDecl] = []
    /// Why the file was kept as one opaque `file` symbol, nil when it was split.
    var opaqueReason: String?
    var isTestFile = false
    var importsXCTest = false
    var importsTesting = false
    /// Parsed `Package.swift` (or `Package@swift-x.y.swift`) manifest.
    var manifest: ExtractPackageManifest?

    func flattened() -> [ExtractedFlatDecl] {
        var out: [ExtractedFlatDecl] = []
        var counts: [String: Int] = [:]
        func visit(_ d: ExtractedDecl, parent: Int?, depth: Int) {
            let rank = out.count + 1
            var name = d.displayName
            if name.isEmpty {
                let prefix = d.kind.unnamedPrefix ?? "__item_"
                let local = d.kind == .file ? prefix : prefix + String(rank)
                name = d.qualifier.isEmpty ? local : d.qualifier + "." + local
            }
            let key = d.namespace + "\u{0}" + name
            let n = counts[key, default: 0]
            counts[key] = n + 1
            var flat = d
            flat.children = []
            flat.displayName = name
            out.append(ExtractedFlatDecl(decl: flat, parent: parent, depth: depth, uniqueName: n == 0 ? name : "\(name)#\(n)"))
            let me = out.count - 1
            for c in d.children { visit(c, parent: me, depth: depth + 1) }
        }
        for d in decls { visit(d, parent: nil, depth: 0) }
        return out
    }

    /// Every test symbol of the file, in source order.
    var tests: [ExtractedFlatDecl] { flattened().filter { $0.decl.test != nil } }
}

// MARK: - Round-trip check (against `Project.swift`)

enum ExtractProjectionCheck {
    /// Text `SwiftProjection.project` renders for `header` + `decls` (children nested under their
    /// parents, `order_rank` = pre-order position, exactly as `ExtractSnapshotBuilder` emits them).
    static func render(header: [String] = [], _ decls: [ExtractedDecl]) -> String {
        var members: [SwiftProjectionMember] = []
        func add(_ d: ExtractedDecl, parent: String?) {
            let id = String(members.count)
            members.append(SwiftProjectionMember(
                symbolId: id, parentId: parent, orderRank: UInt64(members.count + 1), body: d.body
            ))
            for c in d.children { add(c, parent: id) }
        }
        for d in decls { add(d, parent: nil) }
        return SwiftProjection.project(path: "", externalImports: header, members: members).text
    }

    /// `text` as the projection normalises it (a final newline added when missing).
    static func normalized(_ text: String) -> String {
        // Byte check: `"\r\n"` is one `Character`, so `hasSuffix("\n")` misses CRLF endings.
        text.isEmpty || text.utf8.last == ExtractByte.lf ? text : text + "\n"
    }
}

// MARK: - Repository walk

enum ExtractRepo {
    static func checkedRoot(_ repoRoot: String) throws -> String {
        var root = URL(fileURLWithPath: repoRoot).standardizedFileURL.resolvingSymlinksInPath().path
        while root.count > 1, root.hasSuffix("/") { root.removeLast() }
        var isDir: ObjCBool = false
        guard FileManager.default.fileExists(atPath: root, isDirectory: &isDir), isDir.boolValue else {
            throw AdapterError.failed("sace-adapter-swift: repo root `\(repoRoot)` is not a directory")
        }
        return root
    }

    static func normalizedRelative(_ path: String) -> String {
        var rel = path.replacingOccurrences(of: "\\", with: "/")
        while rel.hasPrefix("./") { rel.removeFirst(2) }
        while rel.hasPrefix("/") { rel.removeFirst() }
        return rel
    }

    static func isFile(_ path: String) -> Bool {
        var isDir: ObjCBool = false
        return FileManager.default.fileExists(atPath: path, isDirectory: &isDir) && !isDir.boolValue
    }

    static func isManifestPath(_ rel: String) -> Bool {
        let base = rel.split(separator: "/").last.map(String.init) ?? rel
        return base == "Package.swift" || (base.hasPrefix("Package@swift-") && base.hasSuffix(".swift"))
    }

    static func isTestPath(_ rel: String) -> Bool {
        let parts = rel.split(separator: "/").map(String.init)
        if parts.dropLast().contains(where: { $0 == "Tests" || $0.hasSuffix("Tests") }) { return true }
        let base = parts.last ?? rel
        return base.hasSuffix("Tests.swift") || base.hasSuffix("Test.swift")
    }

    static func dirname(_ rel: String) -> String {
        guard let slash = rel.lastIndex(of: "/") else { return "" }
        return String(rel[..<slash])
    }

    /// Standalone importer. Managed imports receive their canonical paths from SACE.
    static func collectFiles(root: String) -> [String] {
        if let tracked = gitFiles(root: root) { return selectFiles(root: root, files: tracked) }
        var walked: [String] = []
        walk(root: root, rel: "", into: &walked)
        return selectFiles(root: root, files: walked)
    }

    static func selectFiles(root: String, files: [String]) -> [String] {
        var out = Set<String>()
        let realRoot = URL(fileURLWithPath: root).resolvingSymlinksInPath().path
        for file in files {
            let rel = normalizedRelative(file)
            guard rel.hasSuffix(".swift"), !rel.contains(":"),
                  !rel.split(separator: "/", omittingEmptySubsequences: false).contains(where: {
                      $0.isEmpty || $0 == "." || $0 == ".." || SaceSwift.vcsMetadata.contains($0.lowercased())
                  }) else { continue }
            let absolute = realRoot + "/" + rel
            if isFile(absolute), URL(fileURLWithPath: absolute).resolvingSymlinksInPath().path == absolute {
                out.insert(rel)
            }
        }
        return out.sorted(by: utf8Less)
    }

    private static func gitFiles(root: String) -> [String]? {
        guard let inside = run(["git", "-C", root, "rev-parse", "--is-inside-work-tree"]),
              String(decoding: inside, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines) == "true"
        else { return nil }
        guard let out = run(["git", "-C", root, "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", "."])
        else { return nil }
        return out.split(separator: 0).map { String(decoding: $0, as: UTF8.self) }
    }

    private static func run(_ args: [String]) -> Data? {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/env")
        process.arguments = args
        let pipe = Pipe()
        process.standardOutput = pipe
        process.standardError = FileHandle.nullDevice
        process.standardInput = FileHandle.nullDevice
        do { try process.run() } catch { return nil }
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        return process.terminationStatus == 0 ? data : nil
    }

    private static func walk(root: String, rel: String, into out: inout [String]) {
        let dir = rel.isEmpty ? root : root + "/" + rel
        guard let entries = try? FileManager.default.contentsOfDirectory(atPath: dir) else { return }
        for e in entries.sorted(by: utf8Less) {
            let childRel = rel.isEmpty ? e : rel + "/" + e
            let full = root + "/" + childRel
            var isDir: ObjCBool = false
            guard FileManager.default.fileExists(atPath: full, isDirectory: &isDir) else { continue }
            if isDir.boolValue {
                let isLink = (try? FileManager.default.destinationOfSymbolicLink(atPath: full)) != nil
                if isLink || standaloneExcludedDirectory(full, name: e) { continue }
                walk(root: root, rel: childRel, into: &out)
            } else if e.hasSuffix(".swift") {
                out.append(childRel)
            }
        }
    }

    private static func standaloneExcludedDirectory(_ path: String, name: String) -> Bool {
        if SaceSwift.vcsMetadata.contains(name.lowercased()) || SaceSwift.packageDirectories.contains(name) {
            return true
        }
        let parent = (path as NSString).deletingLastPathComponent
        var markerIsDirectory: ObjCBool = false
        if name == ".build" {
            return (FileManager.default.fileExists(atPath: path + "/checkouts", isDirectory: &markerIsDirectory)
                && markerIsDirectory.boolValue) || isFile(parent + "/Package.resolved")
        }
        return (name == "cache" && (parent as NSString).lastPathComponent == ".yarn") || isFile(path + "/pyvenv.cfg")
    }

    static func read(root: String, rel: String) -> String {
        guard let data = FileManager.default.contents(atPath: root + "/" + rel) else { return "" }
        return String(decoding: data, as: UTF8.self)
    }
}

// MARK: - Ids

enum ExtractIds {
    static func containerId(_ rel: String) -> ContainerId {
        "ctr_" + String(SHA256.hex(rel).prefix(12))
    }

    static func pathSlug(_ rel: String) -> String {
        let stem = rel.hasSuffix(".swift") ? String(rel.dropLast(6)) : rel
        var out = ""
        var pendingUnderscore = false
        for scalar in stem.unicodeScalars {
            if scalar.isASCII, CharacterSet.alphanumerics.contains(scalar) || scalar == "_" {
                if pendingUnderscore, !out.isEmpty { out += "_" }
                pendingUnderscore = false
                out.unicodeScalars.append(scalar)
            } else {
                pendingUnderscore = true
            }
        }
        while out.hasPrefix("_") { out.removeFirst() }
        while out.hasSuffix("_") { out.removeLast() }
        return out.isEmpty ? "x" : out
    }

    static func nameSlug(_ display: String) -> String {
        var out = ""
        for scalar in display.unicodeScalars {
            if scalar.isASCII, CharacterSet.alphanumerics.contains(scalar) || scalar == "_" {
                out.unicodeScalars.append(scalar)
            } else {
                out += "_"
            }
        }
        return out.isEmpty ? "x" : out
    }

    /// Readable candidate id, salted only on a collision.
    static func unique(_ taken: inout Set<String>, _ candidate: String, salt: String) -> String {
        if taken.insert(candidate).inserted { return candidate }
        var n = 0
        while true {
            let alt = candidate + "_" + String(SHA256.hex(salt + "#" + String(n)).prefix(8))
            if taken.insert(alt).inserted { return alt }
            n += 1
        }
    }
}

// MARK: - Snapshot assembly

struct ExtractSnapshotBuilder {
    let root: String
    let allFiles: [String]

    func build(only: Set<String>?) throws -> Snapshot {
        var sources: [String: String] = [:]
        var manifests: [(dir: String, manifest: ExtractPackageManifest)] = []
        for rel in allFiles where ExtractRepo.isManifestPath(rel) {
            let src = ExtractRepo.read(root: root, rel: rel)
            sources[rel] = src
            let dir = ExtractRepo.dirname(rel)
            // `Package@swift-x.y.swift` variants describe the same package as `Package.swift`.
            if manifests.contains(where: { $0.dir == dir }) { continue }
            var manifest = ExtractPackageManifest.parse(source: src)
            manifest.resolved = ExtractPackageResolved.load(path: root + "/" + (dir.isEmpty ? "" : dir + "/") + "Package.resolved")
            manifests.append((dir, manifest))
        }
        let modules = ExtractModuleMap(files: allFiles, manifests: manifests)
        let targets = only.map { set in allFiles.filter { set.contains($0) } } ?? allFiles

        var symbols: [SymbolId: SymbolVersion] = [:]
        var containers: [ContainerId: Container] = [:]
        var importedModules: [ContainerId: [String]] = [:]
        var taken = Set<String>()
        let contracts = Contracts()

        for rel in targets {
            let src = sources[rel] ?? ExtractRepo.read(root: root, rel: rel)
            let file = ExtractParser.extractFile(path: rel, source: src)
            if let reason = file.opaqueReason {
                logStderr("\(rel): kept verbatim as one `file` symbol (\(reason))")
            }
            let cid = ExtractIds.containerId(rel)
            let fslug = ExtractIds.pathSlug(rel)
            var sids: [SymbolId] = []
            for (n, f) in file.flattened().enumerated() {
                let sid = ExtractIds.unique(
                    &taken,
                    "sym_swift_\(fslug)__\(ExtractIds.nameSlug(f.uniqueName))",
                    salt: "\(rel):\(f.decl.namespace):\(f.uniqueName)"
                )
                sids.append(sid)
                let parent = f.parent.map { sids[$0] }
                let contract = (try? contracts.contract(forBody: f.decl.body)) ?? Contract.make(surface: f.decl.surface)
                symbols[sid] = SymbolVersion(
                    symbolId: sid,
                    kind: f.decl.saceKind,
                    displayName: f.uniqueName,
                    namespace: f.decl.namespace,
                    containerId: cid,
                    parentId: parent,
                    visibility: f.decl.access.rawValue,
                    body: f.decl.body,
                    doc: f.decl.doc,
                    contract: contract,
                    refs: parent.map { [DependencyEdge(to: $0, kind: .childOf)] } ?? [],
                    orderRank: UInt64(n + 1),
                    sourceLine: UInt32(clamping: f.decl.sourceLine)
                )
            }
            containers[cid] = Container(
                containerId: cid,
                kind: "file",
                pathMeta: rel,
                members: sids,
                externalImports: file.header,
                orderingSensitive: true
            )
            importedModules[cid] = file.imports.map(\.module)
        }

        // `dep_order`: every container of each in-repo module the file imports.
        for (cid, imported) in importedModules {
            guard var ctr = containers[cid] else { continue }
            let own = modules.module(of: ctr.pathMeta)
            var seen = Set<ContainerId>([cid])
            var deps: [DepOrderEntry] = []
            for m in imported where m != own {
                for path in modules.files(of: m) {
                    let dep = ExtractIds.containerId(path)
                    if seen.insert(dep).inserted { deps.append(DepOrderEntry(containerId: dep, sideEffectOnly: false)) }
                }
            }
            if !deps.isEmpty {
                ctr.depOrder = deps
                ctr.rehash()
                containers[cid] = ctr
            }
        }

        var snapshot = Snapshot(symbols: symbols, containers: containers)
        if ProcessInfo.processInfo.environment["SACE_SWIFT_IMPORT_REFS"] != "0" {
            snapshot = withImportRefs(snapshot)
        }
        snapshot.computeId()
        return snapshot
    }

    /// Import-time refs: `SwiftRefGraph` (`Refs.swift`) built once over the imported snapshot,
    /// merged with the extractor's `ChildOf` edge (contracts were set from `Contracts` already).
    private func withImportRefs(_ base: Snapshot) -> Snapshot {
        let refs = SwiftRefGraph(snapshot: base).refsBySymbol()
        var out = base
        for (sid, edges) in refs {
            guard var sv = out.symbols[sid] else { continue }
            sv.refs = edges.filter { $0.to != sid } + sv.refs.filter { $0.kind == .childOf }
            sv.normalizeRefs()
            sv.rehash()
            out.symbols[sid] = sv
        }
        return out
    }
}

/// Module (SwiftPM target) of each file: manifest targets first, then the `Sources/<Module>` /
/// `Tests/<Module>` convention.
struct ExtractModuleMap {
    private var prefixes: [(prefix: String, module: String)] = []
    private var byModule: [String: [String]] = [:]

    init(files: [String], manifests: [(dir: String, manifest: ExtractPackageManifest)]) {
        for (dir, manifest) in manifests {
            for t in manifest.targets where t.kind != "binaryTarget" {
                var p = ExtractRepo.normalizedRelative(t.path ?? t.defaultPath)
                while p.hasSuffix("/") { p.removeLast() }
                prefixes.append((dir.isEmpty ? p : dir + "/" + p, t.name))
            }
        }
        prefixes.sort { $0.prefix.utf8.count > $1.prefix.utf8.count }
        for f in files {
            if let m = module(of: f) { byModule[m, default: []].append(f) }
        }
        for k in byModule.keys { byModule[k]?.sort(by: utf8Less) }
    }

    func module(of rel: String) -> String? {
        for (prefix, module) in prefixes where rel.hasPrefix(prefix + "/") { return module }
        let parts = rel.split(separator: "/").map(String.init)
        guard parts.count >= 3 else { return nil }
        for i in stride(from: parts.count - 3, through: 0, by: -1)
        where parts[i] == "Sources" || parts[i] == "Tests" || parts[i] == "Plugins" {
            return parts[i + 1]
        }
        return nil
    }

    func files(of module: String) -> [String] { byModule[module] ?? [] }
}

// MARK: - Package.swift / Package.resolved

struct ExtractPackageManifest: Sendable, Equatable {
    struct Product: Sendable, Equatable {
        var kind: String
        var name: String
        var targets: [String]
    }

    struct TargetDependency: Sendable, Equatable {
        /// `byName` (`"Core"`), `target`, `product`.
        var kind: String
        var name: String
        var package: String?
    }

    struct Target: Sendable, Equatable {
        /// `target`, `executableTarget`, `testTarget`, `macro`, `plugin`, `systemLibrary`, `binaryTarget`.
        var kind: String
        var name: String
        var path: String?
        var dependencies: [TargetDependency]

        var isTest: Bool { kind == "testTarget" }
        var defaultPath: String {
            switch kind {
            case "testTarget": return "Tests/" + name
            case "plugin": return "Plugins/" + name
            default: return "Sources/" + name
            }
        }
    }

    struct Dependency: Sendable, Equatable {
        /// `url`, `path` or `id` (registry).
        var kind: String
        var location: String
        var name: String?
        /// Requirement arguments, whitespace-normalised (`from: "1.0.0"`).
        var requirement: String
    }

    var toolsVersion: String?
    var name: String?
    var products: [Product] = []
    var targets: [Target] = []
    var dependencies: [Dependency] = []
    var resolved: ExtractPackageResolved?

    var testTargets: [Target] { targets.filter(\.isTest) }

    static func parse(source: String) -> ExtractPackageManifest {
        var m = ExtractPackageManifest()
        if let firstLine = source.split(maxSplits: 1, omittingEmptySubsequences: false, whereSeparator: { $0 == "\n" || $0 == "\r\n" }).first {
            let lower = firstLine.lowercased()
            if let r = lower.range(of: "swift-tools-version") {
                let rest = lower[r.upperBound...].drop(while: { $0 == ":" || $0 == " " })
                let v = rest.prefix(while: { !$0.isWhitespace && $0 != ";" })
                if !v.isEmpty { m.toolsVersion = String(v) }
            }
        }
        let bytes = Array(source.utf8)
        var lexer = ExtractLexer(bytes)
        lexer.run()
        guard lexer.error == nil, let p = ExtractParser(bytes: bytes, lexer: lexer) else { return m }
        p.fillManifest(&m)
        return m
    }
}

struct ExtractPackageResolved: Sendable, Equatable {
    struct Pin: Sendable, Equatable {
        var identity: String
        var location: String
        /// `remoteSourceControl`, `localSourceControl`, `registry` (v2+); nil in v1 files.
        var kind: String?
        var version: String?
        var revision: String?
        var branch: String?
    }

    var formatVersion: Int
    var originHash: String?
    var pins: [Pin]

    static func load(path: String) -> ExtractPackageResolved? {
        guard let data = FileManager.default.contents(atPath: path) else { return nil }
        return parse(data)
    }

    /// Package.resolved v1 (`object.pins[].package/repositoryURL`) and v2/v3 (`pins[].identity/location`).
    static func parse(_ data: Data) -> ExtractPackageResolved? {
        guard let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else { return nil }
        let version = (obj["version"] as? NSNumber)?.intValue ?? 1
        let rawPins = (obj["pins"] as? [[String: Any]])
            ?? ((obj["object"] as? [String: Any])?["pins"] as? [[String: Any]])
            ?? []
        var pins: [Pin] = []
        for p in rawPins {
            let location = (p["location"] as? String) ?? (p["repositoryURL"] as? String) ?? ""
            var identity = (p["identity"] as? String) ?? (p["package"] as? String)?.lowercased() ?? ""
            if identity.isEmpty {
                var last = location.split(separator: "/").last.map(String.init) ?? location
                if last.hasSuffix(".git") { last.removeLast(4) }
                identity = last.lowercased()
            }
            let state = p["state"] as? [String: Any] ?? [:]
            pins.append(Pin(
                identity: identity,
                location: location,
                kind: p["kind"] as? String,
                version: state["version"] as? String,
                revision: state["revision"] as? String,
                branch: state["branch"] as? String
            ))
        }
        return ExtractPackageResolved(formatVersion: version, originHash: obj["originHash"] as? String, pins: pins)
    }
}

// MARK: - swift-syntax check (full build only)

#if canImport(SwiftParser) && canImport(SwiftParserDiagnostics) && !SACE_SWIFT_ZERO_DEP
enum ExtractSwiftSyntaxCheck {
    /// First parser diagnostic of `source` as a 1-based line + message, nil when it parses cleanly.
    static func firstError(_ source: String) -> (line: UInt32, message: String)? {
        let tree = SwiftParser.Parser.parse(source: source)
        guard tree.hasError else { return nil }
        let diagnostics = ParseDiagnosticsGenerator.diagnostics(for: tree)
        guard let first = diagnostics.first else { return (1, "syntax error") }
        let converter = SourceLocationConverter(fileName: "symbol.swift", tree: tree)
        let line = first.location(converter: converter).line
        return (UInt32(max(1, line)), first.message)
    }
}
#endif

// MARK: - Bytes

enum ExtractByte {
    static let lf = UInt8(ascii: "\n"), cr = UInt8(ascii: "\r"), space = UInt8(ascii: " "), tab = UInt8(ascii: "\t")
    static let slash = UInt8(ascii: "/"), star = UInt8(ascii: "*"), quote = UInt8(ascii: "\""), hash = UInt8(ascii: "#")
    static let backslash = UInt8(ascii: "\\"), backtick = UInt8(ascii: "`"), at = UInt8(ascii: "@"), dot = UInt8(ascii: ".")
    static let lparen = UInt8(ascii: "("), rparen = UInt8(ascii: ")"), lbrace = UInt8(ascii: "{"), rbrace = UInt8(ascii: "}")
    static let lbracket = UInt8(ascii: "["), rbracket = UInt8(ascii: "]"), comma = UInt8(ascii: ","), colon = UInt8(ascii: ":")
    static let semicolon = UInt8(ascii: ";"), dollar = UInt8(ascii: "$"), underscore = UInt8(ascii: "_"), bang = UInt8(ascii: "!")
    static let plus = UInt8(ascii: "+"), minus = UInt8(ascii: "-"), equals = UInt8(ascii: "="), lt = UInt8(ascii: "<"), gt = UInt8(ascii: ">")

    private static let opTable: [Bool] = {
        var t = [Bool](repeating: false, count: 256)
        for c in "/=-+!*%<>&|^~?".utf8 { t[Int(c)] = true }
        return t
    }()

    @inline(__always) static func isWS(_ c: UInt8) -> Bool {
        c == space || c == tab || c == lf || c == cr || c == 0x0B || c == 0x0C
    }
    @inline(__always) static func isDigit(_ c: UInt8) -> Bool { c >= 0x30 && c <= 0x39 }
    @inline(__always) static func isIdentStart(_ c: UInt8) -> Bool {
        (c >= 0x41 && c <= 0x5A) || (c >= 0x61 && c <= 0x7A) || c == underscore || c >= 0x80
    }
    @inline(__always) static func isIdentChar(_ c: UInt8) -> Bool { isIdentStart(c) || isDigit(c) || c == dollar }
    @inline(__always) static func isOpChar(_ c: UInt8) -> Bool { opTable[Int(c)] }
}

// MARK: - Lexer

struct ExtractToken {
    enum Kind: UInt8 { case ident, number, string, regex, op, punct, pound, at }
    var kind: Kind
    var start: Int
    var end: Int
    /// A line break (or a comment containing one) separates this token from the previous one.
    var newlineBefore: Bool
    /// Any whitespace or comment separates this token from the previous one.
    var spaceBefore: Bool
}

struct ExtractComment {
    var start: Int
    var end: Int
    var isDoc: Bool
}

/// Swift tokenizer over UTF-8 bytes: identifiers (incl. backticked), numbers, string literals
/// (multi-line, raw, nested interpolation) and regex literals as single tokens, operator runs,
/// punctuation, `#directives` and `@`. Comments are recorded separately.
struct ExtractLexer {
    let s: [UInt8]
    private(set) var tokens: [ExtractToken] = []
    private(set) var comments: [ExtractComment] = []
    private(set) var error: (offset: Int, message: String)?
    private var i = 0
    private var sawNewlineInComment = false

    init(_ bytes: [UInt8]) { s = bytes }

    private typealias B = ExtractByte

    mutating func run() {
        let n = s.count
        if n >= 3, s[0] == 0xEF, s[1] == 0xBB, s[2] == 0xBF { i = 3 }
        var newline = false
        var space = false
        if i + 1 < n, s[i] == B.hash, s[i + 1] == B.bang {
            let start = i
            while i < n, s[i] != B.lf { i += 1 }
            comments.append(ExtractComment(start: start, end: i, isDoc: false))
            space = true
        }
        while i < n, error == nil {
            let c = s[i]
            if c == B.lf { newline = true; space = true; i += 1; continue }
            if B.isWS(c) || c == 0 { space = true; i += 1; continue }
            if c == B.slash, i + 1 < n, s[i + 1] == B.slash || s[i + 1] == B.star {
                let start = i
                if s[i + 1] == B.slash {
                    while i < n, s[i] != B.lf { i += 1 }
                    let isDoc = start + 2 < n && s[start + 2] == B.slash && (start + 3 >= n || s[start + 3] != B.slash)
                    comments.append(ExtractComment(start: start, end: i, isDoc: isDoc))
                } else {
                    guard skipBlockComment() else { return }
                    let isDoc = start + 3 < i - 1 && s[start + 2] == B.star && s[start + 3] != B.star && s[start + 3] != B.slash
                    comments.append(ExtractComment(start: start, end: i, isDoc: isDoc))
                    if sawNewlineInComment { newline = true }
                }
                space = true
                continue
            }
            let start = i
            guard let kind = lexToken() else { return }
            tokens.append(ExtractToken(kind: kind, start: start, end: i, newlineBefore: newline, spaceBefore: space))
            newline = false
            space = false
        }
    }

    /// `i` at `/*`; nested comments. Sets `error` and returns false when unterminated.
    private mutating func skipBlockComment() -> Bool {
        let n = s.count
        let start = i
        i += 2
        var depth = 1
        sawNewlineInComment = false
        while i < n {
            if s[i] == B.slash, i + 1 < n, s[i + 1] == B.star {
                depth += 1
                i += 2
            } else if s[i] == B.star, i + 1 < n, s[i + 1] == B.slash {
                depth -= 1
                i += 2
                if depth == 0 { return true }
            } else {
                if s[i] == B.lf { sawNewlineInComment = true }
                i += 1
            }
        }
        error = (start, "unterminated block comment")
        return false
    }

    private func startsComment(_ j: Int) -> Bool {
        s[j] == B.slash && j + 1 < s.count && (s[j + 1] == B.slash || s[j + 1] == B.star)
    }

    private func hashesFollow(_ j: Int, _ count: Int) -> Bool {
        if count == 0 { return true }
        guard j + count <= s.count else { return false }
        for k in 0..<count where s[j + k] != B.hash { return false }
        return true
    }

    private mutating func lexToken() -> ExtractToken.Kind? {
        let n = s.count
        let c = s[i]
        if B.isIdentStart(c) || c == B.dollar {
            i += 1
            while i < n, B.isIdentChar(s[i]) { i += 1 }
            return .ident
        }
        if c == B.backtick {
            var j = i + 1
            while j < n, s[j] != B.backtick, s[j] != B.lf { j += 1 }
            if j < n, s[j] == B.backtick, j > i + 1 {
                i = j + 1
                return .ident
            }
            i += 1
            return .punct
        }
        if B.isDigit(c) {
            lexNumber()
            return .number
        }
        if c == B.quote { return lexString(hashes: 0) ? .string : nil }
        if c == B.hash {
            var j = i
            while j < n, s[j] == B.hash { j += 1 }
            let h = j - i
            if j < n, s[j] == B.quote {
                i = j
                return lexString(hashes: h) ? .string : nil
            }
            if j < n, s[j] == B.slash, let end = extendedRegexEnd(from: j + 1, hashes: h) {
                i = end
                return .regex
            }
            if h == 1, j < n, B.isIdentStart(s[j]) {
                i = j + 1
                while i < n, B.isIdentChar(s[i]) { i += 1 }
                return .pound
            }
            i += 1
            return .punct
        }
        if c == B.at {
            i += 1
            return .at
        }
        if c == B.dot {
            i += 1
            if i < n, s[i] == B.dot {
                while i < n, s[i] == B.dot || B.isOpChar(s[i]), !startsComment(i) { i += 1 }
                return .op
            }
            return .punct
        }
        if c == B.slash, regexAllowed(), let end = bareRegexEnd() {
            i = end
            return .regex
        }
        if B.isOpChar(c) {
            i += 1
            while i < n, B.isOpChar(s[i]), !startsComment(i) { i += 1 }
            return .op
        }
        i += 1
        return .punct
    }

    private mutating func lexNumber() {
        let n = s.count
        let start = i
        let isHex = s[i] == UInt8(ascii: "0") && i + 1 < n && (s[i + 1] == UInt8(ascii: "x") || s[i + 1] == UInt8(ascii: "X"))
        i += 1
        while i < n {
            let c = s[i]
            if B.isIdentChar(c), c != B.dollar { i += 1; continue }
            if c == B.dot, i + 1 < n, B.isDigit(s[i + 1]) || (isHex && B.isIdentStart(s[i + 1]) && s[i + 1] < 0x80) {
                i += 1
                continue
            }
            if c == B.plus || c == B.minus, i > start, i + 1 < n, B.isDigit(s[i + 1]) {
                let p = s[i - 1]
                let exp = isHex
                    ? (p == UInt8(ascii: "p") || p == UInt8(ascii: "P"))
                    : (p == UInt8(ascii: "e") || p == UInt8(ascii: "E"))
                if exp { i += 1; continue }
            }
            break
        }
    }

    /// `i` at the opening quote of a string with `hashes` raw delimiters (already consumed).
    private mutating func lexString(hashes h: Int) -> Bool {
        let n = s.count
        let open = i
        // `"""` opens a multi-line literal only when the rest of its line is blank
        // (`#"""#` is a one-character raw string, `#""""x""#` a single-line one).
        var multi = false
        if i + 2 < n, s[i + 1] == B.quote, s[i + 2] == B.quote {
            var j = i + 3
            while j < n, s[j] == B.space || s[j] == B.tab { j += 1 }
            multi = j >= n || s[j] == B.lf || s[j] == B.cr
        }
        i += multi ? 3 : 1
        while i < n {
            let c = s[i]
            if c == B.backslash {
                var j = i + 1
                var k = 0
                while k < h, j < n, s[j] == B.hash { j += 1; k += 1 }
                if k == h {
                    if j < n, s[j] == B.lparen {
                        i = j + 1
                        guard skipInterpolation() else { return false }
                        continue
                    }
                    i = j + 1
                    continue
                }
                i += 1
                continue
            }
            if c == B.quote {
                if multi {
                    if i + 2 < n, s[i + 1] == B.quote, s[i + 2] == B.quote, hashesFollow(i + 3, h) {
                        i += 3 + h
                        return true
                    }
                } else if hashesFollow(i + 1, h) {
                    i += 1 + h
                    return true
                }
                i += 1
                continue
            }
            if c == B.lf, !multi { break }
            i += 1
        }
        if error == nil { error = (open, "unterminated string literal") }
        return false
    }

    /// `i` just after `\(`; stops after the matching `)`.
    private mutating func skipInterpolation() -> Bool {
        let n = s.count
        let open = i
        var depth = 1
        while i < n {
            let c = s[i]
            if c == B.lparen {
                depth += 1
                i += 1
            } else if c == B.rparen {
                depth -= 1
                i += 1
                if depth == 0 { return true }
            } else if c == B.quote {
                guard lexString(hashes: 0) else { return false }
            } else if c == B.hash {
                var j = i
                while j < n, s[j] == B.hash { j += 1 }
                if j < n, s[j] == B.quote {
                    let h = j - i
                    i = j
                    guard lexString(hashes: h) else { return false }
                } else {
                    i = j
                }
            } else if c == B.slash, i + 1 < n, s[i + 1] == B.slash {
                while i < n, s[i] != B.lf { i += 1 }
            } else if c == B.slash, i + 1 < n, s[i + 1] == B.star {
                guard skipBlockComment() else { return false }
            } else {
                i += 1
            }
        }
        if error == nil { error = (open, "unterminated string interpolation") }
        return false
    }

    /// End offset of `#/ ... /#` (any number of `#`), `from` just after the opening `/`.
    private func extendedRegexEnd(from: Int, hashes h: Int) -> Int? {
        let n = s.count
        var k = from
        while k < n {
            if s[k] == B.backslash { k += 2; continue }
            if s[k] == B.slash, hashesFollow(k + 1, h) { return k + 1 + h }
            k += 1
        }
        return nil
    }

    /// A bare `/.../` regex literal can only start where an expression can.
    private func regexAllowed() -> Bool {
        guard let p = tokens.last else { return true }
        switch p.kind {
        case .op: return true
        case .punct:
            let ch = s[p.start]
            return ch == B.lparen || ch == B.lbracket || ch == B.lbrace || ch == B.comma || ch == B.colon || ch == B.semicolon
        case .ident:
            let word = String(decoding: s[p.start..<p.end], as: UTF8.self)
            return ["return", "case", "in", "where", "if", "guard", "while", "try", "await", "else", "throw", "is", "switch", "for"].contains(word)
        default:
            return false
        }
    }

    /// End offset of a single-line bare regex starting at `i`, nil when it is not one.
    private func bareRegexEnd() -> Int? {
        let n = s.count
        guard i + 1 < n else { return nil }
        let next = s[i + 1]
        if B.isWS(next) || next == B.slash || next == B.star || next == B.equals { return nil }
        var j = i + 1
        var inClass = false
        while j < n, s[j] != B.lf {
            let c = s[j]
            if c == B.backslash { j += 2; continue }
            if c == B.lbracket { inClass = true } else if c == B.rbracket { inClass = false } else if c == B.slash, !inClass {
                return s[j - 1] == B.space ? nil : j + 1
            }
            j += 1
        }
        return nil
    }
}

// MARK: - Parser

/// Declaration-level scanner over the token stream of one file (or one symbol body).
struct ExtractParser {
    let s: [UInt8]
    let toks: [ExtractToken]
    let comments: [ExtractComment]
    let match: [Int]
    private let lineStarts: [Int]
    private var xctestClasses = Set<String>()
    private(set) var importsXCTest = false
    private(set) var importsTesting = false

    private typealias B = ExtractByte

    static let modifierWords: Set<String> = [
        "public", "private", "fileprivate", "internal", "package", "open", "static", "class", "final",
        "override", "mutating", "nonmutating", "lazy", "weak", "unowned", "dynamic", "optional",
        "required", "convenience", "indirect", "prefix", "postfix", "infix", "nonisolated",
        "distributed", "consuming", "borrowing", "__consuming", "isolated",
    ]
    static let introducerWords: Set<String> = [
        "struct", "class", "actor", "enum", "protocol", "extension", "func", "init", "deinit",
        "subscript", "typealias", "associatedtype", "let", "var", "case", "macro", "operator",
        "precedencegroup", "import",
    ]
    private static let continuationWords: Set<String> = [
        "where", "throws", "rethrows", "async", "else", "catch", "as", "is",
    ]
    private static let accessorWords: Set<String> = [
        "get", "set", "willSet", "didSet", "_read", "_modify", "unsafeAddress", "unsafeMutableAddress", "init",
    ]

    init?(bytes: [UInt8], lexer: ExtractLexer) {
        s = bytes
        toks = lexer.tokens
        comments = lexer.comments
        var starts = [0]
        for (k, c) in bytes.enumerated() where c == B.lf { starts.append(k + 1) }
        lineStarts = starts
        var m = [Int](repeating: -1, count: lexer.tokens.count)
        var stack: [Int] = []
        for (k, t) in lexer.tokens.enumerated() where t.kind == .punct {
            let c = bytes[t.start]
            if c == B.lparen || c == B.lbracket || c == B.lbrace {
                stack.append(k)
            } else if c == B.rparen || c == B.rbracket || c == B.rbrace {
                guard let top = stack.popLast() else { return nil }
                let o = bytes[lexer.tokens[top].start]
                guard (o == B.lparen && c == B.rparen) || (o == B.lbracket && c == B.rbracket) || (o == B.lbrace && c == B.rbrace)
                else { return nil }
                m[top] = k
                m[k] = top
            }
        }
        guard stack.isEmpty else { return nil }
        match = m
    }

    /// First unbalanced bracket as a 1-based line + message (for `parse_symbol` errors).
    static func bracketIssue(bytes: [UInt8], tokens: [ExtractToken]) -> (line: Int, message: String) {
        var stack: [Int] = []
        func line(_ off: Int) -> Int { 1 + bytes[0..<min(off, bytes.count)].reduce(0) { $0 + ($1 == B.lf ? 1 : 0) } }
        for t in tokens where t.kind == .punct {
            let c = bytes[t.start]
            if c == B.lparen || c == B.lbracket || c == B.lbrace {
                stack.append(t.start)
            } else if c == B.rparen || c == B.rbracket || c == B.rbrace {
                guard let open = stack.popLast() else {
                    return (line(t.start), "unexpected `\(Character(Unicode.Scalar(c)))`")
                }
                let o = bytes[open]
                if !((o == B.lparen && c == B.rparen) || (o == B.lbracket && c == B.rbracket) || (o == B.lbrace && c == B.rbrace)) {
                    return (line(t.start), "mismatched `\(Character(Unicode.Scalar(c)))` (opened with `\(Character(Unicode.Scalar(o)))` on line \(line(open)))")
                }
            }
        }
        if let open = stack.last {
            return (line(open), "unclosed `\(Character(Unicode.Scalar(bytes[open])))`")
        }
        return (1, "unbalanced brackets")
    }

    // MARK: Entry points

    static func extractFile(path: String, source: String) -> ExtractedFile {
        let bytes = Array(source.utf8)
        var file = ExtractedFile(path: path)
        file.isTestFile = ExtractRepo.isTestPath(path)
        if ExtractRepo.isManifestPath(path) { file.manifest = ExtractPackageManifest.parse(source: source) }
        var lexer = ExtractLexer(bytes)
        lexer.run()
        if let e = lexer.error {
            return opaque(file, source, reason: "\(e.message) at byte \(e.offset)")
        }
        guard var parser = ExtractParser(bytes: bytes, lexer: lexer) else {
            let issue = bracketIssue(bytes: bytes, tokens: lexer.tokens)
            return opaque(file, source, reason: "line \(issue.line): \(issue.message)")
        }
        parser.prepareTests()
        file.importsXCTest = parser.importsXCTest
        file.importsTesting = parser.importsTesting
        guard let top = parser.topLevel() else {
            return opaque(file, source, reason: "layout does not round-trip")
        }
        file.header = top.header
        file.imports = top.imports
        file.decls = top.decls
        return file
    }

    private static func opaque(_ base: ExtractedFile, _ source: String, reason: String) -> ExtractedFile {
        var file = base
        file.opaqueReason = reason
        file.header = []
        file.imports = []
        var d = ExtractedDecl()
        d.kind = .file
        d.access = .internal
        d.body = source
        d.surface = ""
        d.rawRange = 0..<source.utf8.count
        d.endLine = 1 + source.utf8.reduce(0) { $0 + ($1 == ExtractByte.lf ? 1 : 0) }
        file.decls = source.isEmpty ? [] : [d]
        return file
    }

    enum SingleOutcome {
        case decl(ExtractedDecl)
        case issue(line: Int, message: String)
    }

    /// Exactly one declaration (`allowMany`: the first of several).
    static func parseSingle(_ body: String, allowMany: Bool = false) -> SingleOutcome {
        let bytes = Array(body.utf8)
        var lexer = ExtractLexer(bytes)
        lexer.run()
        if let e = lexer.error {
            let line = 1 + bytes[0..<min(e.offset, bytes.count)].reduce(0) { $0 + ($1 == B.lf ? 1 : 0) }
            return .issue(line: line, message: e.message)
        }
        guard var p = ExtractParser(bytes: bytes, lexer: lexer) else {
            let issue = bracketIssue(bytes: bytes, tokens: lexer.tokens)
            return .issue(line: issue.line, message: issue.message)
        }
        p.prepareTests()
        let items = p.scanScope(lo: 0, hi: p.toks.count, from: 0, to: bytes.count).filter { !$0.commentOnly }
        guard let first = items.first else {
            return .issue(line: 1, message: "expected one declaration, found none")
        }
        if items.count > 1, !allowMany {
            return .issue(
                line: p.line(of: p.toks[items[1].first].start),
                message: "expected exactly one declaration, found \(items.count)"
            )
        }
        let rs = p.lineStartRule(first.start, prevEnd: 0)
        var d = p.buildDecl(first, ExtractContext.top, rawStart: rs, rawEnd: p.trimBack(first.end, floor: rs))
        d.body = body
        return .decl(d)
    }

    // MARK: Tokens

    func line(of offset: Int) -> Int {
        var lo = 0, hi = lineStarts.count - 1
        while lo < hi {
            let mid = (lo + hi + 1) / 2
            if lineStarts[mid] <= offset { lo = mid } else { hi = mid - 1 }
        }
        return lo + 1
    }

    private func lineStart(of offset: Int) -> Int { lineStarts[line(of: offset) - 1] }

    func text(_ k: Int) -> String { String(decoding: s[toks[k].start..<toks[k].end], as: UTF8.self) }

    func str(_ a: Int, _ b: Int) -> String { a < b ? String(decoding: s[a..<b], as: UTF8.self) : "" }

    private func isWord(_ k: Int, _ word: String) -> Bool {
        guard k < toks.count, toks[k].kind == .ident else { return false }
        return s[toks[k].start..<toks[k].end].elementsEqual(word.utf8)
    }

    private func isPunct(_ k: Int, _ c: UInt8) -> Bool {
        k < toks.count && toks[k].kind == .punct && s[toks[k].start] == c
    }

    private func isOpenBracket(_ k: Int) -> Bool {
        guard toks[k].kind == .punct else { return false }
        let c = s[toks[k].start]
        return c == B.lparen || c == B.lbracket || c == B.lbrace
    }

    private func isOp(_ k: Int, _ op: String) -> Bool {
        k < toks.count && toks[k].kind == .op && s[toks[k].start..<toks[k].end].elementsEqual(op.utf8)
    }

    private func isDirective(_ k: Int) -> Bool {
        guard toks[k].kind == .pound else { return false }
        let w = text(k)
        return w == "#if" || w == "#elseif" || w == "#else" || w == "#endif"
    }

    /// Identifier text without backticks.
    private func name(_ k: Int) -> String {
        var t = text(k)
        if t.hasPrefix("`"), t.hasSuffix("`"), t.count >= 2 { t = String(t.dropFirst().dropLast()) }
        return t
    }

    /// Tokens `a..<b` joined, one space where the source had any whitespace or comment.
    func joined(_ a: Int, _ b: Int) -> String {
        var out = ""
        var k = a
        while k < b {
            if k > a, toks[k].spaceBefore { out += " " }
            out += text(k)
            k += 1
        }
        return out
    }

    /// Net `<` / `>` count of an operator token in a type position.
    private func angleDelta(_ k: Int) -> Int {
        guard toks[k].kind == .op else { return 0 }
        let bytes = s[toks[k].start..<toks[k].end]
        if bytes.contains(B.equals) || bytes.elementsEqual("->".utf8) { return 0 }
        var d = 0
        for c in bytes {
            if c == B.lt { d += 1 } else if c == B.gt { d -= 1 }
        }
        return d
    }

    /// `k` at an operator starting with `<`: index after the matching `>` (bounded by `limit`).
    private func skipAngles(_ k: Int, limit: Int) -> Int {
        var depth = 0
        var m = k
        while m < limit {
            if isOpenBracket(m), match[m] > m {
                m = match[m] + 1
                continue
            }
            depth += angleDelta(m)
            m += 1
            if depth <= 0 { return m }
        }
        return m
    }

    private func startsWithLT(_ k: Int) -> Bool {
        k < toks.count && toks[k].kind == .op && s[toks[k].start] == B.lt
    }

    /// Unquoted contents of a simple string-literal token.
    private func unquote(_ k: Int) -> String {
        var t = Substring(text(k))
        var h = 0
        while t.hasPrefix("#") { t = t.dropFirst(); h += 1 }
        if h > 0, t.hasSuffix(String(repeating: "#", count: h)) { t = t.dropLast(h) }
        if t.hasPrefix("\"\"\""), t.hasSuffix("\"\"\""), t.count >= 6 {
            t = t.dropFirst(3).dropLast(3)
        } else if t.hasPrefix("\""), t.hasSuffix("\""), t.count >= 2 {
            t = t.dropFirst().dropLast()
        }
        return String(t)
    }

    // MARK: Comments & spans

    /// Index of the first comment starting at or after `offset`.
    private func firstComment(atOrAfter offset: Int) -> Int {
        var lo = 0, hi = comments.count
        while lo < hi {
            let mid = (lo + hi) / 2
            if comments[mid].start < offset { lo = mid + 1 } else { hi = mid }
        }
        return lo
    }

    /// Extend `end` over comments that start on the same line (only spaces / tabs before them).
    func absorbTrailing(after end: Int, limit: Int) -> Int {
        var e = end
        var ci = firstComment(atOrAfter: e)
        while ci < comments.count, comments[ci].start < limit {
            let c = comments[ci]
            if s[e..<c.start].contains(where: { $0 == B.lf || $0 == B.cr }) { break }
            e = c.end
            ci += 1
        }
        return e
    }

    /// Start of the comment run directly above `tokStart` (no blank line in between), not
    /// reaching below `floor`.
    private func adjacentStart(before tokStart: Int, floor: Int) -> Int {
        var a = tokStart
        var ci = firstComment(atOrAfter: tokStart) - 1
        while ci >= 0 {
            let c = comments[ci]
            guard c.start >= floor, c.end <= a else { break }
            let between = s[c.end..<a]
            guard between.allSatisfy(B.isWS), between.reduce(0, { $0 + ($1 == B.lf ? 1 : 0) }) <= 1 else { break }
            a = c.start
            ci -= 1
        }
        return a
    }

    private func firstNonWS(from a: Int, to b: Int) -> Int {
        var k = a
        if k == 0, b >= 3, s.count >= 3, s[0] == 0xEF, s[1] == 0xBB, s[2] == 0xBF { k = 3 }
        while k < b, B.isWS(s[k]) { k += 1 }
        return k
    }

    func trimBack(_ end: Int, floor: Int) -> Int {
        var e = end
        while e > floor, B.isWS(s[e - 1]) { e -= 1 }
        return e
    }

    /// An item starts at the beginning of its line when only indentation precedes it there.
    func lineStartRule(_ start: Int, prevEnd: Int) -> Int {
        let ls = lineStart(of: start)
        if ls >= prevEnd, s[ls..<start].allSatisfy({ $0 == B.space || $0 == B.tab }) { return ls }
        return start
    }

    /// Whitespace gap `a..<b` as kept trailing text: "" when it equals `def`, nil when not whitespace.
    private func keptGap(_ a: Int, _ b: Int, default def: String) -> String? {
        guard a <= b, s[a..<b].allSatisfy(B.isWS) else { return nil }
        let g = str(a, b)
        return g == def ? "" : g
    }

    // MARK: Items

    struct RawItem {
        var first: Int
        var last: Int
        var intro: Int?
        /// A `#if` / `#elseif` / `#else` / `#endif` directive line.
        var isIfConfig = false
        var attributes: [ExtractedAttribute] = []
        var modifiers: [String] = []
        /// First depth-0 `{` after the introducer (type / function body, accessor block).
        var bodyOpen: Int?
        /// First depth-0 `=` after the introducer.
        var eq: Int?
        /// First non-whitespace byte (free-floating comments included).
        var start = 0
        /// Start of the comment run directly above the first token.
        var adjacent = 0
        /// End of the last token or of a same-line trailing comment.
        var end = 0
        /// Comments after the last item of a scope (`first` / `last` are -1).
        var commentOnly = false
    }

    /// Items of a scope: tokens `lo..<hi`, bytes `from..<to`. Items sharing a line are merged
    /// (siblings must be line-separated for the projection to restore their gaps); comments
    /// after the last item become a trailing comment-only item.
    func scanScope(lo: Int, hi: Int, from: Int, to: Int) -> [RawItem] {
        var items: [RawItem] = []
        var prevEnd = from
        var k = lo
        while k < hi {
            var it = scanItem(k, hi)
            while it.last + 1 < hi, !toks[it.last + 1].newlineBefore {
                it.last = scanItem(it.last + 1, hi).last
            }
            let firstStart = toks[it.first].start
            it.start = firstNonWS(from: prevEnd, to: firstStart)
            it.adjacent = adjacentStart(before: firstStart, floor: prevEnd)
            let limit = it.last + 1 < hi ? toks[it.last + 1].start : to
            it.end = absorbTrailing(after: toks[it.last].end, limit: limit)
            prevEnd = it.end
            k = it.last + 1
            items.append(it)
        }
        if !items.isEmpty {
            var ci = firstComment(atOrAfter: prevEnd)
            if ci < comments.count, comments[ci].start < to {
                var c = RawItem(first: -1, last: -1)
                c.commentOnly = true
                c.start = comments[ci].start
                c.adjacent = c.start
                c.end = comments[ci].end
                while ci < comments.count, comments[ci].start < to {
                    c.end = max(c.end, comments[ci].end)
                    ci += 1
                }
                items.append(c)
            }
        }
        return items
    }

    private func isModifier(_ j: Int, _ hi: Int) -> (text: String, next: Int)? {
        guard toks[j].kind == .ident else { return nil }
        let word = text(j)
        guard Self.modifierWords.contains(word) else { return nil }
        var nx = j + 1
        var full = word
        if nx + 2 < hi, isPunct(nx, B.lparen), !toks[nx].spaceBefore, match[nx] == nx + 2, toks[nx + 1].kind == .ident {
            full += "(" + text(nx + 1) + ")"
            nx += 3
        }
        guard nx < hi else { return nil }
        if toks[nx].kind == .at { return (full, nx) }
        guard toks[nx].kind == .ident else { return nil }
        let next = text(nx)
        guard Self.modifierWords.contains(next) || Self.introducerWords.contains(next) else { return nil }
        return (full, nx)
    }

    private func isIntroducer(_ j: Int, _ hi: Int) -> Bool {
        guard j < hi, toks[j].kind == .ident else { return false }
        let word = text(j)
        guard Self.introducerWords.contains(word) else { return false }
        if word == "actor" || word == "macro" { return j + 1 < hi && toks[j + 1].kind == .ident }
        return true
    }

    /// Does the token at `m` (first on its line) continue the item whose last token is `p`?
    private func continues(_ m: Int, prev p: Int, sawBrace: Bool, startsRepeat: Bool) -> Bool {
        let t = toks[m]
        let pt = toks[p]
        switch pt.kind {
        case .op:
            let w = text(p)
            if pt.spaceBefore || w == "=" || w == "->" { return true }
        case .punct:
            let c = s[pt.start]
            if c == B.comma || c == B.dot || c == B.colon { return true }
        case .at:
            return true
        case .ident:
            let w = text(p)
            if w == "where" || w == "as" || w == "is" || w == "try" || w == "await" { return true }
        default:
            break
        }
        switch t.kind {
        case .punct:
            let c = s[t.start]
            if c == B.dot || c == B.comma || c == B.colon { return true }
            if c == B.lbrace { return !sawBrace }
            return false
        case .op:
            let w = text(m)
            if w.hasPrefix(".") || w == "->" || w == "=" { return true }
            return m + 1 < toks.count && toks[m + 1].spaceBefore
        case .ident:
            let w = text(m)
            if Self.continuationWords.contains(w) { return true }
            return w == "while" && startsRepeat
        default:
            return false
        }
    }

    private func scanItem(_ k: Int, _ hi: Int) -> RawItem {
        var it = RawItem(first: k, last: k)
        // `#if cond` / `#elseif cond` / `#else` / `#endif`: one item per directive line, so the
        // declarations between them stay ordinary (splittable, test-tagged) siblings.
        if isDirective(k) {
            var m = k + 1
            while m < hi, !toks[m].newlineBefore {
                m = isOpenBracket(m) && match[m] > m ? match[m] + 1 : m + 1
            }
            it.last = min(m, hi) - 1
            it.isIfConfig = true
            return it
        }

        var j = k
        while j < hi {
            if toks[j].kind == .at {
                let attrStart = j
                var m = j + 1
                var nameText = ""
                if m < hi, toks[m].kind == .ident {
                    nameText = text(m)
                    m += 1
                    while m + 1 < hi, isPunct(m, B.dot), !toks[m].spaceBefore, toks[m + 1].kind == .ident {
                        nameText += "." + text(m + 1)
                        m += 2
                    }
                    if m < hi, startsWithLT(m), !toks[m].spaceBefore { m = skipAngles(m, limit: hi) }
                }
                var args: String? = nil
                var firstString: String? = nil
                if m < hi, isPunct(m, B.lparen), !toks[m].spaceBefore, match[m] > m {
                    let close = match[m]
                    args = str(toks[m].end, toks[close].start)
                    if m + 1 < close, toks[m + 1].kind == .string { firstString = unquote(m + 1) }
                    m = close + 1
                }
                it.attributes.append(ExtractedAttribute(
                    name: nameText, arguments: args, firstString: firstString, line: line(of: toks[attrStart].start)
                ))
                j = m
                continue
            }
            if let mod = isModifier(j, hi) {
                it.modifiers.append(mod.text)
                j = mod.next
                continue
            }
            break
        }
        if j >= hi {
            it.last = hi - 1
            return it
        }
        if j > k, isDirective(j) {
            // Attributes conditionally applied (`#if os(iOS)\n@MainActor\n#endif`).
            it.last = j - 1
            return it
        }
        if isIntroducer(j, hi) { it.intro = j }
        let startsRepeat = isWord(j, "repeat")
        let isVar = it.intro.map { isWord($0, "var") || isWord($0, "let") } ?? false
        // The token after `func` / `operator` is a name, possibly `<` or `>`: never a generic bracket.
        let operatorName = it.intro.flatMap { isWord($0, "func") || isWord($0, "operator") ? $0 + 1 : nil }
        let isTypeAlias = it.intro.map { isWord($0, "typealias") } ?? false
        var sawBrace = false
        var last = j
        var m = j
        var first = true
        var angle = 0
        while m < hi {
            let t = toks[m]
            if !first, t.newlineBefore, angle <= 0, last != it.intro,
               last == operatorName || !continues(m, prev: last, sawBrace: sawBrace, startsRepeat: startsRepeat) {
                // An operator name ending a line (`prefix operator +++`) is not a binary operator.
                if last != operatorName || !isOpenBracket(m) || s[t.start] != B.lparen { break }
            }
            first = false
            // Generic parameter / argument lists in a declaration header may span lines.
            if it.intro != nil, it.eq == nil || isTypeAlias, !sawBrace, m != operatorName, t.kind == .op {
                angle = max(0, angle + angleDelta(m))
            }
            if t.kind == .punct, s[t.start] == B.semicolon {
                last = m
                break
            }
            if isOpenBracket(m), match[m] > m {
                if s[t.start] == B.lbrace, it.intro != nil, it.bodyOpen == nil, !sawBrace, !(isVar && it.eq != nil) {
                    it.bodyOpen = m
                }
                if s[t.start] == B.lbrace { sawBrace = true }
                last = match[m]
                m = last + 1
                continue
            }
            if it.eq == nil, it.intro != nil, m > (it.intro ?? m), isOp(m, "=") { it.eq = m }
            last = m
            m += 1
        }
        it.last = last
        return it
    }

    // MARK: Declarations

    struct ExtractContext {
        var parentKind: ExtractDeclKind?
        var qualifier = ""
        var defaultAccess: ExtractAccess = .internal
        var caseAccess: ExtractAccess = .internal
        var cap: ExtractAccess = .open
        var isXCTestClass = false

        static let top = ExtractContext()
    }

    private static func access(_ word: String) -> ExtractAccess? {
        ExtractAccess(rawValue: word)
    }

    /// Mark XCTest classes (in-file subclass chains included) and test-framework imports.
    mutating func prepareTests() {
        var bases: [String: String] = [:]
        var k = 0
        while k < toks.count {
            if isWord(k, "import"), k + 1 < toks.count, toks[k + 1].kind == .ident {
                let module = text(k + 1)
                if module == "XCTest" { importsXCTest = true }
                if module == "Testing" { importsTesting = true }
            }
            if isWord(k, "class"), k + 1 < toks.count, toks[k + 1].kind == .ident {
                let nm = name(k + 1)
                if !Self.modifierWords.contains(nm), !Self.introducerWords.contains(nm) {
                    var m = k + 2
                    if startsWithLT(m) { m = skipAngles(m, limit: toks.count) }
                    if isPunct(m, B.colon) {
                        m += 1
                        var base = ""
                        while m < toks.count, toks[m].kind == .ident {
                            base = name(m)
                            if isPunct(m + 1, B.dot) { m += 2 } else { break }
                        }
                        if !base.isEmpty { bases[nm] = base }
                    }
                }
            }
            k += 1
        }
        func isXC(_ n: String, _ depth: Int) -> Bool {
            guard depth < 32, let base = bases[n] else { return false }
            if base == "XCTestCase" { return true }
            if importsXCTest, bases[base] == nil, base.hasSuffix("TestCase") || base.hasSuffix("Tests") { return true }
            return isXC(base, depth + 1)
        }
        xctestClasses = Set(bases.keys.filter { isXC($0, 0) })
    }

    private func isXCTestTypeName(_ typeName: String) -> Bool {
        let last = typeName.split(separator: ".").last.map(String.init) ?? typeName
        let bare = last.split(separator: "<").first.map(String.init) ?? last
        if xctestClasses.contains(bare) { return true }
        return importsXCTest && (bare.hasSuffix("Tests") || bare.hasSuffix("TestCase"))
    }

    private func docText(_ it: RawItem) -> String {
        let firstStart = toks[it.first].start
        var raws: [String] = []
        var ci = firstComment(atOrAfter: it.adjacent)
        while ci < comments.count, comments[ci].start < firstStart {
            if comments[ci].isDoc { raws.append(str(comments[ci].start, comments[ci].end)) }
            ci += 1
        }
        if raws.isEmpty, let intro = it.intro, intro > it.first {
            var cj = firstComment(atOrAfter: firstStart)
            while cj < comments.count, comments[cj].start < toks[intro].start {
                if comments[cj].isDoc { raws.append(str(comments[cj].start, comments[cj].end)) }
                cj += 1
            }
        }
        return ExtractDoc.clean(raws)
    }

    /// Parameter labels of the parenthesised list opened at `open` (`a:_:b:` order).
    private func labels(_ open: Int, subscriptStyle: Bool) -> [String] {
        let close = match[open]
        var out: [String] = []
        var idents: [String] = []
        var inLabel = true
        var inType = false
        var angle = 0
        var any = false
        func finish() {
            if idents.count >= 2 {
                out.append(idents[0])
            } else if idents.count == 1 {
                out.append(subscriptStyle ? "_" : idents[0])
            }
            idents = []
            inLabel = true
            inType = false
            angle = 0
        }
        var m = open + 1
        while m < close {
            any = true
            if isOpenBracket(m), match[m] > m {
                m = match[m] + 1
                continue
            }
            let t = toks[m]
            if inLabel {
                if t.kind == .punct, s[t.start] == B.colon {
                    inLabel = false
                    inType = true
                } else if t.kind == .punct, s[t.start] == B.comma {
                    finish()
                } else if t.kind == .ident {
                    idents.append(name(m))
                }
            } else {
                if inType { angle += angleDelta(m) }
                if isOp(m, "="), angle <= 0 {
                    inType = false
                } else if t.kind == .punct, s[t.start] == B.comma, !inType || angle <= 0 {
                    finish()
                }
            }
            m += 1
        }
        if any { finish() }
        return out
    }

    /// Bound names of a `let` / `var` (pattern per binding) or the elements of a `case`.
    private func boundNames(_ it: RawItem, from: Int, isCase: Bool) -> [String] {
        var names: [String] = []
        var expectName = true
        var region = 0 // 0 pattern, 1 after name, 2 type annotation, 3 initializer
        var angle = 0
        var m = from
        while m <= it.last {
            let t = toks[m]
            if isOpenBracket(m), match[m] > m {
                if s[t.start] == B.lbrace, region != 3 { break }
                if expectName, s[t.start] == B.lparen, !isCase {
                    for q in (m + 1)..<match[m] where toks[q].kind == .ident {
                        let n = name(q)
                        if n != "_", n != "let", n != "var" { names.append(n) }
                    }
                    expectName = false
                    region = 1
                }
                m = match[m] + 1
                continue
            }
            if expectName, t.kind == .ident {
                names.append(name(m))
                expectName = false
                region = 1
            } else if t.kind == .punct, s[t.start] == B.colon, region == 1 {
                region = 2
            } else if region == 2, angleDelta(m) != 0 {
                angle += angleDelta(m)
            } else if isOp(m, "="), angle <= 0 {
                region = 3
            } else if t.kind == .punct, s[t.start] == B.comma, region != 2 || angle <= 0 {
                expectName = true
                region = 0
                angle = 0
            }
            m += 1
        }
        return names
    }

    /// Inheritance entries + `where` clause after the name of a type / extension (`from` at `:`
    /// or `where`), bounded by `limit`.
    private func inheritanceClause(from: Int, limit: Int) -> (entries: [String], whereClause: String?) {
        var m = from
        var entries: [String] = []
        if isPunct(m, B.colon) {
            m += 1
            var entryStart = m
            var angle = 0
            while m < limit, !(isWord(m, "where") && angle <= 0) {
                if isOpenBracket(m), match[m] > m {
                    m = match[m] + 1
                    continue
                }
                angle += angleDelta(m)
                if isPunct(m, B.comma), angle <= 0 {
                    let e = joined(entryStart, m)
                    if !e.isEmpty { entries.append(e) }
                    entryStart = m + 1
                }
                m += 1
            }
            let e = joined(entryStart, m)
            if !e.isEmpty { entries.append(e) }
        }
        var whereClause: String? = nil
        if m < limit, isWord(m, "where") { whereClause = joined(m, limit) }
        return (entries, whereClause)
    }

    /// `{ get }` / `{ get set }` summary of the accessor block opened at `open` ("" for observers).
    private func accessorSummary(_ open: Int) -> String {
        let close = match[open]
        var explicit = false
        var settable = false
        var observers = false
        var m = open + 1
        var atStart = true
        while m < close {
            if isOpenBracket(m), match[m] > m {
                m = match[m] + 1
                atStart = false
                continue
            }
            if toks[m].kind == .ident {
                let w = text(m)
                if atStart, Self.accessorWords.contains(w) || w == "mutating" || w == "nonmutating" || w == "async" { explicit = true }
                if w == "set" || w == "_modify" || w == "unsafeMutableAddress" { settable = true }
                if w == "willSet" || w == "didSet" { observers = true }
            } else if toks[m].kind != .at {
                atStart = false
            }
            m += 1
        }
        if observers { return "" }
        if !explicit { return " { get }" }
        return settable ? " { get set }" : " { get }"
    }

    func buildDecl(_ it: RawItem, _ ctx: ExtractContext, rawStart: Int, rawEnd: Int) -> ExtractedDecl {
        var d = ExtractedDecl()
        d.qualifier = ctx.qualifier
        if it.commentOnly {
            d.kind = .statement
            d.sourceLine = line(of: it.start)
            d.endLine = line(of: max(rawStart, rawEnd - 1))
            d.rawRange = rawStart..<rawEnd
            d.body = str(rawStart, rawEnd)
            d.access = min(ctx.defaultAccess, ctx.cap)
            return d
        }
        d.attributes = it.attributes
        d.modifiers = it.modifiers
        d.sourceLine = line(of: toks[it.first].start)
        d.endLine = line(of: max(rawStart, rawEnd - 1))
        d.rawRange = rawStart..<rawEnd
        d.body = str(rawStart, rawEnd)
        d.doc = docText(it)
        for mod in it.modifiers {
            if mod.hasSuffix("(set)") {
                d.setterAccess = Self.access(String(mod.dropLast(5)))
            } else if let a = Self.access(mod) {
                d.explicitAccess = a
            }
        }
        d.isStatic = it.modifiers.contains("static") || it.modifiers.contains("class")
        let endTok = it.last + 1
        func qualify(_ local: String) -> String { ctx.qualifier.isEmpty ? local : ctx.qualifier + "." + local }
        func setAccess(_ kind: ExtractDeclKind) {
            let declared = d.explicitAccess ?? (kind == .enumCase ? ctx.caseAccess : ctx.defaultAccess)
            d.access = min(declared, ctx.cap)
        }

        if it.isIfConfig {
            d.kind = .ifConfig
            d.surface = joined(it.first, endTok)
            setAccess(.ifConfig)
            return d
        }
        guard let intro = it.intro else {
            d.kind = toks[it.first].kind == .pound ? .macroExpansion : .statement
            d.surface = joined(it.first, endTok)
            setAccess(d.kind)
            return d
        }
        let word = text(intro)
        switch word {
        case "struct", "class", "actor", "enum", "protocol", "extension":
            d.kind = [
                "struct": .structDecl, "class": .classDecl, "actor": .actorDecl, "enum": .enumDecl,
                "protocol": .protocolDecl, "extension": .extensionDecl,
            ][word] ?? .structDecl
            let limit = it.bodyOpen ?? endTok
            var m = intro + 1
            if d.kind == .extensionDecl {
                let typeStart = m
                var angle = 0
                while m < limit {
                    if isOpenBracket(m), match[m] > m {
                        m = match[m] + 1
                        continue
                    }
                    angle += angleDelta(m)
                    if angle <= 0, isPunct(m, B.colon) || isWord(m, "where") { break }
                    m += 1
                }
                let ext = joined(typeStart, m)
                d.extendedType = ext
                d.name = ext
            } else if m < limit {
                d.name = name(m)
                m += 1
                if startsWithLT(m) { m = skipAngles(m, limit: limit) }
            }
            let clause = inheritanceClause(from: m, limit: limit)
            d.inheritance = clause.entries
            d.whereClause = clause.whereClause
            if d.kind == .extensionDecl {
                var display = "extension " + (d.extendedType ?? "")
                if !d.inheritance.isEmpty { display += ": " + d.inheritance.joined(separator: ", ") }
                if let w = d.whereClause { display += " " + w }
                d.displayName = display
            } else {
                d.displayName = qualify(d.name)
            }
            d.surface = joined(it.first, limit)
            setAccess(d.kind)
            if let open = it.bodyOpen {
                splitMembers(&d, it, open: open, ctx: ctx, rawStart: rawStart, rawEnd: rawEnd)
            }

        case "func", "init", "subscript", "deinit":
            var m = intro + 1
            var base = word
            if word == "func", m < endTok {
                base = name(m)
                m += 1
            } else if word == "init", m < endTok, toks[m].kind == .op, !toks[m].spaceBefore,
                      isOp(m, "?") || isOp(m, "!") {
                m += 1
            }
            if startsWithLT(m) { m = skipAngles(m, limit: it.bodyOpen ?? endTok) }
            var full = base
            var paramsClose: Int? = nil
            // Operator functions take no argument labels: `static func + (lhs:rhs:)` is `+(_:_:)`.
            let isOperatorFunc = word == "func" && intro + 1 < endTok && toks[intro + 1].kind == .op
            if word != "deinit", m < endTok, isPunct(m, B.lparen), match[m] > m {
                let names = labels(m, subscriptStyle: word == "subscript" || isOperatorFunc)
                full = base + "(" + names.map { $0 + ":" }.joined() + ")"
                paramsClose = match[m]
            }
            d.name = base
            d.displayName = qualify(full)
            switch word {
            case "init": d.kind = .initializer
            case "deinit": d.kind = .deinitializer
            case "subscript": d.kind = .subscriptDecl
            default: d.kind = ctx.parentKind == nil ? .function : .method
            }
            if let open = it.bodyOpen {
                d.surface = joined(it.first, open) + (word == "subscript" ? accessorSummary(open) : "")
            } else {
                d.surface = joined(it.first, endTok)
            }
            setAccess(d.kind)
            if word == "func" {
                d.test = testInfo(d, it, ctx: ctx, base: base, full: full, paramsClose: paramsClose)
            }

        case "let", "var":
            d.kind = ctx.parentKind == nil ? .variable : .property
            d.names = boundNames(it, from: intro + 1, isCase: false)
            d.name = d.names.first ?? ""
            d.displayName = d.names.isEmpty ? "" : qualify(d.names.joined(separator: ","))
            d.surface = propertySurface(it, intro: intro)
            setAccess(d.kind)

        case "case":
            d.kind = ctx.parentKind == .enumDecl || ctx.parentKind == nil ? .enumCase : .statement
            d.names = boundNames(it, from: intro + 1, isCase: true)
            d.name = d.names.first ?? ""
            d.displayName = d.names.isEmpty ? "" : qualify(d.names.joined(separator: ","))
            d.surface = joined(it.first, endTok)
            setAccess(.enumCase)

        case "typealias", "associatedtype", "macro", "precedencegroup":
            d.kind = [
                "typealias": .typeAlias, "associatedtype": .associatedType, "macro": .macro,
                "precedencegroup": .precedenceGroup,
            ][word] ?? .typeAlias
            d.name = intro + 1 < endTok ? name(intro + 1) : ""
            d.displayName = d.name.isEmpty ? "" : qualify(d.name)
            // A typealias / precedencegroup is all contract; a macro's `= #externalMacro(...)` too.
            d.surface = joined(it.first, endTok)
            setAccess(d.kind)

        case "operator":
            d.kind = .operatorDecl
            let fixity = it.modifiers.first { $0 == "prefix" || $0 == "postfix" || $0 == "infix" } ?? "infix"
            d.name = intro + 1 < endTok ? text(intro + 1) : ""
            d.displayName = d.name.isEmpty ? "" : "\(fixity) operator \(d.name)"
            d.surface = joined(it.first, endTok)
            setAccess(d.kind)

        case "import":
            d.kind = .importDecl
            d.surface = joined(it.first, endTok)
            setAccess(d.kind)

        default:
            d.kind = .statement
            d.surface = joined(it.first, endTok)
            setAccess(d.kind)
        }
        return d
    }

    private func propertySurface(_ it: RawItem, intro: Int) -> String {
        let endTok = it.last + 1
        // An observer block after an initializer (`= 0 { didSet { } }`) ends the declaration.
        var observerOpen: Int? = nil
        if it.eq != nil, isPunct(it.last, B.rbrace) {
            let open = match[it.last]
            if open + 1 < it.last, toks[open + 1].kind == .ident, text(open + 1) == "willSet" || text(open + 1) == "didSet" {
                observerOpen = open
            }
        }
        var annotated = false
        var m = intro + 1
        let annotationLimit = it.eq ?? it.bodyOpen ?? endTok
        while m < annotationLimit {
            if isOpenBracket(m), match[m] > m {
                m = match[m] + 1
                continue
            }
            if isPunct(m, B.colon) {
                annotated = true
                break
            }
            m += 1
        }
        if let eq = it.eq {
            return annotated ? joined(it.first, eq) : joined(it.first, observerOpen ?? endTok)
        }
        if let open = it.bodyOpen {
            return joined(it.first, open) + accessorSummary(open)
        }
        return joined(it.first, endTok)
    }

    private func testInfo(_ d: ExtractedDecl, _ it: RawItem, ctx: ExtractContext, base: String, full: String, paramsClose: Int?) -> ExtractedTest? {
        var isAsync = false
        var isThrowing = false
        if let close = paramsClose {
            var m = close + 1
            let limit = it.bodyOpen ?? (it.last + 1)
            while m < limit, !isOp(m, "->") {
                if isWord(m, "async") { isAsync = true }
                if isWord(m, "throws") || isWord(m, "rethrows") { isThrowing = true }
                m += 1
            }
        }
        let suite = ctx.qualifier.isEmpty ? nil : ctx.qualifier
        if let attr = it.attributes.first(where: { $0.name == "Test" || $0.name == "Testing.Test" }) {
            return ExtractedTest(
                framework: .swiftTesting,
                suite: suite,
                function: base,
                fullName: full,
                label: attr.firstString,
                filter: suite.map { "\($0)/\(full)" } ?? full,
                isAsync: isAsync,
                isThrowing: isThrowing,
                isParameterized: attr.arguments?.contains("arguments:") ?? false
            )
        }
        if ctx.isXCTestClass, d.kind == .method, !d.isStatic, base.hasPrefix("test"), full == base + "()",
           let suite {
            return ExtractedTest(
                framework: .xctest,
                suite: suite,
                function: base,
                fullName: full,
                label: nil,
                filter: "\(suite)/\(base)",
                isAsync: isAsync,
                isThrowing: isThrowing,
                isParameterized: false
            )
        }
        return nil
    }

    /// Split a type body into child symbols when the shell + children recompose byte for byte.
    private func splitMembers(_ d: inout ExtractedDecl, _ it: RawItem, open: Int, ctx: ExtractContext, rawStart: Int, rawEnd: Int) {
        let close = match[open]
        guard close > open else { return }
        let closeStart = toks[close].start
        let headEnd = absorbTrailing(after: toks[open].end, limit: open + 1 < close ? toks[open + 1].start : closeStart)

        var child = ExtractContext()
        child.parentKind = d.kind
        let ownAccess = d.access
        let extensionDefault = d.explicitAccess.map { $0 == .private ? ExtractAccess.fileprivate : $0 }
        switch d.kind {
        case .extensionDecl:
            child.qualifier = d.extendedType ?? d.name
            child.defaultAccess = extensionDefault ?? .internal
            child.caseAccess = extensionDefault ?? .internal
            child.cap = extensionDefault ?? .open
            child.isXCTestClass = isXCTestTypeName(child.qualifier)
        case .protocolDecl:
            child.qualifier = d.displayName
            child.defaultAccess = ownAccess
            child.caseAccess = ownAccess
            child.cap = ownAccess
        default:
            child.qualifier = d.displayName
            child.defaultAccess = .internal
            child.caseAccess = ownAccess
            child.cap = ownAccess
            child.isXCTestClass = d.kind == .classDecl && xctestClasses.contains(d.name)
        }
        splitBody(&d, lo: open + 1, hi: close, headEnd: headEnd, closeStart: closeStart, child: child, rawStart: rawStart, rawEnd: rawEnd)
    }

    /// Children of the body `lo..<hi` (bytes `headEnd..<closeStart`, `closeStart` at the final
    /// `}`). `d` becomes a shell + children only when `SwiftProjection.project` renders them back
    /// to the declaration byte for byte; when it cannot infer the member indentation from a bare
    /// shell, the first member stays in the shell and the rest are split out.
    private func splitBody(_ d: inout ExtractedDecl, lo: Int, hi: Int, headEnd: Int, closeStart: Int, child: ExtractContext, rawStart: Int, rawEnd: Int) {
        let kids = scanScope(lo: lo, hi: hi, from: headEnd, to: closeStart)
        guard !kids.isEmpty else { return }
        var spans: [(start: Int, end: Int)] = []
        var prev = headEnd
        for kid in kids {
            let rs = lineStartRule(kid.start, prevEnd: prev)
            // Every member must start its own line (the projection splices whole lines).
            guard rs == lineStart(of: kid.start), rs >= prev else { return }
            let re = trimBack(kid.end, floor: rs)
            spans.append((rs, re))
            prev = re
        }
        let closeLine = lineStart(of: closeStart)
        guard closeLine >= prev, s[closeLine..<closeStart].allSatisfy({ $0 == B.space || $0 == B.tab }) else { return }
        let expected = ExtractProjectionCheck.normalized(str(rawStart, rawEnd))

        var built: [ExtractedDecl?] = Array(repeating: nil, count: kids.count)
        for keep in 0..<min(2, kids.count) {
            let shell = str(rawStart, spans[keep].start) + str(closeLine, rawEnd)
            let indent = SwiftProjection.memberIndent(forShell: shell)
            var children: [ExtractedDecl] = []
            var ok = true
            for idx in keep..<kids.count {
                let next = idx + 1 < kids.count ? spans[idx + 1].start : closeLine
                let raw = str(spans[idx].start, spans[idx].end)
                let def = idx + 1 < kids.count
                    ? SwiftProjection.separator(after: raw, before: str(spans[idx + 1].start, spans[idx + 1].end))
                    : "\n"
                guard let gap = keptGap(spans[idx].end, next, default: def), gap.isEmpty || gap.utf8.last == B.lf else {
                    ok = false
                    break
                }
                if built[idx] == nil {
                    built[idx] = buildDecl(kids[idx], child, rawStart: spans[idx].start, rawEnd: spans[idx].end)
                }
                guard var c = built[idx], let body = SwiftProjection.dedentMember(c.body + gap, indent: indent) else {
                    ok = false
                    break
                }
                c.body = body
                children.append(c)
            }
            guard ok, !children.isEmpty else { continue }
            var candidate = d
            candidate.body = shell
            candidate.children = children
            if ExtractProjectionCheck.render([candidate]) == expected {
                d = candidate
                return
            }
        }
    }

    // MARK: Top level

    private func importDecl(_ it: RawItem, inHeader: Bool, conditional: Bool) -> ExtractedImport? {
        guard let intro = it.intro, isWord(intro, "import") else { return nil }
        var m = intro + 1
        var kind: String? = nil
        if m <= it.last, toks[m].kind == .ident,
           ["struct", "class", "enum", "protocol", "typealias", "func", "let", "var", "actor", "macro"].contains(text(m)),
           m + 1 <= it.last, toks[m + 1].kind == .ident || toks[m + 1].kind == .op {
            kind = text(m)
            m += 1
        }
        var path: [String] = []
        while m <= it.last {
            if toks[m].kind == .ident || toks[m].kind == .op {
                path.append(toks[m].kind == .ident ? name(m) : text(m))
            } else if !isPunct(m, B.dot) {
                break
            }
            m += 1
        }
        guard let module = path.first else { return nil }
        let access = it.modifiers.compactMap { Self.access($0) }.first
        return ExtractedImport(
            module: module,
            path: path,
            importKind: kind,
            attributes: it.attributes.map(\.name),
            access: access,
            text: joined(it.first, it.last + 1),
            line: line(of: toks[it.first].start),
            inHeader: inHeader,
            isConditional: conditional
        )
    }

    /// Header groups at the start of `items`: single `import` items and import-only
    /// `#if ... #endif` runs (directives + imports), as inclusive item index ranges.
    private func headerGroups(_ items: [RawItem]) -> [(first: Int, last: Int, imports: [ExtractedImport])] {
        var groups: [(first: Int, last: Int, imports: [ExtractedImport])] = []
        var i = 0
        scan: while i < items.count {
            if let imp = importDecl(items[i], inHeader: true, conditional: false) {
                groups.append((i, i, [imp]))
                i += 1
                continue
            }
            guard items[i].isIfConfig, text(items[i].first) == "#if" else { break }
            var depth = 0
            var imps: [ExtractedImport] = []
            var j = i
            while j < items.count {
                let it = items[j]
                if it.isIfConfig {
                    let w = text(it.first)
                    if w == "#if" { depth += 1 } else if w == "#endif" {
                        depth -= 1
                        if depth == 0 { break }
                    }
                } else if let imp = importDecl(it, inHeader: true, conditional: true) {
                    imps.append(imp)
                } else {
                    break scan
                }
                j += 1
            }
            guard j < items.count, !imps.isEmpty else { break }
            groups.append((i, j, imps))
            i = j + 1
        }
        return groups
    }

    func topLevel() -> (header: [String], imports: [ExtractedImport], decls: [ExtractedDecl])? {
        let items = scanScope(lo: 0, hi: toks.count, from: 0, to: s.count)
        let groups = headerGroups(items)
        let firstMember = groups.last.map { $0.last + 1 } ?? 0

        struct Segment {
            var start: Int
            var end: Int
            var isHeader: Bool
            /// Member item index, or header group index.
            var index: Int?
        }
        var segs: [Segment] = []
        var prev = 0
        // No declarations: a comment-only or whitespace-only file is one header item.
        if items.isEmpty, !s.isEmpty {
            segs.append(Segment(start: 0, end: trimBack(s.count, floor: 0), isHeader: true, index: nil))
        }
        func place(_ first: RawItem, endItem: RawItem, isHeader: Bool, index: Int) {
            var start = first.start
            if isHeader, first.adjacent > first.start {
                // Free-floating comments (license, shebang) before a header item: their own item.
                let ffEnd = trimBack(first.adjacent, floor: first.start)
                let rs = segs.isEmpty ? 0 : lineStartRule(first.start, prevEnd: prev)
                segs.append(Segment(start: rs, end: ffEnd, isHeader: true, index: nil))
                prev = ffEnd
                start = first.adjacent
            }
            let rs = segs.isEmpty ? 0 : lineStartRule(start, prevEnd: prev)
            let re = trimBack(endItem.end, floor: rs)
            segs.append(Segment(start: rs, end: re, isHeader: isHeader, index: index))
            prev = re
        }
        for (g, group) in groups.enumerated() {
            place(items[group.first], endItem: items[group.last], isHeader: true, index: g)
        }
        for idx in firstMember..<items.count {
            place(items[idx], endItem: items[idx], isHeader: false, index: idx)
        }

        var header: [String] = []
        var imports: [ExtractedImport] = []
        var decls: [ExtractedDecl] = []
        var depth = 0
        for (j, seg) in segs.enumerated() {
            let next = j + 1 < segs.count ? segs[j + 1].start : s.count
            // `SwiftProjection.project` separators: "\n" between header items, "\n\n" after the
            // header, `separator(after:before:)` between members, a final "\n".
            let def: String
            if j + 1 == segs.count {
                def = "\n"
            } else if seg.isHeader {
                def = segs[j + 1].isHeader ? "\n" : "\n\n"
            } else {
                def = SwiftProjection.separator(after: str(seg.start, seg.end), before: str(segs[j + 1].start, segs[j + 1].end))
            }
            guard let gap = keptGap(seg.end, next, default: def),
                  gap.isEmpty || gap.utf8.last == B.lf || j + 1 == segs.count
            else { return nil }
            if seg.isHeader {
                header.append(str(seg.start, seg.end) + gap)
                if let g = seg.index { imports += groups[g].imports }
            } else if let idx = seg.index {
                let it = items[idx]
                var d = buildDecl(it, .top, rawStart: seg.start, rawEnd: seg.end)
                d.body += gap
                if it.isIfConfig {
                    let w = text(it.first)
                    if w == "#if" { depth += 1 } else if w == "#endif" { depth = max(0, depth - 1) }
                } else if d.kind == .importDecl, let imp = importDecl(it, inHeader: false, conditional: depth > 0) {
                    imports.append(imp)
                }
                decls.append(d)
            }
        }
        guard ExtractProjectionCheck.render(header: header, decls) == ExtractProjectionCheck.normalized(str(0, s.count))
        else { return nil }
        return (header, imports, decls)
    }

    // MARK: Manifest

    /// Labelled arguments of the call whose `(` is at `open`: (label, first token, end token).
    private func callArgs(_ open: Int) -> [(label: String?, lo: Int, hi: Int)] {
        let close = match[open]
        var out: [(String?, Int, Int)] = []
        var start = open + 1
        var m = open + 1
        func flush(_ end: Int) {
            guard start < end else { return }
            if toks[start].kind == .ident, isPunct(start + 1, B.colon), start + 1 < end {
                out.append((text(start), start + 2, end))
            } else {
                out.append((nil, start, end))
            }
        }
        while m < close {
            if isOpenBracket(m), match[m] > m {
                m = match[m] + 1
                continue
            }
            if isPunct(m, B.comma) {
                flush(m)
                start = m + 1
            }
            m += 1
        }
        flush(close)
        return out
    }

    private func stringArg(_ args: [(label: String?, lo: Int, hi: Int)], _ label: String) -> String? {
        guard let a = args.first(where: { $0.label == label }), a.hi == a.lo + 1, toks[a.lo].kind == .string else { return nil }
        return unquote(a.lo)
    }

    /// String literals directly inside the `[...]` argument `label`.
    private func stringList(_ args: [(label: String?, lo: Int, hi: Int)], _ label: String) -> [String] {
        guard let a = args.first(where: { $0.label == label }), isPunct(a.lo, B.lbracket), match[a.lo] > a.lo else { return [] }
        var out: [String] = []
        for m in (a.lo + 1)..<match[a.lo] where toks[m].kind == .string { out.append(unquote(m)) }
        return out
    }

    private func targetDependencies(_ args: [(label: String?, lo: Int, hi: Int)]) -> [ExtractPackageManifest.TargetDependency] {
        guard let a = args.first(where: { $0.label == "dependencies" }), isPunct(a.lo, B.lbracket), match[a.lo] > a.lo else { return [] }
        var out: [ExtractPackageManifest.TargetDependency] = []
        var m = a.lo + 1
        let end = match[a.lo]
        while m < end {
            if toks[m].kind == .string {
                out.append(.init(kind: "byName", name: unquote(m), package: nil))
            } else if isPunct(m, B.dot), m + 2 < end, toks[m + 1].kind == .ident, isPunct(m + 2, B.lparen), match[m + 2] > m + 2 {
                let kind = text(m + 1)
                let inner = callArgs(m + 2)
                if let n = stringArg(inner, "name") {
                    out.append(.init(kind: kind == "product" ? "product" : (kind == "target" ? "target" : "byName"), name: n, package: stringArg(inner, "package")))
                }
                m = match[m + 2] + 1
                continue
            }
            if isOpenBracket(m), match[m] > m { m = match[m] + 1 } else { m += 1 }
        }
        return out
    }

    func fillManifest(_ manifest: inout ExtractPackageManifest) {
        let targetKinds: Set<String> = ["target", "executableTarget", "testTarget", "macro", "systemLibrary", "binaryTarget"]
        var m = 0
        while m < toks.count {
            if isWord(m, "Package"), isPunct(m + 1, B.lparen), !toks[m + 1].spaceBefore, match[m + 1] > m + 1, manifest.name == nil {
                manifest.name = stringArg(callArgs(m + 1), "name")
            }
            if isPunct(m, B.dot), m + 2 < toks.count, toks[m + 1].kind == .ident, isPunct(m + 2, B.lparen), match[m + 2] > m + 2 {
                let kind = text(m + 1)
                let args = callArgs(m + 2)
                var consumed = true
                if kind == "library" || kind == "executable" || (kind == "plugin" && args.contains { $0.label == "targets" }) {
                    if let n = stringArg(args, "name") {
                        manifest.products.append(.init(kind: kind, name: n, targets: stringList(args, "targets")))
                    }
                } else if targetKinds.contains(kind) || (kind == "plugin" && args.contains { $0.label == "capability" }) {
                    if let n = stringArg(args, "name") {
                        manifest.targets.append(.init(kind: kind, name: n, path: stringArg(args, "path"), dependencies: targetDependencies(args)))
                    }
                } else if kind == "package" {
                    var dep: ExtractPackageManifest.Dependency? = nil
                    for label in ["url", "path", "id"] {
                        if let loc = stringArg(args, label) {
                            let req = args.filter { $0.label != label && $0.label != "name" }
                                .map { a in (a.label.map { $0 + ": " } ?? "") + joined(a.lo, a.hi) }
                                .joined(separator: ", ")
                            dep = .init(kind: label, location: loc, name: stringArg(args, "name"), requirement: req)
                            break
                        }
                    }
                    if let dep { manifest.dependencies.append(dep) }
                } else {
                    consumed = false
                }
                if consumed {
                    m = match[m + 2] + 1
                    continue
                }
            }
            m += 1
        }
    }
}

// MARK: - Doc comments

enum ExtractDoc {
    /// `///` lines and `/** */` blocks -> markdown text (markers and one leading space removed).
    static func clean(_ raws: [String]) -> String {
        var lines: [String] = []
        for raw in raws {
            if raw.hasPrefix("///") {
                var t = Substring(raw.dropFirst(3))
                if t.hasPrefix(" ") { t = t.dropFirst() }
                while t.hasSuffix("\r") { t = t.dropLast() }
                lines.append(String(t))
            } else if raw.hasPrefix("/**") {
                var inner = Substring(raw.dropFirst(3))
                if inner.hasSuffix("*/") { inner = inner.dropLast(2) }
                var block: [String] = []
                // `"\r\n"` is a single `Character`: split on both line endings.
                for var l in inner.split(omittingEmptySubsequences: false, whereSeparator: { $0 == "\n" || $0 == "\r\n" }) {
                    while l.hasSuffix("\r") { l = l.dropLast() }
                    var t = l.drop(while: { $0 == " " || $0 == "\t" })
                    if t.hasPrefix("*") {
                        t = t.dropFirst()
                        if t.hasPrefix(" ") { t = t.dropFirst() }
                    } else {
                        t = l
                    }
                    block.append(String(t))
                }
                while let f = block.first, f.trimmingCharacters(in: .whitespaces).isEmpty { block.removeFirst() }
                while let l = block.last, l.trimmingCharacters(in: .whitespaces).isEmpty { block.removeLast() }
                lines += block
            }
        }
        while let f = lines.first, f.trimmingCharacters(in: .whitespaces).isEmpty { lines.removeFirst() }
        while let l = lines.last, l.trimmingCharacters(in: .whitespaces).isEmpty { lines.removeLast() }
        return lines.joined(separator: "\n")
    }
}
