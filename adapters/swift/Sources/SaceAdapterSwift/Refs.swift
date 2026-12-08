// Reference resolution and exact reverse impact for the SACE Swift adapter (Issue #11).
//
// `Refs` implements `RefsService` (see `Protocol.swift`):
//   * `analyze_symbol`: re-extract one symbol's typed `refs` against the overlay snapshot, plus its
//     contract (delegated to `Contracts`).
//   * `impacted`: every live symbol whose validity can depend on the target's public face.
//
// The resolver is `SwiftRefGraph`: a module-aware symbol index over a whole `Snapshot` and a
// token walker over one body. Both use a dependency-free Swift lexer (comments, nested block
// comments, raw / multi-line strings and string interpolation handled exactly), so this file
// builds identically with and without swift-syntax (`SACE_SWIFT_ZERO_DEP`).
//
// Name resolution follows Swift's lookup rules:
//   * Module-wide implicit visibility: every non-`private`/`fileprivate` declaration is visible in
//     every sibling `.swift` file of the same SwiftPM target, without imports. Targets come from
//     `Package.swift` manifests (custom `path:` honoured; read from the snapshot's `Package.swift`
//     containers or from disk via `Layout.discover`) and fall back to the SwiftPM conventions
//     `<pkg>/Sources/<Target>/...`, `<pkg>/Tests/<Target>/...`, `<pkg>/Plugins/<Target>/...`.
//   * Cross-target visibility through `import X` (`public` / `open`; `package` within the same
//     package; `internal` too under `@testable import X`).
//   * Unqualified names: members of the enclosing types first (implicit `self`, through every
//     extension, superclass, protocol and protocol extension), then the module's top level, then
//     imported modules. Parameters and generic parameters shadow everything.
//   * Member access: `self.` / `Self.` / `super.` / `TypeName.` / `Module.` receivers resolve
//     exactly; any other receiver (a value whose type needs inference, or an implicit `.member`)
//     resolves to every visible member of that name: a sound over-approximation, never a dropped
//     edge.
//
// Edge kinds:
//   * `Implements`: type / extension inheritance-clause entry naming a protocol
//     (`struct Foo: Codable, MyProto`, `extension MyType: MyProto`).
//   * `Extends`: superclass, or a protocol refining another protocol.
//   * `ChildOf`: the symbol's structural parent (`parent_id`), and `extension T` -> `T`.
//   * `Calls`: functions, initializers (`Foo(...)` calls the type and its `init`s), subscripts,
//     macros (`#stringify(...)`, attached `@MyMacro`), property-wrapper / result-builder types
//     used as attributes (their `init`s and `build*` methods).
//   * `TypeRef`: a type named anywhere else (annotations, generic arguments, attributes).
//   * `References`: properties, enum cases, constants, the implicit `wrappedValue` /
//     `projectedValue` of a property wrapper.
//   * `Unresolved`: a type-like name (or attribute / macro) that is neither a project declaration
//     nor a known standard-library name, emitted only for files whose imports are all standard
//     library / test framework / project modules (an unknown third-party import makes every
//     unknown name legitimately external, so nothing is flagged there).
//
// Known approximations (all over-approximate, i.e. extra edges, never missing ones): local
// `let`/`var` bindings do not shadow project declarations; custom operator uses are not linked
// to their `func` (the operator `func` itself is still indexed and resolved).

import Foundation

// MARK: - Service

struct Refs: RefsService {
    init() {}

    func analyzeSymbol(snapshot: Snapshot, symbolId: SymbolId) throws -> SymbolAnalysis {
        guard let symbol = snapshot.symbols[symbolId] else {
            throw AdapterError.symbolNotFound(symbolId)
        }
        let graph = SwiftRefGraph(snapshot: snapshot)
        let refs = graph.edges(for: symbolId)
        let contract = try Contracts().contract(forBody: symbol.body)
        // Doc comments live inside Swift bodies (`///`), and `Extract` owns the doc rule:
        // `nil` keeps the stored doc rather than risk a rule mismatch.
        return SymbolAnalysis(refs: refs, contract: contract, doc: nil)
    }

    func impacted(snapshot: Snapshot, target: SymbolId) throws -> [SymbolId] {
        SwiftRefGraph(snapshot: snapshot).impacted(by: target)
    }

    func computeDerivedWrites(
        snapshot: Snapshot,
        writes: [SymbolId: SymbolVersion]
    ) throws -> [SymbolId: SymbolVersion] {
        // Swift has no cross-symbol inferred contracts: an inferred `var x = expr` type is part of
        // the symbol's own contract, and callers depend on it through ordinary edges.
        [:]
    }
}

// MARK: - Graph

/// Module-aware symbol index over one snapshot plus the per-body reference resolver.
///
/// Build once per snapshot (`init(snapshot:layout:)`), then call `edges(for:)` per symbol,
/// `refsBySymbol()` for a whole import, or `impacted(by:)`.
final class SwiftRefGraph {
    let snapshot: Snapshot
    let layout: Layout

    /// Live Swift symbols (excluding `import` declarations), keyed by id.
    private(set) var entries: [SymbolId: Entry] = [:]
    private(set) var projectModuleNames: Set<String> = []

    private var importsByContainer: [ContainerId: [Import]] = [:]
    private var effectiveAccess: [SymbolId: Access] = [:]
    private var ownerOf: [SymbolId: String] = [:]
    private var topLevel: [String: [String: [SymbolId]]] = [:]
    private var membersByOwner: [String: [String: [SymbolId]]] = [:]
    private var membersByName: [String: [SymbolId]] = [:]
    private var typesByName: [String: [SymbolId]] = [:]
    private var extensionsOf: [String: [SymbolId]] = [:]
    private var supertypes: [String: Set<String>] = [:]
    private var subtypes: [String: Set<String>] = [:]
    private var aliasOf: [String: Set<String>] = [:]
    private var moduleKeysByName: [String: Set<String>] = [:]

    // Reverse indexes for `impacted`, built on first use.
    private var reverseBuilt = false
    private var incoming: [SymbolId: Set<SymbolId>] = [:]
    private var children: [SymbolId: Set<SymbolId>] = [:]
    private var unresolvedByName: [String: Set<SymbolId>] = [:]

    struct Entry {
        let symbol: SymbolVersion
        let decl: Decl
        let path: String
        let module: Layout.Module
        var id: SymbolId { symbol.symbolId }
    }

    init(snapshot: Snapshot, layout: Layout? = nil) {
        self.snapshot = snapshot
        self.layout = layout ?? Layout(snapshot: snapshot)

        for (cid, ctr) in snapshot.containers {
            importsByContainer[cid] = Self.parseImports(ctr.externalImports)
        }
        for sv in snapshot.symbols.values where sv.alive && isSwift(sv) {
            let entry = makeEntry(sv)
            if entry.decl.keyword == "import" {
                importsByContainer[sv.containerId, default: []] += Self.parseImports([sv.body])
                continue
            }
            entries[sv.symbolId] = entry
        }
        for target in self.layout.targets {
            moduleKeysByName[target.moduleName, default: []].insert(target.key)
        }
        for id in entries.keys.sorted(by: utf8Less) {
            guard let e = entries[id] else { continue }
            if let name = e.module.name {
                moduleKeysByName[name, default: []].insert(e.module.key)
            }
            index(e)
        }
        projectModuleNames = Set(moduleKeysByName.keys)
    }

    private func isSwift(_ sv: SymbolVersion) -> Bool {
        if sv.language == SaceSwift.language { return true }
        return (snapshot.containers[sv.containerId]?.pathMeta ?? "").hasSuffix(".swift")
    }

    private func makeEntry(_ sv: SymbolVersion) -> Entry {
        let path = snapshot.containers[sv.containerId]?.pathMeta ?? sv.containerId
        return Entry(
            symbol: sv,
            decl: Decl.parse(body: sv.body, storedKind: sv.kind, displayName: sv.displayName),
            path: path,
            module: layout.module(forPath: path)
        )
    }

    private func index(_ e: Entry) {
        let kw = e.decl.keyword
        let name = e.decl.name
        effectiveAccess[e.id] = computeAccess(e)
        if kw == "extension" {
            guard !name.isEmpty else { return }
            extensionsOf[name, default: []].append(e.id)
            addSupertypes(of: name, e.decl.inherited)
            return
        }
        guard !name.isEmpty else { return }
        if let owner = ownerName(of: e) {
            ownerOf[e.id] = owner
            membersByOwner[owner, default: [:]][name, default: []].append(e.id)
            membersByName[name, default: []].append(e.id)
        } else if isTopLevel(e) {
            topLevel[e.module.key, default: [:]][name, default: []].append(e.id)
        }
        if Self.typeKeywords.contains(kw) {
            typesByName[name, default: []].append(e.id)
            if kw != "typealias" && kw != "associatedtype" {
                addSupertypes(of: name, e.decl.inherited)
            }
        }
        if kw == "typealias", let target = e.decl.aliasOf {
            aliasOf[name, default: []].insert(target)
        }
    }

    private func addSupertypes(of name: String, _ inherited: [String]) {
        for s in inherited where s != name {
            supertypes[name, default: []].insert(s)
            subtypes[s, default: []].insert(name)
        }
    }

    private func isTopLevel(_ e: Entry) -> Bool {
        guard let pid = e.symbol.parentId else { return true }
        return entries[pid] == nil && snapshot.symbols[pid]?.alive != true
    }

    /// Simple name of the type `e` is a member of (the extended type for extension members), or
    /// nil for top-level and function-local declarations.
    func ownerName(of e: Entry) -> String? {
        guard let pid = e.symbol.parentId, let p = entries[pid] else { return nil }
        let kw = p.decl.keyword
        if kw == "extension" || Self.nominalKeywords.contains(kw) {
            return p.decl.name.isEmpty ? nil : p.decl.name
        }
        return nil
    }

    private func computeAccess(_ e: Entry) -> Access {
        if let explicit = e.decl.access { return explicit }
        if let pid = e.symbol.parentId, let p = entries[pid] {
            // `public extension Foo { func a() }` makes `a` public; protocol requirements share
            // the protocol's access.
            if p.decl.keyword == "extension" || p.decl.keyword == "protocol",
               let inherited = p.decl.access {
                return inherited
            }
        }
        return Access(word: e.symbol.visibility.lowercased()) ?? .internal
    }

    func access(of id: SymbolId) -> Access {
        effectiveAccess[id] ?? .internal
    }

    func imports(of e: Entry) -> [Import] {
        importsByContainer[e.symbol.containerId] ?? []
    }

    // MARK: Visibility and lookup

    /// Whether declaration `id` is visible from code in `me` (whose file imports `imports`).
    func visible(_ id: SymbolId, from me: Entry, imports: [Import]) -> Bool {
        guard let t = entries[id] else { return false }
        if t.symbol.containerId == me.symbol.containerId { return true }
        let acc = access(of: id)
        if acc <= .fileprivate { return false }
        if t.module.key == me.module.key { return true }
        guard let moduleName = t.module.name,
              let imp = imports.first(where: { $0.module == moduleName }) else { return false }
        switch acc {
        case .open, .public: return true
        case .package: return t.module.packageDir == me.module.packageDir
        case .internal: return imp.testable
        case .fileprivate, .private: return false
        }
    }

    /// Members named `name` of type `owner`, its extensions and (when `inherited`) every
    /// supertype, typealias target and protocol extension reachable from it.
    func memberLookup(
        owner: String,
        name: String,
        from me: Entry,
        imports: [Import],
        inherited: Bool = true
    ) -> [SymbolId] {
        var out: [SymbolId] = []
        var seen = Set<String>()
        var stack = [owner]
        while let o = stack.popLast() {
            guard seen.insert(o).inserted else { continue }
            if let ids = membersByOwner[o]?[name] {
                out += ids.filter { visible($0, from: me, imports: imports) }
            }
            stack += aliasOf[o] ?? []
            if inherited { stack += supertypes[o] ?? [] }
        }
        return Self.unique(out)
    }

    func members(
        ofOwner owner: String,
        withPrefix prefix: String,
        from me: Entry,
        imports: [Import]
    ) -> [SymbolId] {
        var out: [SymbolId] = []
        for (name, ids) in membersByOwner[owner] ?? [:] where name.hasPrefix(prefix) {
            out += ids.filter { visible($0, from: me, imports: imports) }
        }
        return Self.unique(out)
    }

    /// Every visible member named `name`, whatever its owner (receiver type unknown).
    func membersNamed(_ name: String, from me: Entry, imports: [Import]) -> [SymbolId] {
        (membersByName[name] ?? []).filter { visible($0, from: me, imports: imports) }
    }

    func visibleTypes(named name: String, from me: Entry, imports: [Import]) -> [SymbolId] {
        (typesByName[name] ?? []).filter { visible($0, from: me, imports: imports) }
    }

    func hasType(_ name: String) -> Bool {
        typesByName[name] != nil || extensionsOf[name] != nil
    }

    func isProjectModule(_ name: String) -> Bool {
        moduleKeysByName[name] != nil
    }

    func topLevel(inModule name: String, named member: String, from me: Entry, imports: [Import])
        -> [SymbolId]
    {
        var out: [SymbolId] = []
        for key in (moduleKeysByName[name] ?? []).sorted(by: utf8Less) {
            out += (topLevel[key]?[member] ?? []).filter { visible($0, from: me, imports: imports) }
        }
        return out
    }

    /// Swift unqualified lookup: enclosing type members (innermost first), then the module's top
    /// level (which shadows imports), then every imported module's top level.
    func lookupUnqualified(
        _ name: String,
        from me: Entry,
        imports: [Import],
        owners: [String]
    ) -> [SymbolId] {
        for owner in owners {
            let found = memberLookup(owner: owner, name: name, from: me, imports: imports)
            if !found.isEmpty { return found }
        }
        let local = (topLevel[me.module.key]?[name] ?? []).filter {
            visible($0, from: me, imports: imports)
        }
        if !local.isEmpty { return local }
        var out: [SymbolId] = []
        for imp in imports {
            for key in (moduleKeysByName[imp.module] ?? []).sorted(by: utf8Less)
            where key != me.module.key {
                out += (topLevel[key]?[name] ?? []).filter { visible($0, from: me, imports: imports) }
            }
        }
        return Self.unique(out)
    }

    /// Simple names of the types enclosing `me` (itself first when it is a type or extension).
    func enclosingTypes(of me: Entry) -> [String] {
        var out: [String] = []
        var cur: Entry? = me
        var hops = 0
        while let e = cur, hops < 64 {
            let kw = e.decl.keyword
            if (kw == "extension" || Self.nominalKeywords.contains(kw)) && !e.decl.name.isEmpty {
                out.append(e.decl.name)
            }
            cur = e.symbol.parentId.flatMap { entries[$0] }
            hops += 1
        }
        return out
    }

    /// Generic parameters in scope for `me`'s whole body: those of every enclosing declaration
    /// and of the nominal types its extensions extend.
    func outerGenericParams(of me: Entry, owners: [String]) -> Set<String> {
        var out = Set<String>()
        var cur: Entry? = me.symbol.parentId.flatMap { entries[$0] }
        var hops = 0
        while let e = cur, hops < 64 {
            out.formUnion(e.decl.generics)
            cur = e.symbol.parentId.flatMap { entries[$0] }
            hops += 1
        }
        for owner in owners {
            for id in typesByName[owner] ?? [] {
                if let t = entries[id] { out.formUnion(t.decl.generics) }
            }
        }
        return out
    }

    func strictMode(for me: Entry, imports: [Import]) -> Bool {
        guard snapshot.containers[me.symbol.containerId] != nil else { return false }
        if me.module.key.hasPrefix("manifest:") { return false }
        return imports.allSatisfy {
            Self.strictModules.contains($0.module) || isProjectModule($0.module)
        }
    }

    // MARK: Edge extraction

    /// Typed outgoing edges of `symbolId`, sorted like the core's `BTreeSet<DependencyEdge>`.
    func edges(for symbolId: SymbolId) -> [DependencyEdge] {
        guard let sv = snapshot.symbols[symbolId] else { return [] }
        let me = entries[symbolId] ?? makeEntry(sv)
        if me.decl.keyword == "import" { return [] }
        var walker = Walker(graph: self, me: me)
        walker.run()
        return walker.finish()
    }

    /// `edges(for:)` of every live Swift symbol (e.g. to fill `refs` at import time).
    func refsBySymbol() -> [SymbolId: [DependencyEdge]] {
        var out: [SymbolId: [DependencyEdge]] = [:]
        for sv in snapshot.symbols.values where sv.alive && isSwift(sv) {
            out[sv.symbolId] = edges(for: sv.symbolId)
        }
        return out
    }

    // MARK: Reverse impact

    private func buildReverse() {
        guard !reverseBuilt else { return }
        reverseBuilt = true
        for sv in snapshot.symbols.values where sv.alive {
            for e in sv.refs {
                if e.kind == .unresolved {
                    unresolvedByName[e.to, default: []].insert(sv.symbolId)
                } else {
                    incoming[e.to, default: []].insert(sv.symbolId)
                }
            }
            if let pid = sv.parentId {
                children[pid, default: []].insert(sv.symbolId)
            }
        }
    }

    /// Exact reverse impact of a change to `target`'s public face: every live symbol that
    ///   1. has a resolved edge to it, or is its structural child;
    ///   2. holds an `Unresolved` edge naming it (a new / renamed declaration binds it);
    ///   3. references a same-named overload in the same scope (overload resolution can change);
    ///   4. witnesses / overrides it in a conforming type or subclass (protocol requirement,
    ///      protocol-extension default, superclass member);
    ///   5. declares the conformance it witnesses (type or extension listing the protocol).
    func impacted(by target: SymbolId) -> [SymbolId] {
        buildReverse()
        var out = Set<SymbolId>()
        out.formUnion(incoming[target] ?? [])
        out.formUnion(children[target] ?? [])

        if let te = entries[target] ?? snapshot.symbols[target].map(makeEntry) {
            let name = te.decl.name
            var names = Set<String>()
            if !name.isEmpty { names.insert(name) }
            let display = Self.simpleName(te.symbol.displayName)
            if !display.isEmpty { names.insert(display) }
            for n in names { out.formUnion(unresolvedByName[n] ?? []) }

            if !name.isEmpty && te.decl.keyword != "extension" && te.decl.keyword != "import" {
                if let owner = ownerName(of: te) {
                    for sib in membersByOwner[owner]?[name] ?? [] where sib != target {
                        out.formUnion(incoming[sib] ?? [])
                    }
                    // Requirement / overridable member: witnesses and overrides in every
                    // conforming type and subclass, and the declarations of those conformances.
                    for sub in closure(from: owner, over: subtypes) {
                        out.formUnion(membersByOwner[sub]?[name] ?? [])
                        for id in (typesByName[sub] ?? []) + (extensionsOf[sub] ?? []) {
                            if let d = entries[id], !d.decl.inherited.isEmpty { out.insert(id) }
                        }
                    }
                    let supers = closure(from: owner, over: supertypes)
                    if supers.contains(where: { membersByOwner[$0]?[name] != nil }) {
                        for id in (typesByName[owner] ?? []) + (extensionsOf[owner] ?? []) {
                            if let d = entries[id], !d.decl.inherited.isEmpty { out.insert(id) }
                        }
                    }
                } else if isTopLevel(te) {
                    for sib in topLevel[te.module.key]?[name] ?? [] where sib != target {
                        out.formUnion(incoming[sib] ?? [])
                    }
                }
            }
        }
        out.remove(target)
        return out.filter { snapshot.symbols[$0]?.alive == true }.sorted(by: utf8Less)
    }

    /// Transitive closure of `start` over `edges` (excluding `start`), aliases followed.
    private func closure(from start: String, over edges: [String: Set<String>]) -> Set<String> {
        var seen = Set<String>([start])
        var stack = [start] + Array(aliasOf[start] ?? [])
        var out = Set<String>()
        while let n = stack.popLast() {
            for m in edges[n] ?? [] where seen.insert(m).inserted {
                out.insert(m)
                stack.append(m)
            }
        }
        return out
    }

    // MARK: Helpers

    static func unique(_ ids: [SymbolId]) -> [SymbolId] {
        var seen = Set<SymbolId>()
        return ids.filter { seen.insert($0).inserted }
    }

    /// `foo(_:bar:)` -> `foo`, `Outer.Inner` -> `Inner`, `extension Foo` -> `Foo`.
    static func simpleName(_ display: String) -> String {
        var s = Substring(display.split(whereSeparator: { $0 == " " }).last ?? "")
        if let cut = s.firstIndex(where: { $0 == "(" || $0 == "<" }) { s = s[..<cut] }
        if let dot = s.lastIndex(of: ".") { s = s[s.index(after: dot)...] }
        return String(s)
    }

    static func isTypeLikeName(_ name: String) -> Bool {
        guard let c = name.utf8.first else { return false }
        return c >= 65 && c <= 90
    }

    static func isBuiltinName(_ name: String) -> Bool {
        if builtinNames.contains(name) { return true }
        return builtinPrefixes.contains { name.hasPrefix($0) }
    }
}

// MARK: - Access, imports, declarations

extension SwiftRefGraph {
    enum Access: Int, Comparable {
        case `private` = 0, `fileprivate`, `internal`, `package`, `public`, `open`

        init?(word: String) {
            switch word {
            case "private": self = .private
            case "fileprivate": self = .fileprivate
            case "internal": self = .internal
            case "package": self = .package
            case "public": self = .public
            case "open": self = .open
            default: return nil
            }
        }

        static func < (lhs: Access, rhs: Access) -> Bool { lhs.rawValue < rhs.rawValue }
    }

    struct Import: Hashable {
        var module: String
        var testable: Bool
    }

    /// `import X`, `@testable import X`, `@_exported import X`, `import struct X.Y`,
    /// `public import X`, several per line separated by `;`. Other lines are ignored.
    static func parseImports(_ lines: [String]) -> [Import] {
        var out: [Import] = []
        for line in lines {
            let toks = Lexer.tokenize(line)
            var testable = false
            var i = 0
            while i < toks.count {
                let t = toks[i]
                if t.kind == .attr {
                    if t.text == "testable" { testable = true }
                    i += 1
                    continue
                }
                if t.kind == .ident && t.text == "import" && !t.backticked {
                    var j = i + 1
                    if j + 1 < toks.count, toks[j].kind == .ident,
                       importKindWords.contains(toks[j].text), toks[j + 1].kind == .ident {
                        j += 1
                    }
                    if j < toks.count, toks[j].kind == .ident {
                        out.append(Import(module: toks[j].text, testable: testable))
                    }
                    testable = false
                    i = j + 1
                    continue
                }
                if t.kind == .punct && t.text == ";" { testable = false }
                i += 1
            }
        }
        return out
    }

    /// Header facts of one declaration body (doc comments and attributes skipped).
    struct Decl {
        /// `struct`, `class`, `enum`, `protocol`, `actor`, `extension`, `func`, `init`, `var`,
        /// `let`, `case`, `typealias`, `associatedtype`, `subscript`, `deinit`, `macro`,
        /// `operator`, `precedencegroup`, `import`; `""` when unknown.
        var keyword = ""
        /// Simple name (`init`, `subscript`, the extended type's last path component, ...).
        var name = ""
        var access: Access?
        /// Simple names heading each inheritance-clause entry.
        var inherited: [String] = []
        var generics: [String] = []
        var aliasOf: String?

        static func parse(body: String, storedKind: String, displayName: String) -> Decl {
            let toks = Lexer.tokenize(body, headerOnly: true)
            var d = Decl()
            var i = 0
            scan: while i < toks.count {
                let t = toks[i]
                switch t.kind {
                case .attr:
                    i += 1
                    if i < toks.count, toks[i].isPunct("("), !toks[i].nl {
                        i = Walker.skipGroup(toks, i)
                    }
                case .pound:
                    // `#if` lines around attributes: skip the directive line.
                    i += 1
                    while i < toks.count && !toks[i].nl { i += 1 }
                case .ident where !t.backticked:
                    let next = i + 1 < toks.count ? toks[i + 1] : nil
                    if let acc = Access(word: t.text) {
                        if let n = next, n.isPunct("(") {
                            i = Walker.skipGroup(toks, i + 1) // `private(set)`: setter only
                        } else {
                            d.access = acc
                            i += 1
                        }
                        continue
                    }
                    if t.text == "class", let n = next, n.kind == .ident,
                       modifierWords.contains(n.text) || declKeywords.contains(n.text) {
                        i += 1
                        continue
                    }
                    if declKeywords.contains(t.text) || t.text == "import" {
                        d.keyword = t.text
                        i += 1
                        break scan
                    }
                    if modifierWords.contains(t.text) {
                        i += 1
                        if i < toks.count, toks[i].isPunct("(") { i = Walker.skipGroup(toks, i) }
                        continue
                    }
                    break scan
                default:
                    break scan
                }
            }
            if d.keyword.isEmpty {
                d.keyword = fallbackKeyword(storedKind)
                d.name = simpleName(displayName)
                return d
            }
            d.parseRest(toks, from: i)
            return d
        }

        private mutating func parseRest(_ toks: [Token], from start: Int) {
            var i = start
            func tok(_ k: Int) -> Token? { k < toks.count ? toks[k] : nil }
            switch keyword {
            case "extension":
                while let t = tok(i), t.kind == .ident {
                    name = t.text
                    if tok(i + 1)?.isPunct(".") == true { i += 2 } else { i += 1; break }
                }
                if tok(i)?.isPunct("<") == true { i = Walker.skipAngle(toks, i) }
                if tok(i)?.isPunct(":") == true {
                    inherited = Walker.inheritance(toks, from: i + 1).heads.map(\.name)
                }
            case "struct", "class", "enum", "protocol", "actor":
                guard let n = tok(i), n.kind == .ident else { return }
                name = n.text
                i += 1
                if tok(i)?.isPunct("<") == true {
                    let g = Walker.genericParams(toks, i)
                    generics = g.names
                    i = g.end
                }
                if tok(i)?.isPunct(":") == true {
                    inherited = Walker.inheritance(toks, from: i + 1).heads.map(\.name)
                }
            case "func", "macro":
                if let n = tok(i), n.kind == .ident {
                    name = n.text
                    i += 1
                } else {
                    var op = ""
                    while let t = tok(i), t.kind == .punct, t.text != "(", t.text != "<" {
                        op += t.text
                        i += 1
                    }
                    name = op
                }
                if tok(i)?.isPunct("<") == true { generics = Walker.genericParams(toks, i).names }
            case "init":
                name = "init"
                while tok(i)?.isPunct("?") == true || tok(i)?.isPunct("!") == true { i += 1 }
                if tok(i)?.isPunct("<") == true { generics = Walker.genericParams(toks, i).names }
            case "subscript":
                name = "subscript"
                if tok(i)?.isPunct("<") == true { generics = Walker.genericParams(toks, i).names }
            case "deinit":
                name = "deinit"
            case "var", "let":
                if tok(i)?.isPunct("(") == true { i += 1 }
                if let n = tok(i), n.kind == .ident { name = n.text }
            case "typealias":
                guard let n = tok(i), n.kind == .ident else { return }
                name = n.text
                i += 1
                if tok(i)?.isPunct("<") == true {
                    let g = Walker.genericParams(toks, i)
                    generics = g.names
                    i = g.end
                }
                if tok(i)?.isPunct("=") == true {
                    i += 1
                    while let t = tok(i), t.kind == .ident, t.text == "any" || t.text == "some" {
                        i += 1
                    }
                    var last: String?
                    while let t = tok(i), t.kind == .ident {
                        last = t.text
                        if tok(i + 1)?.isPunct(".") == true { i += 2 } else { break }
                    }
                    aliasOf = last
                }
            case "associatedtype":
                guard let n = tok(i), n.kind == .ident else { return }
                name = n.text
                if tok(i + 1)?.isPunct(":") == true {
                    inherited = Walker.inheritance(toks, from: i + 2).heads.map(\.name)
                }
            case "case", "operator", "precedencegroup":
                if let n = tok(i), n.kind == .ident { name = n.text }
            case "import":
                break
            default:
                break
            }
        }

        private static func fallbackKeyword(_ storedKind: String) -> String {
            let k = storedKind.lowercased()
            let table: [(String, String)] = [
                ("protocol", "protocol"), ("extension", "extension"), ("struct", "struct"),
                ("actor", "actor"), ("typealias", "typealias"), ("type_alias", "typealias"),
                ("associatedtype", "associatedtype"), ("enum_case", "case"), ("case", "case"),
                ("enum", "enum"), ("class", "class"), ("init", "init"), ("constructor", "init"),
                ("subscript", "subscript"), ("deinit", "deinit"), ("macro", "macro"),
                ("func", "func"), ("method", "func"), ("operator", "func"), ("let", "let"),
                ("constant", "let"), ("var", "var"), ("property", "var"), ("field", "var"),
                ("import", "import"),
            ]
            for (needle, kw) in table where k.contains(needle) { return kw }
            return ""
        }
    }
}

// MARK: - Package layout (SwiftPM targets)

extension SwiftRefGraph {
    /// Maps repo-relative file paths to SwiftPM targets (Swift modules).
    struct Layout {
        struct Target {
            let name: String
            let packageDir: String
            /// Repo-relative source roots (`""` = the whole repo).
            let roots: [String]
            var moduleName: String { Layout.c99Name(name) }
            var key: String { "\(packageDir)#\(moduleName)" }
        }

        struct Module: Hashable {
            /// Identity of the module: files with equal keys see each other's internal symbols.
            let key: String
            /// Module name used by `import` (nil for files outside any target).
            let name: String?
            let packageDir: String?
        }

        private(set) var targets: [Target] = []
        private(set) var packageDirs: [String] = []

        init(manifests: [(packageDir: String, source: String)]) {
            for (dir, source) in manifests {
                let pkg = Layout.normalize(dir)
                packageDirs.append(pkg)
                targets += Layout.parseManifest(source, packageDir: pkg)
            }
        }

        /// Manifests found among the snapshot's `Package.swift` containers.
        init(snapshot: Snapshot) {
            var manifests: [(packageDir: String, source: String)] = []
            for cid in snapshot.containers.keys.sorted(by: utf8Less) {
                guard let ctr = snapshot.containers[cid], Layout.isManifest(ctr.pathMeta) else {
                    continue
                }
                var text = ctr.externalImports.joined(separator: "\n")
                for sv in snapshot.liveMembers(of: cid) { text += "\n" + sv.body }
                manifests.append((Layout.directory(of: ctr.pathMeta), text))
            }
            self.init(manifests: manifests)
        }

        /// Swift package manifests among the workspace's source paths.
        static func discover(repoRoot: String) -> Layout {
            let manifests = ExtractRepo.collectFiles(root: repoRoot).filter(isManifest).compactMap { rel in
                let full = (repoRoot as NSString).appendingPathComponent(rel)
                return (try? String(contentsOfFile: full, encoding: .utf8)).map { (directory(of: rel), $0) }
            }
            return Layout(manifests: manifests)
        }

        static func isManifest(_ path: String) -> Bool {
            (path as NSString).lastPathComponent == "Package.swift"
        }

        func module(forPath rawPath: String) -> Module {
            let path = Layout.normalize(rawPath)
            if Layout.isManifest(path) {
                return Module(key: "manifest:\(path)", name: nil, packageDir: Layout.directory(of: path))
            }
            var best: (target: Target, length: Int)?
            for t in targets {
                for root in t.roots where Layout.contains(root: root, path: path) {
                    if best == nil || root.utf8.count > best!.length {
                        best = (t, root.utf8.count)
                    }
                }
            }
            if let b = best {
                return Module(key: b.target.key, name: b.target.moduleName, packageDir: b.target.packageDir)
            }
            // SwiftPM convention: the innermost `Sources` / `Tests` / `Plugins` directory.
            let comps = path.split(separator: "/").map(String.init)
            if comps.count >= 3 {
                for k in stride(from: comps.count - 3, through: 0, by: -1)
                where ["Sources", "Tests", "Plugins"].contains(comps[k]) {
                    let pkg = comps[..<k].joined(separator: "/")
                    let name = Layout.c99Name(comps[k + 1])
                    return Module(key: "\(pkg)#\(name)", name: name, packageDir: pkg)
                }
            }
            if let dir = packageDirs.filter({ Layout.contains(root: $0, path: path) })
                .max(by: { $0.utf8.count < $1.utf8.count }) {
                return Module(key: "pkg:\(dir)", name: nil, packageDir: dir)
            }
            return Module(key: "", name: nil, packageDir: nil)
        }

        /// Targets declared with `.target` / `.executableTarget` / `.testTarget` / `.macro` /
        /// `.plugin` / `.systemLibrary` / `.binaryTarget` (`name:` and optional `path:`).
        static func parseManifest(_ source: String, packageDir: String) -> [Target] {
            let toks = Lexer.tokenize(source)
            let factories: Set<String> = [
                "target", "executableTarget", "testTarget", "macro", "plugin", "systemLibrary",
                "binaryTarget",
            ]
            var out: [Target] = []
            var i = 0
            while i + 2 < toks.count {
                guard toks[i].isPunct("."), toks[i + 1].kind == .ident,
                      factories.contains(toks[i + 1].text), toks[i + 2].isPunct("(") else {
                    i += 1
                    continue
                }
                let factory = toks[i + 1].text
                var name: String?
                var path: String?
                var depth = 0
                var j = i + 2
                while j < toks.count {
                    let t = toks[j]
                    if t.kind == .punct {
                        if t.text == "(" || t.text == "[" || t.text == "{" { depth += 1 }
                        if t.text == ")" || t.text == "]" || t.text == "}" {
                            depth -= 1
                            if depth == 0 { break }
                        }
                    } else if depth == 1, t.kind == .ident, j + 2 < toks.count,
                              toks[j + 1].isPunct(":"), toks[j + 2].kind == .string {
                        if t.text == "name" { name = toks[j + 2].text }
                        if t.text == "path" { path = toks[j + 2].text }
                    }
                    j += 1
                }
                if let n = name, !n.isEmpty {
                    let defaults: [String]
                    switch factory {
                    case "testTarget": defaults = ["Tests/\(n)"]
                    case "plugin": defaults = ["Plugins/\(n)"]
                    default: defaults = ["Sources/\(n)", "Source/\(n)", "src/\(n)", "srcs/\(n)"]
                    }
                    let rels = path.map { [$0] } ?? defaults
                    let roots = rels.map { rel -> String in
                        normalize(packageDir.isEmpty ? rel : "\(packageDir)/\(rel)")
                    }
                    out.append(Target(name: n, packageDir: packageDir, roots: roots))
                }
                i = j
            }
            return out
        }

        static func normalize(_ path: String) -> String {
            var parts: [Substring] = []
            for p in path.split(separator: "/", omittingEmptySubsequences: true) where p != "." {
                parts.append(p)
            }
            return parts.joined(separator: "/")
        }

        static func directory(of path: String) -> String {
            let n = normalize(path)
            guard let slash = n.lastIndex(of: "/") else { return "" }
            return String(n[..<slash])
        }

        static func contains(root: String, path: String) -> Bool {
            root.isEmpty || path == root || path.hasPrefix(root + "/")
        }

        /// SwiftPM's module name for a target name (`my-lib` -> `my_lib`).
        static func c99Name(_ name: String) -> String {
            var out = ""
            for (k, ch) in name.unicodeScalars.enumerated() {
                let ok = CharacterSet.alphanumerics.contains(ch) || ch == "_"
                if k == 0 && CharacterSet.decimalDigits.contains(ch) { out += "_" }
                out.unicodeScalars.append(ok ? ch : "_")
            }
            return out
        }
    }
}

// MARK: - Lexer

extension SwiftRefGraph {
    struct Token {
        enum Kind { case ident, punct, attr, pound, number, string }
        var kind: Kind
        /// Identifier / punctuation text; attribute and directive names without `@` / `#`;
        /// the content of a non-interpolated string literal.
        var text: String
        /// A line break precedes this token.
        var nl: Bool
        /// `$name` (property-wrapper projection); text is `name`.
        var dollar = false
        /// `` `name` ``.
        var backticked = false

        func isPunct(_ s: String) -> Bool { kind == .punct && text == s }
    }

    /// Dependency-free Swift tokenizer. Comments vanish; string literals become one `.string`
    /// token followed by the tokens of their interpolations; `->` is one token, every other
    /// punctuation character is its own token.
    struct Lexer {
        private let b: [UInt8]
        private var i = 0
        private var out: [Token] = []
        private var nl = true

        private init(_ s: String) { b = Array(s.utf8) }

        /// `headerOnly` stops at the first `{` outside parentheses and brackets.
        static func tokenize(_ source: String, headerOnly: Bool = false) -> [Token] {
            var lx = Lexer(source)
            lx.lexCode(closeParen: false, headerOnly: headerOnly)
            return lx.out
        }

        private func at(_ k: Int) -> UInt8 { k < b.count ? b[k] : 0 }

        private static func isIdentStart(_ c: UInt8) -> Bool {
            (c >= 65 && c <= 90) || (c >= 97 && c <= 122) || c == 95 || c >= 0x80
        }

        private static func isDigit(_ c: UInt8) -> Bool { c >= 48 && c <= 57 }

        private static func isIdentChar(_ c: UInt8) -> Bool { isIdentStart(c) || isDigit(c) }

        private mutating func emit(_ kind: Token.Kind, _ text: String, dollar: Bool = false,
                                   backticked: Bool = false) {
            out.append(Token(kind: kind, text: text, nl: nl, dollar: dollar, backticked: backticked))
            nl = false
        }

        private mutating func readIdent() -> String {
            let s = i
            while i < b.count && Lexer.isIdentChar(b[i]) { i += 1 }
            return String(decoding: b[s..<i], as: UTF8.self)
        }

        private func hashesFollow(_ k: Int, _ n: Int) -> Bool {
            var j = 0
            while j < n {
                if at(k + j) != 35 { return false }
                j += 1
            }
            return true
        }

        private mutating func lexCode(closeParen: Bool, headerOnly: Bool) {
            var paren = 0
            var bracket = 0
            while i < b.count {
                let c = b[i]
                if c == 10 { nl = true; i += 1; continue }
                if c == 32 || c == 9 || c == 13 || c == 11 || c == 12 { i += 1; continue }
                if c == 47 && at(i + 1) == 47 { // line comment
                    while i < b.count && b[i] != 10 { i += 1 }
                    continue
                }
                if c == 47 && at(i + 1) == 42 { // nested block comment
                    var depth = 0
                    while i < b.count {
                        if b[i] == 47 && at(i + 1) == 42 {
                            depth += 1
                            i += 2
                        } else if b[i] == 42 && at(i + 1) == 47 {
                            depth -= 1
                            i += 2
                            if depth == 0 { break }
                        } else {
                            if b[i] == 10 { nl = true }
                            i += 1
                        }
                    }
                    continue
                }
                if c == 34 { lexString(); continue }
                if c == 35 { // `#`: raw string, directive / macro, or plain punctuation
                    var k = i
                    while at(k) == 35 { k += 1 }
                    if at(k) == 34 { lexString(); continue }
                    if Lexer.isIdentStart(at(i + 1)) {
                        i += 1
                        emit(.pound, readIdent())
                        continue
                    }
                    emit(.punct, "#")
                    i += 1
                    continue
                }
                if c == 64 { // `@`
                    i += 1
                    if Lexer.isIdentStart(at(i)) { emit(.attr, readIdent()) } else { emit(.punct, "@") }
                    continue
                }
                if c == 96 { // backticked identifier
                    let s = i + 1
                    var k = s
                    while k < b.count && b[k] != 96 && b[k] != 10 { k += 1 }
                    emit(.ident, String(decoding: b[s..<k], as: UTF8.self), backticked: true)
                    i = min(k + 1, b.count)
                    continue
                }
                if c == 36 { // `$0`, `$name`
                    i += 1
                    if Lexer.isDigit(at(i)) {
                        let s = i
                        while i < b.count && Lexer.isDigit(b[i]) { i += 1 }
                        emit(.number, "$" + String(decoding: b[s..<i], as: UTF8.self))
                    } else if Lexer.isIdentStart(at(i)) {
                        emit(.ident, readIdent(), dollar: true)
                    } else {
                        emit(.punct, "$")
                    }
                    continue
                }
                if Lexer.isIdentStart(c) { emit(.ident, readIdent()); continue }
                if Lexer.isDigit(c) {
                    let s = i
                    while i < b.count
                        && (Lexer.isIdentChar(b[i]) || (b[i] == 46 && Lexer.isDigit(at(i + 1)))) {
                        i += 1
                    }
                    emit(.number, String(decoding: b[s..<i], as: UTF8.self))
                    continue
                }
                if c == 45 && at(i + 1) == 62 {
                    emit(.punct, "->")
                    i += 2
                    continue
                }
                switch c {
                case 40: paren += 1
                case 41:
                    if closeParen && paren == 0 {
                        i += 1
                        return
                    }
                    paren -= 1
                case 91: bracket += 1
                case 93: bracket -= 1
                case 123:
                    if headerOnly && paren <= 0 && bracket <= 0 { i = b.count; return }
                default: break
                }
                emit(.punct, String(UnicodeScalar(c)))
                i += 1
            }
        }

        private mutating func lexString() {
            var hashes = 0
            while at(i) == 35 { hashes += 1; i += 1 }
            let multi = at(i) == 34 && at(i + 1) == 34 && at(i + 2) == 34
            i += multi ? 3 : 1
            let idx = out.count
            emit(.string, "")
            var content: [UInt8] = []
            var interpolated = false
            while i < b.count {
                let c = b[i]
                if c == 34 {
                    if multi {
                        if at(i + 1) == 34 && at(i + 2) == 34 && hashesFollow(i + 3, hashes) {
                            i += 3 + hashes
                            break
                        }
                    } else if hashesFollow(i + 1, hashes) {
                        i += 1 + hashes
                        break
                    }
                    content.append(c)
                    i += 1
                    continue
                }
                if c == 10 && !multi { break } // unterminated single-line literal
                if c == 92 && hashesFollow(i + 1, hashes) {
                    let k = i + 1 + hashes
                    if at(k) == 40 { // interpolation: real code up to the matching `)`
                        interpolated = true
                        i = k + 1
                        lexCode(closeParen: true, headerOnly: false)
                        continue
                    }
                    if k < b.count { content.append(b[k]) }
                    i = k + 1
                    continue
                }
                content.append(c)
                i += 1
            }
            if !interpolated { out[idx].text = String(decoding: content, as: UTF8.self) }
        }
    }
}

// MARK: - Body walker

extension SwiftRefGraph {
    struct Walker {
        enum Role {
            case skip
            case declName
            /// Head of an inheritance-clause entry of a declaration introduced by this keyword.
            case inherit(String)
            /// The type named by `extension`.
            case extended
        }

        struct Scope {
            /// Brace depth of the declaration that opened the scope.
            var outer: Int
            /// Brace depth inside its body once the body `{` is seen (nil: signature only).
            var bodyDepth: Int?
            /// Open-bracket count when the scope was pushed (a body brace is only at this level).
            var bracketLevel: Int
            var names: Set<String>
        }

        let g: SwiftRefGraph
        let me: Entry
        let toks: [Token]
        let imports: [Import]
        let strict: Bool
        let owners: [String]
        let baseShadow: Set<String>
        private var out = Set<DependencyEdge>()
        private var roles: [Int: Role] = [:]
        private var scopes: [Scope] = []
        private var brackets: [String] = []
        private var depth = 0
        private var declared = Set<String>()
        private var unresolved = Set<String>()

        init(graph: SwiftRefGraph, me: Entry) {
            g = graph
            self.me = me
            toks = Lexer.tokenize(me.symbol.body)
            imports = graph.imports(of: me)
            strict = graph.strictMode(for: me, imports: imports)
            owners = graph.enclosingTypes(of: me)
            baseShadow = graph.outerGenericParams(of: me, owners: owners)
        }

        // MARK: Driver

        mutating func run() {
            var i = 0
            while i < toks.count {
                switch toks[i].kind {
                case .string, .number: i += 1
                case .punct:
                    punct(i)
                    i += 1
                case .pound: i = pound(i)
                case .attr: i = attr(i)
                case .ident: i = ident(i)
                }
            }
        }

        mutating func finish() -> [DependencyEdge] {
            let selfId = me.id
            if let pid = me.symbol.parentId, pid != selfId, g.snapshot.symbols[pid]?.alive == true {
                out.insert(DependencyEdge(to: pid, kind: .childOf))
            }
            for name in unresolved where !declared.contains(name) && !baseShadow.contains(name) {
                out.insert(DependencyEdge(to: name, kind: .unresolved))
            }
            return out.filter { $0.to != selfId }.sorted()
        }

        // MARK: Token helpers

        private func tok(_ k: Int) -> Token? { k >= 0 && k < toks.count ? toks[k] : nil }

        private func isPunct(_ k: Int, _ s: String) -> Bool { tok(k)?.isPunct(s) == true }

        /// Index just past the group opened at `open` (`(`, `[` or `{`), nesting all three.
        static func skipGroup(_ toks: [Token], _ open: Int) -> Int {
            var d = 0
            var j = open
            while j < toks.count {
                let t = toks[j]
                if t.kind == .punct {
                    if t.text == "(" || t.text == "[" || t.text == "{" { d += 1 }
                    if t.text == ")" || t.text == "]" || t.text == "}" {
                        d -= 1
                        if d <= 0 { return j + 1 }
                    }
                }
                j += 1
            }
            return j
        }

        /// Index just past the `<...>` group opened at `open`.
        static func skipAngle(_ toks: [Token], _ open: Int) -> Int {
            var d = 0
            var j = open
            while j < toks.count {
                let t = toks[j]
                if t.kind == .punct {
                    if t.text == "<" { d += 1 }
                    if t.text == ">" {
                        d -= 1
                        if d <= 0 { return j + 1 }
                    }
                    if t.text == "{" || t.text == ";" { return j }
                }
                j += 1
            }
            return j
        }

        /// Generic parameter names of the `<...>` clause at `open` (constraints excluded).
        static func genericParams(_ toks: [Token], _ open: Int) -> (names: [String], idxs: [Int], end: Int) {
            var names: [String] = []
            var idxs: [Int] = []
            var d = 0
            var expectName = true
            var j = open
            while j < toks.count {
                let t = toks[j]
                if t.kind == .punct {
                    switch t.text {
                    case "<", "(", "[": d += 1
                    case ">", ")", "]":
                        d -= 1
                        if d <= 0 { return (names, idxs, j + 1) }
                    case ",": if d == 1 { expectName = true }
                    case "{": return (names, idxs, j)
                    default: break
                    }
                } else if t.kind == .ident && d == 1 && expectName {
                    if t.text == "each" && !t.backticked && j + 1 < toks.count
                        && toks[j + 1].kind == .ident {
                        idxs.append(j)
                        j += 1
                        continue
                    }
                    names.append(t.text)
                    idxs.append(j)
                    expectName = false
                }
                j += 1
            }
            return (names, idxs, j)
        }

        /// Heads of the inheritance-clause entries starting at `start` (just after `:`), up to
        /// `{`, `where` or `=`. `~Copyable` suppressions are not heads.
        static func inheritance(_ toks: [Token], from start: Int) -> (heads: [(idx: Int, name: String)], end: Int) {
            var heads: [(idx: Int, name: String)] = []
            var d = 0
            var head: Int?
            var suppressed = false
            var pathOpen = true
            var j = start
            func finishEntry() {
                if let h = head, !suppressed { heads.append((h, toks[h].text)) }
                head = nil
                suppressed = false
                pathOpen = true
            }
            while j < toks.count {
                let t = toks[j]
                if t.kind == .punct {
                    if d == 0 && (t.text == "{" || t.text == "=" || t.text == ";") { break }
                    switch t.text {
                    case "<", "(", "[":
                        d += 1
                        pathOpen = false
                    case ">", ")", "]":
                        d -= 1
                        if d < 0 { finishEntry(); return (heads, j) }
                    case ",", "&": if d == 0 { finishEntry() }
                    case "~": if d == 0 { suppressed = true }
                    case ".": break
                    default: if d == 0 { pathOpen = false }
                    }
                } else if t.kind == .ident && d == 0 {
                    if !t.backticked && t.text == "where" { break }
                    if !t.backticked && (t.text == "any" || t.text == "some") {
                        // existential / opaque marker
                    } else if pathOpen {
                        head = j
                    }
                } else if t.kind == .string || t.kind == .number {
                    break
                }
                j += 1
            }
            finishEntry()
            return (heads, j)
        }

        /// Parameter names of the `(...)` clause at `open`: internal names (the identifier right
        /// before `:`) of typed parameters, and bare names of untyped closure parameters. `idxs`
        /// are every label / name token (never references).
        private func paramClause(_ open: Int) -> (names: Set<String>, idxs: [Int], end: Int) {
            var names = Set<String>()
            var idxs: [Int] = []
            var d = 0
            var head = true
            var seg: [Int] = []
            var j = open + 1
            func closeSegment() {
                if head, seg.count == 1, let last = seg.last {
                    names.insert(toks[last].text)
                    idxs += seg
                }
            }
            while let t = tok(j) {
                if t.kind == .punct {
                    switch t.text {
                    case "(", "[", "<": d += 1
                    case ")", "]", ">":
                        if d > 0 {
                            d -= 1
                        } else if t.text == ")" {
                            closeSegment()
                            return (names, idxs, j + 1)
                        }
                    case ",":
                        if d == 0 {
                            closeSegment()
                            head = true
                            seg = []
                        }
                    case ":":
                        if d == 0 && head {
                            if let last = seg.last { names.insert(toks[last].text) }
                            idxs += seg
                            head = false
                        }
                    case "{", "}":
                        return (names, idxs, j)
                    default:
                        if d == 0 && head { head = seg.isEmpty ? head : false }
                    }
                } else if t.kind == .ident && d == 0 && head {
                    seg.append(j)
                }
                j += 1
            }
            return (names, idxs, j)
        }

        /// Closure parameters of the `{` at `open` (`{ a, b in`, `{ (a: Int) -> R in`,
        /// `{ [weak self] x in`), or nil when the closure has none.
        private func closureParams(_ open: Int) -> (names: Set<String>, idxs: [Int])? {
            var j = open + 1
            if isPunct(j, "[") { j = Walker.skipGroup(toks, j) }
            var names = Set<String>()
            var idxs: [Int] = []
            if isPunct(j, "(") {
                let p = paramClause(j)
                names = p.names
                idxs = p.idxs
                j = p.end
            } else {
                while let t = tok(j), t.kind == .ident,
                      t.backticked || !(SwiftRefGraph.reserved.contains(t.text)
                          || SwiftRefGraph.declKeywords.contains(t.text)) {
                    names.insert(t.text)
                    idxs.append(j)
                    j += 1
                    if isPunct(j, ",") { j += 1 } else { break }
                }
                if names.isEmpty { return nil }
            }
            guard let first = tok(j) else { return nil }
            let effects: Set<String> = ["in", "throws", "rethrows", "async"]
            guard first.isPunct("->") || (first.kind == .ident && effects.contains(first.text)) else {
                return nil
            }
            var steps = 0
            while let t = tok(j), steps < 64 {
                if t.kind == .ident && t.text == "in" && !t.backticked { return (names, idxs) }
                if t.kind == .punct && (t.text == "{" || t.text == "}") { return nil }
                j += 1
                steps += 1
            }
            return nil
        }

        private func skipLine(_ i: Int) -> Int {
            var j = i + 1
            while j < toks.count && !toks[j].nl { j += 1 }
            return j
        }

        private func isShadowed(_ name: String) -> Bool {
            baseShadow.contains(name) || scopes.contains { $0.names.contains(name) }
        }

        private func isModuleName(_ name: String) -> Bool {
            g.isProjectModule(name) || imports.contains { $0.module == name }
        }

        // MARK: Emission

        private mutating func add(_ to: SymbolId, _ kind: EdgeKind) {
            if to != me.id { out.insert(DependencyEdge(to: to, kind: kind)) }
        }

        private mutating func noteUnresolved(_ name: String, force: Bool = false) {
            guard strict, !isShadowed(name), !isModuleName(name) else { return }
            if !force && !SwiftRefGraph.isTypeLikeName(name) { return }
            if SwiftRefGraph.isBuiltinName(name) { return }
            unresolved.insert(name)
        }

        /// Whether the type named at `i` is being constructed (`Foo(...)`, `Foo<T>(...)`,
        /// `Foo { ... }` trailing-closure initializer).
        private func isTypeCall(_ i: Int) -> Bool {
            var j = i + 1
            if isPunct(j, "<") { j = Walker.skipAngle(toks, j) }
            guard let n = tok(j), !n.nl else { return false }
            if n.isPunct("(") { return true }
            guard n.isPunct("{"), j == i + 1 else { return false }
            guard let p = tok(i - 1) else { return true }
            if p.kind == .punct && ["->", ":", "&", ",", "<", "?"].contains(p.text) { return false }
            if p.isPunct("="), isPunct(i - 2, "=") { return false } // `where T == Foo {`
            if p.kind == .ident && !p.backticked
                && ["some", "any", "as", "is", "where", "in", "extension", "struct", "class",
                    "enum", "protocol", "actor", "throws", "async"].contains(p.text) {
                return false
            }
            return true
        }

        /// Edges for a use of declaration `c` at token `i`.
        private mutating func use(_ c: SymbolId, at i: Int) {
            guard c != me.id, let te = g.entries[c] else { return }
            switch SwiftRefGraph.category(te.decl.keyword) {
            case .type:
                if isTypeCall(i) {
                    add(c, .calls)
                    for ini in g.memberLookup(owner: te.decl.name, name: "init", from: me,
                                              imports: imports, inherited: false) {
                        add(ini, .calls)
                    }
                } else {
                    add(c, .typeRef)
                }
            case .callable:
                add(c, .calls)
            case .value:
                add(c, .references)
            }
        }

        // MARK: Token handlers

        private mutating func punct(_ i: Int) {
            let s = toks[i].text
            switch s {
            case "{":
                let level = brackets.count
                brackets.append("{")
                depth += 1
                if let k = scopes.lastIndex(where: {
                    $0.bodyDepth == nil && $0.outer == depth - 1 && $0.bracketLevel == level
                }) {
                    scopes[k].bodyDepth = depth
                }
                if let cp = closureParams(i) {
                    for x in cp.idxs { roles[x] = .skip }
                    declared.formUnion(cp.names)
                    scopes.append(Scope(outer: depth - 1, bodyDepth: depth, bracketLevel: level,
                                        names: cp.names))
                }
            case "}":
                if let k = brackets.lastIndex(of: "{") { brackets.removeSubrange(k...) }
                depth = max(0, depth - 1)
                scopes.removeAll { s in
                    if let b = s.bodyDepth { return b > depth }
                    return s.outer > depth
                }
            case "(", "[":
                brackets.append(s)
            case ")":
                if brackets.last == "(" { brackets.removeLast() }
            case "]":
                if brackets.last == "[" { brackets.removeLast() }
            default:
                break
            }
        }

        private mutating func pound(_ i: Int) -> Int {
            let name = toks[i].text
            switch name {
            case "if", "elseif":
                return skipLine(i)
            case "else", "endif":
                return i + 1
            case "selector", "keyPath":
                return i + 1
            default:
                break
            }
            if SwiftRefGraph.poundDirectives.contains(name) {
                if isPunct(i + 1, "("), let n = tok(i + 1), !n.nl {
                    return Walker.skipGroup(toks, i + 1)
                }
                return i + 1
            }
            // Freestanding macro expansion.
            let cands = g.lookupUnqualified(name, from: me, imports: imports, owners: owners)
            if cands.isEmpty {
                if !SwiftRefGraph.builtinMacros.contains(name) { noteUnresolved(name, force: true) }
            }
            for c in cands { add(c, .calls) }
            return i + 1
        }

        private mutating func attr(_ i: Int) -> Int {
            var name = toks[i].text
            var j = i + 1
            if isPunct(j, "."), let q = tok(j + 1), q.kind == .ident, let dot = tok(j), !dot.nl {
                name = q.text // `@Module.Wrapper`
                j += 2
            }
            if SwiftRefGraph.builtinAttributes.contains(name) || name.hasPrefix("_") {
                if SwiftRefGraph.attributesWithArguments.contains(name) || name.hasPrefix("_"),
                   isPunct(j, "("), let p = tok(j), !p.nl {
                    return Walker.skipGroup(toks, j)
                }
                return j
            }
            let cands = g.lookupUnqualified(name, from: me, imports: imports, owners: owners)
            if cands.isEmpty {
                noteUnresolved(name, force: true)
                return j
            }
            for c in cands {
                guard let te = g.entries[c] else { continue }
                switch SwiftRefGraph.category(te.decl.keyword) {
                case .callable:
                    add(c, .calls) // attached macro
                case .type:
                    // Property wrapper, result builder or global actor: the type, the `init`
                    // the attribute invokes, the builder's `build*` methods and the wrapper's
                    // implicit `wrappedValue` / `projectedValue` accessors.
                    add(c, .typeRef)
                    let owner = te.decl.name
                    for m in g.memberLookup(owner: owner, name: "init", from: me, imports: imports,
                                            inherited: false) {
                        add(m, .calls)
                    }
                    for m in g.members(ofOwner: owner, withPrefix: "build", from: me, imports: imports) {
                        add(m, .calls)
                    }
                    for accessor in ["wrappedValue", "projectedValue"] {
                        for m in g.memberLookup(owner: owner, name: accessor, from: me,
                                                imports: imports) {
                            add(m, .references)
                        }
                    }
                case .value:
                    add(c, .references)
                }
            }
            return j
        }

        private mutating func ident(_ i: Int) -> Int {
            let t = toks[i]
            let name = t.text
            if let role = roles[i] {
                applyRole(role, name: name)
                return i + 1
            }
            let afterDot = isPunct(i - 1, ".") && !t.dollar
            if afterDot {
                if !t.backticked && ["Type", "Protocol", "self"].contains(name) { return i + 1 }
                member(i)
                return i + 1
            }
            if !t.backticked && !t.dollar {
                if name == "import" { return skipLine(i) }
                if SwiftRefGraph.declKeywords.contains(name) {
                    if let j = decl(i) { return j }
                }
                if name == "for" {
                    forBindings(i)
                    return i + 1
                }
                if SwiftRefGraph.modifierWords.contains(name) && isModifierUse(i) { return i + 1 }
                if SwiftRefGraph.accessorWords.contains(name) && isAccessor(i) { return i + 1 }
                if SwiftRefGraph.reserved.contains(name) { return i + 1 }
            }
            if name == "_" { return i + 1 }
            if isLabel(i) { return i + 1 }
            if isShadowed(name) { return i + 1 }
            if isPunct(i + 1, "."), isModuleName(name), !g.hasType(name) { return i + 1 }
            let cands = g.lookupUnqualified(name, from: me, imports: imports, owners: owners)
            if cands.isEmpty {
                if !isModuleName(name) { noteUnresolved(name) }
                return i + 1
            }
            for c in cands { use(c, at: i) }
            return i + 1
        }

        private mutating func applyRole(_ role: Role, name: String) {
            switch role {
            case .skip:
                break
            case .declName:
                declared.insert(name)
            case .inherit(let declKeyword):
                let cands = g.visibleTypes(named: name, from: me, imports: imports)
                if cands.isEmpty { noteUnresolved(name) }
                for c in cands {
                    switch g.entries[c]?.decl.keyword {
                    case "protocol": add(c, declKeyword == "protocol" ? .extends : .implements)
                    case "class": add(c, .extends)
                    default: add(c, .typeRef)
                    }
                }
            case .extended:
                let cands = g.visibleTypes(named: name, from: me, imports: imports)
                if cands.isEmpty { noteUnresolved(name) }
                for c in cands { add(c, .childOf) }
            }
        }

        /// `receiver.name` / implicit `.name`.
        private mutating func member(_ i: Int) {
            let name = toks[i].text
            var cands: [SymbolId] = []
            var known = false
            if let r = tok(i - 2), r.kind == .ident, !r.dollar {
                let rn = r.text
                let qualified = isPunct(i - 3, ".")
                if !r.backticked && (rn == "self" || rn == "Self") && !owners.isEmpty {
                    known = true
                    for o in owners {
                        cands += g.memberLookup(owner: o, name: name, from: me, imports: imports)
                        if !cands.isEmpty { break }
                    }
                } else if !r.backticked && rn == "super", let o = owners.first {
                    known = true
                    for s in (g.supertypes[o] ?? []).sorted(by: utf8Less) {
                        cands += g.memberLookup(owner: s, name: name, from: me, imports: imports)
                    }
                } else if !qualified && g.isProjectModule(rn) && !g.hasType(rn) && !isShadowed(rn) {
                    known = true
                    cands = g.topLevel(inModule: rn, named: name, from: me, imports: imports)
                } else if SwiftRefGraph.isTypeLikeName(rn) && !isShadowed(rn) {
                    known = true
                    cands = g.memberLookup(owner: rn, name: name, from: me, imports: imports)
                }
            }
            if !known { cands = g.membersNamed(name, from: me, imports: imports) }
            for c in SwiftRefGraph.unique(cands) { use(c, at: i) }
        }

        private mutating func pushPending(_ names: Set<String>) {
            scopes.append(Scope(outer: depth, bodyDepth: nil, bracketLevel: brackets.count, names: names))
        }

        /// Declaration keyword at `i`: marks the declared name, generic / parameter names and
        /// inheritance-clause heads. Returns nil when `class` is only a modifier.
        private mutating func decl(_ i: Int) -> Int? {
            let kw = toks[i].text
            if kw == "class", let n = tok(i + 1), n.kind == .ident,
               SwiftRefGraph.modifierWords.contains(n.text) || SwiftRefGraph.declKeywords.contains(n.text) {
                return i + 1
            }
            scopes.removeAll { $0.bodyDepth == nil && $0.outer == depth }
            switch kw {
            case "struct", "class", "enum", "protocol", "actor":
                var j = i + 1
                guard let n = tok(j), n.kind == .ident else { return i + 1 }
                roles[j] = .declName
                j += 1
                var generics = Set<String>()
                if isPunct(j, "<") {
                    let r = Walker.genericParams(toks, j)
                    generics.formUnion(r.names)
                    for x in r.idxs { roles[x] = .skip }
                    j = r.end
                }
                if isPunct(j, ":") {
                    for h in Walker.inheritance(toks, from: j + 1).heads { roles[h.idx] = .inherit(kw) }
                }
                declared.formUnion(generics)
                pushPending(generics)
            case "extension":
                var j = i + 1
                var last: Int?
                while let t = tok(j), t.kind == .ident {
                    last = j
                    if isPunct(j + 1, ".") { j += 2 } else { j += 1; break }
                }
                if let l = last { roles[l] = .extended }
                if isPunct(j, "<") { j = Walker.skipAngle(toks, j) }
                if isPunct(j, ":") {
                    for h in Walker.inheritance(toks, from: j + 1).heads {
                        roles[h.idx] = .inherit("extension")
                    }
                }
            case "func", "macro", "init", "subscript":
                var j = i + 1
                if kw == "func" || kw == "macro" {
                    if let n = tok(j), n.kind == .ident {
                        roles[j] = .declName
                        j += 1
                    } else {
                        while let t = tok(j), t.kind == .punct, t.text != "(", t.text != "<" { j += 1 }
                    }
                } else if kw == "init" {
                    while isPunct(j, "?") || isPunct(j, "!") { j += 1 }
                }
                var names = Set<String>()
                if isPunct(j, "<") {
                    let r = Walker.genericParams(toks, j)
                    names.formUnion(r.names)
                    for x in r.idxs { roles[x] = .skip }
                    j = r.end
                }
                if isPunct(j, "(") {
                    let p = paramClause(j)
                    names.formUnion(p.names)
                    for x in p.idxs { roles[x] = .skip }
                }
                declared.formUnion(names)
                pushPending(names)
            case "var", "let":
                let j = i + 1
                if let n = tok(j), n.kind == .ident {
                    let shorthand = (isPunct(j + 1, "{") || isPunct(j + 1, ",")) && isConditionBinding(i)
                    if !shorthand { roles[j] = .declName }
                } else if isPunct(j, "(") {
                    var k = j + 1
                    var d = 0
                    while let t = tok(k) {
                        if t.isPunct("(") { d += 1 }
                        if t.isPunct(")") {
                            if d == 0 { break }
                            d -= 1
                        }
                        if t.kind == .ident && !t.isPunct(":") && !isPunct(k - 1, ":") {
                            roles[k] = .declName
                        }
                        k += 1
                    }
                }
            case "case":
                if let n = tok(i + 1), n.kind == .ident, !n.dollar,
                   n.backticked || !(SwiftRefGraph.reserved.contains(n.text)
                       || SwiftRefGraph.declKeywords.contains(n.text)),
                   !isPunct(i + 2, ":"), !isPunct(i + 2, ".") {
                    roles[i + 1] = .declName
                }
            case "typealias", "associatedtype", "operator", "precedencegroup":
                var j = i + 1
                if let n = tok(j), n.kind == .ident {
                    roles[j] = .declName
                    j += 1
                }
                if kw == "typealias" && isPunct(j, "<") {
                    let r = Walker.genericParams(toks, j)
                    for x in r.idxs { roles[x] = .skip }
                    declared.formUnion(r.names)
                    pushPending(Set(r.names))
                }
            default:
                break
            }
            return i + 1
        }

        /// `if let x {` / `guard var x, ...` (Swift 5.7 shorthand: `x` is also a use).
        private func isConditionBinding(_ i: Int) -> Bool {
            guard let p = tok(i - 1) else { return false }
            if p.isPunct(",") { return true }
            return p.kind == .ident && ["if", "guard", "while"].contains(p.text)
        }

        /// `for x in`, `for (a, b) in`, `for case let .some(x) in`, `for try await x in`.
        private mutating func forBindings(_ i: Int) {
            var j = i + 1
            var steps = 0
            while let t = tok(j), steps < 32 {
                if t.kind == .ident && t.text == "in" && !t.backticked { return }
                if t.kind == .punct && (t.text == "{" || t.text == "}") { return }
                if t.kind == .ident && !isPunct(j - 1, ".")
                    && (t.backticked || !(SwiftRefGraph.reserved.contains(t.text)
                        || SwiftRefGraph.declKeywords.contains(t.text))) {
                    roles[j] = .declName
                }
                j += 1
                steps += 1
            }
        }

        private func isModifierUse(_ i: Int) -> Bool {
            guard let n = tok(i + 1) else { return true }
            if n.kind == .ident {
                return SwiftRefGraph.modifierWords.contains(n.text)
                    || SwiftRefGraph.declKeywords.contains(n.text)
            }
            if n.kind == .attr { return true }
            if n.isPunct("("), let a = tok(i + 2), a.kind == .ident, isPunct(i + 3, ")") {
                return ["set", "unsafe", "safe"].contains(a.text)
            }
            return false
        }

        private func isAccessor(_ i: Int) -> Bool {
            guard let n = tok(i + 1) else { return true }
            if n.nl || n.isPunct("{") || n.isPunct("}") { return true }
            if n.kind == .ident
                && (SwiftRefGraph.accessorWords.contains(n.text)
                    || ["async", "throws", "mutating", "nonmutating"].contains(n.text)) {
                return true
            }
            if n.isPunct("(") {
                let end = Walker.skipGroup(toks, i + 1)
                return isPunct(end, "{")
            }
            return false
        }

        private func isLabel(_ i: Int) -> Bool {
            guard isPunct(i + 1, ":") else { return false }
            if let p = tok(i - 1), p.kind == .punct {
                if (p.text == "(" || p.text == ",") && brackets.last == "(" { return true }
                if p.text == "}" { return true } // trailing-closure label `} onError: {`
            }
            if toks[i].nl || i == 0, let n = tok(i + 2), n.kind == .ident,
               ["for", "while", "repeat", "do", "if", "switch"].contains(n.text) {
                return true // statement label
            }
            return false
        }
    }
}

// MARK: - Vocabulary

extension SwiftRefGraph {
    enum Category { case type, callable, value }

    static func category(_ keyword: String) -> Category {
        switch keyword {
        case "struct", "class", "enum", "protocol", "actor", "typealias", "associatedtype":
            return .type
        case "func", "init", "subscript", "deinit", "macro", "operator":
            return .callable
        default:
            return .value
        }
    }

    static let nominalKeywords: Set<String> = ["struct", "class", "enum", "protocol", "actor"]

    static let typeKeywords: Set<String> = [
        "struct", "class", "enum", "protocol", "actor", "typealias", "associatedtype",
    ]

    static let declKeywords: Set<String> = [
        "struct", "class", "enum", "protocol", "actor", "extension", "func", "init", "deinit",
        "subscript", "var", "let", "case", "typealias", "associatedtype", "macro", "operator",
        "precedencegroup",
    ]

    static let importKindWords: Set<String> = [
        "struct", "class", "enum", "protocol", "typealias", "func", "var", "let",
    ]

    /// Declaration modifiers (skipped only where they actually modify a declaration).
    static let modifierWords: Set<String> = [
        "public", "private", "fileprivate", "internal", "open", "package", "static", "final",
        "override", "mutating", "nonmutating", "lazy", "weak", "unowned", "convenience",
        "required", "dynamic", "optional", "indirect", "nonisolated", "isolated", "prefix",
        "postfix", "infix", "distributed", "consuming", "borrowing", "__consuming", "class",
    ]

    static let accessorWords: Set<String> = [
        "get", "set", "willSet", "didSet", "_modify", "_read", "unsafeAddress",
        "unsafeMutableAddress",
    ]

    /// Words that never name a declaration in expression / type position.
    static let reserved: Set<String> = [
        "as", "is", "in", "if", "else", "guard", "switch", "default", "for", "while", "repeat",
        "do", "catch", "throw", "throws", "rethrows", "try", "await", "async", "return", "break",
        "continue", "fallthrough", "where", "some", "any", "true", "false", "nil", "self", "Self",
        "super", "defer", "inout", "import", "static", "final", "public", "private",
        "fileprivate", "internal", "override", "mutating", "nonmutating", "convenience",
        "required", "indirect", "nonisolated", "__consuming", "sending", "Any",
    ]

    static let poundDirectives: Set<String> = [
        "available", "unavailable", "sourceLocation", "warning", "error", "externalMacro",
        "file", "fileID", "filePath", "line", "column", "function", "dsohandle",
        "colorLiteral", "imageLiteral", "fileLiteral", "isolation", "_hasSymbol", "hasFeature",
        "hasAttribute",
    ]

    static let builtinMacros: Set<String> = [
        "Preview", "expect", "require", "Predicate", "Expression", "URL", "bundle",
        "SwiftDataModel", "Playground",
    ]

    static let builtinAttributes: Set<String> = [
        "available", "objc", "objcMembers", "nonobjc", "escaping", "autoclosure",
        "discardableResult", "inlinable", "usableFromInline", "frozen", "main", "MainActor",
        "Sendable", "unchecked", "preconcurrency", "propertyWrapper", "resultBuilder",
        "dynamicMemberLookup", "dynamicCallable", "testable", "IBOutlet", "IBAction",
        "IBInspectable", "IBDesignable", "IBSegueAction", "NSManaged", "NSCopying",
        "GKInspectable", "UIApplicationMain", "NSApplicationMain", "warn_unqualified_access",
        "convention", "noDerivative", "differentiable", "derivative", "transpose",
        "requires_stored_property_inits", "globalActor", "isolated", "retroactive",
        "backDeployed", "attached", "freestanding", "unknown", "TaskLocal", "inline",
        "exclusivity", "storageRestrictions", "export", "abi", "concurrent", "execution",
        "nonexhaustive", "specialize", "lifetime", "safe", "unsafe", "c", "implementation",
        // Apple-framework attributes (lenient files only reach them through imports anyway).
        "Observable", "ObservationIgnored", "ObservationTracked", "Model", "Attribute",
        "Relationship", "Transient", "Query", "Environment", "EnvironmentObject", "State",
        "StateObject", "ObservedObject", "Binding", "Published", "AppStorage", "SceneStorage",
        "FocusState", "GestureState", "Namespace", "ScaledMetric", "FetchRequest",
        "SectionedFetchRequest", "UIApplicationDelegateAdaptor", "NSApplicationDelegateAdaptor",
        "Bindable", "ViewBuilder", "SceneBuilder", "ToolbarContentBuilder", "CommandsBuilder",
        "Test", "Suite", "Entry", "Dependency",
    ]

    static let attributesWithArguments: Set<String> = [
        "available", "objc", "backDeployed", "convention", "differentiable", "derivative",
        "transpose", "inline", "attached", "freestanding", "exclusivity", "storageRestrictions",
        "export", "abi", "specialize", "lifetime", "execution", "implementation", "c",
    ]

    /// Imports that keep a file in strict `Unresolved` mode (their public names are known).
    static let strictModules: Set<String> = [
        "Swift", "_Concurrency", "_StringProcessing", "XCTest", "Testing",
    ]

    static let builtinPrefixes: [String] = [
        "NS", "CF", "CG", "XCT", "Unsafe", "SIMD", "ExpressibleBy", "Async", "Checked",
        "Dispatch", "Any", "Int", "UInt", "Float", "Mutable", "Lazy", "Flatten", "Joined",
        "Unicode", "Default", "Reversed", "Repeated", "Enumerated", "Zip", "Stride", "Indexing",
        "Empty", "Collection", "Sequence", "Atomic", "Unmanaged",
    ]

    /// Standard-library (and XCTest / Swift Testing) names that are never project symbols.
    static let builtinNames: Set<String> = [
        // Core types
        "Bool", "String", "Character", "Substring", "Double", "Float", "Float16", "Float80",
        "CGFloat", "Decimal", "Array", "Dictionary", "Set", "Optional", "Result", "Never",
        "Void", "AnyObject", "AnyHashable", "AnyClass", "Error", "Range", "ClosedRange",
        "PartialRangeFrom", "PartialRangeUpTo", "PartialRangeThrough", "UnboundedRange",
        "ObjectIdentifier", "KeyPath", "WritableKeyPath", "ReferenceWritableKeyPath",
        "PartialKeyPath", "Mirror", "StaticString", "ContiguousArray", "ArraySlice", "Slice",
        "Hasher", "Duration", "ContinuousClock", "SuspendingClock", "Clock", "InstantProtocol",
        "DurationProtocol", "OpaquePointer", "Task", "TaskGroup", "ThrowingTaskGroup",
        "DiscardingTaskGroup", "ThrowingDiscardingTaskGroup", "TaskPriority", "TaskLocal",
        "CancellationError", "DecodingError", "EncodingError", "Actor", "MainActor",
        "GlobalActor", "SerialExecutor", "Executor", "TaskExecutor", "UnownedJob",
        "ExecutorJob", "Job", "CodingUserInfoKey", "DefaultIndices", "Character",
        "StringInterpolationProtocol", "DefaultStringInterpolation", "Regex", "Mutex",
        "OSLog", "Logger", "Data", "Date", "URL", "UUID",
        // Protocols
        "Equatable", "Hashable", "Comparable", "Codable", "Encodable", "Decodable", "Encoder",
        "Decoder", "CodingKey", "Sendable", "Identifiable", "CustomStringConvertible",
        "CustomDebugStringConvertible", "LosslessStringConvertible", "CustomReflectable",
        "CustomPlaygroundDisplayConvertible", "TextOutputStream", "TextOutputStreamable",
        "Sequence", "Collection", "BidirectionalCollection", "RandomAccessCollection",
        "MutableCollection", "RangeReplaceableCollection", "IteratorProtocol", "Numeric",
        "SignedNumeric", "BinaryInteger", "FixedWidthInteger", "SignedInteger",
        "UnsignedInteger", "FloatingPoint", "BinaryFloatingPoint", "AdditiveArithmetic",
        "Strideable", "StringProtocol", "RawRepresentable", "CaseIterable", "OptionSet",
        "SetAlgebra", "AsyncSequence", "AsyncIteratorProtocol", "AsyncStream",
        "AsyncThrowingStream", "CheckedContinuation", "UnsafeContinuation", "Copyable",
        "Escapable", "BitwiseCopyable", "SendableMetatype", "RangeExpression",
        "KeyedEncodingContainer", "KeyedDecodingContainer", "UnkeyedEncodingContainer",
        "UnkeyedDecodingContainer", "SingleValueEncodingContainer", "SingleValueDecodingContainer",
        "KeyedEncodingContainerProtocol", "KeyedDecodingContainerProtocol", "LazySequenceProtocol",
        "LazyCollectionProtocol", "RegexComponent", "Error",
        // Associated types and conventional generic names of standard protocols
        "Element", "Key", "Value", "Index", "Indices", "Iterator", "SubSequence", "RawValue",
        "AllCases", "Failure", "Success", "Wrapped", "Stride", "Magnitude", "Words",
        "Exponent", "Output", "Input", "Body", "Content", "ID", "Instant", "ArrayLiteralElement",
        "StringLiteralType", "IntegerLiteralType", "FloatLiteralType", "BooleanLiteralType",
        "ExtendedGraphemeClusterLiteralType", "UnicodeScalarLiteralType", "AsyncIterator",
        "CodingKeys", "StringInterpolation", "ChildTaskResult", "Context", "Root",
        // XCTest / Swift Testing
        "Test", "Suite", "Tag", "Issue", "Trait", "Confirmation", "Comment", "SourceLocation",
        "Bug", "TimeLimitTrait", "Attachment", "ConditionTrait", "ParallelizationTrait",
        // Foundation names that appear in otherwise import-free code through Swift overlays
        "TimeInterval", "Locale", "Calendar", "TimeZone", "JSONEncoder", "JSONDecoder",
    ]
}
