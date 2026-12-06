<?php

declare(strict_types=1);

function checkSgpReads(SgpFixture $sgp, string $repo, callable $step): array
{
    $ids = [];

    $step('the SGP server recognizes the expected graph operations', function () use ($sgp) {
        $reply = $sgp->pipeline('unknown_operation');
        T::eq(false, $reply['ok']);
        $operations = $reply['result']['error']['valid_ops'];
        foreach (['list', 'search', 'read', 'callers', 'edit', 'commit', 'create', 'rename', 'export_git'] as $operation) {
            T::true(in_array($operation, $operations, true), "operation {$operation}");
        }
    });

    $step('import_repo: every .php file is a container, welcome.blade.php is skipped', function () use ($sgp, $repo) {
        $paths = array_column($sgp->ok('list')['containers'], 'path');
        $expected = [];
        $it = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($repo, FilesystemIterator::SKIP_DOTS));
        foreach ($it as $f) {
            $rel = substr($f->getPathname(), strlen($repo) + 1);
            if (str_ends_with($rel, '.php') && !str_ends_with($rel, '.blade.php')) {
                $expected[] = $rel;
            }
        }
        sort($paths);
        sort($expected);
        T::eq($expected, $paths);
        T::true(!in_array('resources/views/welcome.blade.php', $paths, true), 'blade skipped');
        foreach ($sgp->ok('list')['containers'] as $c) {
            T::eq('php', $c['language']);
        }
    });

    $step('search_symbols + read_symbol: class shells and methods are separate symbols', function () use ($sgp, &$ids) {
        $hits = $sgp->ok('search', ['query' => 'PostService'])['matches'];
        $ids['svc'] = array_values(array_filter($hits, static fn ($h) => $h['name'] === 'PostService'))[0]['symbol_id'];
        T::eq('sym_php_app_Services_PostService__PostService', $ids['svc']);
        $ids['ctl'] = 'sym_php_app_Http_Controllers_PostController__PostController';
        $ids['ctl.ctor'] = $ids['ctl'] . '____construct';
        $ids['ctl.index'] = $ids['ctl'] . '__index';
        $ids['ctl.store'] = $ids['ctl'] . '__store';
        $ids['ctl.publish'] = $ids['ctl'] . '__publish';
        $ids['ctl.destroy'] = $ids['ctl'] . '__destroy';
        $ids['svc.publish'] = $ids['svc'] . '__publish';
        $ids['svc.draft'] = $ids['svc'] . '__createDraft';
        $ids['post'] = 'sym_php_app_Models_Post__Post';
        $ids['slug'] = 'sym_php_app_Services_SlugGenerator__SlugGenerator';
        $ids['assets.index'] = 'sym_php_app_Domains_ProjectAssets_Http_Controllers_ProjectAssetController__ProjectAssetController__index';
        $shell = $sgp->symbol($ids['svc']);
        T::eq('class', $shell['kind']);
        T::notContains('function publish', $shell['body'], 'methods are not inside the class shell');
        $m = $sgp->symbol($ids['svc.publish']);
        T::eq('method', $m['kind']);
        T::eq('PostService::publish', $m['name'] ?? $m['display_name'] ?? null);
        T::true(str_starts_with($m['body'], '    public function publish(Post $post, bool $notify = true): Post'), 'method body keeps its indentation: ' . T::show($m['body']));
        $mig = $sgp->symbol('sym_php_database_migrations_2026_01_01_000000_create_posts_table____return');
        T::true(str_starts_with($mig['body'], 'return new class extends Migration'), 'migration body keeps `return new class`');
        $names = static fn (string $q) => array_column($sgp->ok('search', ['query' => $q])['matches'], 'symbol_id');
        T::eq([$ids['assets.index']], $names('ProjectAssetController::index'), 'Class::method finds exactly the method');
        $handle = $names('handle');
        foreach (['sym_php_app_Domains_ProjectAssets_Actions_ListProjectAssets__ListProjectAssets__handle', 'sym_php_app_Actions_PublishPost__PublishPost__handle'] as $want) {
            T::true(in_array($want, $handle, true), "search `handle` finds {$want}");
        }
        T::true(in_array($ids['ctl.index'], $names('index'), true), 'search `index` finds PostController::index');
    });

    $step('callers at class and method granularity, including domain route files outside routes/', function () use ($sgp, $ids) {
        $callers = static fn ($sid) => array_column($sgp->ok('callers', ['symbol_id' => $sid])['callers'], 'symbol_id');
        $pub = $callers($ids['svc.publish']);
        foreach ([$ids['ctl.store'], $ids['ctl.publish'], 'sym_php_app_Actions_PublishPost__PublishPost__handle'] as $want) {
            T::true(in_array($want, $pub, true), "caller of PostService::publish: {$want} in " . T::show($pub));
        }
        $svc = $callers($ids['svc']);
        T::true(in_array($ids['ctl.ctor'], $svc, true), 'PostController::__construct type-hints PostService');
        T::true(in_array($ids['ctl.store'], $svc, true), 'PostController::store calls into PostService');
        T::true(in_array('sym_php_app_Providers_AppServiceProvider__AppServiceProvider__register', $svc, true), 'container binding');
        T::true(in_array($ids['svc.publish'], $svc, true), 'its own methods (ChildOf)');
        $post = $callers($ids['post']);
        foreach ([$ids['svc.publish'], $ids['ctl.destroy'], 'sym_php_app_Models_User__User__posts', 'sym_php_app_Observers_PostObserver__PostObserver__created', 'sym_php_app_helpers__post_url'] as $want) {
            T::true(in_array($want, $post, true), "caller of Post: {$want}");
        }
        $index = $callers($ids['ctl.index']);
        T::true(in_array('sym_php_routes_api____stmt_3', $index, true), 'apiResource route -> PostController::index');
        T::true(in_array('sym_php_routes_api____stmt_4', $index, true), 'controller group route -> PostController::index');
        $assets = $callers($ids['assets.index']);
        T::true(in_array('sym_php_app_Domains_ProjectAssets_routes____stmt_1', $assets, true), 'domain routes.php (bootstrap then:) -> ProjectAssetController::index');
        T::true(in_array('sym_php_app_Domains_Assets_routes____stmt_1', $assets, true), 'standalone domain route file -> ProjectAssetController::index');
    });

    $step('route contracts carry bootstrap/app.php, provider and in-file prefixes', function () use ($sgp) {
        $contracts = static fn (string $path) => implode("\n", array_column($sgp->ok('read', ['scope' => 'container', 'path' => $path])['outline'], 'contract'));
        $api = $contracts('routes/api.php');
        foreach ([
            'GET /api/posts -> App\\Http\\Controllers\\PostController@index [posts.index]',
            'POST /api/posts -> App\\Http\\Controllers\\PostController@store [posts.store]',
            'DELETE /api/posts/{post} -> App\\Http\\Controllers\\PostController@destroy [posts.destroy]',
            'POST /api/posts/{post}/publish -> App\\Http\\Controllers\\PostController@publish [posts.publish]',
            'GET /api/health -> App\\Http\\Controllers\\HealthController@__invoke [health]',
            'GET /api/v2/posts -> App\\Http\\Controllers\\PostController@index [v2.posts.index]',
        ] as $route) {
            T::contains($route, $api);
        }
        T::notContains('PUT /api/posts', $api, 'apiResource()->except([update])');
        T::contains('GET /api/project-assets -> App\\Domains\\ProjectAssets\\Http\\Controllers\\ProjectAssetController@index [project-assets.index]', $contracts('app/Domains/ProjectAssets/routes.php'));
        T::contains('POST /api/phone-sync/devices/{device}/sync -> App\\Domains\\PhoneSync\\Http\\Controllers\\SyncController@__invoke [phone-sync.sync]', $contracts('app/Domains/PhoneSync/routes/api.php'));
        T::contains('GET /api/billing/health -> App\\Http\\Controllers\\HealthController@__invoke [billing.health]', $contracts('modules/Billing/routes/api.php'));
        T::contains('GET /v2/assets -> App\\Domains\\ProjectAssets\\Http\\Controllers\\ProjectAssetController@index [assets.index]', $contracts('app/Domains/Assets/routes.php'));
    });

    return $ids;
}
