package extract

import (
	"io/fs"
	"os"
	"os/exec"
	"path"
	"path/filepath"
	"sort"
	"strings"
)

// WalkOptions configures WalkGoFiles.
type WalkOptions struct {
	// ExtraExcludes are additional directory names to skip. When nil, the comma-separated
	// SACE_EXCLUDE environment variable is used.
	ExtraExcludes []string
}

// SelectGoFiles keeps existing regular Go sources from the host's repository-relative manifest.
func SelectGoFiles(root string, paths []string) []string {
	return selectRepoFiles(root, paths, func(rel string) bool { return strings.HasSuffix(rel, ".go") })
}

// SelectModuleFiles keeps go.mod files from the same source universe as SelectGoFiles.
func SelectModuleFiles(root string, paths []string) []string {
	return selectRepoFiles(root, paths, func(rel string) bool { return path.Base(rel) == "go.mod" })
}

func selectRepoFiles(root string, paths []string, accepts func(string) bool) []string {
	out := make([]string, 0, len(paths))
	seen := make(map[string]bool, len(paths))
	for _, rel := range paths {
		if seen[rel] || !accepts(rel) || strings.ContainsAny(rel, "\\:") || path.IsAbs(rel) {
			continue
		}
		parts := strings.Split(rel, "/")
		abs := root
		valid := true
		for _, part := range parts {
			if part == "" || part == "." || part == ".." || vcsMetadata(part) {
				valid = false
				break
			}
			abs = filepath.Join(abs, part)
			st, err := os.Lstat(abs)
			if err != nil || st.Mode()&os.ModeSymlink != 0 {
				valid = false
				break
			}
		}
		if valid {
			if st, err := os.Lstat(abs); err == nil && st.Mode().IsRegular() {
				out = append(out, rel)
				seen[rel] = true
			}
		}
	}
	sort.Strings(out)
	return out
}

func vcsMetadata(dir string) bool {
	switch strings.ToLower(dir) {
	case ".git", ".hg", ".svn":
		return true
	default:
		return false
	}
}

func standalonePackageDirectory(name string) bool {
	switch name {
	case "node_modules", ".pnpm-store", "__pycache__", ".terraform", ".terragrunt-cache":
		return true
	default:
		return false
	}
}

// WalkGoFiles is the standalone fallback. The managed sidecar receives paths from SACE.
func WalkGoFiles(root string, opts WalkOptions) ([]string, error) {
	excluded := map[string]bool{}
	extra := opts.ExtraExcludes
	if extra == nil {
		extra = strings.Split(os.Getenv("SACE_EXCLUDE"), ",")
	}
	for _, d := range extra {
		if d = strings.TrimSpace(d); d != "" {
			excluded[d] = true
		}
	}
	// Git's tracked paths take precedence over structural directory rules.
	if list, err := exec.Command("git", "-C", root, "ls-files", "-z", "--cached", "--others", "--exclude-standard").Output(); err == nil {
		var paths []string
		for _, rel := range strings.Split(string(list), "\x00") {
			skip := false
			for _, dir := range strings.Split(path.Dir(rel), "/") {
				skip = skip || excluded[dir]
			}
			if !skip {
				paths = append(paths, rel)
			}
		}
		return SelectGoFiles(root, paths), nil
	}
	var out []string
	err := filepath.WalkDir(root, func(p string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		name := d.Name()
		if d.IsDir() {
			if p != root && (excluded[name] || vcsMetadata(name) || standalonePackageDirectory(name)) {
				return filepath.SkipDir
			}
			return nil
		}
		if !d.Type().IsRegular() || !strings.HasSuffix(name, ".go") {
			return nil
		}
		rel, err := filepath.Rel(root, p)
		if err != nil {
			return err
		}
		out = append(out, filepath.ToSlash(rel))
		return nil
	})
	if err != nil {
		return nil, err
	}
	sort.Strings(out)
	return out, nil
}

// FileError is a file that could not be read or parsed during ExtractRepo.
type FileError struct {
	Path  string `json:"path"`
	Line  int    `json:"line"`
	Error string `json:"error"`
}

// ExtractRepo walks root and extracts every Go file, in path order. Unparseable files are
// reported in the second result rather than aborting the walk.
func ExtractRepo(root string, opts WalkOptions) ([]*File, []FileError, error) {
	paths, err := WalkGoFiles(root, opts)
	if err != nil {
		return nil, nil, err
	}
	files := make([]*File, 0, len(paths))
	var bad []FileError
	for _, rel := range paths {
		src, err := os.ReadFile(filepath.Join(root, filepath.FromSlash(rel)))
		if err != nil {
			bad = append(bad, FileError{Path: rel, Error: err.Error()})
			continue
		}
		f, err := ExtractFile(rel, src)
		if err != nil {
			fe := FileError{Path: rel, Error: err.Error()}
			if pe, ok := err.(*ParseError); ok {
				fe.Line = pe.Line
			}
			bad = append(bad, fe)
			continue
		}
		files = append(files, f)
	}
	return files, bad, nil
}
