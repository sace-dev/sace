<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

/**
 * Line-delimited JSON-RPC sidecar loop (same framing as `crates/sace-adapter-stdio`): one
 * `{"id","method","params"}` request per stdin line, one `{"id","ok","result"|"error"}` per
 * stdout line. stdout carries nothing else; logs go to stderr.
 */
final class Server
{
    /** Repo root: `--import` dir of the last `import_repo`, else `$SACE_REPO_ROOT`. */
    public static ?string $repoRoot = null;

    public static function log(string $message): void
    {
        fwrite(\STDERR, "[sace-adapter-php] {$message}\n");
    }

    public static function repoRoot(): ?string
    {
        if (self::$repoRoot !== null) {
            return self::$repoRoot;
        }
        $env = getenv('SACE_REPO_ROOT');
        if ($env !== false && $env !== '' && is_dir($env)) {
            return self::$repoRoot = rtrim((string) (realpath($env) ?: $env), '/');
        }
        return null;
    }

    public static function main(): int
    {
        ini_set('display_errors', 'stderr');
        set_error_handler(static function (int $severity, string $message, string $file, int $line): bool {
            if (!(error_reporting() & $severity)) {
                return false;
            }
            throw new \ErrorException($message, 0, $severity, $file, $line);
        });
        Scratch::sweepStale();
        $in = fopen('php://stdin', 'rb');
        while (($line = fgets($in)) !== false) {
            $line = trim($line);
            if ($line === '') {
                continue;
            }
            $resp = self::handleLine($line);
            fwrite(\STDOUT, self::encode($resp) . "\n");
            fflush(\STDOUT);
        }
        // stdin EOF: SACE gives the sidecar ~150 ms before SIGKILL, so clean up right now.
        Scratch::cleanup();
        return 0;
    }

    public static function encode(array $resp): string
    {
        $flags = JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE | JSON_INVALID_UTF8_SUBSTITUTE | JSON_PRESERVE_ZERO_FRACTION;
        $out = json_encode($resp, $flags);
        if ($out === false) {
            $out = json_encode(['id' => $resp['id'] ?? 0, 'ok' => false, 'error' => 'unserializable result: ' . json_last_error_msg()], $flags);
        }
        return (string) $out;
    }

    public static function handleLine(string $line): array
    {
        try {
            $req = json_decode($line, true, 100000, JSON_THROW_ON_ERROR | JSON_BIGINT_AS_STRING);
        } catch (\Throwable $e) {
            return ['id' => 0, 'ok' => false, 'error' => 'invalid request: ' . $e->getMessage()];
        }
        return self::handle(is_array($req) ? $req : []);
    }

    public static function handle(array $req): array
    {
        $id = $req['id'] ?? 0;
        $method = (string) ($req['method'] ?? '');
        $params = is_array($req['params'] ?? null) ? $req['params'] : [];
        try {
            $result = self::dispatch($method, $params);
            if ($result === null) {
                return ['id' => $id, 'ok' => false, 'error' => "unknown method: {$method}"];
            }
            return ['id' => $id, 'ok' => true, 'result' => $result];
        } catch (\Throwable $e) {
            $msg = get_class($e) . ': ' . $e->getMessage() . "\n" . $e->getTraceAsString();
            if (in_array($method, ['impacted', 'classify_compat', 'compute_derived_writes'], true)) {
                self::log("{$method} failed (SACE treats this as an empty result): {$msg}");
            }
            return ['id' => $id, 'ok' => false, 'error' => $msg];
        }
    }

    private static function snapshotParam(array $params): array
    {
        return is_array($params['snapshot'] ?? null) ? $params['snapshot'] : [];
    }

    public static function dispatch(string $method, array $params): ?array
    {
        if (!in_array($method, ['handshake', 'parse_symbol', 'rename_symbol_body', 'classify_compat', 'compute_derived_writes'], true)) {
            self::refreshManifests($params);
        }
        switch ($method) {
            case 'handshake':
                return [
                    'language' => Model::LANGUAGE,
                    'adapter' => 'sace-adapter-php',
                    'version' => '0.1.0',
                    'soundness' => 'DynamicPartial',
                    'extensions' => ['php'],
                    'excluded_suffixes' => ['.blade.php'],
                    'memory_limit' => (string) ini_get('memory_limit'),
                ];
            case 'import_repo':
                $root = (string) ($params['repo_root'] ?? '');
                self::$repoRoot = rtrim((string) (realpath($root) ?: $root), '/');
                $routes = null;
                return Importer::importRepo($root, $routes, $params['files'] ?? null);
            case 'import_files':
                return Importer::importFiles((string) ($params['repo_root'] ?? ''), array_values((array) ($params['files'] ?? [])), $params['workspace_files'] ?? null);
            case 'project_container':
                $view = new View(self::snapshotParam($params), self::repoRoot());
                $cid = (string) ($params['container_id'] ?? '');
                $ctr = $view->containers[$cid] ?? null;
                if ($ctr === null) {
                    throw new \RuntimeException("container not found: {$cid}");
                }
                $proj = $view->project($cid);
                $path = (string) $ctr['path_meta'];
                return ['files' => [$path => $proj['text']], 'maps' => [$path => $proj['maps']]];
            case 'validate_scoped':
                $view = new View(self::snapshotParam($params), self::repoRoot());
                $diags = (new Validator($view))->run(array_values(array_map('strval', (array) ($params['to_check'] ?? []))));
                return [
                    'diagnostics' => $diags,
                    'engine' => 'php-parser' . (Validator::$lastPhpstan ? '+phpstan' : ''),
                    'soundness' => 'DynamicPartial',
                    'external_checkers_available' => Phpstan::available(self::repoRoot()) ? ['phpstan'] : [],
                ];
            case 'impacted':
                return ['impacted' => self::impacted(self::snapshotParam($params), (string) ($params['target'] ?? ''))];
            case 'compute_derived_writes':
                return ['derived_writes' => new \stdClass()];
            case 'classify_compat':
                return ['compat' => self::classifyCompat((array) ($params['old'] ?? []), (array) ($params['new'] ?? []))];
            case 'parse_symbol':
                return self::parseSymbol((string) ($params['body'] ?? ''));
            case 'analyze_symbol':
            case 'resolve_and_extract':
            case 'extract_contract':
                $out = self::analyzeSymbol(self::snapshotParam($params), (string) ($params['symbol_id'] ?? ''));
                return $method === 'extract_contract' ? ['contract' => $out['contract']] : $out;
            case 'rename_symbol_body':
                $old = (string) ($params['old_name'] ?? '');
                $new = (string) ($params['new_name'] ?? '');
                $body = (string) ($params['body'] ?? '');
                return Renamer::renameSymbolBody($body, $old, $new, (bool) ($params['is_definition'] ?? false));
            case 'extract_routes':
                return ['routes' => self::extractRoutes($params)];
            case 'plan_move_containers':
                return Mover::plan(self::snapshotParam($params), array_values((array) ($params['moves'] ?? [])), self::repoRoot());
        }
        return null;
    }

    /**
     * Pick up `composer.json`, `composer.lock` and `bootstrap/app.php` edits made while the sidecar
     * runs, for the root this request works on (`repo_root`, else `repoRoot()`): one `stat` per
     * watched file when nothing changed. Never fails the request; open SACE transactions are not
     * affected (they live in the engine, not here).
     */
    private static function refreshManifests(array $params): void
    {
        try {
            $root = is_string($params['repo_root'] ?? null) && $params['repo_root'] !== ''
                ? rtrim((string) (realpath($params['repo_root']) ?: $params['repo_root']), '/')
                : self::repoRoot();
            if ($root === null) {
                return;
            }
            $composer = Composer::refreshIfChanged($root);
            $routes = RoutePrefixes::refreshIfChanged($root);
            if ($composer || $routes) {
                self::log('manifest change under ' . $root . ': reloaded' . ($composer ? ' composer.json / vendor autoload' : '') . ($routes ? ' route prefixes' : ''));
            }
        } catch (\Throwable $e) {
            self::log('manifest refresh failed (keeping cached manifests): ' . $e->getMessage());
        }
    }

    /** @return list<string> */
    public static function impacted(array $snapshot, string $target): array
    {
        $out = [];
        foreach ((array) ($snapshot['symbols'] ?? []) as $sv) {
            if (!($sv['alive'] ?? false)) {
                continue;
            }
            foreach ((array) ($sv['refs'] ?? []) as $e) {
                if (($e['to'] ?? null) === $target && ($e['kind'] ?? '') !== 'Unresolved') {
                    $out[] = (string) $sv['symbol_id'];
                    continue 2;
                }
            }
            if (($sv['parent_id'] ?? null) === $target) {
                $out[] = (string) $sv['symbol_id'];
            }
        }
        sort($out, SORT_STRING);
        return array_values(array_unique($out));
    }

    /**
     * `Identical` (same hash), `Compatible` (every old surface line still present: only members,
     * routes or optional parameters were added), else `Breaking`.
     */
    public static function classifyCompat(array $old, array $new): string
    {
        if (($old['contract_hash'] ?? null) === ($new['contract_hash'] ?? null)) {
            return 'Identical';
        }
        $oldLines = array_filter(array_map('trim', explode("\n", (string) ($old['surface'] ?? ''))));
        $newLines = array_flip(array_filter(array_map('trim', explode("\n", (string) ($new['surface'] ?? '')))));
        foreach ($oldLines as $line) {
            if (!isset($newLines[$line]) && !in_array($line, ['{', '}'], true)) {
                return 'Breaking';
            }
        }
        return 'Compatible';
    }

    public static function parseSymbol(string $body): array
    {
        $text = Layout::startsWithOpenTag(ltrim($body)) ? $body : "<?php\n" . $body;
        $shift = Layout::startsWithOpenTag(ltrim($body)) ? 0 : 1;
        try {
            $stmts = Parsing::parser()->parse($text) ?? [];
        } catch (\PhpParser\Error $e) {
            return self::parseMethodSymbol($body) ?? ['ok' => false, 'syntax_error' => ['line' => max(1, $e->getStartLine() - $shift), 'message' => $e->getRawMessage()]];
        }
        $flat = array_values(array_filter(Parsing::flatten($stmts), static fn ($s) => !$s instanceof \PhpParser\Node\Stmt\Nop));
        $decls = array_values(array_filter($flat, static fn ($s) => !$s instanceof \PhpParser\Node\Stmt\Use_ && !$s instanceof \PhpParser\Node\Stmt\GroupUse && !$s instanceof \PhpParser\Node\Stmt\Declare_));
        [$kind, $name, $doc] = count($decls) === 1 ? Layout::classify($decls[0]) : ['statement', null, ''];
        $namespace = in_array($kind, ['class', 'interface', 'trait', 'enum'], true) ? 'type' : 'value';
        $surface = '';
        if (count($decls) === 1 && ($stub = self::stubOfBare($text)) !== null) {
            $surface = $stub;
        }
        return [
            'ok' => true,
            'kind' => $kind,
            'namespace' => $namespace,
            'display_name' => $name,
            'visibility' => $name === null || str_starts_with((string) $name, '__') ? 'private' : 'exported',
            'contract' => Model::contract($surface),
            'doc' => $doc,
        ];
    }

    /**
     * `parse_symbol` of a bare method declaration (`public function store(..) {..}`), the body of
     * a `method` symbol: kind `method`, its plain name (the class is not part of the body).
     */
    private static function parseMethodSymbol(string $body): ?array
    {
        if (!Layout::isMethodSnippet($body)) {
            return null;
        }
        $parsed = Layout::parseMethod($body);
        if ($parsed['error'] !== null) {
            $wrapLines = 3; // "<?php", "class __SaceHost__", "{"
            return ['ok' => false, 'syntax_error' => ['line' => max(1, $parsed['error']->getStartLine() - $wrapLines), 'message' => $parsed['error']->getRawMessage()]];
        }
        $m = $parsed['method'];
        if ($m === null) {
            return null;
        }
        return [
            'ok' => true,
            'kind' => 'method',
            'namespace' => 'value',
            'display_name' => $m->name->toString(),
            'visibility' => $m->isPublic() ? 'exported' : 'private',
            'contract' => Model::contract((string) Analyzer::stub($m)),
            'doc' => Layout::docOf($m),
        ];
    }

    private static function stubOfBare(string $text): ?string
    {
        $parsed = Parsing::parseResolved($text);
        if ($parsed['error'] !== null) {
            return null;
        }
        $parts = [];
        foreach (Parsing::flatten($parsed['stmts']) as $n) {
            $s = Analyzer::stub($n);
            if ($s !== null && $s !== '') {
                $parts[] = $s;
            }
        }
        return implode("\n", $parts);
    }

    /** Re-extract one (edited) symbol's `refs`, `contract` and `doc` against the overlay snapshot. */
    public static function analyzeSymbol(array $snapshot, string $sid): array
    {
        $symbols = (array) ($snapshot['symbols'] ?? []);
        $sv = $symbols[$sid] ?? null;
        if ($sv === null) {
            throw new \RuntimeException("analyze_symbol: symbol not found in snapshot: {$sid}");
        }
        if (!($sv['alive'] ?? false)) {
            return ['refs' => [], 'contract' => $sv['contract'] ?? Model::contract(''), 'doc' => (string) ($sv['doc'] ?? '')];
        }
        $view = new View($snapshot, self::repoRoot());
        if (!isset($view->containers[$sv['container_id']])) {
            throw new \RuntimeException("analyze_symbol: container not found: {$sv['container_id']}");
        }
        $ast = $view->symbolAst($sid);
        $doc = (string) ($sv['doc'] ?? '');
        if ($ast !== null && $ast['error'] === null) {
            foreach ($ast['nodes'] as $n) {
                if (!$n instanceof \PhpParser\Node\Stmt\Nop) {
                    $doc = Layout::classify($n)[2];
                    break;
                }
            }
        }
        return [
            'refs' => Analyzer::edges($view, $sid),
            'contract' => Model::contract(Analyzer::surface($view, $sid)),
            'doc' => $doc,
        ];
    }

    /**
     * `extract_routes {snapshot}` or `{repo_root}`: the static HTTP route table. From a repo root
     * the rows are collected during the import pass itself (one parse per file, ASTs released per
     * container), never by re-encoding and re-parsing the whole snapshot.
     */
    public static function extractRoutes(array $params): array
    {
        $snapshot = $params['snapshot'] ?? null;
        $root = isset($params['repo_root']) ? (string) $params['repo_root'] : self::repoRoot();
        $out = [];
        if (!is_array($snapshot)) {
            Importer::importRepo((string) $root, $out);
        } else {
            $view = new View($snapshot, $root);
            foreach ($view->symbols as $sid => $sv) {
                if (($sv['language'] ?? '') !== Model::LANGUAGE || !($sv['alive'] ?? false)) {
                    continue;
                }
                foreach (Analyzer::routeRows($view, (string) $sid) as $row) {
                    $out[] = $row;
                }
            }
        }
        usort($out, static fn ($a, $b) => strcmp($a['uri'], $b['uri']) ?: strcmp($a['method'], $b['method']) ?: strcmp($a['symbol_id'], $b['symbol_id']));
        return $out;
    }
}
