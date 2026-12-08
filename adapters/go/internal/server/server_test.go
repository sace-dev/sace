package server

import (
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"strings"
	"testing"

	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
)

// reply is the shape the Rust `StdioAdapter` decodes (`RpcResponse`).
type reply struct {
	ID     uint64          `json:"id"`
	Ok     bool            `json:"ok"`
	Result json.RawMessage `json:"result"`
	Error  *string         `json:"error"`
}

func serve(t *testing.T, b protocol.Backends, input string) []reply {
	t.Helper()
	var out bytes.Buffer
	s := New(b)
	s.Log = io.Discard
	if err := s.Serve(strings.NewReader(input), &out); err != nil {
		t.Fatalf("Serve: %v", err)
	}
	var replies []reply
	for _, line := range strings.Split(strings.TrimSuffix(out.String(), "\n"), "\n") {
		if line == "" {
			continue
		}
		var r reply
		if err := json.Unmarshal([]byte(line), &r); err != nil {
			t.Fatalf("reply is not one JSON object per line: %q: %v", line, err)
		}
		replies = append(replies, r)
	}
	return replies
}

func TestInitializeAndEOF(t *testing.T) {
	rs := serve(t, protocol.Backends{}, `{"jsonrpc":"2.0","id":7,"method":"initialize","params":{}}`) // no trailing newline
	if len(rs) != 1 || !rs[0].Ok || rs[0].ID != 7 {
		t.Fatalf("replies = %+v", rs)
	}
	var init protocol.InitializeResult
	if err := json.Unmarshal(rs[0].Result, &init); err != nil {
		t.Fatal(err)
	}
	if init.Language != "go" || init.Soundness != protocol.StaticSound || len(init.Methods) != len(protocol.Methods) {
		t.Fatalf("initialize = %+v", init)
	}
	if init.Backends == nil {
		t.Fatal("backends must be [] not null")
	}
}

func TestBadInputNeverDesyncs(t *testing.T) {
	in := "not json\n\n   \n" +
		`{"id":2,"method":"no_such_method","params":{}}` + "\n" +
		`{"id":3,"method":"import_repo","params":{"repo_root":"/x"}}` + "\n" +
		`{"id":4,"method":"validate_scoped","params":{"snapshot":{"snapshot_id":"","symbols":{},"containers":{}},"to_check":[]}}` + "\n" +
		`{"id":5,"method":"parse_symbol","params":"wrong type"}` + "\n"
	rs := serve(t, protocol.Backends{}, in)
	if len(rs) != 5 {
		t.Fatalf("want 5 replies (blank lines skipped), got %d: %+v", len(rs), rs)
	}
	wantIDs := []uint64{0, 2, 3, 4, 5}
	for i, r := range rs {
		if r.Ok || r.ID != wantIDs[i] || r.Error == nil || *r.Error == "" {
			t.Fatalf("reply %d = %+v, want ok:false id %d with error", i, r, wantIDs[i])
		}
	}
	if !strings.Contains(*rs[3].Error, `"check"`) {
		t.Fatalf("validate_scoped without a checker must fail closed, got %q", *rs[3].Error)
	}
}

func TestShutdownStopsLoop(t *testing.T) {
	in := `{"id":1,"method":"shutdown"}` + "\n" + `{"id":2,"method":"initialize"}` + "\n"
	rs := serve(t, protocol.Backends{}, in)
	if len(rs) != 1 || !rs[0].Ok || rs[0].ID != 1 {
		t.Fatalf("replies = %+v", rs)
	}
}

func TestLargeLine(t *testing.T) {
	body := strings.Repeat("x", 5<<20) // multi-megabyte bodies must not hit a scanner limit
	in := `{"id":1,"method":"parse_symbol","params":{"body":"` + body + `"}}` + "\n"
	rs := serve(t, protocol.Backends{Extractor: fakeExtractor{}}, in)
	if len(rs) != 1 || !rs[0].Ok {
		t.Fatalf("replies = %+v", rs)
	}
}

type fakeExtractor struct{}

func (fakeExtractor) ImportRepo(string, []string) (*protocol.Snapshot, error) {
	s := &protocol.Snapshot{}
	s.ComputeID()
	return s, nil
}
func (fakeExtractor) ImportFiles(string, []string, []string) (*protocol.Snapshot, error) {
	return nil, nil
}
func (fakeExtractor) ParseSymbol(body string) (*protocol.ParsedSymbol, error) {
	kind := "function"
	return &protocol.ParsedSymbol{Ok: len(body) > 0, Kind: &kind}, nil
}

type panickyRefs struct{}

func (panickyRefs) AnalyzeSymbol(*protocol.Snapshot, protocol.SymbolID) (*protocol.SymbolAnalysis, error) {
	panic("boom")
}

type erroringChecker struct{}

func (erroringChecker) ValidateScoped(*protocol.Snapshot, []protocol.SymbolID) ([]protocol.Diagnostic, error) {
	return nil, errors.New("go toolchain crashed")
}

func TestBackendFailuresBecomeErrorReplies(t *testing.T) {
	snap := `{"snapshot_id":"","symbols":{"a.go::F":{"symbol_id":"a.go::F","alive":true,"refs":[]}},"containers":{}}`
	in := `{"id":1,"method":"analyze_symbol","params":{"snapshot":` + snap + `,"symbol_id":"a.go::F"}}` + "\n" +
		`{"id":2,"method":"validate_scoped","params":{"snapshot":` + snap + `,"to_check":["a.go::F"]}}` + "\n" +
		`{"id":3,"method":"import_files","params":{"repo_root":"/r","files":["a.go"]}}` + "\n" +
		`{"id":4,"method":"import_repo","params":{"repo_root":"/r"}}` + "\n"
	rs := serve(t, protocol.Backends{Refs: panickyRefs{}, Checker: erroringChecker{}, Extractor: fakeExtractor{}}, in)
	if len(rs) != 4 {
		t.Fatalf("replies = %+v", rs)
	}
	if rs[0].Ok || !strings.Contains(*rs[0].Error, "boom") {
		t.Fatalf("panic must become ok:false: %+v", rs[0])
	}
	if rs[1].Ok || !strings.Contains(*rs[1].Error, "crashed") {
		t.Fatalf("checker error must fail closed: %+v", rs[1])
	}
	if rs[2].Ok {
		t.Fatalf("nil snapshot must be an error: %+v", rs[2])
	}
	if !rs[3].Ok || !strings.Contains(string(rs[3].Result), `"symbols":{}`) {
		t.Fatalf("import_repo = %+v (%s)", rs[3], rs[3].Result)
	}
}

func TestDefaults(t *testing.T) {
	snap := `{"snapshot_id":"","containers":{},"symbols":{` +
		`"a":{"symbol_id":"a","alive":true,"refs":[{"to":"t","kind":"Calls"}]},` +
		`"b":{"symbol_id":"b","alive":true,"refs":[{"to":"t","kind":"Unresolved"}]},` +
		`"c":{"symbol_id":"c","alive":true,"parent_id":"t","refs":[]},` +
		`"d":{"symbol_id":"d","alive":false,"refs":[{"to":"t","kind":"Calls"}]}}}`
	c := func(surface string) string {
		raw, _ := json.Marshal(protocol.NewContract("go", surface))
		return string(raw)
	}
	in := `{"id":1,"method":"impacted","params":{"snapshot":` + snap + `,"target":"t"}}` + "\n" +
		`{"id":2,"method":"classify_compat","params":{"old":` + c("func F()") + `,"new":` + c("func F()") + `}}` + "\n" +
		`{"id":3,"method":"classify_compat","params":{"old":` + c("func F()") + `,"new":` + c("func F(int)") + `}}` + "\n" +
		`{"id":4,"method":"compute_derived_writes","params":{"snapshot":` + snap + `,"writes":{}}}` + "\n"
	rs := serve(t, protocol.Backends{}, in)
	want := []string{
		`{"impacted":["a","c"]}`,
		`{"compat":"Identical"}`,
		`{"compat":"Unknown"}`,
		`{"derived_writes":{}}`,
	}
	for i, r := range rs {
		if !r.Ok || string(r.Result) != want[i] {
			t.Fatalf("reply %d = %s (ok=%v), want %s", i, r.Result, r.Ok, want[i])
		}
	}
}
