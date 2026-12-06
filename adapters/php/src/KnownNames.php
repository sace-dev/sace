<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

/**
 * Project class / function names (lower-case FQN) this adapter has seen in any snapshot of a
 * repo, persisted in `<scratch base>/known-<repo_hash>.json` so they survive a restart of
 * `sace-server` on an existing database. Used only to say "this name exists" (never to invent a
 * symbol id), so a class created through SACE and not yet exported is not reported as undefined.
 */
final class KnownNames
{
    /** @var array<string, array{classes: array<string, true>, functions: array<string, true>}> */
    private static array $names = [];
    /** @var array<string, array<string, true>> repo root => lower-case function short names on disk */
    private static array $functionsOnDisk = [];

    private static function file(string $root): string
    {
        return Scratch::base() . '/known-' . substr(Model::sha256($root), 0, 16) . '.json';
    }

    private static function load(string $root): array
    {
        if (!isset(self::$names[$root])) {
            $data = @json_decode((string) @file_get_contents(self::file($root)), true);
            self::$names[$root] = [
                'classes' => is_array($data['classes'] ?? null) ? array_fill_keys($data['classes'], true) : [],
                'functions' => is_array($data['functions'] ?? null) ? array_fill_keys($data['functions'], true) : [],
            ];
        }
        return self::$names[$root];
    }

    /** @param list<string> $classes @param list<string> $functions lower-case FQNs */
    public static function remember(?string $root, array $classes, array $functions): void
    {
        if ($root === null || $root === '') {
            return;
        }
        $names = self::load($root);
        $before = count($names['classes']) + count($names['functions']);
        foreach ($classes as $c) {
            $names['classes'][(string) $c] = true;
        }
        foreach ($functions as $f) {
            $names['functions'][(string) $f] = true;
        }
        self::$names[$root] = $names;
        if (count($names['classes']) + count($names['functions']) === $before) {
            return;
        }
        $file = self::file($root);
        if (!is_dir(dirname($file))) {
            @mkdir(dirname($file), 0700, true);
        }
        $tmp = $file . '.' . getmypid() . '.tmp';
        $json = json_encode(['classes' => array_keys($names['classes']), 'functions' => array_keys($names['functions'])], JSON_UNESCAPED_SLASHES);
        if (@file_put_contents($tmp, (string) $json) !== false) {
            @rename($tmp, $file);
        }
    }

    public static function has(?string $root, string $kind, string $lowerName): bool
    {
        return $root !== null && $root !== '' && isset(self::load($root)[$kind][$lowerName]);
    }

    /** Does any project file on disk declare a function with this short name? */
    public static function functionOnDisk(string $root, string $name): bool
    {
        if (!isset(self::$functionsOnDisk[$root])) {
            $set = [];
            foreach (Importer::collectFiles($root) as $rel) {
                if (preg_match_all('/\bfunction\s+&?\s*([A-Za-z_\x80-\xff][A-Za-z0-9_\x80-\xff]*)\s*\(/', (string) @file_get_contents($root . '/' . $rel), $m)) {
                    foreach ($m[1] as $fn) {
                        $set[strtolower($fn)] = true;
                    }
                }
            }
            self::$functionsOnDisk[$root] = $set;
        }
        $short = strtolower(substr($name, (int) strrpos('\\' . $name, '\\')));
        return isset(self::$functionsOnDisk[$root][$short]);
    }

    /** Test hook: forget in-memory state (the file stays). */
    public static function reset(): void
    {
        self::$names = [];
        self::$functionsOnDisk = [];
    }
}
