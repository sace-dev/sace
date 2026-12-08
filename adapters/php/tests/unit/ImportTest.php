<?php

declare(strict_types=1);

use Sace\PhpAdapter\Composer;
use Sace\PhpAdapter\Importer;
use Sace\PhpAdapter\Server;

return [
    'imports every php file and skips blade templates' => function () {
        $snap = T::fixture();
        $paths = array_column($snap['containers'], 'path_meta');
        sort($paths);
        T::true(in_array('app/Models/Post.php', $paths, true), 'Post.php imported');
        T::true(in_array('routes/api.php', $paths, true), 'routes/api.php imported');
        T::true(in_array('database/migrations/2026_01_01_000000_create_posts_table.php', $paths, true), 'migration imported');
        foreach ($paths as $p) {
            T::true(!str_ends_with($p, '.blade.php'), "blade excluded: {$p}");
        }
        $onDisk = 0;
        $it = new RecursiveIteratorIterator(new RecursiveDirectoryIterator(T::FIXTURE, FilesystemIterator::SKIP_DOTS));
        foreach ($it as $f) {
            if (str_ends_with($f->getFilename(), '.php') && !str_ends_with($f->getFilename(), '.blade.php')) {
                $onDisk++;
            }
        }
        T::eq($onDisk, count($paths), 'one container per non-blade .php file');
    },
    'standalone collection retains source in ambiguous directories' => function () {
        $dir = T::tempDir('excl');
        T::copyTree(T::FIXTURE, $dir);
        foreach (['vendor/laravel/framework/src/X.php', 'node_modules/pkg/a.php', 'storage/framework/views/abc.php', 'bootstrap/cache/services.php', 'public/build/x.php', '.phpunit.cache/t.php', '.git/hooks/x.php', '_ide_helper.php', '.phpstorm.meta.php', 'app/Ok.php'] as $rel) {
            @mkdir(dirname($dir . '/' . $rel), 0777, true);
            file_put_contents($dir . '/' . $rel, "<?php\n\nnamespace App;\n\nclass Ok {}\n");
        }
        $paths = Importer::collectFiles($dir);
        foreach (['app/Ok.php', 'vendor/laravel/framework/src/X.php', 'storage/framework/views/abc.php', 'bootstrap/cache/services.php', 'public/build/x.php', '.phpunit.cache/t.php'] as $candidate) {
            T::true(in_array($candidate, $paths, true), "source kept: {$candidate}");
        }
        foreach (['node_modules/pkg/a.php', '.git/hooks/x.php', '_ide_helper.php', '.phpstorm.meta.php'] as $excluded) {
            T::true(!in_array($excluded, $paths, true), "excluded: {$excluded}");
        }
        $manifest = ['storage/framework/views/abc.php', 'app/Ok.php', '.git/hooks/x.php'];
        T::eq(['app/Ok.php', 'storage/framework/views/abc.php'], Importer::collectFiles($dir, $manifest));
    },
    'psr-4 map from autoload and autoload-dev' => function () {
        $map = Composer::psr4(realpath(T::FIXTURE));
        T::eq(['app'], $map['App\\']);
        T::eq(['database/factories'], $map['Database\\Factories\\']);
        T::eq(['database/seeders'], $map['Database\\Seeders\\']);
        T::eq(['tests'], $map['Tests\\']);
        T::eq('App\\Http\\Controllers', Composer::namespaceForPath($map, 'app/Http/Controllers/X.php'));
        T::eq('Database\\Factories', Composer::namespaceForPath($map, 'database/factories/PostFactory.php'));
        T::eq(null, Composer::namespaceForPath($map, 'routes/api.php'));
        T::eq(['app/Services/Ghost.php'], Composer::candidatePaths($map, 'App\\Services\\Ghost'));
        T::true(Composer::isProjectName($map, 'App\\Models\\User'), 'App is project');
        T::true(!Composer::isProjectName($map, 'Illuminate\\Support\\Str'), 'Illuminate is vendor');
    },
    'deterministic symbol and container ids' => function () {
        $snap = T::fixture();
        T::true(isset($snap['symbols']['sym_php_app_Models_Post__Post']), 'class id');
        T::true(isset($snap['symbols']['sym_php_app_helpers__post_url']), 'helper id');
        T::true(isset($snap['symbols']['sym_php_routes_api____stmt_1']), 'route statement id');
        T::true(isset($snap['symbols']['sym_php_database_migrations_2026_01_01_000000_create_posts_table____return']), 'migration id');
        $post = $snap['symbols']['sym_php_app_Models_Post__Post'];
        T::eq('class', $post['kind']);
        T::eq('type', $post['namespace']);
        T::eq('exported', $post['visibility']);
        T::eq(null, $post['parent_id']);
        T::eq('ctr_' . substr(hash('sha256', 'app/Models/Post.php'), 0, 12), $post['container_id']);
        T::eq($snap['snapshot_id'], T::import(T::FIXTURE)['snapshot_id'], 'import twice, same snapshot');
    },
    'kinds of every laravel file shape' => function () {
        $snap = T::fixture();
        T::eq('enum', T::sym($snap, 'PostStatus')['kind']);
        T::eq('interface', T::sym($snap, 'PublishesPosts')['kind']);
        T::eq('trait', T::sym($snap, 'HasSlug')['kind']);
        T::eq('function', T::sym($snap, 'post_url')['kind']);
        T::eq('constant', T::sym($snap, 'BLOG_VERSION')['kind']);
        T::eq('anonymous_class', T::sym($snap, '__return', 'create_posts_table.php')['kind']);
        T::eq('return', T::sym($snap, '__return', 'config/app.php')['kind']);
        T::eq('return', T::sym($snap, '__return', 'bootstrap/app.php')['kind']);
        T::eq('statement', T::sym($snap, '__stmt_1', 'routes/api.php')['kind']);
    },
    'container header keeps open tag, declare, namespace and imports verbatim' => function () {
        $snap = T::fixture();
        $ctr = $snap['containers']['ctr_' . substr(hash('sha256', 'app/Services/PostService.php'), 0, 12)];
        T::eq(['<?php', 'declare(strict_types=1);', 'namespace App\\Services;', 'use App\\Contracts\\PublishesPosts;', 'use App\\Enums\\PostStatus;', 'use App\\Models\\{Post, User};', 'use Illuminate\\Support\\Facades\\DB;', 'use Illuminate\\Support\\Facades\\Log;'], $ctr['external_imports']);
        // dep_order: the project containers named by `use` lines (group use expanded), in order.
        $deps = array_map(static fn ($d) => $snap['containers'][$d['container_id']]['path_meta'], $ctr['dep_order']);
        T::eq(['app/Contracts/PublishesPosts.php', 'app/Enums/PostStatus.php', 'app/Models/Post.php', 'app/Models/User.php'], $deps);
    },
    'edges: extends, implements, trait use, type hints, promoted ctor, static calls, ::class, attributes' => function () {
        $snap = T::fixture();
        $edges = T::edges(T::sym($snap, 'Post'));
        T::true(in_array('app_Concerns_HasSlug__HasSlug:TraitImpl', $edges, true), 'project trait use => TraitImpl (class shell)');
        T::true(in_array('app_Observers_PostObserver__PostObserver:References', $edges, true), '#[ObservedBy([PostObserver::class])]');
        T::true(in_array('app_Enums_PostStatus__PostStatus:References', T::edges(T::sym($snap, 'Post::casts')), true), 'enum cast, in the method');
        T::true(in_array('app_Models_User__User:References', T::edges(T::sym($snap, 'Post::author')), true), 'belongsTo(User::class)');
        $svc = T::edges(T::sym($snap, 'PostService'));
        T::true(in_array('app_Contracts_PublishesPosts__PublishesPosts:Implements', $svc, true), 'implements');
        T::true(in_array('app_Services_SlugGenerator__SlugGenerator:TypeRef', T::edges(T::sym($snap, 'PostService::__construct')), true), 'promoted ctor type, same namespace');
        $draft = T::edges(T::sym($snap, 'PostService::createDraft'));
        T::true(in_array('app_Services_SlugGenerator__SlugGenerator:Calls', $draft, true), '$this->slugs->generate(): the class');
        T::true(in_array('app_Services_SlugGenerator__SlugGenerator__generate:Calls', $draft, true), '$this->slugs->generate(): the exact method');
        T::true(in_array('app_Services_PostService__PostService____construct:References', $draft, true), '$this->slugs is declared by the promoted ctor');
        T::true(in_array('app_Models_Post__Post:Calls', $draft, true), 'Post::create() through group use');
        T::true(in_array('app_Models_User__User:TypeRef', $draft, true), 'User from group use');
        T::true(!in_array('app_Services_PostService__PostService:Calls', $draft, true), 'no edge to its own class shell (parent_id covers it)');
        T::true(in_array('app_Http_Controllers_Controller__Controller:Extends', T::edges(T::sym($snap, 'PostController')), true), 'extends base controller');
        T::true(in_array('app_Services_PostService__PostService:TypeRef', T::edges(T::sym($snap, 'PostController::__construct')), true), 'DI type hint');
        $store = T::edges(T::sym($snap, 'PostController::store'));
        T::true(in_array('app_Services_PostService__PostService:Calls', $store, true), 'typed DI call: class');
        T::true(in_array('app_Services_PostService__PostService__publish:Calls', $store, true), 'typed DI call: PostService::publish');
        T::true(in_array('app_Http_Requests_StorePostRequest__StorePostRequest:TypeRef', $store, true), 'FormRequest type hint');
        $test = T::sym($snap, 'PostTest');
        T::true(in_array('tests_TestCase__TestCase:Extends', T::edges($test), true), 'autoload-dev Tests\\TestCase');
        T::true(in_array('app_Models_User__User:Calls', T::edges(T::sym($snap, 'PostTest::test_it_lists_published_posts')), true), 'User::factory()');
        foreach (T::sym($snap, 'User')['refs'] as $e) {
            T::true(!str_contains($e['to'], 'HasFactory'), 'vendor traits produce no edges');
        }
    },
    'edges: unions, intersections, nullable, aliases, use function, catch, instanceof, new' => function () {
        $root = T::repo([
            'app/A.php' => "<?php\n\nnamespace App;\n\nclass A {}\n",
            'app/B.php' => "<?php\n\nnamespace App;\n\ninterface B {}\n",
            'app/C.php' => "<?php\n\nnamespace App;\n\nclass C extends \\Exception {}\n",
            'app/Support/helpers.php' => "<?php\n\nnamespace App\\Support;\n\nfunction helper(int \$x): int\n{\n    return \$x;\n}\n\nconst LIMIT = 3;\n",
            'app/Use.php' => "<?php\n\nnamespace App;\n\nuse App\\A as Alias;\nuse function App\\Support\\helper;\nuse const App\\Support\\LIMIT;\n\nfinal class UseIt\n{\n    public function run(A|B \$u, (A&B)|null \$i, ?Alias \$n): ?C\n    {\n        try {\n            \$a = new Alias();\n            if (\$a instanceof B) {\n                return null;\n            }\n            helper(LIMIT);\n        } catch (C \$e) {\n        }\n        return null;\n    }\n}\n",
        ]);
        $snap = T::import($root);
        $e = T::edges(T::sym($snap, 'UseIt::run'));
        foreach (['app_A__A:TypeRef', 'app_B__B:TypeRef', 'app_C__C:TypeRef', 'app_A__A:Instantiates', 'app_B__B:References', 'app_C__C:References', 'app_Support_helpers__helper:Calls', 'app_Support_helpers__LIMIT:References'] as $want) {
            T::true(in_array($want, $e, true), "edge {$want} in " . json_encode($e));
        }
    },
    'route files produce Calls edges to controllers (tuples, invokables, controller groups)' => function () {
        $snap = T::fixture();
        T::true(in_array('app_Http_Controllers_HealthController__HealthController:Calls', T::edges(T::sym($snap, '__stmt_2', 'routes/api.php')), true), 'invokable');
        T::true(in_array('app_Http_Controllers_PostController__PostController:Calls', T::edges(T::sym($snap, '__stmt_3', 'routes/api.php')), true), 'apiResource + tuple');
        T::true(in_array('app_Http_Middleware_EnsureJson__EnsureJson:References', T::edges(T::sym($snap, '__stmt_3', 'routes/api.php')), true), 'middleware class');
        T::true(in_array('app_Http_Controllers_PostController__PostController:Calls', T::edges(T::sym($snap, '__stmt_4', 'routes/api.php')), true), 'controller group');
    },
    'contracts are signature stubs without bodies or private members' => function () {
        $snap = T::fixture();
        $s = T::sym($snap, 'PostService')['contract']['surface'];
        T::eq("final readonly class PostService implements \\App\\Contracts\\PublishesPosts\n{\n}", $s, 'class shell: its own surface, methods are their own symbols');
        $m = T::sym($snap, 'PostService::publish')['contract']['surface'];
        T::eq('public function publish(\\App\\Models\\Post $post, bool $notify = ...): \\App\\Models\\Post;', $m);
        T::eq('public function __construct(private \\App\\Services\\SlugGenerator $slugs);', T::sym($snap, 'PostService::__construct')['contract']['surface']);
        T::notContains('transaction', T::sym($snap, 'PostService::createDraft')['contract']['surface']);
        T::eq('function post_url(\\App\\Models\\Post $post, bool $absolute = ...): string;', T::sym($snap, 'post_url')['contract']['surface']);
        T::contains("case Published = 'published';", T::sym($snap, 'PostStatus')['contract']['surface']);
        T::eq(hash('sha256', "php\0" . $s), T::sym($snap, 'PostService')['contract']['contract_hash']);
    },
    'files without an open tag import as bare declarations only for create_symbol id derivation' => function () {
        $dir = T::tempDir('bare');
        @mkdir($dir . '/app/Services', 0777, true);
        file_put_contents($dir . '/app/Services/TagService.php', "class TagService\n{\n}");
        $snap = T::wire(Importer::importFiles($dir, ['app/Services/TagService.php']));
        T::eq(['sym_php_app_Services_TagService__TagService'], array_keys($snap['symbols']));
        T::eq('class', $snap['symbols']['sym_php_app_Services_TagService__TagService']['kind']);
    },
    'import_files returns only the requested containers with full-import ids' => function () {
        $snap = T::wire(Importer::importFiles(T::FIXTURE, ['./app/Models/Post.php', 'routes/api.php']));
        T::eq(2, count($snap['containers']));
        T::true(isset($snap['symbols']['sym_php_app_Models_Post__Post']), 'same id as full import');
        T::eq(T::fixture()['symbols']['sym_php_app_Models_Post__Post'], $snap['symbols']['sym_php_app_Models_Post__Post']);
        Server::$repoRoot = realpath(T::FIXTURE);
    },
];
