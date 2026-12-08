<?php

declare(strict_types=1);

use Sace\PhpAdapter\Importer;
use Sace\PhpAdapter\Model;
use Sace\PhpAdapter\RoutePrefixes;
use Sace\PhpAdapter\Routes;
use Sace\PhpAdapter\Server;
use Sace\PhpAdapter\View;

/**
 * Route lines `METHOD /uri [name]` of a static route extraction from `$root`.
 *
 * @return list<string>
 */
function monorepoRouteLines(string $root): array
{
    $lines = array_map(static fn ($r) => $r['method'] . ' ' . $r['uri'] . ($r['name'] !== null && $r['name'] !== '' ? ' [' . $r['name'] . ']' : ''), Server::extractRoutes(['repo_root' => $root]));
    sort($lines, SORT_STRING);
    return $lines;
}

/**
 * A monorepo: three nested Laravel apps under `apps/` (each with `bootstrap/app.php` and its own
 * `composer.json`) and a package that has `routes/api.php` but no `bootstrap/app.php`. The parent
 * has no Laravel app of its own.
 */
function monorepoLayout(): string
{
    $h = "<?php\n\nuse App\\Http\\Controllers\\ProjectController;\nuse Illuminate\\Support\\Facades\\Route;\n\n";
    $controller = "<?php\n\nnamespace App\\Http\\Controllers;\n\nclass ProjectController\n{\n    public function index() {}\n\n    public function show() {}\n}\n";
    $composer = json_encode(['require' => ['laravel/framework' => '^11.0'], 'autoload' => ['psr-4' => ['App\\' => 'app/']]], JSON_UNESCAPED_SLASHES);
    return T::repo([
        // Laravel 11 skeleton: api: file (default /api prefix) and a then: closure using base_path().
        'apps/api/composer.json' => $composer,
        'apps/api/bootstrap/app.php' => "<?php\n\nuse Illuminate\\Foundation\\Application;\nuse Illuminate\\Support\\Facades\\Route;\n\nreturn Application::configure(basePath: dirname(__DIR__))\n    ->withRouting(\n        web: __DIR__.'/../routes/web.php',\n        api: __DIR__.'/../routes/api.php',\n        then: function () {\n            Route::prefix('webhooks')->name('webhooks.')->group(base_path('routes/webhooks.php'));\n        },\n    )->create();\n",
        'apps/api/routes/api.php' => $h . "Route::get('/projects/{project}', [ProjectController::class, 'show'])->name('projects.show');\n",
        'apps/api/routes/web.php' => $h . "Route::get('/', [ProjectController::class, 'index']);\n",
        'apps/api/routes/webhooks.php' => $h . "Route::post('/stripe', [ProjectController::class, 'index'])->name('stripe');\n",
        'apps/api/app/Http/Controllers/ProjectController.php' => $controller,
        'apps/api/storage/framework/views/0a1b2c.php' => "<?php echo 'compiled view';\n",
        'apps/api/bootstrap/cache/packages.php' => "<?php return [];\n",
        // A sibling whose name starts with the first app's: custom apiPrefix, RouteServiceProvider with base_path().
        'apps/api-admin/composer.json' => $composer,
        'apps/api-admin/bootstrap/app.php' => "<?php\n\nuse Illuminate\\Foundation\\Application;\n\nreturn Application::configure(basePath: dirname(__DIR__))\n    ->withRouting(\n        api: __DIR__.'/../routes/api.php',\n        apiPrefix: 'admin/v2',\n    )->create();\n",
        'apps/api-admin/routes/api.php' => $h . "Route::get('/projects', [ProjectController::class, 'index'])->name('projects.index');\n",
        'apps/api-admin/routes/internal.php' => $h . "Route::get('/health', [ProjectController::class, 'index']);\n",
        'apps/api-admin/app/Providers/RouteServiceProvider.php' => "<?php\n\nnamespace App\\Providers;\n\nuse Illuminate\\Support\\Facades\\Route;\nuse Illuminate\\Foundation\\Support\\Providers\\RouteServiceProvider as Base;\n\nclass RouteServiceProvider extends Base\n{\n    public function boot(): void\n    {\n        \$this->routes(function () {\n            Route::middleware('api')->prefix('internal')->group(base_path('routes/internal.php'));\n        });\n    }\n}\n",
        'apps/api-admin/app/Http/Controllers/ProjectController.php' => $controller,
        // No routing rule at all: routes/api.php of the app gets the default /api prefix.
        'apps/legacy/composer.json' => $composer,
        'apps/legacy/bootstrap/app.php' => "<?php\n\n\$app = new Illuminate\\Foundation\\Application(dirname(__DIR__));\n\nreturn \$app;\n",
        'apps/legacy/routes/api.php' => $h . "Route::get('/ping', [ProjectController::class, 'index']);\n",
        'apps/legacy/app/Http/Controllers/ProjectController.php' => $controller,
        // Not an app root (no bootstrap/app.php): no default prefix, storage/ kept.
        'packages/billing/composer.json' => json_encode(['require' => ['illuminate/support' => '^11.0']]),
        'packages/billing/routes/api.php' => $h . "Route::get('/invoices', [ProjectController::class, 'index']);\n",
        'packages/billing/storage/Ledger.php' => "<?php\n\nnamespace Billing\\Storage;\n\nclass Ledger\n{\n}\n",
    ], []);
}

/**
 * Two sibling Laravel apps (`apps/api`, `apps/api-admin`) that both declare
 * `App\Http\Controllers\HealthController`, each with its own `composer.json` PSR-4 map (the
 * admin app also maps `Admin\Support\` => `support/`), under a root `composer.json` that maps only
 * a shared package.
 */
function siblingAppsLayout(): string
{
    $h = "<?php\n\nuse App\\Http\\Controllers\\HealthController;\nuse Illuminate\\Support\\Facades\\Route;\n\n";
    $controller = static fn (string $app) => "<?php\n\nnamespace App\\Http\\Controllers;\n\nclass HealthController\n{\n    public function show()\n    {\n        return '{$app}';\n    }\n}\n";
    $boot = "<?php\n\nuse Illuminate\\Foundation\\Application;\n\nreturn Application::configure(basePath: dirname(__DIR__))\n    ->withRouting(\n        api: __DIR__.'/../routes/api.php',\n    )->create();\n";
    $composer = static fn (array $psr4) => json_encode(['require' => ['laravel/framework' => '^11.0'], 'autoload' => ['psr-4' => $psr4]], JSON_UNESCAPED_SLASHES);
    return T::repo([
        'apps/api/composer.json' => $composer(['App\\' => 'app/']),
        'apps/api/bootstrap/app.php' => $boot,
        'apps/api/routes/api.php' => $h . "Route::get('/health', [HealthController::class, 'show']);\n",
        'apps/api/app/Http/Controllers/HealthController.php' => $controller('api'),
        'apps/api-admin/composer.json' => $composer(['App\\' => 'app/', 'Admin\\Support\\' => 'support/']),
        'apps/api-admin/bootstrap/app.php' => $boot,
        'apps/api-admin/routes/api.php' => $h . "Route::get('/admin-health', [HealthController::class, 'show']);\n",
        'apps/api-admin/app/Http/Controllers/HealthController.php' => $controller('api-admin'),
        'packages/shared/Money.php' => "<?php\n\nnamespace Shared;\n\nclass Money\n{\n}\n",
    ], ['Shared\\' => 'packages/shared/']);
}

/**
 * `uri => [controller container path, action container path]` of the routes `extract_routes`
 * reports for `$params`, with symbol ids mapped back to the containers of `$snap`.
 *
 * @return array<string, array{0: ?string, 1: ?string}>
 */
function routeTargets(array $snap, array $params): array
{
    $path = static fn (?string $sid) => $sid === null ? null : ($snap['containers'][$snap['symbols'][$sid]['container_id'] ?? '']['path_meta'] ?? $sid);
    $out = [];
    foreach (Server::extractRoutes($params) as $r) {
        $out[$r['uri']] = [$path($r['controller_symbol']), $path($r['action_symbol'])];
    }
    ksort($out);
    return $out;
}

return [
    'sibling apps declaring the same controller FQCN: each route links its own app\'s controller (#40)' => function () {
        $root = (string) realpath(siblingAppsLayout());
        $snap = T::import($root);
        $api = 'apps/api/app/Http/Controllers/HealthController.php';
        $admin = 'apps/api-admin/app/Http/Controllers/HealthController.php';
        $want = ['/api/admin-health' => [$admin, $admin], '/api/health' => [$api, $api]];
        T::eq($want, routeTargets($snap, ['repo_root' => $root]), 'full import');
        $controllers = [T::sym($snap, 'HealthController', $api)['symbol_id'], T::sym($snap, 'HealthController', $admin)['symbol_id']];
        T::eq([], T::validate($snap, $controllers, $root), 'one HealthController per app root is no duplicate declaration');
        // Closure slices: the other app's controller is outside the slice, so the target comes
        // from what this process learned at import, which must stay scoped per app root.
        foreach (['apps/api/routes/api.php', 'apps/api-admin/routes/api.php'] as $routes) {
            $part = $snap;
            $part['containers'] = array_filter($snap['containers'], static fn ($c) => $c['path_meta'] === $routes);
            $part['symbols'] = array_filter($snap['symbols'], static fn ($sv) => isset($part['containers'][$sv['container_id']]));
            $uri = str_starts_with($routes, 'apps/api/') ? '/api/health' : '/api/admin-health';
            T::eq([$uri => $want[$uri]], routeTargets($snap, ['repo_root' => $root, 'snapshot' => $part]), "slice of {$routes}");
        }
    },
    'nested apps\' composer.json PSR-4 maps apply inside their own app root only (#40)' => function () {
        $root = (string) realpath(siblingAppsLayout());
        $ctr = static fn (string $path) => ['container_id' => 'ctr_' . md5($path), 'language' => Model::LANGUAGE, 'kind' => 'module', 'path_meta' => $path, 'external_imports' => []];
        $paths = ['apps/api/app/Models/User.php', 'apps/api-admin/support/Clock.php', 'apps/api/support/Clock.php', 'packages/shared/Money.php'];
        $containers = [];
        foreach ($paths as $p) {
            $c = $ctr($p);
            $containers[$c['container_id']] = $c;
        }
        $view = new View(['snapshot_id' => '', 'symbols' => [], 'containers' => $containers], $root);
        $ns = [];
        foreach ($containers as $cid => $c) {
            $ns[$c['path_meta']] = $view->namespaceOf($cid);
        }
        T::eq([
            'apps/api/app/Models/User.php' => 'App\\Models',
            'apps/api-admin/support/Clock.php' => 'Admin\\Support',
            'apps/api/support/Clock.php' => '',
            'packages/shared/Money.php' => 'Shared',
        ], $ns);
    },
    'monorepo parent import gives each nested app the prefixes of importing it directly' => function () {
        $root = monorepoLayout();
        $want = [
            'apps/api' => ['GET /', 'GET /api/projects/{project} [projects.show]', 'POST /webhooks/stripe [webhooks.stripe]'],
            'apps/api-admin' => ['GET /admin/v2/projects [projects.index]', 'GET /internal/health'],
            'apps/legacy' => ['GET /api/ping'],
        ];
        $union = ['GET /invoices'];
        foreach ($want as $app => $lines) {
            sort($lines, SORT_STRING);
            T::eq($lines, monorepoRouteLines($root . '/' . $app), "direct import of {$app}");
            array_push($union, ...$lines);
        }
        sort($union, SORT_STRING);
        T::eq($union, monorepoRouteLines($root), 'parent import');
        $show = array_values(array_filter(Server::extractRoutes(['repo_root' => $root]), static fn ($r) => $r['uri'] === '/api/projects/{project}'))[0];
        T::eq('sym_php_apps_api_routes_api____stmt_1', $show['symbol_id']);
        T::true($show['controller_symbol'] !== null, 'nested controller resolves: ' . json_encode($show));
    },
    'app roots: nested bootstrap/app.php dirs, longest first, always the repo root' => function () {
        T::eq(['apps/api-admin/', 'apps/api/', ''], RoutePrefixes::appRoots(['apps/api/bootstrap/app.php', 'apps/api-admin/bootstrap/app.php', 'packages/billing/routes/api.php', 'apps/api/routes/api.php']));
        T::eq([''], RoutePrefixes::appRoots(['bootstrap/app.php', 'routes/api.php', 'modules/Billing/routes/api.php']));
        T::eq('apps/api/', RoutePrefixes::appOf(['apps/api-admin/', 'apps/api/', ''], 'apps/api/routes/api.php'));
        T::eq('apps/api-admin/', RoutePrefixes::appOf(['apps/api-admin/', 'apps/api/', ''], 'apps/api-admin/routes/api.php'));
        T::eq('', RoutePrefixes::appOf(['apps/api-admin/', 'apps/api/', ''], 'packages/billing/routes/api.php'));
        T::eq('api', Routes::filePrefix('apps/api/routes/api.php', 'apps/api/'));
        T::eq('', Routes::filePrefix('apps/api/routes/api.php'));
        T::eq('', Routes::filePrefix('apps/api/routes/web.php', 'apps/api/'));
        T::eq('api', Routes::filePrefix('routes/api.php'));
    },
    'nested storage and cache source paths honor the supplied manifest' => function () {
        $files = Importer::collectFiles(monorepoLayout(), ['packages/billing/storage/Ledger.php', 'apps/api/bootstrap/app.php']);
        T::true(!in_array('apps/api/storage/framework/views/0a1b2c.php', $files, true), 'nested storage excluded: ' . json_encode($files));
        T::true(!in_array('apps/api/bootstrap/cache/packages.php', $files, true), 'nested bootstrap/cache excluded');
        T::true(in_array('packages/billing/storage/Ledger.php', $files, true), 'non-app storage kept');
        T::true(in_array('apps/api/bootstrap/app.php', $files, true), 'nested bootstrap/app.php kept');
    },
    'editing a nested bootstrap/app.php on disk relearns that app, and only that app' => function () {
        $root = (string) realpath(monorepoLayout());
        RoutePrefixes::forget($root);
        T::eq(['prefix' => 'api', 'name' => ''], RoutePrefixes::for($root, 'apps/legacy/routes/api.php'));
        T::eq(['prefix' => 'admin/v2', 'name' => ''], RoutePrefixes::for($root, 'apps/api-admin/routes/api.php'));
        T::eq(['prefix' => '', 'name' => ''], RoutePrefixes::for($root, 'packages/billing/routes/api.php'));
        // apps/legacy/bootstrap/app.php registers no rule; it is watched because it is an app root.
        file_put_contents($root . '/apps/legacy/bootstrap/app.php', "<?php\n\nuse Illuminate\\Foundation\\Application;\n\nreturn Application::configure(basePath: dirname(__DIR__))\n    ->withRouting(\n        api: __DIR__.'/../routes/api.php',\n        apiPrefix: 'legacy/v1',\n    )->create();\n");
        clearstatcache();
        T::true(RoutePrefixes::refreshIfChanged($root), 'nested bootstrap/app.php is watched');
        T::eq(['prefix' => 'legacy/v1', 'name' => ''], RoutePrefixes::for($root, 'apps/legacy/routes/api.php'));
        T::eq(['prefix' => 'admin/v2', 'name' => ''], RoutePrefixes::for($root, 'apps/api-admin/routes/api.php'));
        T::eq(['prefix' => 'api', 'name' => ''], RoutePrefixes::for($root, 'apps/api/routes/api.php'));
        RoutePrefixes::forget($root);
    },
];
