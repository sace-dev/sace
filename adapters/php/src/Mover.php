<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

use PhpParser\Node;
use PhpParser\Node\Name;
use PhpParser\Node\Scalar;
use PhpParser\Node\Stmt;
use PhpParser\NodeTraverser;
use PhpParser\NodeVisitor\NameResolver;

/**
 * `plan_move_containers`: atomic PSR-4 bulk file / namespace moves.
 *
 * Given `[{from_path, to_path}, ...]` (a `from_path` may be a directory prefix), returns the
 * generic SACE `MovePlan`:
 *
 * - `container_renames`: per moved file its new path, its header with the PSR-4 namespace of the
 *   new path (`composer.json` `autoload` + `autoload-dev`, nearest one up from the file) and the
 *   `use` lines it now needs for old-namespace siblings it used unqualified, plus rewritten bodies.
 * - `file_rewrites`: every other file whose `use` lines (plain, aliased, grouped: groups are
 *   split), fully-qualified names (code, attributes, PHPDoc), exact class-name string literals
 *   (`'App\Old\Foo'`, `'App\\Old\\Foo'`, `'App\Old\FooController@index'`) or unqualified
 *   same-namespace references change. Imports made redundant by the move are pruned.
 * - `external_file_edits`: advisory edits of `*.blade.php` templates (`@use`, `@inject`, `\X::`).
 * - `dynamic_string_warnings`: class names built at runtime under a moved namespace.
 * - `runtime_persistence_warnings`: moved Eloquent models without a morph-map alias, queued
 *   jobs, notifications, mailables, events and polymorphic relations.
 */
final class Mover
{
    /** Framework base classes / interfaces / traits whose subclasses persist their FQCN. */
    private const PERSISTED = [
        'illuminate\\database\\eloquent\\model' => 'eloquent_model',
        'illuminate\\foundation\\auth\\user' => 'eloquent_model',
        'illuminate\\database\\eloquent\\relations\\pivot' => 'eloquent_model',
        'illuminate\\database\\eloquent\\relations\\morphpivot' => 'eloquent_model',
        'illuminate\\contracts\\queue\\shouldqueue' => 'queued_job',
        'illuminate\\contracts\\broadcasting\\shouldbroadcast' => 'event',
        'illuminate\\notifications\\notification' => 'notification',
        'illuminate\\mail\\mailable' => 'mailable',
        'illuminate\\foundation\\events\\dispatchable' => 'event',
    ];

    private View $view;
    private ?string $root;
    /** @var array<string, string> lower old FQCN => new FQCN (class-likes) */
    private array $classMap = [];
    /** @var array<string, string> lower old FQN => new FQN (functions) */
    private array $fnMap = [];
    /** @var array<string, string> exact old FQN => new FQN (constants) */
    private array $constMap = [];
    /** @var array<string, array{from: string, to: string, old_ns: string, new_ns: string}> cid => move */
    private array $moved = [];
    /** @var array<string, true> lower FQCN of every morph-map aliased class */
    private array $morphAliased = [];
    /** @var array<string, array{extends: ?string, implements: list<string>, traits: list<string>, morph: bool}> lower FQCN => facts */
    private array $facts = [];
    private array $dynamicWarnings = [];

    private function __construct(array $snapshot, ?string $root)
    {
        $this->view = new View($snapshot, $root);
        $this->root = $root;
    }

    /** @return array<string, mixed> the wire `MovePlan` */
    public static function plan(array $snapshot, array $moves, ?string $root): array
    {
        $m = new self($snapshot, $root);
        return $m->run($moves);
    }

    private function run(array $moves): array
    {
        $this->expandMoves($moves);
        $this->buildMaps();

        $renames = [];
        $rewrites = [];
        foreach ($this->view->containers as $cid => $ctr) {
            $cid = (string) $cid;
            if (!$this->view->isPhp($cid)) {
                continue;
            }
            $r = $this->rewriteContainer($cid);
            if (isset($this->moved[$cid])) {
                $renames[] = [
                    'from_path' => $this->moved[$cid]['from'],
                    'to_path' => $this->moved[$cid]['to'],
                    'external_imports' => $r['imports'],
                    'symbol_rewrites' => $r['bodies'],
                ];
            } elseif ($r['imports_changed'] || $r['bodies'] !== []) {
                $rewrites[] = [
                    'path' => (string) $ctr['path_meta'],
                    'external_imports' => $r['imports_changed'] ? $r['imports'] : null,
                    'symbol_rewrites' => $r['bodies'],
                ];
            }
        }
        usort($renames, static fn ($a, $b) => strcmp($a['from_path'], $b['from_path']));
        usort($rewrites, static fn ($a, $b) => strcmp($a['path'], $b['path']));
        $dyn = $this->dynamicWarnings;
        usort($dyn, static fn ($a, $b) => strcmp($a['path'], $b['path']) ?: $a['line'] <=> $b['line']);

        return [
            'container_renames' => $renames,
            'file_rewrites' => $rewrites,
            'external_file_edits' => $this->bladeEdits(),
            'dynamic_string_warnings' => array_values(array_unique($dyn, SORT_REGULAR)),
            'runtime_persistence_warnings' => $this->persistenceWarnings(),
        ];
    }

    // ---------------------------------------------------------------------------------------
    // Moves and PSR-4

    private function expandMoves(array $moves): void
    {
        if ($moves === []) {
            throw new \InvalidArgumentException('plan_move_containers: `moves` is empty');
        }
        $byPath = [];
        foreach ($this->view->containers as $cid => $c) {
            $byPath[(string) $c['path_meta']] = (string) $cid;
        }
        $targets = [];
        foreach ($moves as $mv) {
            $from = trim(self::cleanPath((string) ($mv['from_path'] ?? '')), '/');
            $to = trim(self::cleanPath((string) ($mv['to_path'] ?? '')), '/');
            if ($from === '' || $to === '') {
                throw new \InvalidArgumentException('every move needs from_path and to_path');
            }
            $pairs = [];
            if (isset($byPath[$from])) {
                if (!str_ends_with($to, '.php')) {
                    $to .= '/' . basename($from);
                }
                $pairs[$byPath[$from]] = $to;
            } else {
                foreach ($byPath as $path => $cid) {
                    if (str_starts_with($path, $from . '/')) {
                        $pairs[$cid] = $to . substr($path, strlen($from));
                    }
                }
                if ($pairs === []) {
                    throw new \InvalidArgumentException("no container at or under `{$from}`");
                }
            }
            foreach ($pairs as $cid => $target) {
                $source = (string) $this->view->containers[$cid]['path_meta'];
                if (!$this->view->isPhp($cid)) {
                    throw new \InvalidArgumentException("`{$source}` is not a PHP container");
                }
                if (isset($this->moved[$cid])) {
                    throw new \InvalidArgumentException("`{$source}` is moved twice");
                }
                if (isset($targets[$target])) {
                    throw new \InvalidArgumentException("two moves target `{$target}`");
                }
                if ($target === $source) {
                    throw new \InvalidArgumentException("`{$source}` is moved onto itself");
                }
                if (isset($byPath[$target])) {
                    throw new \InvalidArgumentException("`{$target}` already exists");
                }
                if (str_contains($target, '..') || str_ends_with($target, '.blade.php') || !str_ends_with($target, '.php')) {
                    throw new \InvalidArgumentException("invalid to_path `{$target}`");
                }
                $this->checkClassFileName($cid, $source, $target);
                $targets[$target] = true;
                $oldNs = $this->view->namespaceOf($cid);
                $newNs = $this->hasNamespaceLine($cid) || $oldNs !== ''
                    ? (Composer::namespaceForPath(self::psr4For($this->root, $target), $target) ?? $oldNs)
                    : '';
                $this->moved[$cid] = ['from' => $source, 'to' => $target, 'old_ns' => $oldNs, 'new_ns' => $newNs];
            }
        }
    }

    /** A PSR-4 class file keeps its class name: refuse a move that renames `Foo.php`. */
    private function checkClassFileName(string $cid, string $source, string $target): void
    {
        $old = basename($source, '.php');
        $new = basename($target, '.php');
        if ($old === $new) {
            return;
        }
        foreach ($this->view->members($cid) as $sv) {
            if (in_array($sv['kind'], Layout::CLASS_KINDS, true) && $sv['display_name'] === $old) {
                throw new \InvalidArgumentException("`{$source}` declares class `{$old}`: moving it to `{$target}` would break PSR-4 (rename the class with rename_symbol instead)");
            }
        }
    }

    private static function cleanPath(string $p): string
    {
        $p = str_replace('\\', '/', $p);
        return str_starts_with($p, './') ? substr($p, 2) : $p;
    }

    /**
     * PSR-4 map for a repo-relative path: the nearest `composer.json` at or above the file's
     * directory (a monorepo can hold several apps), with its directories made repo-relative.
     *
     * @return array<string, list<string>>
     */
    public static function psr4For(?string $root, string $relPath): array
    {
        $pkg = Composer::packageRoot($root, $relPath);
        if ($pkg === null) {
            return [];
        }
        $dir = rtrim($pkg, '/');
        $out = [];
        foreach (Composer::psr4($dir === '' ? $root : $root . '/' . $dir) as $prefix => $dirs) {
            $out[$prefix] = array_map(static fn ($d) => $dir === '' ? $d : ($d === '' ? $dir : $dir . '/' . $d), $dirs);
        }
        return $out;
    }

    private function hasNamespaceLine(string $cid): bool
    {
        foreach ($this->view->containers[$cid]['external_imports'] ?? [] as $e) {
            if (preg_match('/^\s*namespace\s+[^;]+;/mi', (string) $e)) {
                return true;
            }
        }
        return false;
    }

    private function buildMaps(): void
    {
        foreach ($this->moved as $cid => $mv) {
            if ($mv['old_ns'] === $mv['new_ns']) {
                continue;
            }
            foreach ($this->view->members((string) $cid) as $sv) {
                $name = Model::baseName((string) ($sv['display_name'] ?? ''));
                if ($name === '' || str_contains($name, '::')) {
                    continue;
                }
                $old = self::join($mv['old_ns'], $name);
                $new = self::join($mv['new_ns'], $name);
                $kind = (string) $sv['kind'];
                if (in_array($kind, Layout::CLASS_KINDS, true)) {
                    $this->classMap[strtolower($old)] = $new;
                } elseif ($kind === 'function') {
                    $this->fnMap[strtolower($old)] = $new;
                } elseif ($kind === 'constant') {
                    $this->constMap[$old] = $new;
                }
            }
        }
    }

    private static function join(string $ns, string $name): string
    {
        return $ns === '' ? $name : $ns . '\\' . $name;
    }

    private static function nsOf(string $fq): string
    {
        $fq = ltrim($fq, '\\');
        $p = strrpos($fq, '\\');
        return $p === false ? '' : substr($fq, 0, $p);
    }

    private static function short(string $fq): string
    {
        $fq = ltrim($fq, '\\');
        $p = strrpos($fq, '\\');
        return $p === false ? $fq : substr($fq, $p + 1);
    }

    // ---------------------------------------------------------------------------------------
    // Per-container rewrite

    /** @return array{imports: list<string>, imports_changed: bool, bodies: list<array{symbol_id: string, body: string}>} */
    private function rewriteContainer(string $cid): array
    {
        $ctr = $this->view->containers[$cid];
        $header = array_values(array_map('strval', $ctr['external_imports'] ?? []));
        $curNs = $this->view->namespaceOf($cid);
        $isMoved = isset($this->moved[$cid]);
        $finalNs = $isMoved ? $this->moved[$cid]['new_ns'] : $curNs;
        $path = (string) $ctr['path_meta'];

        // 1. Header `use` lines: rewrite, split groups, prune now-redundant ones.
        $uses = $this->rewriteHeader($header, $isMoved ? $this->moved[$cid] : null, $finalNs);
        $headerText = self::headerText($header, $this->view->autoNamespace($cid));
        $aliases = $this->aliasTable($header);
        $declared = [];
        foreach ($this->view->members($cid) as $sv) {
            if (in_array($sv['kind'], Layout::CLASS_KINDS, true)) {
                $declared[strtolower((string) $sv['display_name'])] = true;
            }
        }

        // 2. Bodies: collect edits + the imports unqualified same-namespace names now need.
        $edits = [];
        $needs = [];
        $proj = null;
        foreach ($this->view->members($cid) as $sv) {
            $sid = (string) $sv['symbol_id'];
            $body = (string) $sv['body'];
            $scan = $this->scanBody($sv, $body, $headerText, $curNs, $finalNs, $aliases, $isMoved);
            if ($scan === null) {
                $proj ??= $this->view->project($cid);
                $this->dynamicWarnings[] = ['path' => $path, 'line' => self::fileLine($proj, $sid, 0), 'snippet' => self::firstLine($body), 'reason' => 'unparseable symbol: class references in it were NOT rewritten'];
                continue;
            }
            $edits[$sid] = $scan['edits'];
            foreach ($scan['needs'] as $n) {
                $needs[] = $n + ['sid' => $sid];
            }
            if ($scan['dynamic'] !== []) {
                $proj ??= $this->view->project($cid);
                foreach ($scan['dynamic'] as $d) {
                    $this->dynamicWarnings[] = ['path' => $path, 'line' => self::fileLine($proj, $sid, $d['offset']), 'snippet' => self::lineAt($body, $d['offset']), 'reason' => $d['reason']];
                }
            }
        }

        // 3. New `use` lines (or `\FQ` edits when the short name is already taken).
        $finalAliases = $this->aliasTable($uses);
        $add = [];
        foreach ($needs as $n) {
            $alias = strtolower($n['alias']);
            $key = $n['type'] . ':' . $alias;
            $have = $finalAliases[$key] ?? null;
            if ($have !== null && strcasecmp($have, $n['target']) === 0) {
                continue;
            }
            if ($have === null && ($n['type'] !== 'class' || !isset($declared[$alias]))) {
                $finalAliases[$key] = $n['target'];
                $add[] = ['type' => $n['type'], 'name' => $n['target'], 'alias' => $n['alias']];
                continue;
            }
            $edits[$n['sid']][] = [$n['start'], $n['end'], '\\' . $n['target']];
        }
        foreach ($add as $a) {
            $uses = self::insertUse($uses, $a);
        }

        $bodies = [];
        foreach ($this->view->members($cid) as $sv) {
            $sid = (string) $sv['symbol_id'];
            if (($edits[$sid] ?? []) === []) {
                continue;
            }
            $new = self::applyEdits((string) $sv['body'], $edits[$sid]);
            if ($new !== $sv['body']) {
                $bodies[] = ['symbol_id' => $sid, 'body' => $new];
            }
        }
        return ['imports' => $uses, 'imports_changed' => $uses !== $header, 'bodies' => $bodies];
    }

    private static function headerText(array $header, ?string $autoNs): string
    {
        $text = implode("\n", $header);
        if ($header === [] || !Layout::startsWithOpenTag(ltrim($header[0]))) {
            $text = "<?php\n" . ($header === [] && $autoNs !== null && $autoNs !== '' ? "namespace {$autoNs};\n" : '') . $text;
        }
        return $text . "\n";
    }

    /** @return array<string, string> "class:alias" / "function:alias" / "const:alias" (lower) => FQN */
    private function aliasTable(array $header): array
    {
        $out = [];
        foreach ($header as $entry) {
            foreach (self::parseUses($entry) ?? [] as $u) {
                $alias = $u['alias'] ?? self::short($u['name']);
                $out[$u['type'] . ':' . strtolower($alias)] = $u['name'];
            }
        }
        return $out;
    }

    /**
     * Use items of one header entry, or null when it is not (only) a use statement.
     *
     * @return ?list<array{type: string, name: string, alias: ?string, group: ?string, stmt: string}>
     */
    private static function parseUses(string $entry): ?array
    {
        if (!preg_match('/^\s*use\s/i', $entry)) {
            return null;
        }
        try {
            $stmts = Parsing::parser()->parse("<?php\n" . $entry) ?? [];
        } catch (\Throwable) {
            return null;
        }
        $out = [];
        foreach ($stmts as $s) {
            if ($s instanceof Stmt\Use_) {
                foreach ($s->uses as $u) {
                    $out[] = ['type' => self::useType($u->type ?: $s->type), 'name' => $u->name->toString(), 'alias' => $u->alias?->toString(), 'group' => null, 'stmt' => self::useType($s->type)];
                }
            } elseif ($s instanceof Stmt\GroupUse) {
                foreach ($s->uses as $u) {
                    $out[] = ['type' => self::useType($u->type ?: $s->type), 'name' => $s->prefix->toString() . '\\' . $u->name->toString(), 'alias' => $u->alias?->toString(), 'group' => $s->prefix->toString(), 'stmt' => self::useType($s->type), 'item' => $u->name->toString(), 'item_type' => $u->type];
                }
            } elseif (!$s instanceof Stmt\Nop) {
                return null;
            }
        }
        return $out === [] ? null : $out;
    }

    private static function useType(int $t): string
    {
        return match ($t) {
            Stmt\Use_::TYPE_FUNCTION => 'function',
            Stmt\Use_::TYPE_CONSTANT => 'const',
            default => 'class',
        };
    }

    private function mapName(string $type, string $fq): ?string
    {
        $fq = ltrim($fq, '\\');
        return match ($type) {
            'function' => $this->fnMap[strtolower($fq)] ?? null,
            'const' => $this->constMap[$fq] ?? null,
            default => $this->classMap[strtolower($fq)] ?? null,
        };
    }

    /**
     * @param ?array{from: string, to: string, old_ns: string, new_ns: string} $move
     * @return list<string>
     */
    private function rewriteHeader(array $header, ?array $move, string $finalNs): array
    {
        $out = [];
        foreach ($header as $entry) {
            if ($move !== null && $move['old_ns'] !== $move['new_ns'] && preg_match('/^(\s*namespace\s+)([^;\s]+)(\s*;.*)$/si', $entry, $m)) {
                $out[] = $m[1] . $move['new_ns'] . $m[3];
                continue;
            }
            $items = self::parseUses($entry);
            if ($items === null) {
                $out[] = $entry;
                continue;
            }
            $changed = false;
            $keptGroup = [];
            $kept = [];
            $split = [];
            foreach ($items as $u) {
                $new = $this->mapName($u['type'], $u['name']);
                $final = $new ?? $u['name'];
                $alias = $u['alias'];
                $redundant = ($new !== null || $move !== null)
                    && $u['type'] === 'class'
                    && strcasecmp(self::nsOf($final), $finalNs) === 0
                    && ($alias === null || strcasecmp($alias, self::short($final)) === 0);
                if ($redundant) {
                    $changed = true;
                    continue;
                }
                if ($new === null) {
                    if ($u['group'] !== null) {
                        $keptGroup[] = $u;
                    } else {
                        $kept[] = $u;
                    }
                    continue;
                }
                $changed = true;
                $u['name'] = $new;
                if ($u['group'] !== null) {
                    $split[] = $u;
                } else {
                    $kept[] = $u;
                }
            }
            if (!$changed) {
                $out[] = $entry;
                continue;
            }
            if ($keptGroup !== []) {
                $first = $keptGroup[0];
                $prefix = 'use ' . ($first['stmt'] === 'class' ? '' : $first['stmt'] . ' ');
                if (count($keptGroup) === 1) {
                    $out[] = self::useLine($first['type'], $first['name'], $first['alias']);
                } else {
                    $parts = array_map(static fn ($u) => ($u['item_type'] ? self::useType($u['item_type']) . ' ' : '') . $u['item'] . ($u['alias'] !== null ? ' as ' . $u['alias'] : ''), $keptGroup);
                    $out[] = $prefix . $first['group'] . '\\{' . implode(', ', $parts) . '};';
                }
            }
            if ($kept !== []) {
                $types = array_unique(array_column($kept, 'type'));
                if (count($kept) === 1 || count($types) > 1) {
                    foreach ($kept as $u) {
                        $out[] = self::useLine($u['type'], $u['name'], $u['alias']);
                    }
                } else {
                    $t = $kept[0]['type'];
                    $out[] = 'use ' . ($t === 'class' ? '' : $t . ' ') . implode(', ', array_map(static fn ($u) => $u['name'] . ($u['alias'] !== null ? ' as ' . $u['alias'] : ''), $kept)) . ';';
                }
            }
            foreach ($split as $u) {
                $out[] = self::useLine($u['type'], $u['name'], $u['alias']);
            }
        }
        return $out;
    }

    private static function useLine(string $type, string $name, ?string $alias): string
    {
        return 'use ' . ($type === 'class' ? '' : $type . ' ') . ltrim($name, '\\') . ($alias !== null && strcasecmp($alias, self::short($name)) !== 0 ? ' as ' . $alias : '') . ';';
    }

    /**
     * Insert a `use` line into the header: alphabetically among the single-line `use` lines of
     * the same kind, else after the last `use` / the `namespace` line.
     *
     * @param array{type: string, name: string, alias: string} $use
     */
    private static function insertUse(array $header, array $use): array
    {
        $line = self::useLine($use['type'], $use['name'], $use['alias']);
        if (in_array($line, $header, true)) {
            return $header;
        }
        $lastUse = null;
        $nsAt = null;
        $before = null;
        foreach ($header as $i => $entry) {
            if (preg_match('/^\s*namespace\s/i', $entry)) {
                $nsAt = $i;
            }
            if (preg_match('/^\s*use\s/i', $entry)) {
                $lastUse = $i;
                $sameKind = ($use['type'] === 'class') === !preg_match('/^\s*use\s+(function|const)\s/i', $entry);
                if ($before === null && $sameKind && strcasecmp(trim($entry), $line) > 0) {
                    $before = $i;
                }
            }
        }
        $at = $before ?? ($lastUse !== null ? $lastUse + 1 : ($nsAt !== null ? $nsAt + 1 : count($header)));
        array_splice($header, $at, 0, [$line]);
        return $header;
    }

    /** @param list<array{0: int, 1: int, 2: string}> $edits [start, end exclusive, replacement] */
    private static function applyEdits(string $body, array $edits): string
    {
        usort($edits, static fn ($a, $b) => $b[0] <=> $a[0]);
        $lastStart = PHP_INT_MAX;
        foreach ($edits as [$s, $e, $r]) {
            if ($e > $lastStart || $s < 0 || $e > strlen($body)) {
                continue; // overlapping / out of range: keep the first (later) edit
            }
            $body = substr($body, 0, $s) . $r . substr($body, $e);
            $lastStart = $s;
        }
        return $body;
    }

    // ---------------------------------------------------------------------------------------
    // Body scan (names, strings, comments, dynamic strings, persistence facts)

    /**
     * @return ?array{edits: list<array{0: int, 1: int, 2: string}>, needs: list<array>, dynamic: list<array{offset: int, reason: string}>}
     */
    private function scanBody(array $sv, string $body, string $headerText, string $curNs, string $finalNs, array $aliases, bool $isMoved): ?array
    {
        $kind = (string) $sv['kind'];
        if ($kind === 'file' || Layout::startsWithOpenTag(ltrim($body))) {
            $prefix = '';
            $suffix = '';
        } elseif ($kind === 'method') {
            [$pre, $post] = Layout::methodWrap();
            $prefix = $headerText . $pre;
            $suffix = $post;
        } else {
            $prefix = $headerText;
            $suffix = '';
        }
        $text = $prefix . $body . $suffix;
        try {
            $stmts = Parsing::parser()->parse($text) ?? [];
        } catch (\PhpParser\Error) {
            return null;
        }
        $collector = new MoverCollector();
        $tr = new NodeTraverser();
        $tr->addVisitor(new NameResolver(null, ['replaceNodes' => false, 'preserveOriginalNames' => true]));
        $tr->addVisitor($collector);
        $tr->traverse($stmts);

        $off = strlen($prefix);
        $len = strlen($body);
        $in = static fn (Node $n) => $n->getStartFilePos() >= $off && $n->getEndFilePos() < $off + $len;
        $edits = [];
        $needs = [];
        $dynamic = [];
        $index = $this->view->index();

        foreach ($collector->names as [$n, $type]) {
            /** @var Name $n */
            if (!$in($n) || $n->isSpecialClassName()) {
                continue;
            }
            $start = $n->getStartFilePos() - $off;
            $end = $n->getEndFilePos() - $off + 1;
            $resolved = $n->getAttribute('resolvedName');
            $resolved = $resolved instanceof Name ? $resolved->toString() : null;
            if ($type !== 'class' && $resolved === null) {
                // Unqualified function / constant: namespace-relative with global fallback.
                $nsName = $n->getAttribute('namespacedName');
                if (!$nsName instanceof Name || !$n->isUnqualified() || $type !== 'function') {
                    continue;
                }
                $cand = $nsName->toString();
                if (!isset($index['functions'][strtolower($cand)])) {
                    continue;
                }
                $target = $this->mapName('function', $cand) ?? $cand;
                if (strcasecmp(self::nsOf($target), $finalNs) !== 0) {
                    $needs[] = ['type' => 'function', 'target' => $target, 'alias' => $n->toString(), 'start' => $start, 'end' => $end];
                }
                continue;
            }
            if ($resolved === null) {
                continue;
            }
            $new = $this->mapName($type, $resolved);
            if ($n->isFullyQualified()) {
                if ($new !== null) {
                    $edits[] = [$start, $end, '\\' . $new];
                }
                continue;
            }
            $first = strtolower($n->getFirst());
            $viaImport = isset($aliases[($n->isUnqualified() ? $type : 'class') . ':' . $first]);
            if (!$n->isUnqualified()) {
                if ($new !== null || ($isMoved && !$viaImport && $curNs !== $finalNs)) {
                    $edits[] = [$start, $end, '\\' . ($new ?? $resolved)];
                }
                continue;
            }
            if ($viaImport || $type !== 'class') {
                continue; // the `use` line is rewritten instead
            }
            if (!isset($index['classes'][strtolower($resolved)]) && $new === null) {
                continue; // not a project class (e.g. a missing import): leave it
            }
            $target = $new ?? $resolved;
            if (strcasecmp(self::nsOf($target), $finalNs) !== 0) {
                $needs[] = ['type' => 'class', 'target' => $target, 'alias' => $n->toString(), 'start' => $start, 'end' => $end];
            }
        }

        foreach ($collector->strings as $s) {
            if (!$in($s)) {
                continue;
            }
            $e = $this->stringEdit($text, $s);
            if ($e !== null) {
                $edits[] = [$e[0] - $off, $e[1] - $off, $e[2]];
            }
        }

        foreach ($collector->dynamic as [$node, $prefixStr]) {
            if (!$in($node)) {
                continue;
            }
            $reason = $this->dynamicReason($prefixStr);
            if ($reason !== null) {
                $dynamic[] = ['offset' => $node->getStartFilePos() - $off, 'reason' => $reason];
            }
        }

        foreach ($collector->morphMaps as $fq) {
            $this->morphAliased[strtolower($fq)] = true;
        }
        foreach ($collector->classes as $c) {
            $fq = $c['name'];
            $this->facts[strtolower($fq)] = ($this->facts[strtolower($fq)] ?? ['morph' => false]) + $c;
        }
        if ($collector->morphCalls && $kind === 'method') {
            $host = self::methodHost($sv, $curNs);
            if ($host !== null) {
                $this->facts[strtolower($host)]['morph'] = true;
            }
        }

        foreach ($this->commentEdits($body, $curNs, $finalNs, $aliases, $index) as $e) {
            if ($e[0] === 'edit') {
                $edits[] = [$e[1], $e[2], $e[3]];
            } else {
                $needs[] = ['type' => 'class', 'target' => $e[3], 'alias' => $e[4], 'start' => $e[1], 'end' => $e[2], 'doc' => true];
            }
        }
        return ['edits' => $edits, 'needs' => $needs, 'dynamic' => $dynamic];
    }

    private static function methodHost(array $sv, string $ns): ?string
    {
        $display = Model::baseName((string) ($sv['display_name'] ?? ''));
        $cut = strrpos($display, '::');
        return $cut === false ? null : self::join($ns, substr($display, 0, $cut));
    }

    /**
     * Rewrite of a string literal that is exactly a moved class name (optionally `\`-led, or
     * followed by `@method` / `::member`), keeping its quoting and backslash style.
     *
     * @return ?array{0: int, 1: int, 2: string} [start, end exclusive, replacement] in `$text`
     */
    private function stringEdit(string $text, Scalar\String_ $s): ?array
    {
        $value = $s->value;
        if (!preg_match('/^(\\\\?)([A-Za-z_\x80-\xff][\w\x80-\xff]*(?:\\\\[A-Za-z_\x80-\xff][\w\x80-\xff]*)+)((?:@|::)[\w\x80-\xff]*)?$/', $value, $m)) {
            return null;
        }
        $new = $this->classMap[strtolower($m[2])] ?? null;
        if ($new === null) {
            return null;
        }
        $start = $s->getStartFilePos();
        $end = $s->getEndFilePos() + 1;
        $raw = substr($text, $start, $end - $start);
        foreach ([2, 1] as $width) {
            $enc = static fn (string $v) => str_replace('\\', str_repeat('\\', $width), $v);
            $pos = stripos($raw, $enc($m[2]));
            if ($pos !== false) {
                return [$start, $end, substr($raw, 0, $pos) . $enc($new) . substr($raw, $pos + strlen($enc($m[2])))];
            }
        }
        $q = $raw[0] === '"' ? '"' : "'";
        return [$start, $end, $q . str_replace('\\', '\\\\', $m[1] . $new . ($m[3] ?? '')) . $q];
    }

    /** Why a runtime-built `Prefix\` string may name a moved class, or null when it cannot. */
    private function dynamicReason(string $prefix): ?string
    {
        $p = trim(str_replace('\\\\', '\\', $prefix), '\\');
        if ($p === '' || !str_contains($prefix, '\\')) {
            return null;
        }
        $hits = [];
        foreach ($this->classMap as $old => $new) {
            if (str_starts_with($old, strtolower($p) . '\\')) {
                $hits[] = $new;
            }
        }
        if ($hits === []) {
            return null;
        }
        $oldNs = [];
        foreach ($this->moved as $mv) {
            if ($mv['old_ns'] !== $mv['new_ns'] && str_starts_with(strtolower($mv['old_ns']) . '\\', strtolower($p) . '\\')) {
                $oldNs[$mv['old_ns']] = $mv['new_ns'];
            }
        }
        $pairs = implode(', ', array_map(static fn ($o, $n) => "{$o} -> {$n}", array_keys($oldNs), $oldNs));
        return "class name built at runtime from `{$p}\\`, which holds " . count($hits) . " moved class(es) ({$pairs}); not rewritten automatically: update the prefix or map the names explicitly";
    }

    /**
     * Edits inside comments: `\`-led names and exact moved FQCNs everywhere; in PHPDoc tag lines
     * also unqualified same-namespace class names (which then need a `use` line).
     *
     * @return list<array> ['edit', start, end, replacement] | ['need', start, end, target, alias]
     */
    private function commentEdits(string $body, string $curNs, string $finalNs, array $aliases, array $index): array
    {
        if (!str_contains($body, '/*') && !str_contains($body, '//') && !str_contains($body, '#')) {
            return [];
        }
        $out = [];
        $tokens = \PhpToken::tokenize('<?php ' . $body);
        foreach ($tokens as $t) {
            if ($t->id !== \T_DOC_COMMENT && $t->id !== \T_COMMENT) {
                continue;
            }
            $base = $t->pos - 6;
            if ($base < 0) {
                continue;
            }
            $isDoc = $t->id === \T_DOC_COMMENT;
            preg_match_all('/(?<![\w\x80-\xff\\\\$-])\\\\?[A-Za-z_\x80-\xff][\w\x80-\xff]*(?:\\\\[A-Za-z_\x80-\xff][\w\x80-\xff]*)*/', $t->text, $mm, PREG_OFFSET_CAPTURE);
            foreach ($mm[0] as [$word, $pos]) {
                $start = $base + $pos;
                $end = $start + strlen($word);
                $bare = ltrim($word, '\\');
                $lead = str_starts_with($word, '\\');
                if (str_contains($bare, '\\')) {
                    $new = $this->classMap[strtolower($bare)] ?? null;
                    if ($new !== null) {
                        $out[] = ['edit', $start, $end, ($lead ? '\\' : '') . $new];
                    }
                    continue;
                }
                if (!$isDoc || $lead || $curNs === '' || !self::inTagLine($t->text, $pos)) {
                    continue;
                }
                if (isset($aliases['class:' . strtolower($bare)])) {
                    continue;
                }
                $fq = self::join($curNs, $bare);
                if (!isset($index['classes'][strtolower($fq)]) || self::short($fq) !== $bare) {
                    continue;
                }
                $target = $this->classMap[strtolower($fq)] ?? $fq;
                if (strcasecmp(self::nsOf($target), $finalNs) !== 0) {
                    $out[] = ['need', $start, $end, $target, $bare];
                }
            }
        }
        return $out;
    }

    /** Is `$pos` on a PHPDoc line that carries a type tag (`@param`, `@var`, `@property`, ...)? */
    private static function inTagLine(string $doc, int $pos): bool
    {
        $lineStart = strrpos(substr($doc, 0, $pos), "\n");
        $line = substr($doc, $lineStart === false ? 0 : $lineStart + 1, $pos - ($lineStart === false ? 0 : $lineStart + 1));
        return (bool) preg_match('/@(?:param|return|var|property(?:-read|-write)?|method|throws|mixin|extends|implements|use|template(?:-covariant)?|see|phpstan-[\w-]+|psalm-[\w-]+)\b/', $line);
    }

    // ---------------------------------------------------------------------------------------
    // Reports

    private static function fileLine(array $proj, string $sid, int $offset): int
    {
        $start = $proj['ranges'][$sid][0] ?? 0;
        return substr_count($proj['text'], "\n", 0, min(strlen($proj['text']), $start)) + 1 + substr_count(substr((string) self::bodyOf($proj, $sid), 0, max(0, $offset)), "\n");
    }

    private static function bodyOf(array $proj, string $sid): string
    {
        [$a, $b] = $proj['ranges'][$sid] ?? [0, 0];
        return substr($proj['text'], $a, $b - $a);
    }

    private static function lineAt(string $body, int $offset): string
    {
        $offset = max(0, min(strlen($body), $offset));
        $s = strrpos(substr($body, 0, $offset), "\n");
        $s = $s === false ? 0 : $s + 1;
        $e = strpos($body, "\n", $offset);
        return trim(substr($body, $s, ($e === false ? strlen($body) : $e) - $s));
    }

    private static function firstLine(string $body): string
    {
        return self::lineAt($body, 0);
    }

    /** @return list<array{symbol: string, kind: string, reason: string, suggestion: string}> */
    private function persistenceWarnings(): array
    {
        $out = [];
        foreach ($this->moved as $cid => $mv) {
            if ($mv['old_ns'] === $mv['new_ns']) {
                continue;
            }
            foreach ($this->view->members((string) $cid) as $sv) {
                if (!in_array($sv['kind'], Layout::CLASS_KINDS, true)) {
                    continue;
                }
                $old = self::join($mv['old_ns'], (string) $sv['display_name']);
                $new = self::join($mv['new_ns'], (string) $sv['display_name']);
                $kinds = $this->persistedKinds($old);
                if (($this->facts[strtolower($old)]['morph'] ?? false) === true) {
                    $kinds['polymorphic_relation'] = true;
                }
                $aliased = isset($this->morphAliased[strtolower($old)]) || isset($this->morphAliased[strtolower($new)]);
                foreach (array_keys($kinds) as $kind) {
                    $w = $this->persistenceWarning($kind, $old, $new, $aliased);
                    if ($w !== null) {
                        $out[] = $w;
                    }
                }
            }
        }
        usort($out, static fn ($a, $b) => strcmp($a['symbol'], $b['symbol']) ?: strcmp($a['kind'], $b['kind']));
        return $out;
    }

    /** @return array<string, true> persistence kinds of `$fq` through its project class chain */
    private function persistedKinds(string $fq): array
    {
        $kinds = [];
        $seen = [];
        $queue = [$fq];
        while ($queue !== [] && count($seen) < 32) {
            $cur = strtolower(ltrim((string) array_shift($queue), '\\'));
            if (isset($seen[$cur])) {
                continue;
            }
            $seen[$cur] = true;
            if ($cur !== strtolower($fq)) {
                if (isset(self::PERSISTED[$cur])) {
                    $kinds[self::PERSISTED[$cur]] = true;
                    continue;
                }
                if (str_ends_with($cur, '\\event')) {
                    $kinds['event'] = true;
                }
            }
            $f = $this->facts[$cur] ?? null;
            if ($f === null) {
                continue;
            }
            foreach (array_merge([$f['extends'] ?? null], $f['implements'] ?? [], $f['traits'] ?? []) as $parent) {
                if ($parent !== null) {
                    $queue[] = $parent;
                }
            }
        }
        return $kinds;
    }

    private function persistenceWarning(string $kind, string $old, string $new, bool $aliased): ?array
    {
        $alias = strtolower(preg_replace('/(?<!^)[A-Z]/', '_$0', self::short($new)) ?? self::short($new));
        switch ($kind) {
            case 'eloquent_model':
            case 'polymorphic_relation':
                if ($aliased) {
                    return null;
                }
                return [
                    'symbol' => $new,
                    'kind' => $kind,
                    'reason' => $kind === 'eloquent_model'
                        ? "Eloquent model moved from `{$old}`: polymorphic `*_type` columns (and serialized model identifiers) store the FQCN, and no Relation::morphMap / enforceMorphMap alias for it was found"
                        : "`{$old}` declares polymorphic relations (morphTo / morphMany / ...): rows already stored hold the FQCN `{$old}` and no morph-map alias for it was found",
                    'suggestion' => "Register `Relation::enforceMorphMap(['{$alias}' => \\{$new}::class])` in a service provider's boot(), then migrate existing rows: UPDATE <table> SET <relation>_type = '{$alias}' WHERE <relation>_type = '" . str_replace('\\', '\\\\', $old) . "'",
                ];
            case 'queued_job':
            case 'mailable':
            case 'event':
                return [
                    'symbol' => $new,
                    'kind' => $kind,
                    'reason' => "`{$old}` may be serialized onto a queue: payloads already queued reference the old class name and fail to unserialize after the move",
                    'suggestion' => "Drain the queue before deploying, or keep `class_alias(\\{$new}::class, '" . str_replace('\\', '\\\\', $old) . "')` until in-flight jobs finish",
                ];
            case 'notification':
                return [
                    'symbol' => $new,
                    'kind' => $kind,
                    'reason' => "database notifications store the FQCN `{$old}` in `notifications.type`" . ' (and queued notifications serialize it)',
                    'suggestion' => "Define `databaseType()` returning a stable alias, or run UPDATE notifications SET type = '" . str_replace('\\', '\\\\', $new) . "' WHERE type = '" . str_replace('\\', '\\\\', $old) . "'; drain queued notifications first",
                ];
        }
        return null;
    }

    /**
     * Advisory edits of Blade templates (never containers): explicit `@use(...)`, `@inject(...)`
     * and `\App\...::` references to moved classes.
     *
     * @return list<array{path: string, line: int, before: string, after: string, reason: string}>
     */
    private function bladeEdits(): array
    {
        if ($this->root === null || $this->classMap === [] || !is_dir($this->root)) {
            return [];
        }
        $out = [];
        foreach (Importer::collectBladeFiles($this->root) as $rel) {
            $lines = preg_split('/\R/', (string) @file_get_contents($this->root . '/' . $rel)) ?: [];
            foreach ($lines as $i => $line) {
                if (!str_contains($line, '\\')) {
                    continue;
                }
                $after = preg_replace_callback(
                    '/(?<![\w\x80-\xff\\\\])(\\\\{0,2})([A-Za-z_\x80-\xff][\w\x80-\xff]*(?:\\\\{1,2}[A-Za-z_\x80-\xff][\w\x80-\xff]*)+)/',
                    function (array $m): string {
                        $sep = str_contains($m[2], '\\\\') ? '\\\\' : '\\';
                        $new = $this->classMap[strtolower(str_replace('\\\\', '\\', $m[2]))] ?? null;
                        return $new === null ? $m[0] : $m[1] . str_replace('\\', $sep, $new);
                    },
                    $line
                );
                if ($after === null || $after === $line) {
                    continue;
                }
                $reason = match (true) {
                    (bool) preg_match('/@use\s*\(/', $line) => 'Blade @use import of a moved class',
                    (bool) preg_match('/@inject\s*\(/', $line) => 'Blade @inject of a moved class',
                    str_contains($line, '::') => 'static reference to a moved class in a Blade template',
                    default => 'moved class name in a Blade template',
                };
                $out[] = ['path' => $rel, 'line' => $i + 1, 'before' => $line, 'after' => $after, 'reason' => $reason . ' (Blade files are not SACE containers: apply this edit outside the tx)'];
            }
        }
        return $out;
    }
}
