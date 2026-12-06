<?php

declare(strict_types=1);

function checkSgpRenames(SgpFixture $sgp, array $ids, callable $step): void
{
    $body = static fn (string $sid): string => $sgp->symbol($sid)['body'];

    $step('rename_symbol SlugGenerator -> Slugger updates every caller and commits', function () use ($sgp, $ids) {
        $tx = $sgp->begin();
        $r = $sgp->ok('rename', ['validate' => true, 'tx_id' => $tx, 'symbol_id' => $ids['slug'], 'new_name' => 'Slugger']);
        $updated = array_column($r['updated_callers'], 'name');
        sort($updated);
        T::eq(['PostService::__construct', 'TagService'], $updated);
        T::eq([], $r['advisory_diagnostics']);
        $sgp->ok('commit', ['tx_id' => $tx, 'message' => 'rename']);
        T::contains('class Slugger', $sgp->symbol($ids['slug'])['body']);
    });

    $step('rename_symbol on a method: PostService::createDraft -> draft renames the definition and the typed call in PostController::store', function () use ($sgp, $ids, $body) {
        $tx = $sgp->begin();
        $r = $sgp->ok('rename', ['validate' => true, 'tx_id' => $tx, 'symbol_id' => $ids['svc.draft'], 'new_name' => 'draft']);
        T::eq(['PostController::store'], array_column($r['updated_callers'], 'name'));
        T::eq([], $r['advisory_diagnostics']);
        $sgp->ok('commit', ['tx_id' => $tx, 'message' => 'rename method']);
        T::contains('public function draft(User $author', $body($ids['svc.draft']));
        T::contains('$this->posts->draft($request->user()', $body($ids['ctl.store']));
        T::true(in_array($ids['ctl.store'], array_column($sgp->ok('callers', ['symbol_id' => $ids['svc.draft']])['callers'], 'symbol_id'), true), 'callers(draft) still has PostController::store');
    });

    $step('a second rename of that method (bare display name `draft`) still renames definition and caller', function () use ($sgp, $ids, $body) {
        $tx = $sgp->begin();
        $r = $sgp->ok('rename', ['validate' => true, 'tx_id' => $tx, 'symbol_id' => $ids['svc.draft'], 'new_name' => 'makeDraft']);
        T::eq(['PostController::store'], array_column($r['updated_callers'], 'name'));
        T::eq([], $r['advisory_diagnostics']);
        $sgp->ok('commit', ['tx_id' => $tx, 'message' => 'rename method again']);
        T::contains('public function makeDraft(User $author', $body($ids['svc.draft']));
        T::contains('$this->posts->makeDraft($request->user()', $body($ids['ctl.store']));
    });

    $step('rename a method created through SACE (PostController::count -> total), then delete it', function () use ($sgp, $ids, $body) {
        $tx = $sgp->begin();
        $r = $sgp->ok('rename', ['validate' => true, 'tx_id' => $tx, 'symbol_id' => $ids['ctl.count'], 'new_name' => 'total']);
        T::eq([], $r['advisory_diagnostics']);
        $sgp->ok('commit', ['tx_id' => $tx, 'message' => 'rename created method']);
        T::contains('public function total(): JsonResponse', $body($ids['ctl.count']));
        $tx = $sgp->begin();
        $sgp->ok('delete', ['tx_id' => $tx, 'symbol_id' => $ids['ctl.count']]);
        $sgp->ok('commit', ['tx_id' => $tx, 'message' => 'delete method']);
        $file = $sgp->ok('read', ['scope' => 'container', 'path' => 'app/Http/Controllers/PostController.php']);
        T::true(!in_array($ids['ctl.count'], array_column($file['outline'], 'symbol_id'), true), 'deleted method left the outline');
    });

    $step('rename a method after renaming its class (Slugger, formerly SlugGenerator, ::generate -> make)', function () use ($sgp, $ids, $body) {
        $tx = $sgp->begin();
        $r = $sgp->ok('rename', ['validate' => true, 'tx_id' => $tx, 'symbol_id' => $ids['slug'] . '__generate', 'new_name' => 'make']);
        $updated = array_column($r['updated_callers'], 'name');
        sort($updated);
        T::eq(['TagService', 'makeDraft'], $updated);
        T::eq([], $r['advisory_diagnostics']);
        $sgp->ok('commit', ['tx_id' => $tx, 'message' => 'rename after class rename']);
        T::contains('public function make(string $title', $body($ids['slug'] . '__generate'));
        T::contains("'slug' => \$this->slugs->make(\$title)", $body($ids['svc.draft']));
    });

    $step('update_container_imports adds a `use` line; the short name resolves, links and commits', function () use ($sgp, $ids, $body) {
        $tag = array_values(array_filter($sgp->ok('search', ['query' => 'TagService'])['matches'], static fn ($h) => $h['name'] === 'TagService'))[0]['symbol_id'];
        $ctl = $sgp->symbol($ids['ctl.destroy']);
        $tx = $sgp->begin();
        $sgp->ok('imports', ['tx_id' => $tx, 'container_id' => $ctl['container_id'], 'add' => ['use App\\Services\\TagService;']]);
        $new = T::swap($ctl['symbol']['body'], '$post->delete();', "(new TagService(new \\App\\Services\\Slugger()))->normalize(\$post->title);\n        \$post->delete();");
        $staged = $sgp->ok('edit', ['validate' => true, 'tx_id' => $tx, 'symbol_id' => $ids['ctl.destroy'], 'body' => $new]);
        T::eq([], $staged['advisory_diagnostics']);
        $sgp->ok('commit', ['tx_id' => $tx, 'message' => 'use TagService']);
        $refs = array_map(static fn ($e) => $e['to'] . ':' . $e['kind'], $sgp->symbol($ids['ctl.destroy'], true)['refs']);
        T::true(in_array($tag . ':Instantiates', $refs, true), 'edge to the SACE-created class: ' . T::show($refs));
        T::true(in_array($ids['ctl.destroy'], array_column($sgp->ok('callers', ['symbol_id' => $tag])['callers'], 'symbol_id'), true), 'callers(TagService) has PostController::destroy');
    });
}
