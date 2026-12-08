//go:build !sace_nobackends

package main

import (
	"os"
	"path/filepath"
	"sort"

	"github.com/brytoncooper/sace/adapters/go/internal/contract"
	"github.com/brytoncooper/sace/adapters/go/internal/extract"
	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
	"github.com/brytoncooper/sace/adapters/go/internal/refs"
)

// extractBridge implements protocol.Extractor: internal/extract splits files into containers and
// lossless top-level symbols, internal/contract computes their contracts and internal/refs their
// dependency edges.
type extractBridge struct{ st *state }

func workspacePaths(root string, manifest []string) ([]string, error) {
	if manifest != nil {
		return extract.SelectGoFiles(root, manifest), nil
	}
	return extract.WalkGoFiles(root, extract.WalkOptions{})
}

func (b extractBridge) ImportRepo(repoRoot string, manifest []string) (*protocol.Snapshot, error) {
	root, err := b.st.setRoot(repoRoot, manifest)
	if err != nil {
		return nil, err
	}
	paths, err := workspacePaths(root, manifest)
	if err != nil {
		return nil, err
	}
	return b.build(root, paths), nil
}

// ImportFiles resolves references against the entire eligible workspace, while emitting only
// the requested containers.
func (b extractBridge) ImportFiles(repoRoot string, relPaths, manifest []string) (*protocol.Snapshot, error) {
	root, err := b.st.setRoot(repoRoot, manifest)
	if err != nil {
		return nil, err
	}
	paths, err := workspacePaths(root, manifest)
	if err != nil {
		return nil, err
	}
	want := map[string]bool{}
	for _, p := range extract.SelectGoFiles(root, relPaths) {
		want[p] = true
	}
	snap := b.build(root, paths)
	for cid, c := range snap.Containers {
		if !want[c.PathMeta] {
			delete(snap.Containers, cid)
		}
	}
	for sid, sv := range snap.Symbols {
		if _, ok := snap.Containers[sv.ContainerID]; !ok {
			delete(snap.Symbols, sid)
		}
	}
	snap.ComputeID()
	return snap, nil
}

// build extracts paths (repo-relative, under root) into a fully hashed snapshot. A file that
// cannot be read or parsed is logged and left out: it stays untouched on disk, and the type
// checker reports it if a checked package depends on it.
func (b extractBridge) build(root string, paths []string) *protocol.Snapshot {
	snap := &protocol.Snapshot{
		Symbols:    map[protocol.SymbolID]protocol.SymbolVersion{},
		Containers: map[protocol.ContainerID]protocol.Container{},
	}
	for _, rel := range paths {
		src, err := os.ReadFile(filepath.Join(root, filepath.FromSlash(rel)))
		if err != nil {
			logf("import: skipping %s: %v", rel, err)
			continue
		}
		f, err := extract.ExtractFile(rel, src)
		if err != nil {
			logf("import: skipping unparsable %s: %v", rel, err)
			continue
		}
		cid := containerID(rel)
		ctr := protocol.Container{
			ContainerID:     cid,
			Language:        protocol.Language,
			Kind:            "module",
			PathMeta:        rel,
			Members:         []protocol.SymbolID{},
			DepOrder:        []protocol.DepOrderEntry{},
			ExternalImports: append([]string{}, f.ExternalImports...),
		}
		for i, s := range f.Symbols {
			sid := symbolID(rel, s.DisplayName)
			line := uint32(s.SourceLine)
			ctr.Members = append(ctr.Members, sid)
			snap.Symbols[sid] = protocol.SymbolVersion{
				SymbolID:    sid,
				Alive:       true,
				Language:    protocol.Language,
				Kind:        s.Kind,
				DisplayName: s.DisplayName,
				Namespace:   s.Namespace,
				ContainerID: cid,
				Visibility:  s.Visibility,
				Body:        s.Body,
				Doc:         s.Doc,
				Contract:    goContract(s.Body, s.Surface),
				Refs:        []protocol.DependencyEdge{},
				OrderRank:   uint64(i + 1),
				SourceLine:  &line,
			}
		}
		snap.Containers[cid] = ctr
	}

	r := refs.NewResolver(toRefsSnapshot(snap), b.st.config())
	edges, errs := r.AnalyzeAll()
	for sid, es := range edges {
		sv := snap.Symbols[sid]
		sv.Refs = protocol.NormalizeEdges(es)
		snap.Symbols[sid] = sv
	}
	if len(errs) > 0 {
		ids := make([]string, 0, len(errs))
		for id := range errs {
			ids = append(ids, id)
		}
		sort.Strings(ids)
		logf("import: no refs for %d symbol(s), first %s: %v", len(ids), ids[0], errs[ids[0]])
	}
	for sid, sv := range snap.Symbols {
		sv.Rehash()
		snap.Symbols[sid] = sv
	}
	for cid, c := range snap.Containers {
		c.Rehash()
		snap.Containers[cid] = c
	}
	snap.ComputeID()
	return snap
}

func (b extractBridge) ParseSymbol(body string) (*protocol.ParsedSymbol, error) {
	p := extract.ParseSymbol(body, "")
	if !p.OK {
		se := &protocol.SyntaxError{Line: 1, Message: "invalid Go declaration"}
		if p.SyntaxError != nil {
			se = &protocol.SyntaxError{Line: uint32(max(p.SyntaxError.Line, 1)), Message: p.SyntaxError.Message}
		}
		return &protocol.ParsedSymbol{Ok: false, SyntaxError: se}, nil
	}
	surface := ""
	if p.Contract != nil {
		surface = p.Contract.Surface
	}
	c := goContract(body, surface)
	return &protocol.ParsedSymbol{
		Ok:          true,
		Kind:        &p.Kind,
		Namespace:   &p.Namespace,
		DisplayName: &p.DisplayName,
		Visibility:  &p.Visibility,
		Contract:    &c,
		Doc:         p.Doc,
	}, nil
}

// goContract is the SACE contract of one Go declaration body: internal/contract's canonical
// surface (what classify_compat compares), or fallback (extract's printed signature) when the
// body declares nothing internal/contract can canonicalize.
func goContract(body, fallback string) protocol.Contract {
	if s, err := contract.SurfaceOf(body); err == nil {
		return contract.New(s)
	}
	return contract.New(fallback)
}
