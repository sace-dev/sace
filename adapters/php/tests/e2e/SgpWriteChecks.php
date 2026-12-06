<?php

declare(strict_types=1);

function checkSgpWrites(SgpFixture $sgp, array $ids, callable $step): array
{
    $reject = static function (string $sid, string $body, string $needle) use ($sgp): void {
        $tx = $sgp->begin();
        $staged = $sgp->ok('edit', ['validate' => true, 'tx_id' => $tx, 'symbol_id' => $sid, 'body' => $body]);
        $commit = $sgp->pipeline('commit', ['tx_id' => $tx]);
        T::eq(false, $commit['ok'], 'commit must be rejected: ' . T::show($commit));
        T::contains('validation failed', (string) ($commit['result']['error']['reason'] ?? ''));
        T::contains($needle, T::show($commit['result']['error']['detail']['diagnostics'] ?? []) . T::show($staged['advisory_diagnostics'] ?? []));
        $sgp->ok('abort', ['tx_id' => $tx]);
    };
    $body = static fn (string $sid): string => $sgp->symbol($sid)['body'];

    $step('write_symbol on one method (PostController::destroy) commits', function () use ($sgp, $ids, $body) {
        $new = T::swap($body($ids['ctl.destroy']), 'return response()->json(null, 204);', "return response()->json(['deleted' => \$post->id], 200);");
        $tx = $sgp->begin();
        $staged = $sgp->ok('edit', ['validate' => true, 'tx_id' => $tx, 'symbol_id' => $ids['ctl.destroy'], 'body' => $new]);
        T::eq([], $staged['advisory_diagnostics']);
        $sgp->ok('commit', ['tx_id' => $tx, 'message' => 'return the deleted id']);
    });

    $step('two transactions from one base edit PostController::index and ::store; both commit, no conflict', function () use ($sgp, $ids, $body) {
        $index = T::swap($body($ids['ctl.index']), "\$request->integer('per_page', 15)", "\$request->integer('per_page', 20)");
        $store = T::swap($body($ids['ctl.store']), 'return response()->json($post, 201);', "return response()->json(\$post, 201)->header('X-Draft', '1');");
        $a = $sgp->begin('agent-a');
        $b = $sgp->begin('agent-b');
        T::eq([], $sgp->ok('edit', ['validate' => true, 'tx_id' => $a, 'symbol_id' => $ids['ctl.index'], 'body' => $index])['advisory_diagnostics']);
        T::eq([], $sgp->ok('edit', ['validate' => true, 'tx_id' => $b, 'symbol_id' => $ids['ctl.store'], 'body' => $store])['advisory_diagnostics']);
        $sgp->ok('commit', ['tx_id' => $a, 'message' => 'page size']);
        $sgp->ok('commit', ['tx_id' => $b, 'message' => 'draft header']);
        T::contains("per_page', 20", $body($ids['ctl.index']));
        T::contains("X-Draft", $body($ids['ctl.store']));
    });

    $step('a syntax error in a method is rejected at the right line', function () use ($ids, $reject, $body) {
        $reject($ids['ctl.destroy'], T::swap($body($ids['ctl.destroy']), '$post->delete();', '$post->delete(;'), 'syntax error');
    });

    $step('calling a nonexistent App\\Services\\GhostService is rejected', function () use ($ids, $reject, $body) {
        $reject($ids['ctl.destroy'], T::swap($body($ids['ctl.destroy']), '$post->delete();', "\\App\\Services\\GhostService::purge(\$post);\n        \$post->delete();"), 'undefined class App\\\\Services\\\\GhostService');
    });

    $step('wrong arity on PostService::publish is rejected', function () use ($ids, $reject, $body) {
        $reject($ids['ctl.publish'], T::swap($body($ids['ctl.publish']), '$this->posts->publish($post)', '$this->posts->publish()'), 'too few arguments to App\\\\Services\\\\PostService::publish()');
    });

    $step('a breaking signature change on PostService::publish is rejected because of its stale caller', function () use ($ids, $reject, $body) {
        $reject($ids['svc.publish'], T::swap($body($ids['svc.publish']), 'public function publish(Post $post, bool $notify = true): Post', 'public function publish(Post $post, User $by, bool $notify = true): Post'), $ids['ctl.publish']);
    });

    $step('changing the promoted property type in PostController::__construct re-validates PostController::store', function () use ($ids, $reject, $body) {
        $reject($ids['ctl.ctor'], T::swap($body($ids['ctl.ctor']), 'private readonly PostService $posts', 'private readonly \\App\\Services\\SlugGenerator $posts'), $ids['ctl.store']);
    });

    $step('create_symbol adds a method to an existing class after PostController::index', function () use ($sgp, &$ids) {
        $tx = $sgp->begin();
        $made = $sgp->ok('create', ['scope' => 'symbol', 'validate' => true, 'tx_id' => $tx, 'path' => 'app/Http/Controllers/PostController.php', 'after_symbol_id' => $ids['ctl.index'], 'body' => "    public function count(): JsonResponse\n    {\n        return response()->json(['count' => Post::query()->count()]);\n    }"]);
        T::eq([], $made['advisory_diagnostics']);
        T::eq('method', $made['kind']);
        T::eq($ids['ctl'] . '__count', $made['symbol_id'], 'importer-scheme id');
        $sgp->ok('commit', ['tx_id' => $tx, 'message' => 'count']);
        $ids['ctl.count'] = $made['symbol_id'];
    });

    $step('create_container + create_symbol (class with PSR-4 namespace, helper function) commit', function () use ($sgp, $ids) {
        $tx = $sgp->begin();
        $sgp->ok('create', ['scope' => 'container', 'tx_id' => $tx, 'path' => 'app/Services/TagService.php']);
        $made = $sgp->ok('create', ['scope' => 'symbol', 'validate' => true, 'tx_id' => $tx, 'path' => 'app/Services/TagService.php', 'body' => "class TagService\n{\n    public function __construct(private SlugGenerator \$slugs)\n    {\n    }\n\n    public function normalize(string \$tag): string\n    {\n        return \$this->slugs->generate(\$tag);\n    }\n}"]);
        T::eq([], $made['advisory_diagnostics']);
        T::eq('class', $made['kind']);
        T::true(in_array($ids['slug'] . ':Calls', array_map(static fn ($e) => $e['to'] . ':' . $e['kind'], $made['refs']), true), 'new class edges resolved against the PSR-4 namespace: ' . T::show($made['refs']));
        $helper = $sgp->ok('create', ['scope' => 'symbol', 'validate' => true, 'tx_id' => $tx, 'path' => 'app/helpers.php', 'body' => "function excerpt(string \$text, int \$limit = 100): string\n{\n    return mb_strimwidth(\$text, 0, \$limit, '...');\n}"]);
        T::eq('function', $helper['kind']);
        $sgp->ok('commit', ['tx_id' => $tx, 'message' => 'tags']);
    });

    return $ids;
}
