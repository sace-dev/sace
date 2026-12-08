<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

use PhpParser\Node\Stmt;

/** `import_repo` / `import_files`: PHP files on disk -> SACE snapshot. */
final class Importer
{
    /** Metadata directories are never source, including when explicitly named in an import. */
    private const VCS_METADATA = ['.git', '.svn', '.hg'];

    /** @return list<string> repo-relative PHP paths in the host manifest or standalone checkout */
    public static function collectFiles(string $root, ?array $manifest = null): array
    {
        return self::selectPaths($root, $manifest, self::isPhpSource(...));
    }

    /** @return list<string> repo-relative Blade templates, used for move advisories */
    public static function collectBladeFiles(string $root): array
    {
        return self::selectPaths($root, null, static fn (string $rel): bool => str_ends_with($rel, '.blade.php'));
    }

    /** @return list<string> */
    private static function selectPaths(string $root, ?array $manifest, callable $accepts): array
    {
        $root = rtrim((string) (realpath($root) ?: $root), '/');
        $files = $manifest ?? self::gitFiles($root);
        if ($files === null) {
            $files = [];
            self::walk($root, '', $files);
        }
        $out = [];
        foreach ($files as $rel) {
            if (!is_string($rel) || !$accepts($rel) || str_contains($rel, '\\') || str_contains($rel, ':')) {
                continue;
            }
            $parts = explode('/', $rel);
            if (array_intersect(array_map('strtolower', $parts), ['', '.', '..', ...self::VCS_METADATA]) !== []) {
                continue;
            }
            $absolute = $root . '/' . $rel;
            if (is_file($absolute) && !is_link($absolute) && realpath($absolute) === $absolute) {
                $out[$rel] = true;
            }
        }
        $paths = array_keys($out);
        sort($paths, SORT_STRING);
        return $paths;
    }

    /** IDE metadata that is never executed and redeclares framework classes (laravel-ide-helper, PhpStorm). */
    public const EXCLUDED_FILES = ['.phpstorm.meta.php', '_ide_helper.php', '_ide_helper_models.php', '_ide_helper_actions.php'];

    public static function isPhpSource(string $rel): bool
    {
        if (!str_ends_with($rel, '.php') || str_ends_with($rel, '.blade.php')) {
            return false;
        }
        $base = basename($rel);
        return !in_array($base, self::EXCLUDED_FILES, true);
    }

    private static function gitFiles(string $root): ?array
    {
        // Standalone operation also accepts fixture roots ignored by an enclosing repo.
        $probe = @shell_exec('git -C ' . escapeshellarg($root) . ' rev-parse --is-inside-work-tree 2>/dev/null');
        if (trim((string) $probe) !== 'true') {
            return null;
        }
        $cmd = 'git -C ' . escapeshellarg($root) . ' ls-files -z --cached --others --exclude-standard -- . 2>/dev/null';
        $out = @shell_exec($cmd);
        if (!is_string($out) || $out === '') {
            return null;
        }
        return array_values(array_filter(explode("\0", $out), static fn ($p) => $p !== ''));
    }

    private static function walk(string $root, string $rel, array &$out): void
    {
        $dir = $rel === '' ? $root : $root . '/' . $rel;
        $entries = @scandir($dir);
        if ($entries === false) {
            return;
        }
        foreach ($entries as $e) {
            if ($e === '.' || $e === '..') {
                continue;
            }
            $childRel = $rel === '' ? $e : $rel . '/' . $e;
            $path = $root . '/' . $childRel;
            if (is_dir($path) && !is_link($path)) {
                if (in_array(strtolower($e), self::VCS_METADATA, true) || self::standaloneDependencyDirectory($path, $e)) {
                    continue;
                }
                self::walk($root, $childRel, $out);
            } elseif (str_ends_with($e, '.php')) {
                $out[] = $childRel;
            }
        }
    }

    private static function standaloneDependencyDirectory(string $path, string $name): bool
    {
        return in_array($name, ['node_modules', '.pnpm-store', '__pycache__', '.terraform', '.terragrunt-cache'], true)
            || ($name === 'vendor' && (is_file($path . '/composer/installed.json') || is_file($path . '/modules.txt')))
            || ($name === 'cache' && basename(dirname($path)) === '.yarn')
            || is_file($path . '/pyvenv.cfg');
    }

    public static function readSource(string $path): string
    {
        $raw = (string) @file_get_contents($path);
        if (!mb_check_encoding($raw, 'UTF-8')) {
            $prev = mb_substitute_character();
            mb_substitute_character(0xFFFD);
            $raw = mb_scrub($raw, 'UTF-8');
            mb_substitute_character($prev);
        }
        return $raw;
    }

    /**
     * @param ?list<array> $routes when given, filled with the static route table (rows of
     *   `Server::extractRoutes`) while the files are analysed, so no second pass is needed
     */
    public static function importRepo(string $repoRoot, ?array &$routes = null, ?array $manifest = null): array
    {
        $root = rtrim((string) (realpath($repoRoot) ?: $repoRoot), '/');
        Composer::forget($root);
        $files = self::collectFiles($root, $manifest);
        $bare = !is_file($root . '/composer.json');
        $sources = [];
        foreach ($files as $rel) {
            $sources[$rel] = self::readSource($root . '/' . $rel);
        }
        unset($files);
        return self::build($root, $sources, $bare, $routes);
    }

    /** @param list<string> $files repo-relative paths */
    public static function importFiles(string $repoRoot, array $files, ?array $manifest = null): array
    {
        $routes = null;
        $full = self::importRepo($repoRoot, $routes, $manifest);
        $wanted = [];
        foreach ($files as $f) {
            $rel = str_replace('\\', '/', (string) $f);
            while (str_starts_with($rel, './')) {
                $rel = substr($rel, 2);
            }
            $wanted[$rel] = true;
        }
        $containers = [];
        foreach ($full['containers'] as $cid => $c) {
            if (isset($wanted[$c['path_meta']])) {
                $containers[$cid] = $c;
            }
        }
        $symbols = [];
        foreach ($full['symbols'] as $sid => $sv) {
            if (isset($containers[$sv['container_id']])) {
                $symbols[$sid] = $sv;
            }
        }
        return Model::snapshot($symbols, $containers);
    }

    /** Files analysed between two `gc_collect_cycles()` calls on a large import. */
    public const GC_EVERY = 500;

    /**
     * @param array<string, string> $sources repo-relative path => source
     * @param bool $bare accept bodies without `<?php` (SACE's `create_*` id derivation writes bare
     *   declarations, including bare method bodies, into a scratch root that has no `composer.json`)
     * @param ?list<array> $routes filled with the route table when given (see `importRepo`)
     */
    public static function build(?string $root, array $sources, bool $bare = false, ?array &$routes = null): array
    {
        ksort($sources, SORT_STRING);
        // Route prefixes come from bootstrap/app.php and service providers; learn them first so
        // every route file (and every later closure slice) sees the same prefix.
        RoutePrefixes::seed($root, $sources);
        $symbols = [];
        $containers = [];
        $taken = [];
        foreach (array_keys($sources) as $rel) {
            $rel = (string) $rel;
            $src = $sources[$rel];
            unset($sources[$rel]);
            $layout = null;
            if ($bare && $src !== '' && !Layout::startsWithOpenTag($src)) {
                $layout = self::bareMethod($rel, $src);
                $src = "<?php\n" . $src;
            }
            $layout ??= Layout::split($src);
            unset($src);
            if ($layout['opaque']) {
                Server::log("{$rel}: kept verbatim as one `file` symbol (inline HTML, `?>`, braced namespaces or a parse error)");
            }
            $cid = Model::containerIdForPath($rel);
            $fslug = Model::pathSlug($rel);
            $counts = [];
            $members = [];
            $host = null;
            foreach ($layout['members'] as $i => $m) {
                $rank = $i + 1;
                if ($m['name'] === null) {
                    $display = ($m['kind'] === 'import' ? '__import_' : '__stmt_') . $rank;
                } else {
                    $n = $counts[strtolower($m['name'])] ?? 0;
                    $counts[strtolower($m['name'])] = $n + 1;
                    $display = $n === 0 ? $m['name'] : $m['name'] . '#' . $n;
                }
                $isClass = in_array($m['kind'], Layout::CLASS_KINDS, true);
                $namespace = $isClass ? 'type' : 'value';
                $sid = Model::uniqueSymbolId($taken, 'sym_php_' . $fslug . '__' . Model::nameSlug($display), "{$rel}:{$namespace}:{$display}");
                $isMethod = $m['kind'] === 'method';
                $symbols[$sid] = [
                    'symbol_id' => $sid,
                    'alive' => true,
                    'language' => Model::LANGUAGE,
                    'kind' => $m['kind'],
                    'display_name' => $display,
                    'namespace' => $namespace,
                    'container_id' => $cid,
                    'parent_id' => $isMethod ? $host : null,
                    'visibility' => $isMethod ? (($m['public'] ?? true) ? 'exported' : 'private') : ($m['name'] === null || str_starts_with($display, '__') ? 'private' : 'exported'),
                    'body' => $m['text'],
                    'doc' => $m['doc'],
                    'contract' => Model::contract(''),
                    'refs' => [],
                    'order_rank' => $rank,
                    'body_hash' => '',
                    'version_hash' => '',
                    'body_commit' => '',
                    'meta_commit' => '',
                    'last_commit' => '',
                    'sym_ver' => 0,
                ];
                if (!$isMethod) {
                    $host = $isClass ? $sid : null;
                }
                $members[] = $sid;
            }
            $containers[$cid] = [
                'container_id' => $cid,
                'language' => Model::LANGUAGE,
                'kind' => 'module',
                'path_meta' => $rel,
                'members' => $members,
                'dep_order' => [],
                'external_imports' => $layout['header'],
                'ordering_sensitive' => true,
                'order_ver' => 0,
                'container_hash' => '',
            ];
            unset($layout);
        }

        $view = new View(['snapshot_id' => '', 'symbols' => $symbols, 'containers' => $containers], $root);
        $view->complete = true;
        // The index parses opaque files and class-declaring statements; drop those ASTs now.
        $view->index();
        $view->evictParsed();
        foreach ($containers as $cid => &$ctr) {
            $ctr['dep_order'] = self::depOrder($view, $cid);
            $ctr = Model::finalizeContainer($ctr);
        }
        unset($ctr);
        $done = 0;
        foreach ($containers as $cid => $ctr) {
            foreach ($ctr['members'] as $sid) {
                $sv = $symbols[$sid];
                $sv['refs'] = Analyzer::edges($view, $sid);
                $sv['contract'] = Model::contract(Analyzer::surface($view, $sid));
                $symbols[$sid] = Model::finalizeSymbol($sv);
                if ($routes !== null) {
                    foreach (Analyzer::routeRows($view, $sid) as $row) {
                        $routes[] = $row;
                    }
                }
            }
            // Keep peak memory flat on large repos: ASTs are only needed while their container
            // (or a class it calls into, whose ClassInfo stays cached) is being analysed.
            $view->evictParsed();
            if (++$done % self::GC_EVERY === 0) {
                gc_collect_cycles();
            }
        }
        unset($view);
        return Model::snapshot($symbols, $containers);
    }

    /**
     * `create_symbol` id derivation for a bare method body: one `method` member named
     * `<Class>::<name>`, the class taken from the PSR-4 file name, so the derived id matches the
     * id a later re-import of the exported file gives the method.
     */
    private static function bareMethod(string $rel, string $src): ?array
    {
        if (!Layout::isMethodSnippet($src)) {
            return null;
        }
        $m = Layout::parseMethod($src)['method'];
        if ($m === null) {
            return null;
        }
        $class = basename($rel, '.php');
        $text = str_ends_with($src, "\n") && !Layout::endsWithWs(substr($src, 0, -1)) ? substr($src, 0, -1) : $src;
        return ['opaque' => false, 'header' => [], 'members' => [['kind' => 'method', 'name' => $class . '::' . $m->name->toString(), 'text' => $text, 'doc' => Layout::docOf($m), 'public' => $m->isPublic()]]];
    }

    /**
     * Project containers named by the header's `use` imports, in order. They are what pulls a
     * class's dependencies into the closure slices SACE hands adapters.
     *
     * @return list<array{container_id: string, side_effect_only: bool}>
     */
    public static function depOrder(View $view, string $cid): array
    {
        $out = [];
        $seen = [$cid => true];
        $scope = (string) ($view->containers[$cid]['path_meta'] ?? '');
        foreach (self::headerImports($view->containers[$cid]['external_imports'] ?? []) as $fqcn) {
            $sid = $view->classSymbol($fqcn, $scope);
            if ($sid === null) {
                continue;
            }
            $target = (string) $view->symbols[$sid]['container_id'];
            if (!isset($seen[$target])) {
                $seen[$target] = true;
                $out[] = ['container_id' => $target, 'side_effect_only' => false];
            }
        }
        return $out;
    }

    /** Class names imported by header `use` lines (group uses expanded; `use function/const` skipped). @return list<string> */
    public static function headerImports(array $entries): array
    {
        $uses = array_values(array_filter(array_map('strval', $entries), [Layout::class, 'isUseItem']));
        if ($uses === []) {
            return [];
        }
        try {
            $stmts = Parsing::parser()->parse("<?php\n" . implode("\n", $uses)) ?? [];
        } catch (\Throwable) {
            return [];
        }
        $out = [];
        foreach ($stmts as $s) {
            if ($s instanceof Stmt\Use_ && $s->type === Stmt\Use_::TYPE_NORMAL) {
                foreach ($s->uses as $u) {
                    $out[] = $u->name->toString();
                }
            } elseif ($s instanceof Stmt\GroupUse && $s->type !== Stmt\Use_::TYPE_FUNCTION && $s->type !== Stmt\Use_::TYPE_CONSTANT) {
                foreach ($s->uses as $u) {
                    if ($u->type === Stmt\Use_::TYPE_UNKNOWN || $u->type === Stmt\Use_::TYPE_NORMAL) {
                        $out[] = $s->prefix->toString() . '\\' . $u->name->toString();
                    }
                }
            }
        }
        return $out;
    }
}
