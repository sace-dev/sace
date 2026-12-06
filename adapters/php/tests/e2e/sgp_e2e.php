<?php

declare(strict_types=1);

/*
 * End-to-end Laravel fixture driven through the real HTTP SGP server.
 * php tests/e2e/sgp_e2e.php [path/to/sace-server]
 * Set SACE_SERVER_BIN to override binary discovery.
 */

require dirname(__DIR__) . '/lib.php';
require __DIR__ . '/SgpFixture.php';
require __DIR__ . '/SgpReadChecks.php';
require __DIR__ . '/SgpWriteChecks.php';
require __DIR__ . '/SgpRenameChecks.php';

$bin = SgpFixture::binary($argv[1] ?? null);
$adapter = realpath(dirname(__DIR__, 2) . '/bin/sace-adapter-php');

$checks = 0;
$step = static function (string $label, callable $fn) use (&$checks): void {
    $fn();
    $checks++;
    echo "  ok  {$label}\n";
};

$work = T::tempDir('e2e');
$repo = $work . '/laravel-app';
T::copyTree(T::FIXTURE, $repo);
// Over 64 containers, so the engine sends adapters real closure / projection slices (as on any
// real app) instead of the whole snapshot.
for ($i = 0; $i < 60; $i++) {
    @mkdir($repo . '/app/Filler', 0777, true);
    file_put_contents($repo . "/app/Filler/Filler{$i}.php", "<?php\n\nnamespace App\\Filler;\n\nuse App\\Models\\Post;\n\nfinal class Filler{$i}\n{\n    public function title(Post \$post): string\n    {\n        return (string) \$post->title;\n    }\n}\n");
}
$data = $work . '/data';
$export = $work . '/export';
echo "sace-server: {$bin}\nadapter:  {$adapter}\n";

$sgp = new SgpFixture($bin, $data, $adapter, $repo);
$failed = null;
$head = null;
try {
    $ids = checkSgpReads($sgp, $repo, $step);
    $ids = checkSgpWrites($sgp, $ids, $step);
    checkSgpRenames($sgp, $ids, $step);

    $step('export_git: every exported .php file opens with <?php and passes php -l; untouched files are byte-identical', function () use ($sgp, $repo, $export) {
        $sgp->ok('export_git', ['out_dir' => $export]);
        $count = 0;
        $it = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($export, FilesystemIterator::SKIP_DOTS));
        foreach ($it as $f) {
            if (!str_ends_with($f->getFilename(), '.php')) {
                continue;
            }
            $count++;
            $text = (string) file_get_contents($f->getPathname());
            T::true(str_starts_with($text, '<?php'), 'opens with <?php: ' . $f->getPathname());
            exec(escapeshellarg(PHP_BINARY) . ' -l ' . escapeshellarg($f->getPathname()) . ' 2>&1', $out, $code);
            T::eq(0, $code, 'php -l ' . $f->getPathname() . ': ' . implode("\n", $out));
            $rel = substr($f->getPathname(), strlen($export) + 1);
            $changed = ['app/Http/Controllers/PostController.php', 'app/Services/PostService.php', 'app/Services/SlugGenerator.php', 'app/Services/TagService.php', 'app/helpers.php'];
            if (!in_array($rel, $changed, true)) {
                T::eq((string) file_get_contents($repo . '/' . $rel), $text, "untouched file byte-identical: {$rel}");
            }
        }
        $source = 0;
        $it2 = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($repo, FilesystemIterator::SKIP_DOTS));
        foreach ($it2 as $f2) {
            $source += str_ends_with($f2->getFilename(), '.php') && !str_ends_with($f2->getFilename(), '.blade.php') ? 1 : 0;
        }
        T::eq($source + 1, $count, 'every imported file plus the new TagService.php is exported');
        $tag = (string) file_get_contents($export . '/app/Services/TagService.php');
        T::eq("<?php\n\nnamespace App\\Services;\n\nclass TagService\n{\n    public function __construct(private Slugger \$slugs)\n    {\n    }\n\n    public function normalize(string \$tag): string\n    {\n        return \$this->slugs->make(\$tag);\n    }\n}\n", $tag);
        $svcFile = (string) file_get_contents($export . '/app/Services/PostService.php');
        T::contains('private Slugger $slugs,', $svcFile);
        T::contains('public function makeDraft(User $author, string $title, string $body): Post', $svcFile);
        T::contains('$this->slugs->make($title)', $svcFile);
        T::contains("function excerpt(string \$text, int \$limit = 100): string", (string) file_get_contents($export . '/app/helpers.php'));
        $ctlFile = (string) file_get_contents($export . '/app/Http/Controllers/PostController.php');
        T::contains("return response()->json(['deleted' => \$post->id], 200);", $ctlFile);
        T::contains("use Illuminate\\Support\\Facades\\Gate;\nuse App\\Services\\TagService;\n\nclass PostController extends Controller", $ctlFile);
        // Every method edit landed in place (the created method was renamed, then deleted).
        $expected = (string) file_get_contents($repo . '/app/Http/Controllers/PostController.php');
        $expected = T::swap($expected, "use Illuminate\\Support\\Facades\\Gate;\n", "use Illuminate\\Support\\Facades\\Gate;\nuse App\\Services\\TagService;\n");
        $expected = T::swap($expected, "\$request->integer('per_page', 15)", "\$request->integer('per_page', 20)");
        $expected = T::swap($expected, '$this->posts->createDraft(', '$this->posts->makeDraft(');
        $expected = T::swap($expected, 'return response()->json($post, 201);', "return response()->json(\$post, 201)->header('X-Draft', '1');");
        $expected = T::swap($expected, '$post->delete();', "(new TagService(new \\App\\Services\\Slugger()))->normalize(\$post->title);\n        \$post->delete();");
        $expected = T::swap($expected, 'return response()->json(null, 204);', "return response()->json(['deleted' => \$post->id], 200);");
        T::eq($expected, $ctlFile, 'PostController.php: exactly the method edits, nothing else');
        T::true(str_starts_with((string) file_get_contents($export . '/database/migrations/2026_01_01_000000_create_posts_table.php'), "<?php\n\nuse Illuminate\\Database\\Migrations\\Migration;"), 'migration exported intact');
    });

    $step('the exported tree re-imports with the same declarations', function () use ($export, $repo) {
        copy($repo . '/composer.json', $export . '/composer.json');
        $snap = T::import($export);
        foreach (['TagService', 'Slugger', 'Slugger::make', 'PostService', 'PostService::makeDraft', 'excerpt', 'post_url', '__return'] as $name) {
            T::sym($snap, $name);
        }
        T::eq([], T::validate($snap, array_keys($snap['symbols'])), 'exported tree validates clean');
    });

    $step('SGP operations leave no open transactions', function () use ($sgp) {
        T::eq(0, $sgp->request('/v1/health/diagnostics')['queues']['active_txs']);
    });
    $head = $sgp->ok('head')['commit_id'];
} catch (Throwable $e) {
    $failed = $e;
} finally {
    $sgp->close();
}

if ($failed === null) {
    $step('restart on the same SQLite DB keeps HEAD and the committed edits', function () use ($sgp, $head) {
        $sgp->start();
        try {
            T::eq($head, $sgp->ok('head')['commit_id']);
            T::contains('class Slugger', $sgp->symbol('sym_php_app_Services_SlugGenerator__SlugGenerator')['body']);
            $commits = $sgp->request('/v1/repos/' . SgpFixture::REPO . '/commits')['result']['commits'];
            T::true(count($commits) >= 4, 'import + 3 commits kept: ' . T::show($commits));
        } finally {
            $sgp->close();
        }
    });
}

T::cleanupTemp();
if ($failed !== null) {
    fwrite(STDERR, "\nE2E FAILED: " . $failed->getMessage() . "\n  at " . $failed->getFile() . ':' . $failed->getLine() . "\n");
    exit(1);
}
echo "\n{$checks} end-to-end checks passed\n";
