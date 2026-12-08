//go:build !sace_nobackends

package main

import (
	"fmt"
	"os"
	"path"
	"path/filepath"
	"sort"
	"strings"
	"sync"

	"github.com/brytoncooper/sace/adapters/go/internal/extract"
	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
	"github.com/brytoncooper/sace/adapters/go/internal/refs"
)

// state is what the bridges remember between requests: the repository root (the last
// `import_repo` / `import_files` root, else `$SACE_REPO_ROOT`, which `sace-server`
// sets when it spawns a sidecar) and the go.mod modules found under it.
type state struct {
	mu      sync.Mutex
	root    string
	modules map[string][]refs.Module // by root
	// members records bare names whose definition was renamed as a method / field (see
	// renameBridge), so caller bodies are rewritten in the selector namespace too.
	members map[string]bool
}

func newState() *state {
	return &state{modules: map[string][]refs.Module{}, members: map[string]bool{}}
}

// setRoot records root (made absolute) as the repository root and returns it.
func (s *state) setRoot(root string, manifest []string) (string, error) {
	if strings.TrimSpace(root) == "" {
		return "", fmt.Errorf("repo_root is empty")
	}
	abs, err := filepath.Abs(root)
	if err != nil {
		return "", err
	}
	if st, err := os.Stat(abs); err != nil || !st.IsDir() {
		return "", fmt.Errorf("repo_root %q is not a directory", root)
	}
	var modules []refs.Module
	if manifest != nil {
		modules, err = refs.ModulesFromFiles(abs, extract.SelectModuleFiles(abs, manifest))
		if err != nil {
			return "", err
		}
	}
	s.mu.Lock()
	s.root = abs
	if manifest == nil {
		delete(s.modules, abs) // go.mod may have changed since the last import
	} else {
		s.modules[abs] = modules
	}
	s.mu.Unlock()
	return abs, nil
}

// repoRoot is the recorded root, else `$SACE_REPO_ROOT`, else "".
func (s *state) repoRoot() string {
	s.mu.Lock()
	root := s.root
	s.mu.Unlock()
	if root != "" {
		return root
	}
	if env := os.Getenv("SACE_REPO_ROOT"); env != "" {
		if abs, err := filepath.Abs(env); err == nil {
			return abs
		}
	}
	return ""
}

// config is the refs resolution config for the current root (workspace go.mod modules).
func (s *state) config() refs.Config {
	root := s.repoRoot()
	if root == "" {
		return refs.Config{}
	}
	s.mu.Lock()
	mods, ok := s.modules[root]
	s.mu.Unlock()
	if !ok {
		var err error
		mods, err = refs.ModulesFromFS(root)
		if err != nil {
			logf("scanning go.mod files under %s: %v", root, err)
		}
		s.mu.Lock()
		s.modules[root] = mods
		s.mu.Unlock()
	}
	return refs.Config{Modules: mods}
}

// importPath is the import path of the workspace package in repo-relative directory dir, or
// "" when no workspace module contains it.
func (s *state) importPath(dir string) string {
	var best *refs.Module
	mods := s.config().Modules
	for i := range mods {
		m := &mods[i]
		if m.Dir != "" && dir != m.Dir && !strings.HasPrefix(dir, m.Dir+"/") {
			continue
		}
		if best == nil || len(m.Dir) > len(best.Dir) {
			best = m
		}
	}
	if best == nil {
		return ""
	}
	rel := strings.TrimPrefix(strings.TrimPrefix(dir, best.Dir), "/")
	if rel == "" || rel == "." {
		return best.Path
	}
	return best.Path + "/" + rel
}

// containerID is the stable id of the Go container imported from repo-relative path p.
func containerID(p string) protocol.ContainerID {
	return "ctr_go_" + protocol.SHA256Hex(p)[:16]
}

// symbolID is the stable id of the top-level declaration `display` (unique per file, see
// extract.Symbol.DisplayName) imported from repo-relative path p.
func symbolID(p, display string) protocol.SymbolID {
	return "go:" + p + "::" + display
}

// dirOf is the slash-separated directory of a repo-relative path ("" for the root).
func dirOf(p string) string {
	d := path.Dir(p)
	if d == "." {
		return ""
	}
	return d
}

// isGo reports whether a container belongs to this adapter.
func isGo(c protocol.Container) bool {
	return c.Language == protocol.Language || (c.Language == "" && strings.HasSuffix(c.PathMeta, ".go"))
}

// liveMembers are the live symbols of container cid in (OrderRank, SymbolID) order: the
// container's member list plus any live symbol that names cid as its container.
func liveMembers(snap *protocol.Snapshot, cid protocol.ContainerID) []protocol.SymbolVersion {
	seen := map[string]bool{}
	var out []protocol.SymbolVersion
	add := func(sv protocol.SymbolVersion) {
		if sv.Alive && sv.ContainerID == cid && !seen[sv.SymbolID] {
			seen[sv.SymbolID] = true
			out = append(out, sv)
		}
	}
	for _, id := range snap.Containers[cid].Members {
		if sv, ok := snap.Symbols[id]; ok {
			add(sv)
		}
	}
	for _, sv := range snap.Symbols {
		add(sv)
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].OrderRank != out[j].OrderRank {
			return out[i].OrderRank < out[j].OrderRank
		}
		return out[i].SymbolID < out[j].SymbolID
	})
	return out
}

// toRefsSnapshot converts a wire snapshot into the subset internal/refs reads.
func toRefsSnapshot(snap *protocol.Snapshot) *refs.Snapshot {
	out := &refs.Snapshot{
		SnapshotID: snap.SnapshotID,
		Symbols:    make(map[string]refs.SymbolVersion, len(snap.Symbols)),
		Containers: make(map[string]refs.Container, len(snap.Containers)),
	}
	for id, sv := range snap.Symbols {
		out.Symbols[id] = refs.SymbolVersion{
			SymbolID:    sv.SymbolID,
			Alive:       sv.Alive,
			Language:    sv.Language,
			Kind:        sv.Kind,
			DisplayName: sv.DisplayName,
			Namespace:   sv.Namespace,
			ContainerID: sv.ContainerID,
			ParentID:    sv.ParentID,
			Body:        sv.Body,
			Refs:        sv.Refs,
		}
	}
	for id, c := range snap.Containers {
		out.Containers[id] = refs.Container{
			ContainerID:     c.ContainerID,
			Language:        c.Language,
			Kind:            c.Kind,
			PathMeta:        c.PathMeta,
			Members:         c.Members,
			ExternalImports: c.ExternalImports,
		}
	}
	return out
}

// logf writes a diagnostic line to stderr (stdout carries the protocol).
func logf(format string, args ...any) {
	fmt.Fprintf(os.Stderr, "[%s] "+format+"\n", append([]any{protocol.AdapterName}, args...)...)
}
