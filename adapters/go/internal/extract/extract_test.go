package extract

import (
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"testing"
)

const serverSrc = `// Copyright 2026 Example. All rights reserved.

//go:build linux && !race
// +build linux,!race

// Package server serves things.
package server // trailing package note

// cgo-free preamble comment for net/http.
import "net/http"

import (
	"fmt"
	alias "strings" // why alias
	_ "embed"
)

// floating comment that is not a doc comment

// Server handles requests.
//
//go:generate stringer
type Server struct {
	addr string // listen address
}

// Serve starts the server.
func (s *Server) Serve() error { return http.ListenAndServe(s.addr, nil) }

func (s Server) Addr() string { return alias.ToUpper(s.addr) } // value receiver

func (l *list[K, V]) Len() int { return 0 }

type list[K comparable, V any] struct{}

// Mode enumerates modes.
const (
	ModeA Mode = iota
	ModeB
)

const single = 1

var (
	// Default is the default server.
	Default = &Server{}
)

var a, b int = 1, 2

// Handler is an alias.
type Handler = http.Handler

type Mode int

type Doer interface{ Do() }

type (
	x int
	y string
)

func init() {}

func init() { fmt.Println() }

var _ Doer = (*doer)(nil)

var _ = 3

func helper() {}
`

func mustExtract(t *testing.T, path, src string) *File {
	t.Helper()
	f, err := ExtractFile(path, []byte(src))
	if err != nil {
		t.Fatalf("ExtractFile: %v", err)
	}
	if got := Reassemble(f); got != src {
		t.Fatalf("round trip mismatch:\n--- got ---\n%s\n--- want ---\n%s", got, src)
	}
	if got := JoinHeader(f.ExternalImports, f.HeaderSeparators); got != f.Header {
		t.Fatalf("header join mismatch:\n%q\nvs\n%q", got, f.Header)
	}
	return f
}

func byName(f *File) map[string]*Symbol {
	m := map[string]*Symbol{}
	for _, s := range f.Symbols {
		m[s.DisplayName] = s
	}
	return m
}

func TestContainerMetadata(t *testing.T) {
	f := mustExtract(t, "pkg/server/server.go", serverSrc)
	if f.Package != "server" || f.PackageLine != 7 || f.IsTestFile {
		t.Fatalf("package=%q line=%d test=%v", f.Package, f.PackageLine, f.IsTestFile)
	}
	wantBuild := []string{"//go:build linux && !race", "// +build linux,!race"}
	if !reflect.DeepEqual(f.BuildConstraints, wantBuild) {
		t.Fatalf("build constraints = %q", f.BuildConstraints)
	}
	wantImports := []Import{
		{Path: "net/http", Line: 10},
		{Path: "fmt", Line: 13},
		{Name: "alias", Path: "strings", Line: 14},
		{Name: "_", Path: "embed", Line: 15},
	}
	if !reflect.DeepEqual(f.Imports, wantImports) {
		t.Fatalf("imports = %+v", f.Imports)
	}
	wantChunks := []string{
		"// Copyright 2026 Example. All rights reserved.",
		"//go:build linux && !race\n// +build linux,!race",
		"// Package server serves things.\npackage server // trailing package note",
		"// cgo-free preamble comment for net/http.\nimport \"net/http\"",
		"import (\n\t\"fmt\"\n\talias \"strings\" // why alias\n\t_ \"embed\"\n)",
	}
	if !reflect.DeepEqual(f.ExternalImports, wantChunks) {
		t.Fatalf("external imports =\n%q", f.ExternalImports)
	}
	// gofmt-canonical join reproduces this (gofmt'd) header exactly as well.
	if JoinHeader(f.ExternalImports, nil) != f.Header {
		t.Fatalf("canonical header join differs")
	}
}

func TestSymbols(t *testing.T) {
	f := mustExtract(t, "pkg/server/server.go", serverSrc)
	var names []string
	for i, s := range f.Symbols {
		names = append(names, s.DisplayName)
		if s.OrderRank != uint64(i) {
			t.Fatalf("%s order_rank=%d want %d", s.DisplayName, s.OrderRank, i)
		}
	}
	want := []string{
		"Server", "(*Server).Serve", "Server.Addr", "(*list).Len", "list", "ModeA", "single",
		"Default", "a", "Handler", "Mode", "Doer", "x", "init", "init#2", "_", "_#2", "helper",
	}
	if !reflect.DeepEqual(names, want) {
		t.Fatalf("display names =\n%q", names)
	}
	m := byName(f)
	type exp struct {
		kind, ns, vis string
		line          int
	}
	checks := map[string]exp{
		"Server":          {KindStruct, NamespaceType, VisibilityPublic, 23},
		"(*Server).Serve": {KindMethod, NamespaceValue, VisibilityPublic, 28},
		"Server.Addr":     {KindMethod, NamespaceValue, VisibilityPublic, 30},
		"(*list).Len":     {KindMethod, NamespaceValue, VisibilityInternal, 32},
		"list":            {KindStruct, NamespaceType, VisibilityInternal, 34},
		"ModeA":           {KindConstGroup, NamespaceValue, VisibilityPublic, 37},
		"single":          {KindConst, NamespaceValue, VisibilityInternal, 42},
		"Default":         {KindVar, NamespaceValue, VisibilityPublic, 44},
		"a":               {KindVarGroup, NamespaceValue, VisibilityInternal, 49},
		"Handler":         {KindTypeAlias, NamespaceType, VisibilityPublic, 52},
		"Mode":            {KindType, NamespaceType, VisibilityPublic, 54},
		"Doer":            {KindInterface, NamespaceType, VisibilityPublic, 56},
		"x":               {KindTypeGroup, NamespaceType, VisibilityInternal, 58},
		"init#2":          {KindFunction, NamespaceValue, VisibilityInternal, 65},
		"helper":          {KindFunction, NamespaceValue, VisibilityInternal, 71},
	}
	for name, e := range checks {
		s := m[name]
		if s == nil {
			t.Fatalf("missing %s", name)
		}
		if s.Kind != e.kind || s.Namespace != e.ns || s.Visibility != e.vis || s.SourceLine != e.line {
			t.Errorf("%s: got kind=%s ns=%s vis=%s line=%d, want %+v", name, s.Kind, s.Namespace, s.Visibility, s.SourceLine, e)
		}
	}
	if s := m["(*Server).Serve"]; s.Receiver != "*Server" || s.ReceiverType != "Server" || s.Name != "Serve" {
		t.Errorf("receiver = %q / %q", s.Receiver, s.ReceiverType)
	}
	if s := m["(*list).Len"]; s.Receiver != "*list" {
		t.Errorf("generic receiver = %q", s.Receiver)
	}
	if got := m["ModeA"].Names; !reflect.DeepEqual(got, []string{"ModeA", "ModeB"}) {
		t.Errorf("group names = %q", got)
	}
	if got := m["a"].Names; !reflect.DeepEqual(got, []string{"a", "b"}) {
		t.Errorf("var names = %q", got)
	}
	// Docs: cleaned, directives dropped, floating comments not a doc but kept in the body.
	if d := m["Server"].Doc; d != "Server handles requests." {
		t.Errorf("Server doc = %q", d)
	}
	if b := m["Server"].Body; !strings.HasPrefix(b, "// floating comment") || m["Server"].BodyLine != 18 {
		t.Errorf("Server body/line = %d %q", m["Server"].BodyLine, b)
	}
	if d := m["Default"].Doc; d != "Default is the default server." {
		t.Errorf("Default doc (spec doc in single-spec group) = %q", d)
	}
	if d := m["ModeA"].Doc; d != "Mode enumerates modes." {
		t.Errorf("ModeA doc = %q", d)
	}
	if b := m["Server.Addr"].Body; !strings.HasSuffix(b, "} // value receiver") {
		t.Errorf("trailing comment not attached: %q", b)
	}
	if m["Server.Addr"].Leading != "\n\n" {
		t.Errorf("leading = %q", m["Server.Addr"].Leading)
	}
	// Surfaces: no comments, no bodies, typed var values dropped, const values kept.
	if s := m["(*Server).Serve"].Surface; s != "func (s *Server) Serve() error" {
		t.Errorf("Serve surface = %q", s)
	}
	if s := m["Server"].Surface; strings.Contains(s, "//") || !strings.Contains(s, "addr string") {
		t.Errorf("Server surface = %q", s)
	}
	if s := m["a"].Surface; s != "var a, b int" {
		t.Errorf("typed var surface = %q", s)
	}
	if s := m["single"].Surface; s != "const single = 1" {
		t.Errorf("const surface = %q", s)
	}
}

func TestTestFunctions(t *testing.T) {
	src := `package server_test

import (
	"testing"
	tt "testing"
)

func TestServe(t *testing.T) {}
func Test(t *testing.T) {}
func Testify(t *testing.T) {}
func TestWrongSig(x int) {}
func Test_under(t *tt.T) {}
func BenchmarkServe(b *testing.B) {}
func FuzzParse(f *testing.F) {}
func ExampleServer_Serve() {}
func ExampleBad(x int) {}
func TestMain(m *testing.M) {}
func (s suite) TestMethod(t *testing.T) {}
func helper(t *testing.T) {}
`
	f := mustExtract(t, "pkg/server/server_test.go", src)
	if !f.IsTestFile || f.Package != "server_test" {
		t.Fatalf("test file metadata: %+v", f)
	}
	got := map[string]string{}
	for _, s := range f.Symbols {
		got[s.DisplayName] = s.TestKind
	}
	want := map[string]string{
		"TestServe": TestKindTest, "Test": TestKindTest, "Testify": "", "TestWrongSig": "",
		"Test_under": TestKindTest, "BenchmarkServe": TestKindBenchmark, "FuzzParse": TestKindFuzz,
		"ExampleServer_Serve": TestKindExample, "ExampleBad": "", "TestMain": TestKindMain,
		"suite.TestMethod": "", "helper": "",
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("test kinds =\n%v\nwant\n%v", got, want)
	}
	// Same names outside a _test.go file are never tagged.
	g := mustExtract(t, "pkg/server/server.go", src)
	for _, s := range g.Symbols {
		if s.TestKind != "" {
			t.Fatalf("%s tagged in non-test file", s.DisplayName)
		}
	}
}

func TestEdgeCases(t *testing.T) {
	cases := map[string]string{
		"package only":          "package p\n",
		"no trailing newline":   "package p\nfunc f() {}",
		"trailing comment":      "package p\n\nfunc f() {}\n\n// the end\n",
		"crlf":                  "package p\r\n\r\n// F doc.\r\nfunc F() {}\r\n",
		"bom":                   "\uFEFFpackage p\n\nfunc f() {}\n",
		"same line decls":       "package p\nfunc a() {}; func b() {}\n",
		"block comment trailer": "package p\n\nvar v = 1 /* a */ /* b */\n\nvar w = 2\n",
		"comment before import": "package p\n\n// floating\n\n// doc\nimport \"fmt\"\n\nvar _ = fmt.Sprint\n",
		"cgo preamble":          "package p\n\n/*\n#include <stdio.h>\n*/\nimport \"C\"\n\nfunc f() {}\n",
		"empty groups":          "package p\n\nconst ()\n\ntype ()\n",
	}
	for name, src := range cases {
		t.Run(name, func(t *testing.T) { mustExtract(t, "p.go", src) })
	}
	f := mustExtract(t, "p.go", cases["trailing comment"])
	if f.Trailer != "\n\n// the end\n" {
		t.Fatalf("trailer = %q", f.Trailer)
	}
	f = mustExtract(t, "p.go", cases["crlf"])
	if f.Symbols[0].Doc != "F doc." {
		t.Fatalf("crlf doc = %q", f.Symbols[0].Doc)
	}
	f = mustExtract(t, "p.go", cases["block comment trailer"])
	if f.Symbols[0].Body != "var v = 1 /* a */ /* b */" {
		t.Fatalf("body = %q", f.Symbols[0].Body)
	}
	f = mustExtract(t, "p.go", cases["cgo preamble"])
	if len(f.ExternalImports) != 2 || !strings.HasPrefix(f.ExternalImports[1], "/*\n#include") {
		t.Fatalf("cgo chunks = %q", f.ExternalImports)
	}
}

func TestParseError(t *testing.T) {
	_, err := ExtractFile("bad.go", []byte("package p\n\nfunc f( {\n"))
	pe, ok := err.(*ParseError)
	if !ok || pe.Line != 3 {
		t.Fatalf("err = %#v", err)
	}
}

func TestParseSymbolMatchesImport(t *testing.T) {
	f := mustExtract(t, "pkg/server/server.go", serverSrc)
	for _, s := range f.Symbols {
		p := ParseSymbol(s.Body, f.Path)
		if !p.OK {
			t.Fatalf("%s: %+v", s.DisplayName, p.SyntaxError)
		}
		base, _, _ := strings.Cut(s.DisplayName, "#")
		if p.Kind != s.Kind || p.DisplayName != base || p.Namespace != s.Namespace ||
			p.Visibility != s.Visibility || *p.Doc != s.Doc || p.Contract.Surface != s.Surface {
			t.Errorf("%s: parse_symbol %+v disagrees with import %+v", s.DisplayName, p, s)
		}
		if p.Contract.ContractHash != ContractHash(Language, s.Surface) || p.Contract.Language != "go" {
			t.Errorf("%s: contract = %+v", s.DisplayName, p.Contract)
		}
		if want := s.SourceLine - s.BodyLine + 1; p.DeclLine != want {
			t.Errorf("%s: decl line %d want %d", s.DisplayName, p.DeclLine, want)
		}
	}
	p := ParseSymbol("// TestX checks.\nfunc TestX(t *testing.T) {}", "a_test.go")
	if !p.OK || p.TestKind != TestKindTest || *p.Doc != "TestX checks." || p.DeclLine != 2 {
		t.Fatalf("test symbol = %+v", p)
	}
	if p := ParseSymbol("func TestX(t *testing.T) {}", "a.go"); p.TestKind != "" {
		t.Fatalf("non-test path tagged: %+v", p)
	}
}

func TestParseSymbolRejects(t *testing.T) {
	cases := map[string]int{
		"func f() {}\nfunc g() {}":        2,
		"func f( {":                       1,
		"import \"fmt\"":                  1,
		"// just a comment":               1,
		"":                                1,
		"\n\nfunc f() {\n\treturn 1 +\n}": 5,
		"package q\nfunc f() {}":          1,
	}
	for body, line := range cases {
		p := ParseSymbol(body, "")
		if p.OK || p.SyntaxError == nil || p.SyntaxError.Line != line {
			t.Errorf("%q: got %+v (line want %d)", body, p.SyntaxError, line)
		}
	}
}

func TestContractHashMatchesRust(t *testing.T) {
	// sace_model::Contract::new("go", "func F()") == sha256("go\x00func F()").
	const want = "59f3fe7cfc1c63cb797b0540ddee1b413db138f516512a3142ab89d6dec93a89"
	if got := ContractHash("go", "func F()"); got != want {
		t.Fatalf("hash = %s", got)
	}
}

func TestWalkAndExtractRepo(t *testing.T) {
	root := t.TempDir()
	write := func(rel, content string) {
		p := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	write("main.go", "package main\n\nfunc main() {}\n")
	write("pkg/a/a.go", "package a\n\nfunc A() {}\n")
	write("pkg/a/a_test.go", "package a\n\nimport \"testing\"\n\nfunc TestA(t *testing.T) {}\n")
	write("pkg/a/bad.go", "package a\n\nfunc (\n")
	for _, skip := range []string{".git/x.go", "vendor/v/v.go", "node_modules/n/n.go", "pkg/a/testdata/t.go", "_tools/t.go", "dist/d.go", "target/t.go", "gen/g.go"} {
		write(skip, "package x\n")
	}
	write("pkg/a/README.md", "# not go\n")
	if err := os.Symlink(filepath.Join(root, "main.go"), filepath.Join(root, "link.go")); err != nil {
		t.Fatal(err)
	}
	paths, err := WalkGoFiles(root, WalkOptions{ExtraExcludes: []string{"gen"}})
	if err != nil {
		t.Fatal(err)
	}
	want := []string{"_tools/t.go", "dist/d.go", "main.go", "pkg/a/a.go", "pkg/a/a_test.go", "pkg/a/bad.go", "pkg/a/testdata/t.go", "target/t.go", "vendor/v/v.go"}
	if !reflect.DeepEqual(paths, want) {
		t.Fatalf("paths = %q", paths)
	}
	files, bad, err := ExtractRepo(root, WalkOptions{ExtraExcludes: []string{"gen"}})
	if err != nil {
		t.Fatal(err)
	}
	if len(files) != len(want)-1 || len(bad) != 1 || bad[0].Path != "pkg/a/bad.go" || bad[0].Line != 3 {
		t.Fatalf("files=%d bad=%+v", len(files), bad)
	}
	if files[4].Symbols[0].TestKind != TestKindTest {
		t.Fatalf("TestA not tagged: %+v", files[4].Symbols[0])
	}
}

// TestRoundTripGoroot extracts a slice of the Go standard library and checks the byte-exact
// round trip and ParseSymbol/import agreement on every declaration.
func TestRoundTripGoroot(t *testing.T) {
	root := filepath.Join(runtime.GOROOT(), "src")
	dirs := []string{"go/ast", "go/parser", "go/printer", "net/http", "strings", "sync", "testing", "encoding/json"}
	if os.Getenv("SACE_GO_FULL_GOROOT") == "1" { // exhaustive sweep, opt-in
		dirs = nil
		_ = filepath.WalkDir(root, func(p string, d os.DirEntry, err error) error {
			if err == nil && d.IsDir() && d.Name() != "testdata" {
				rel, _ := filepath.Rel(root, p)
				dirs = append(dirs, filepath.ToSlash(rel))
			} else if err == nil && d.IsDir() {
				return filepath.SkipDir
			}
			return nil
		})
	}
	n := 0
	for _, d := range dirs {
		dir := filepath.Join(root, filepath.FromSlash(d))
		entries, err := os.ReadDir(dir)
		if err != nil {
			t.Skipf("GOROOT source not available: %v", err)
		}
		for _, e := range entries {
			if e.IsDir() || !strings.HasSuffix(e.Name(), ".go") {
				continue
			}
			src, err := os.ReadFile(filepath.Join(dir, e.Name()))
			if err != nil {
				t.Fatal(err)
			}
			if _, err := ExtractFile(e.Name(), src); err != nil {
				continue // intentionally invalid sources exist outside testdata in a few places
			}
			f := mustExtract(t, d+"/"+e.Name(), string(src))
			for _, s := range f.Symbols {
				p := ParseSymbol(s.Body, f.Path)
				base, _, _ := strings.Cut(s.DisplayName, "#")
				if !p.OK || p.DisplayName != base || p.Kind != s.Kind || p.Contract.Surface != s.Surface || *p.Doc != s.Doc || p.TestKind != s.TestKind {
					t.Fatalf("%s %s: parse_symbol disagrees: %+v", f.Path, s.DisplayName, p)
				}
			}
			n++
		}
	}
	if n == 0 {
		t.Skip("no GOROOT files found")
	}
}
