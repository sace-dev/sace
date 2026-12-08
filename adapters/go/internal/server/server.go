// Package server is the stdio request loop of `sace-adapter-go`: it reads one JSON request per
// line, dispatches it to the registered protocol.Backends, and writes one JSON response per line.
//
// It never panics out of a request (a panicking backend becomes an `ok:false` reply), never lets
// a backend write to stdout, and returns cleanly on stdin EOF or a `shutdown` request.
package server

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"runtime/debug"
	"sort"

	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
)

// Engine is the `engine` tag reported by `validate_scoped`.
const Engine = "go/types"

// Server dispatches requests to a fixed set of backends.
type Server struct {
	backends protocol.Backends
	// Log receives diagnostics (never stdout, which carries the protocol). Defaults to stderr.
	Log io.Writer
}

// New returns a server for b (optional roles are filled via b.WithFallbacks()).
func New(b protocol.Backends) *Server {
	return &Server{backends: b.WithFallbacks(), Log: os.Stderr}
}

// Serve answers requests from r on w until EOF, a `shutdown` request, or a read/write error.
// It returns nil on EOF and on `shutdown`. Lines of any length are accepted (snapshots can be
// many megabytes); blank lines are skipped.
func (s *Server) Serve(r io.Reader, w io.Writer) error {
	in := bufio.NewReaderSize(r, 1<<20)
	out := bufio.NewWriterSize(w, 1<<16)
	for {
		line, readErr := in.ReadBytes('\n')
		if trimmed := bytes.TrimSpace(line); len(trimmed) > 0 {
			resp, stop := s.HandleLine(trimmed)
			if err := writeResponse(out, resp); err != nil {
				return fmt.Errorf("write response: %w", err)
			}
			if stop {
				return nil
			}
		}
		if readErr != nil {
			if errors.Is(readErr, io.EOF) {
				return nil
			}
			return fmt.Errorf("read request: %w", readErr)
		}
	}
}

// HandleLine decodes and answers one request line. stop is true after `shutdown`.
func (s *Server) HandleLine(line []byte) (resp protocol.Response, stop bool) {
	var req protocol.Request
	if err := json.Unmarshal(line, &req); err != nil {
		return errorResponse(0, fmt.Sprintf("invalid request: %v", err)), false
	}
	return s.Handle(req), req.Method == protocol.MethodShutdown
}

// Handle answers one decoded request, converting errors and panics into `ok:false` replies.
func (s *Server) Handle(req protocol.Request) (resp protocol.Response) {
	defer func() {
		if p := recover(); p != nil {
			msg := fmt.Sprintf("%s panicked: %v\n%s", req.Method, p, debug.Stack())
			s.logf("%s", msg)
			resp = errorResponse(req.ID, msg)
		}
	}()
	result, err := s.dispatch(req.Method, req.Params)
	if err != nil {
		if isBestEffort(req.Method) {
			s.logf("%s failed (the SACE core treats this as an empty result): %v", req.Method, err)
		}
		return errorResponse(req.ID, err.Error())
	}
	return protocol.Response{ID: req.ID, Ok: true, Result: result}
}

// isBestEffort lists methods whose errors the Rust client silently maps to an empty result, so
// they are worth logging here.
func isBestEffort(method string) bool {
	switch method {
	case protocol.MethodImpacted, protocol.MethodClassifyCompat, protocol.MethodComputeDerivedWrites:
		return true
	}
	return false
}

func (s *Server) dispatch(method string, raw json.RawMessage) (any, error) {
	b := s.backends
	switch method {
	case protocol.MethodInitialize:
		var p protocol.InitializeParams
		if err := decode(raw, &p); err != nil {
			return nil, err
		}
		return protocol.InitializeResult{
			Name:            protocol.AdapterName,
			Version:         protocol.AdapterVersion,
			Language:        protocol.Language,
			ProtocolVersion: protocol.ProtocolVersion,
			Soundness:       protocol.StaticSound,
			Methods:         append([]string(nil), protocol.Methods...),
			Backends:        nonNil(b.Names()),
		}, nil

	case protocol.MethodShutdown:
		return struct{}{}, nil

	case protocol.MethodImportRepo:
		var p protocol.ImportRepoParams
		if err := decode(raw, &p); err != nil {
			return nil, err
		}
		if b.Extractor == nil {
			return nil, missing("extract", method)
		}
		return nonNilSnapshot(b.Extractor.ImportRepo(p.RepoRoot, p.Files))

	case protocol.MethodImportFiles:
		var p protocol.ImportFilesParams
		if err := decode(raw, &p); err != nil {
			return nil, err
		}
		if b.Extractor == nil {
			return nil, missing("extract", method)
		}
		return nonNilSnapshot(b.Extractor.ImportFiles(p.RepoRoot, nonNil(p.Files), p.WorkspaceFiles))

	case protocol.MethodParseSymbol:
		var p protocol.ParseSymbolParams
		if err := decode(raw, &p); err != nil {
			return nil, err
		}
		if b.Extractor == nil {
			return nil, missing("extract", method)
		}
		parsed, err := b.Extractor.ParseSymbol(p.Body)
		if err != nil {
			return nil, err
		}
		if parsed == nil {
			return nil, fmt.Errorf("%s: backend returned no result", method)
		}
		return parsed, nil

	case protocol.MethodAnalyzeSymbol, protocol.MethodResolveAndExtract, protocol.MethodExtractContract:
		var p protocol.AnalyzeSymbolParams
		if err := decode(raw, &p); err != nil {
			return nil, err
		}
		if b.Refs == nil {
			return nil, missing("refs", method)
		}
		if _, ok := p.Snapshot.Symbols[p.SymbolID]; !ok {
			return nil, fmt.Errorf("%s: unknown symbol_id %q", method, p.SymbolID)
		}
		a, err := b.Refs.AnalyzeSymbol(&p.Snapshot, p.SymbolID)
		if err != nil {
			return nil, err
		}
		if a == nil {
			return nil, fmt.Errorf("%s: backend returned no result", method)
		}
		if method == protocol.MethodExtractContract {
			return protocol.ExtractContractResult{Contract: a.Contract}, nil
		}
		return a, nil

	case protocol.MethodProjectContainer:
		var p protocol.ProjectContainerParams
		if err := decode(raw, &p); err != nil {
			return nil, err
		}
		if b.Projector == nil {
			return nil, missing("project", method)
		}
		if _, ok := p.Snapshot.Containers[p.ContainerID]; !ok {
			return nil, fmt.Errorf("%s: unknown container_id %q", method, p.ContainerID)
		}
		pc, err := b.Projector.ProjectContainer(&p.Snapshot, p.ContainerID)
		if err != nil {
			return nil, err
		}
		if pc == nil {
			return nil, fmt.Errorf("%s: backend returned no result", method)
		}
		return pc, nil

	case protocol.MethodValidateScoped:
		var p protocol.ValidateScopedParams
		if err := decode(raw, &p); err != nil {
			return nil, err
		}
		// Fail closed: with no checker, every commit is rejected rather than silently accepted.
		if b.Checker == nil {
			return nil, missing("check", method)
		}
		diags, err := b.Checker.ValidateScoped(&p.Snapshot, nonNil(p.ToCheck))
		if err != nil {
			return nil, err
		}
		return protocol.ValidateScopedResult{
			Diagnostics: diags,
			Engine:      Engine,
			Soundness:   protocol.StaticSound,
		}, nil

	case protocol.MethodImpacted:
		var p protocol.ImpactedParams
		if err := decode(raw, &p); err != nil {
			return nil, err
		}
		if b.Impacter == nil {
			return protocol.ImpactedResult{Impacted: DefaultImpacted(&p.Snapshot, p.Target)}, nil
		}
		ids, err := b.Impacter.Impacted(&p.Snapshot, p.Target)
		if err != nil {
			return nil, err
		}
		return protocol.ImpactedResult{Impacted: ids}, nil

	case protocol.MethodComputeDerivedWrites:
		var p protocol.ComputeDerivedWritesParams
		if err := decode(raw, &p); err != nil {
			return nil, err
		}
		if b.DerivedWriter == nil {
			return protocol.ComputeDerivedWritesResult{}, nil
		}
		dw, err := b.DerivedWriter.ComputeDerivedWrites(&p.Snapshot, p.Writes)
		if err != nil {
			return nil, err
		}
		return protocol.ComputeDerivedWritesResult{DerivedWrites: dw}, nil

	case protocol.MethodClassifyCompat:
		var p protocol.ClassifyCompatParams
		if err := decode(raw, &p); err != nil {
			return nil, err
		}
		if b.Contracts == nil {
			return protocol.ClassifyCompatResult{Compat: DefaultClassifyCompat(p.Old, p.New)}, nil
		}
		return protocol.ClassifyCompatResult{Compat: b.Contracts.ClassifyCompat(p.Old, p.New)}, nil

	case protocol.MethodRenameSymbolBody:
		var p protocol.RenameSymbolBodyParams
		if err := decode(raw, &p); err != nil {
			return nil, err
		}
		if b.Renamer == nil {
			return nil, missing("rename", method)
		}
		body, n, err := b.Renamer.RenameSymbolBody(p.Body, p.OldName, p.NewName, p.IsDefinition)
		if err != nil {
			return nil, err
		}
		return protocol.RenameSymbolBodyResult{Body: body, Replacements: n}, nil

	case protocol.MethodPlanMoveContainers:
		var p protocol.PlanMoveContainersParams
		if err := decode(raw, &p); err != nil {
			return nil, err
		}
		if b.MovePlanner == nil {
			return nil, missing("move", method)
		}
		plan, err := b.MovePlanner.PlanMoveContainers(&p.Snapshot, nonNil(p.Moves))
		if err != nil {
			return nil, err
		}
		if plan == nil {
			return protocol.MovePlan{}, nil
		}
		return plan, nil

	default:
		return nil, fmt.Errorf("unknown method: %s", method)
	}
}

// DefaultImpacted is the edge-based reverse impact the core assumes when an adapter does not
// override it: every live symbol with a resolved edge to target, plus target's structural
// children. Sorted, never nil.
func DefaultImpacted(snap *protocol.Snapshot, target protocol.SymbolID) []protocol.SymbolID {
	out := []protocol.SymbolID{}
	for id, sv := range snap.Symbols {
		if !sv.Alive {
			continue
		}
		hit := sv.ParentID != nil && *sv.ParentID == target
		for _, e := range sv.Refs {
			if hit {
				break
			}
			hit = e.To == target && e.Kind != protocol.EdgeUnresolved
		}
		if hit {
			out = append(out, id)
		}
	}
	sort.Strings(out)
	return out
}

// DefaultClassifyCompat is used when no ContractEngine is registered: identical surfaces are
// Identical, anything else is Unknown (the core then treats the change conservatively).
func DefaultClassifyCompat(old, new protocol.Contract) protocol.CompatClass {
	if old.Language == new.Language && old.Surface == new.Surface {
		return protocol.CompatIdentical
	}
	return protocol.CompatUnknown
}

// decode unmarshals params; absent or null params leave v at its zero value.
func decode(raw json.RawMessage, v any) error {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || bytes.Equal(trimmed, []byte("null")) {
		return nil
	}
	if err := json.Unmarshal(trimmed, v); err != nil {
		return fmt.Errorf("invalid params: %w", err)
	}
	return nil
}

func missing(role, method string) error {
	return fmt.Errorf("%s: no %q backend is registered in %s", method, role, protocol.AdapterName)
}

func nonNilSnapshot(s *protocol.Snapshot, err error) (any, error) {
	if err != nil {
		return nil, err
	}
	if s == nil {
		return nil, errors.New("backend returned no snapshot")
	}
	return s, nil
}

func nonNil[T any](s []T) []T {
	if s == nil {
		return []T{}
	}
	return s
}

func errorResponse(id uint64, msg string) protocol.Response {
	if msg == "" {
		msg = "unknown adapter error"
	}
	return protocol.Response{ID: id, Ok: false, Error: msg}
}

// writeResponse writes resp as exactly one line and flushes. If the result cannot be encoded,
// an `ok:false` reply with the same id is written instead, so the client never desyncs.
func writeResponse(w *bufio.Writer, resp protocol.Response) error {
	line, err := encodeLine(resp)
	if err != nil {
		line, err = encodeLine(errorResponse(resp.ID, fmt.Sprintf("unserializable result: %v", err)))
		if err != nil {
			return err
		}
	}
	if _, err := w.Write(line); err != nil {
		return err
	}
	return w.Flush()
}

func encodeLine(v any) ([]byte, error) {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(v); err != nil { // Encode appends exactly one '\n'.
		return nil, err
	}
	return buf.Bytes(), nil
}

func (s *Server) logf(format string, args ...any) {
	if s.Log == nil {
		return
	}
	fmt.Fprintf(s.Log, "[%s] "+format+"\n", append([]any{protocol.AdapterName}, args...)...)
}
