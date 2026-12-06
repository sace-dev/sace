# PHP / Laravel Language Adapter (`adapters/php/`)

A SACE `LanguageAdapter` sidecar for PHP 8.1+ and Laravel 10, 11 and 12, also run on a Laravel 13 app. It speaks the same line-delimited JSON-RPC protocol as the TypeScript and Python adapters (`crates/sace-adapter-stdio/src/lib.rs`) and works with `sace-engine` and `sace-server`.

- **Real AST:** parsing, name resolution and printing use [`nikic/php-parser`](https://github.com/nikic/PHP-Parser) 5. No regex parsing of PHP.
- **Static only:** it never boots Laravel or runs project code. The only processes it spawns are `php -l` and, when the repo has it, PHPStan.
- **Soundness mode:** `DynamicPartial`. Calls it can resolve statically are checked exactly. Laravel magic is skipped, never guessed at.

## Install and run

```bash
(cd adapters/php && composer install)        # one dependency: nikic/php-parser

# Register a Laravel app with the PHP sidecar
sace-server repo register --data-dir ~/.sace/data --id my-laravel \
  --root /path/to/laravel-app --adapter php=php,/abs/path/to/adapters/php/bin/sace-adapter-php --import
```

Any `php` >= 8.1 on `PATH` works. Nothing in the Laravel app needs to be installed: `vendor/` is optional. When it is present, the adapter uses it to see more (see Validation).

`bin/sace-adapter-php routes <repo>` prints the static HTTP route table as JSON.

**Memory.** At startup the sidecar raises `memory_limit` to `$SACE_PHP_MEMORY_LIMIT` (default `1024M`). It only ever raises it: a higher limit or `-1` is kept, and the env var never lowers one. `handshake` reports the limit in effect. Imports, route scans and wide validations keep one container's ASTs at a time, and imports run `gc_collect_cycles()` every 500 files. On a generated 5,000-file Laravel repo (20,002 symbols), `import_repo` and `routes` peak at about 165 MB of PHP heap, and a `validate_scoped` of every symbol over stdio peaks at 324 MB RSS.

## How a Laravel repo maps to SACE

**Files.** Every `.php` file becomes one container (`ctr_<sha256(path)[:12]>`). Skipped:

- `*.blade.php`
- `vendor/`, `node_modules/`, `.git/` and `.phpunit.cache/`, anywhere in the tree
- `storage/`, `bootstrap/cache/`, `public/build/`, `public/hot` and `public/vendor` at the repo root
- the IDE stubs `_ide_helper*.php` and `.phpstorm.meta.php`
- anything ignored by git, or listed in `SACE_EXCLUDE`

**Header.** The container's `external_imports` hold the file header, one statement per entry and verbatim:

- `<?php`
- `declare(strict_types=1);`
- `namespace App\Http\Controllers;`
- `use` imports, including aliases, group `use App\Models\{User, Post};`, `use function` and `use const`

A trait `use HasFactory, SoftDeletes;` inside a class body is part of the class, not the header. `dep_order` lists the project containers named by header imports.

**Symbols.** Each top-level declaration or statement is one symbol. Methods of top-level classes, interfaces, traits and enums are symbols of their own, with `parent_id` set to their class.

| Source | `kind` | `display_name` | id |
| --- | --- | --- | --- |
| `class` (also `final`, `readonly`, `abstract`), `interface`, `trait`, `enum` | same | `PostService` | `sym_php_app_Services_PostService__PostService` |
| a method of one of those | `method` | `PostService::publish` | `sym_php_app_Services_PostService__PostService__publish` |
| `function`, and `if (! function_exists('x')) { function x() {} }` | `function` | `x` | `sym_php_app_helpers__x` |
| `const X = ...;`, `define('X', ...)` | `constant` | `X` | |
| `return new class extends Migration { ... };` | `anonymous_class` | `__return` | `sym_php_database_migrations_<file>____return` |
| `return [...]` (config), `return Application::configure(...)` | `return` | `__return` | |
| other statements (`Route::...`) | `statement` | `__stmt_<rank>` | |
| a file that cannot round-trip (inline HTML, `?>`, braced or multiple namespaces) | `file` | `__file` | |

`search_symbols` finds the method `ProjectAssetController::index` by `index`, by `ProjectAssetController::index` and by `ProjectAssetController`. A method's `namespace` is `value`; its `visibility` is `exported` when it is public, else `private`.

The class symbol is a "shell": the class declaration with its trailing run of methods taken out. It keeps the PHPDoc, attributes, header, traits (`use HasFactory;`), constants, enum cases, properties, any method that comes before one of those, and the closing `}`. Each method body starts at the line of its first PHPDoc, comment or attribute, indentation included. Anonymous classes (migrations) and classes inside `if` blocks are not split.

PHPDoc and attributes (`#[ObservedBy(...)]`, `#[AsCommand(...)]`, `#[Override]`) stay in the body of the symbol they belong to. A comment on the same line as a statement stays with that statement. Consecutive plain statements with no blank line between them form one symbol, so a routes file splits into its natural blocks.

**Lossless projection.** `project_container` rebuilds the file byte for byte. Two items are joined with `"\n"` when both are `use` lines and with a blank line otherwise. A gap that differs from that default is kept as trailing whitespace on the item before it. Every import is checked against `project(split(file)) == file`, and any file that would not match is kept as one verbatim `file` symbol. The one normalisation: a file with no final newline gets one.

Methods are spliced back into their class shell before its closing `}`, in `order_rank` order. They are separated by a blank line, with a newline before the `}`, and the same trailing-whitespace rule applies. A method belongs to the nearest class symbol before it, so a method created after `PostController::index`, or appended to the file, lands inside the class. A class is split only when this splice reproduces it exactly; otherwise it stays one symbol.

A container created through SACE with no header gets `<?php` and, when `composer.json` PSR-4 maps its path, the matching `namespace` line.

**Edges (`refs`)**

- `Extends`: `extends`
- `Implements`: `implements`
- `TraitImpl`: class-body `use Trait;`
- `Instantiates`: `new X`
- `TypeRef`: parameter, return and property types, including unions, intersections, nullables and promoted constructor parameters
- `Calls`:
  - static calls `X::m()`
  - project function calls
  - typed method calls such as `$this->service->publish()`, `$param->m()`, `$local = new X; $local->m()`
  - route targets: `[PostController::class, 'index']`, `'PostController@index'`, invokable `X::class`, `Route::controller(X::class)->group(...)`, resources
  - each of these goes to the class and to the exact method symbol that runs, found through traits, parents and interfaces. `new X` also reaches `X::__construct`.
- `References` from a method to the symbol that declares a property it calls through. `$this->posts->publish()` depends on the constructor that promotes `$posts`, so changing that type re-validates the caller.
- `References`: `X::class`, `X::CONST`, attributes, `instanceof`, `catch`, middleware classes

A method has no edge to its own class shell: `parent_id` already makes it a dependent. `callers` therefore works at both levels: `callers(PostService::publish)` lists `PostController::store`, and `callers(PostController::index)` lists the route statements.

Names resolve against the file's `namespace` and `use` table, and edges only point at project symbols. SACE hands adapters closure slices, so a name outside the slice resolves to the exact id this process learned from an earlier snapshot of the repo. A project-namespace name with no known id becomes an `Unresolved` edge to its FQCN, which SACE reports as `callers` coverage. The adapter never guesses an id, because a resolved edge to a missing symbol would fail the commit.

**Monorepos.** Every directory holding a `composer.json` is a package that owns the files below it, up to the next nested `composer.json`. This works the same for Laravel apps, Symfony bundles, Drupal modules and plain Composer workspaces. `bootstrap/app.php` plays no part in it. When several packages declare the same class, method, function or constant name, every declaration is indexed. A reference resolves to the copy in its own package, then to the repo root package's copy, then to the first one seen. A package's own PSR-4 map applies inside it, ahead of the root's. The same name in two packages is not a duplicate declaration. Class hierarchies learned for `rename_symbol_body` are kept per package. The lookup scope is passed with every call, so no request inherits another's scope.

**Contracts.** The contract surface is a stub with no bodies or attributes. A class shell's stub lists its header, traits, constants, cases, all properties and any unsplit public or protected methods. A method's contract is its own signature, whatever its visibility:

```text
final readonly class PostService implements \App\Contracts\PublishesPosts
{
}

public function publish(\App\Models\Post $post, bool $notify = ...): \App\Models\Post;
```

A route symbol's contract is its route table. It includes `Route::prefix`, `name`, `controller`, nested `group`s (closure and legacy array form), `apiResource` / `resource` / `resources` / `singleton` with `only`, `except` and `parameters`, and `match` / `any` / `view` / `redirect`.

**Route discovery.** Any `.php` file can register routes, not only files under `routes/`. `Route::` and `$router->` calls are read from statements, method bodies (a provider's `boot()`), and closures passed to any call (`withRouting(then:)`, `$this->routes(fn)`). A file's URI and name prefix come from whatever registers it:

- `bootstrap/app.php`: `withRouting(web:, api:, apiPrefix:)`, where `web` and `api` take a path or an array of paths
- `->group(<file>)` after `prefix()` / `name()` / `middleware()`, `loadRoutesFrom(<file>)`, and `require <file>` inside a group, in any file, including a `then:` closure or a `*ServiceProvider`
- `foreach (glob(app_path('Domains/*/routes.php')) as $f) { Route::prefix('api')->group($f); }`
- another routes file, for nested registrations

Paths may use string literals, `.`, `__DIR__`, `dirname()`, `base_path()` and `app_path()`. A file nothing registers gets no prefix, except `routes/api.php`, which gets `api` (`SACE_PHP_API_PREFIX` overrides it). Prefix rules are learned at `import_repo` (or from disk after a restart), so a route contract does not change when a closure slice leaves out `bootstrap/app.php`.

```text
GET /api/posts -> App\Http\Controllers\PostController@index [posts.index]
POST /api/posts/{post}/publish -> App\Http\Controllers\PostController@publish [posts.publish]
```

```text
GET /api/project-assets -> App\Domains\ProjectAssets\Http\Controllers\ProjectAssetController@index [project-assets.index]
```

Changing a signature or a route changes the contract, so SACE re-validates every caller.

## Validation (`validate_scoped`)

Only the `to_check` symbols are reported. Each diagnostic's line counts from the start of the symbol body.

**Tier 1 (always on)**

1. Every checked body parses with `nikic/php-parser`, and so does the projected file. The parser uses the newest PHP grammar, whatever PHP runs the adapter.
2. `php -l` accepts the projected file. This catches compile errors such as a method declared twice. Its parse errors are ignored, since they only mean the adapter's PHP is older than the project's syntax. A compile error is reported only when the unedited file on disk compiles cleanly.
3. The body still declares the symbol's name, and the recorded contract matches the body. A method body must declare exactly that one method. It is parsed inside a throwaway class.
4. No class-like or function is declared twice.
5. Names in the project's own PSR-4 namespaces exist. Flagged: `new`, static calls, constants, types, `extends`, `implements`, traits, qualified functions, and route controllers. `X::class`, `instanceof`, `catch` and attribute names are not flagged, because PHP never autoloads them.
6. Calls into project code are checked: the methods, functions, constructors, class constants and enum cases must exist, and calls must pass enough arguments. They must not pass too many, or unknown named arguments, except to interface or abstract methods.

**Zero false positives on Laravel magic.** A call is checked only when the target's whole hierarchy is project code, with no `__call`, `__callStatic` or `__get` and no `@method`, `@mixin` or `@property` PHPDoc. These are never checked:

- anything that extends a vendor class: Eloquent `Model`, `Facade`, `FormRequest`, `Request`, `JsonResource`, `ServiceProvider`
- global helpers (`app()`, `auth()`, `config()`, `collect()`, `now()`, `route()`, `view()`, and the rest)
- `$this` inside closures, which Laravel rebinds in macros
- `self`, `static` and `$this` inside traits
- calls on interface- or abstract-typed receivers
- calls guarded by `method_exists`
- instance calls on a non-final class the project extends
- calls that use `...$spread` or first-class callables

Tier 1 reports zero diagnostics on correct code across these corpora:

- the fixture app
- a fresh `laravel/laravel` 12 skeleton
- the whole `laravel/framework` source (1,500 files, 14,845 symbols, 13,232 of them methods)
- Carbon, Symfony Console, HttpFoundation and HttpKernel, Guzzle, Monolog, Flysystem, php-parser, Laravel Prompts and ramsey/uuid

Every one of those files projects byte for byte, and each corpus re-imports to an identical snapshot.

An undefined-class check only fires when the repo root is known (from import, or `SACE_REPO_ROOT`, which `sace-server` sets) and `composer.json` declares PSR-4. A class also counts as existing when any of these is true:

- it is in the snapshot
- it appeared in any earlier snapshot. These names persist in `known-<repo_hash>.json` next to the scratch dirs, so they survive a restart
- its PSR-4 file exists
- installed `vendor/composer/autoload_psr4.php` or `autoload_classmap.php` provides it (read as data, never executed)
- no directory exists for its namespace, so another package may own it

**Tier 2 (PHPStan / Larastan)**

Tier 2 runs automatically when the repo has `vendor/bin/phpstan` plus `phpstan.neon`, `phpstan.neon.dist` or `phpstan.dist.neon`, and Tier 1 passed:

- It analyses the projected files from the scratch dir with the repo's config.
- It subtracts any finding already reported for the unedited file on disk, so existing PHPStan debt never blocks a commit.
- It maps the remaining findings to symbol and line.

Set `SACE_PHP_PHPSTAN=0` to turn it off. `SACE_PHP_PHPSTAN_TIMEOUT` (default 60 s) bounds each run. A timeout or crash falls back to Tier 1 silently.

## Scratch directory

`php -l` and PHPStan overlays go to `<base>/scratch-<repo_hash>-<pid>`. `<base>` is `$SACE_PHP_SCRATCH_DIR` if set, else `$TMPDIR/sace-adapter-php`.

- The directory belongs to one process and is created on first use.
- It is deleted on stdin EOF, which is how SACE stops a sidecar.
- Directories left by dead processes are swept at startup.

## Protocol methods

| Method | Notes |
| --- | --- |
| `import_repo`, `import_files` | Deterministic ids and hashes, byte-identical to `crates/sace-model`. `import_files` accepts the bare declarations that `create_symbol` writes to derive ids. |
| `project_container` | Byte-exact file and `SymbolMap`. |
| `validate_scoped` | Tiers 1 and 2. Returns `{diagnostics, engine, soundness, external_checkers_available}`. |
| `analyze_symbol` (also `resolve_and_extract`, `extract_contract`) | `{refs, contract, doc}` for an edited body. |
| `parse_symbol` | Kind, name, namespace (`type` for class-likes, `value` otherwise), visibility and contract of one bare declaration, or `syntax_error`. A bare method body gives kind `method` and its plain name. |
| `rename_symbol_body` | See Rename. |
| `impacted`, `classify_compat`, `compute_derived_writes` | `classify_compat` returns `Compatible` when only lines were added to the contract. |
| `handshake`, `extract_routes` | Extras, not called by the engine. `extract_routes` rows carry `controller_symbol` and `action_symbol` (the method). |

## Rename (`rename_symbol_body`)

Rename works on `PhpToken` tokens. These are renamed:

- class-like, function and global-constant names, where they are declared and where they are used
- the last segment of a qualified name: `\App\Models\Post`, `use App\Models\Post;`, `use App\Models\{Post}`

These are never renamed:

- strings, including `'PostController@index'` and heredocs
- comments and PHPDoc
- `$variables`
- members after `->`, `?->` or `::`
- method, constant, case and property declarations inside a class body
- named arguments
- other namespace segments
- longer identifiers that contain the name

Matching is case-sensitive.

Renaming a method (`old_name` is `Class::method`) works on the AST instead. It renames:

- the declaration
- calls the adapter can tie to that class: typed receivers (`$this->posts->publish()`, `$svc->publish()`), `$this->`, `self::`, `static::` and `parent::` calls, `Class::method()`, and first-class callables
- `[Class::class, 'method']`, `'Class@method'` strings, and string actions in `Route::controller(Class::class)` groups

A call on an untyped receiver is never renamed. If it really meant that method, validation reports the stale call.

## Limits

- **Method display names after a rename or create.** `rename_symbol` and a `create_symbol` without `display_name` give a method its plain name (`draft`, not `PostService::draft`), so `search_symbols("PostService::draft")` misses it until a re-import restores the prefix. Renaming a class likewise leaves its methods' old `Class::` prefix. Placement, edges and further renames are unaffected: they use the method's position and the class the definition body sits in. Symbol ids never change.
- **Method rename needs this process to have seen the bodies.** The class of a method body, and the property types used to type `$this->prop`, come from snapshots this sidecar has handled. Right after a restart, before any snapshot of that code, a typed call through `$this->prop` may stay unrenamed. The commit is then rejected as a stale call instead of landing broken.
- **Prefix rules are learned once per process.** An edit through SACE to `bootstrap/app.php` or a provider's route registration changes route prefixes only after a re-import or restart.
- **Renaming a class does not rename its file.** PSR-4 then expects the old file name. Use `move_symbol` or a new container if the path matters.
- **The engine renames `external_imports` lines with its own lexer.** That lexer treats only `.` and `::` as path separators. When the old name equals a namespace segment, for example renaming a class `App` while `use App\Models\Post;` is in the header, that segment is renamed too.
- **Routes are cross-language contract text.** They are recorded as contract surfaces and exposed by `extract_routes`. Linking them to TypeScript fetch calls needs engine support: today's `CrossLangContract` edges are record schemas bound by `@sace-contract` directives.
- **Restarts lose exact ids.** After a restart on an existing database (no `--import`), a new reference to a class outside the slice gets an `Unresolved` edge until the class shows up in a snapshot. Its existence is still known, so it is never reported as undefined. Until then, `rename_symbol` on that class does not update the new reference.

## Tests

```bash
composer test                                   # unit tests (php tests/run.php)
php tests/e2e/sgp_e2e.php [path/to/sace-server]    # end-to-end checks over HTTP SGP
```

The end-to-end test copies `tests/fixtures/laravel-app/` into a temp dir and registers it with a private `sace-server` and a temporary SQLite database, then drives the graph over HTTP SGP. It covers:

- the import, with the blade view skipped
- search, read and `callers` at class and method level, including `search_symbols("ProjectAssetController::index")` and `"handle"`
- route contracts, including domain route files registered by `bootstrap/app.php`, a service provider and a glob
- a valid method edit, and two transactions from one base editing `PostController::index` and `PostController::store`, which both commit
- rejected edits: a syntax error, `App\Services\GhostService`, the wrong arity on `PostService::publish`, a breaking signature change with a stale caller, and a promoted constructor property type change that breaks `PostController::store`
- `create_symbol` of a method after `PostController::index`, `create_container` + `create_symbol`, `rename_symbol` on a class and on a method, then `update_container_imports`
- `export_git`, where every file must start with `<?php`, pass `php -l` and stay byte-identical unless edited. `PostController.php` must equal the original plus exactly the method edits
- a re-import of the export, and a restart on the same database
