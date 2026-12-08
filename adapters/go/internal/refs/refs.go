// Package refs extracts typed SACE dependency edges from Go symbol bodies and computes exact
// reverse impact over a snapshot, using only the standard library (go/parser, go/ast, go/types).
//
// # Model
//
// Every live Go symbol of the snapshot is rendered as its own virtual file:
//
//	<container header: package clause + import decls>  +  "\n\n"  +  <symbol body>
//
// and all files of one Go package (same directory, same package clause) are type-checked
// together with go/types. One file per symbol means every resolved object maps back to exactly
// one declaring symbol (the token.File name IS the symbol id), and every use inside a body is
// attributed to exactly one referencing symbol.
//
// Go nuances handled:
//
//   - Same-package resolution across sibling files: `a.go` may call unexported `helper()` from
//     `b.go` without an import; both files share one package scope.
//   - Cross-package resolution through each file's own import specs (plain, aliased, dot
//     imports) against go.mod module paths of the workspace ([Module]).
//   - Internal test files (`package foo` in `foo_test.go`) join the package only when a test
//     file is analyzed; external test packages (`package foo_test`) are separate packages that
//     see `foo` plus its internal test files.
//   - Imports a projector regenerates from edges (absent from the stored header) are
//     synthesized when an undefined selector base names exactly one workspace package.
//   - Packages outside the workspace (stdlib, third party) are opaque: uses become honest
//     `Unresolved` edges keyed `<import path>#<Name>` (`fmt#Println`), and selections on values
//     whose type cannot be known become `*.<Name>` (ambiguous receiver).
//
// # Unresolved edge keys
//
//	<import path>#<Name>        qualified use of a package outside the workspace (or a missing
//	                            name of a workspace package)
//	<import path>#<Type>.<Name> method/field of a named type from an outside package
//	                            (only with Config.ExternalImporter)
//	<local>#<Name>              `<local>.<Name>` whose package `<local>` is not imported and
//	                            could not be identified
//	#<Name>                     undefined unqualified identifier (e.g. a deleted sibling)
//	*.<Name>                    method/field selected on a value of unknown type
package refs

import (
	"bufio"
	"bytes"
	"errors"
	"go/ast"
	"go/parser"
	"go/token"
	"go/types"
	"io/fs"
	"os"
	"path"
	"path/filepath"
	"sort"
	"strconv"
	"strings"

	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
)

// Language is the SACE language identifier of Go symbols and containers.
const Language = "go"

// EdgeKind is the wire `sace_model::EdgeKind` (serialized as the variant name).
type EdgeKind = protocol.EdgeKind

// Edge kinds emitted by this package (a subset of `sace_model::EdgeKind`).
const (
	Calls        = protocol.EdgeCalls
	References   = protocol.EdgeReferences
	TypeRef      = protocol.EdgeTypeRef
	Instantiates = protocol.EdgeInstantiates
	ChildOf      = protocol.EdgeChildOf
	Implements   = protocol.EdgeImplements
	Unresolved   = protocol.EdgeUnresolved
)

// DependencyEdge is the wire `sace_model::DependencyEdge`.
type DependencyEdge = protocol.DependencyEdge

// SymbolVersion is the subset of `sace_model::SymbolVersion` this package reads. Its JSON tags
// match the wire format, so a full snapshot JSON decodes into [Snapshot] directly.
type SymbolVersion struct {
	SymbolID    string           `json:"symbol_id"`
	Alive       bool             `json:"alive"`
	Language    string           `json:"language"`
	Kind        string           `json:"kind"`
	DisplayName string           `json:"display_name"`
	Namespace   string           `json:"namespace"`
	ContainerID string           `json:"container_id"`
	ParentID    *string          `json:"parent_id"`
	Body        string           `json:"body"`
	Refs        []DependencyEdge `json:"refs"`
}

// Container is the subset of `sace_model::Container` this package reads.
type Container struct {
	ContainerID string `json:"container_id"`
	Language    string `json:"language"`
	Kind        string `json:"kind"`
	// PathMeta is the repo-relative, slash-separated file path (`pkg/util/a.go`).
	PathMeta string   `json:"path_meta"`
	Members  []string `json:"members"`
	// ExternalImports holds the verbatim header chunks of the file: comments, the package
	// clause and the import declarations (see internal/extract).
	ExternalImports []string `json:"external_imports"`
}

// Snapshot is the subset of `sace_model::Snapshot` this package reads.
type Snapshot struct {
	SnapshotID string                   `json:"snapshot_id"`
	Symbols    map[string]SymbolVersion `json:"symbols"`
	Containers map[string]Container     `json:"containers"`
}

// Module is one Go module of the workspace: its go.mod module path and the repo-relative,
// slash-separated directory holding go.mod ("" for the repository root).
type Module struct {
	Path string `json:"path"`
	Dir  string `json:"dir"`
}

// Config configures resolution.
type Config struct {
	// Modules maps import paths to workspace directories. When empty, an import path resolves
	// to the unique workspace package directory it ends with (best effort).
	Modules []Module
	// ExternalImporter, when set, supplies real type information for packages outside the
	// workspace (e.g. importer.ForCompiler(fset, "source", nil)), so selections on their values
	// resolve to precise `path#Type.Name` Unresolved keys. When nil (default), outside packages
	// are opaque and such selections become `*.Name`.
	ExternalImporter types.Importer
}

// ParseModulePath returns the module path declared by go.mod content.
func ParseModulePath(gomod []byte) (string, error) {
	sc := bufio.NewScanner(bytes.NewReader(gomod))
	for sc.Scan() {
		line := strings.TrimSpace(sc.Text())
		if i := strings.Index(line, "//"); i >= 0 {
			line = strings.TrimSpace(line[:i])
		}
		rest, ok := strings.CutPrefix(line, "module")
		if !ok || (rest != "" && rest[0] != ' ' && rest[0] != '\t' && rest[0] != '"') {
			continue
		}
		rest = strings.TrimSpace(rest)
		if unq, err := strconv.Unquote(rest); err == nil {
			rest = unq
		}
		if rest == "" {
			break
		}
		return rest, nil
	}
	if err := sc.Err(); err != nil {
		return "", err
	}
	return "", errors.New("go.mod: no module directive")
}

// ModulesFromFiles resolves workspace imports using go.mod files selected by the host.
func ModulesFromFiles(root string, paths []string) ([]Module, error) {
	var mods []Module
	for _, rel := range paths {
		data, err := os.ReadFile(filepath.Join(root, filepath.FromSlash(rel)))
		if err != nil {
			return nil, err
		}
		mp, err := ParseModulePath(data)
		if err != nil {
			continue // A broken go.mod declares no module.
		}
		dir := filepath.ToSlash(filepath.Dir(rel))
		if dir == "." {
			dir = ""
		}
		mods = append(mods, Module{Path: mp, Dir: dir})
	}
	sort.Slice(mods, func(i, j int) bool { return mods[i].Dir < mods[j].Dir })
	return mods, nil
}

// ModulesFromFS discovers manifest files when the adapter runs without a host manifest.
func ModulesFromFS(root string) ([]Module, error) {
	var paths []string
	err := filepath.WalkDir(root, func(p string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if d.IsDir() {
			switch d.Name() {
			case ".git", ".hg", ".svn", "node_modules":
				if p != root {
					return filepath.SkipDir
				}
			}
			return nil
		}
		if d.Type().IsRegular() && d.Name() == "go.mod" {
			rel, err := filepath.Rel(root, p)
			if err != nil {
				return err
			}
			paths = append(paths, filepath.ToSlash(rel))
		}
		return nil
	})
	if err != nil {
		return nil, err
	}
	return ModulesFromFiles(root, paths)
}

// SortEdges sorts edges in `sace_model::DependencyEdge` order (by `to`, then kind) and removes
// duplicates (see protocol.NormalizeEdges).
func SortEdges(edges []DependencyEdge) []DependencyEdge {
	return protocol.NormalizeEdges(edges)
}

// ---------------------------------------------------------------------------------------------
// Workspace model
// ---------------------------------------------------------------------------------------------

// unitKey identifies one Go package of the workspace: its directory and package clause name.
type unitKey struct {
	dir  string
	name string
}

// unit is one Go package: every live Go symbol file of one directory with one package name.
type unit struct {
	key        unitKey
	importPath string
	xtest      bool // external test package (`package foo_test`)
	files      []*symFile
	// decls maps a package-level name (or `Recv.Method`) to every symbol declaring it
	// (several under mutually exclusive build constraints).
	decls map[string][]string
}

// ctrInfo is the parsed header of one container.
type ctrInfo struct {
	id       string
	path     string
	dir      string
	pkgName  string // "" when the header has no parseable package clause
	isTest   bool
	header   string // package clause + import decls, ready to prefix a body
	imports  []importSpec
	unit     *unit
	ordering map[string]int
}

type importSpec struct {
	name string // "", ".", "_", or alias
	path string
}

// symFile is one symbol rendered as its own virtual file.
type symFile struct {
	sym      *SymbolVersion
	ctr      *ctrInfo
	src      string
	file     *ast.File
	parseErr error
	info     declInfo
}

// declInfo summarizes what one body declares at package level.
type declInfo struct {
	names      []string            // package-level names (funcs, types, vars, consts)
	methods    []string            // `Recv.Method`
	recvBase   string              // receiver base type of a method decl
	isMethod   bool                // body is a method declaration
	interfaces []string            // interface type names declared
	members    map[string][]string // type name -> field / interface method names
}

// Resolver resolves dependency edges of Go symbols in one snapshot. It is not safe for
// concurrent use; create one per snapshot.
type Resolver struct {
	snap     *Snapshot
	cfg      Config
	fset     *token.FileSet
	ctrs     map[string]*ctrInfo
	files    map[string]*symFile // symbol id -> file (live Go symbols only)
	units    map[unitKey]*unit
	byPath   map[string]*unit // import path -> unit (non-xtest)
	wsPaths  map[string]bool  // every workspace package path (xtest included)
	children map[string][]string
	checked  map[checkKey]*checkedPkg
	busy     map[checkKey]bool
	fakes    map[string]*types.Package
}

// NewResolver indexes the Go symbols of snap. Symbols are parsed lazily on first use.
func NewResolver(snap *Snapshot, cfg Config) *Resolver {
	r := &Resolver{
		snap:     snap,
		cfg:      cfg,
		fset:     token.NewFileSet(),
		ctrs:     map[string]*ctrInfo{},
		files:    map[string]*symFile{},
		units:    map[unitKey]*unit{},
		byPath:   map[string]*unit{},
		wsPaths:  map[string]bool{},
		children: map[string][]string{},
		checked:  map[checkKey]*checkedPkg{},
		busy:     map[checkKey]bool{},
		fakes:    map[string]*types.Package{},
	}
	r.index()
	return r
}

func isGoContainer(c *Container) bool {
	return c.Language == Language || (c.Language == "" && strings.HasSuffix(c.PathMeta, ".go"))
}

func (r *Resolver) index() {
	ids := make([]string, 0, len(r.snap.Containers))
	for id := range r.snap.Containers {
		ids = append(ids, id)
	}
	sort.Strings(ids)
	for _, id := range ids {
		c := r.snap.Containers[id]
		if !isGoContainer(&c) {
			continue
		}
		r.ctrs[id] = r.parseHeader(&c)
	}

	// Unknown package names join their directory's dominant non-test package name.
	dominant := map[string]string{}
	counts := map[string]map[string]int{}
	for _, ci := range r.ctrs {
		if ci.pkgName == "" || strings.HasSuffix(ci.pkgName, "_test") {
			continue
		}
		if counts[ci.dir] == nil {
			counts[ci.dir] = map[string]int{}
		}
		counts[ci.dir][ci.pkgName]++
	}
	for dir, m := range counts {
		best, bestN := "", -1
		for name, n := range m {
			if n > bestN || (n == bestN && name < best) {
				best, bestN = name, n
			}
		}
		dominant[dir] = best
	}

	for _, id := range ids {
		ci := r.ctrs[id]
		if ci == nil {
			continue
		}
		if ci.pkgName == "" {
			ci.pkgName = dominant[ci.dir]
			if ci.pkgName == "" {
				ci.pkgName = guessPkgName(ci.dir)
			}
			if ci.header == "" {
				ci.header = "package " + ci.pkgName + "\n"
			}
		}
		k := unitKey{dir: ci.dir, name: ci.pkgName}
		u := r.units[k]
		if u == nil {
			u = &unit{key: k, xtest: strings.HasSuffix(ci.pkgName, "_test"), decls: map[string][]string{}}
			r.units[k] = u
		}
		ci.unit = u
	}
	for _, u := range r.units {
		base := r.importPathOf(u.key.dir)
		if u.xtest {
			u.importPath = base + "_test"
			r.wsPaths[u.importPath] = true
			continue
		}
		r.wsPaths[base] = true
		u.importPath = base
		if prev := r.byPath[base]; prev == nil || u.key.name < prev.key.name {
			r.byPath[base] = u
		}
	}

	symIDs := make([]string, 0, len(r.snap.Symbols))
	for id := range r.snap.Symbols {
		symIDs = append(symIDs, id)
	}
	sort.Strings(symIDs)
	for _, id := range symIDs {
		sv := r.snap.Symbols[id]
		if !sv.Alive {
			continue
		}
		if sv.ParentID != nil {
			r.children[*sv.ParentID] = append(r.children[*sv.ParentID], id)
		}
		ci := r.ctrs[sv.ContainerID]
		if ci == nil || sv.ParentID != nil {
			continue // only top-level Go declarations become files
		}
		svCopy := sv
		sf := &symFile{sym: &svCopy, ctr: ci}
		r.files[id] = sf
		ci.unit.files = append(ci.unit.files, sf)
	}
	for _, u := range r.units {
		sort.Slice(u.files, func(i, j int) bool {
			a, b := u.files[i], u.files[j]
			if a.ctr.path != b.ctr.path {
				return a.ctr.path < b.ctr.path
			}
			ra, rb := a.ctr.ordering[a.sym.SymbolID], b.ctr.ordering[b.sym.SymbolID]
			if ra != rb {
				return ra < rb
			}
			return a.sym.SymbolID < b.sym.SymbolID
		})
		for _, sf := range u.files {
			r.parse(sf)
			for _, n := range sf.info.names {
				u.decls[n] = append(u.decls[n], sf.sym.SymbolID)
			}
			for _, m := range sf.info.methods {
				u.decls[m] = append(u.decls[m], sf.sym.SymbolID)
			}
		}
	}
}

func (r *Resolver) parseHeader(c *Container) *ctrInfo {
	p := path.Clean(strings.TrimPrefix(c.PathMeta, "./"))
	dir := path.Dir(p)
	if dir == "." {
		dir = ""
	}
	ci := &ctrInfo{
		id: c.ContainerID, path: p, dir: dir,
		isTest:   strings.HasSuffix(p, "_test.go"),
		ordering: map[string]int{},
	}
	for i, m := range c.Members {
		ci.ordering[m] = i
	}
	header := strings.Join(c.ExternalImports, "\n\n")
	if strings.TrimSpace(header) == "" {
		return ci
	}
	fset := token.NewFileSet()
	f, err := parser.ParseFile(fset, p, header, parser.ImportsOnly|parser.ParseComments)
	if err != nil || f.Name == nil {
		// Keep whatever package clause parses; drop unparseable imports.
		if f2, err2 := parser.ParseFile(fset, p, header, parser.PackageClauseOnly); err2 == nil && f2.Name != nil {
			ci.pkgName = f2.Name.Name
			ci.header = "package " + ci.pkgName + "\n"
		}
		return ci
	}
	ci.pkgName = f.Name.Name
	ci.header = header + "\n"
	for _, is := range f.Imports {
		ip, err := strconv.Unquote(is.Path.Value)
		if err != nil {
			continue
		}
		spec := importSpec{path: ip}
		if is.Name != nil {
			spec.name = is.Name.Name
		}
		ci.imports = append(ci.imports, spec)
	}
	return ci
}

// importPathOf maps a workspace directory to its Go import path.
func (r *Resolver) importPathOf(dir string) string {
	best := -1
	for i, m := range r.cfg.Modules {
		md := strings.Trim(m.Dir, "/")
		if md == "." {
			md = ""
		}
		if md != "" && dir != md && !strings.HasPrefix(dir, md+"/") {
			continue
		}
		if best < 0 || len(md) > len(strings.Trim(r.cfg.Modules[best].Dir, "/")) {
			best = i
		}
	}
	if best < 0 {
		return dir
	}
	m := r.cfg.Modules[best]
	md := strings.Trim(m.Dir, "/")
	if md == "." {
		md = ""
	}
	rel := strings.TrimPrefix(strings.TrimPrefix(dir, md), "/")
	if rel == "" {
		return m.Path
	}
	return m.Path + "/" + rel
}

// unitForImport resolves an import path to a workspace package.
func (r *Resolver) unitForImport(ip string) *unit {
	if u := r.byPath[ip]; u != nil {
		return u
	}
	if len(r.cfg.Modules) > 0 {
		return nil
	}
	var found *unit
	for p, u := range r.byPath {
		if p != "" && strings.HasSuffix(ip, "/"+p) {
			if found != nil {
				return nil // ambiguous
			}
			found = u
		}
	}
	return found
}

// parse renders sf as `header + body` and parses it.
func (r *Resolver) parse(sf *symFile) {
	if sf.file != nil || sf.parseErr != nil {
		return
	}
	sf.src = sf.ctr.header + "\n" + sf.sym.Body + "\n"
	f, err := parser.ParseFile(r.fset, sf.sym.SymbolID, sf.src, parser.AllErrors|parser.SkipObjectResolution)
	if err != nil {
		sf.parseErr = err
		sf.info = declInfoFromName(sf.sym)
		return
	}
	sf.file = f
	sf.info = declInfoOf(f)
}

// bodyDecls returns the declarations that come from the symbol body (not the header).
func bodyDecls(f *ast.File) []ast.Decl {
	var out []ast.Decl
	for _, d := range f.Decls {
		if g, ok := d.(*ast.GenDecl); ok && g.Tok == token.IMPORT {
			continue
		}
		out = append(out, d)
	}
	return out
}

func declInfoOf(f *ast.File) declInfo {
	di := declInfo{members: map[string][]string{}}
	for _, d := range bodyDecls(f) {
		switch d := d.(type) {
		case *ast.FuncDecl:
			if d.Recv != nil && len(d.Recv.List) > 0 {
				di.isMethod = true
				di.recvBase = recvBaseName(d.Recv.List[0].Type)
				di.methods = append(di.methods, di.recvBase+"."+d.Name.Name)
				continue
			}
			if d.Name.Name != "init" && d.Name.Name != "_" {
				di.names = append(di.names, d.Name.Name)
			}
		case *ast.GenDecl:
			for _, s := range d.Specs {
				switch s := s.(type) {
				case *ast.TypeSpec:
					di.names = append(di.names, s.Name.Name)
					switch t := s.Type.(type) {
					case *ast.InterfaceType:
						di.interfaces = append(di.interfaces, s.Name.Name)
						di.members[s.Name.Name] = fieldNames(t.Methods)
					case *ast.StructType:
						di.members[s.Name.Name] = fieldNames(t.Fields)
					}
				case *ast.ValueSpec:
					for _, n := range s.Names {
						if n.Name != "_" {
							di.names = append(di.names, n.Name)
						}
					}
				}
			}
		}
	}
	return di
}

func fieldNames(fl *ast.FieldList) []string {
	if fl == nil {
		return nil
	}
	var out []string
	for _, f := range fl.List {
		if len(f.Names) == 0 {
			if n := recvBaseName(f.Type); n != "" {
				out = append(out, n) // embedded
			}
			continue
		}
		for _, n := range f.Names {
			out = append(out, n.Name)
		}
	}
	return out
}

// declInfoFromName is the best-effort declaration summary of an unparseable body, taken from
// its display name (`F`, `T.M`, `(*T).M`).
func declInfoFromName(sv *SymbolVersion) declInfo {
	di := declInfo{members: map[string][]string{}}
	dn := sv.DisplayName
	if i := strings.Index(dn, "#"); i >= 0 {
		dn = dn[:i]
	}
	if i := strings.LastIndex(dn, "."); i >= 0 {
		recv := strings.Trim(dn[:i], "()*")
		if j := strings.Index(recv, "["); j >= 0 {
			recv = recv[:j]
		}
		di.isMethod = true
		di.recvBase = recv
		di.methods = []string{recv + "." + dn[i+1:]}
		return di
	}
	if token.IsIdentifier(dn) {
		di.names = []string{dn}
	}
	return di
}

func recvBaseName(e ast.Expr) string {
	for {
		switch t := e.(type) {
		case *ast.StarExpr:
			e = t.X
		case *ast.ParenExpr:
			e = t.X
		case *ast.IndexExpr:
			e = t.X
		case *ast.IndexListExpr:
			e = t.X
		case *ast.Ident:
			return t.Name
		case *ast.SelectorExpr:
			return t.Sel.Name
		default:
			return ""
		}
	}
}

// guessPkgName guesses the package name of an import path or directory (`go-yaml` -> `yaml`,
// `gopkg.in/yaml.v3` -> `yaml`, `x/foo/v2` -> `foo`).
func guessPkgName(p string) string {
	elems := strings.Split(strings.Trim(p, "/"), "/")
	last := elems[len(elems)-1]
	if len(elems) > 1 && isMajorVersion(last) {
		last = elems[len(elems)-2]
	}
	if i := strings.Index(last, ".v"); i > 0 {
		last = last[:i]
	}
	last = strings.TrimPrefix(last, "go-")
	last = strings.TrimSuffix(last, "-go")
	last = strings.TrimSuffix(last, ".go")
	var b strings.Builder
	for _, r := range last {
		switch {
		case r == '-' || r == '.':
			b.WriteRune('_')
		default:
			b.WriteRune(r)
		}
	}
	s := b.String()
	if !token.IsIdentifier(s) {
		return "main"
	}
	return s
}

func isMajorVersion(s string) bool {
	if len(s) < 2 || s[0] != 'v' {
		return false
	}
	_, err := strconv.Atoi(s[1:])
	return err == nil
}

// normalizedName lowercases s and drops everything but letters and digits.
func normalizedName(s string) string {
	var b strings.Builder
	for _, r := range strings.ToLower(s) {
		if (r >= 'a' && r <= 'z') || (r >= '0' && r <= '9') {
			b.WriteRune(r)
		}
	}
	return b.String()
}
