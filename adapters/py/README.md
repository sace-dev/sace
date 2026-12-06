# Python Language Adapter (`adapters/py/`)

Adapter #2 implements the same stdio JSON-RPC `LanguageAdapter` protocol as the TypeScript adapter (`adapters/ts/src/protocol.ts`, `crates/sace-adapter-stdio/src/lib.rs`), for Python codebases. It works with `sace-engine` and `sace-server`.

- **One file, standard library only:** `sace_adapter_py.py` needs nothing from pip. It uses `ast.unparse`, so Python 3.9 is the minimum, but it has only been tested on Python 3.14.
- **Static only:** validation parses code with `ast` and calls `compile()` on the AST. It never imports or runs the code it checks.
- **Soundness mode:** `DynamicPartial`. Edges the adapter can resolve statically are checked exactly. Dynamic constructs are skipped, not guessed at.

## Run

```bash
# Raw sidecar (one JSON request per stdin line, one response per stdout line)
python3 adapters/py/sace_adapter_py.py

# Register the Python repository
sace-server repo register --data-dir ~/.sace/data --id my-python \
  --root /path/to/python/repo --adapter python=python3,/abs/path/to/sace_adapter_py.py --import
```

From Rust:

```rust
let adapter = StdioAdapter::spawn("python", SoundnessMode::DynamicPartial,
                                  "python3", &["adapters/py/sace_adapter_py.py"])?;
```

## Protocol Methods

| Method | What it does |
| --- | --- |
| `import_repo` | Walks the `.py` files and turns each top-level statement into a `SymbolVersion` (`language: "python"`). It skips `__pycache__`, `.venv`, `venv`, `node_modules`, `site-packages`, dot-dirs and anything listed in `SACE_EXCLUDE`. |
| `project_container` | Rebuilds `.py` source from a container deterministically and returns a byte-exact `SymbolMap`. |
| `validate_scoped` | Checks only the `to_check` symbols and returns diagnostics as `symbol_id:line`. |
| `impacted` | Returns live symbols that have a resolved edge to the target, or whose `parent_id` is the target. |
| `classify_compat` | Compares two contract stubs: `Identical`, `Compatible` (for example, only new optional parameters), `Breaking`, or `Unknown`. |
| `compute_derived_writes` | Always returns `{}`. At module scope Python has no inferred contracts that change another symbol's public face. |
| `parse_symbol`, `extract_contract`, `resolve_and_extract` | Helpers for agents. They report a body's kind, bound names, free names and contract, and resolve a new symbol's `refs` plus candidate targets for names that are still unresolved. |

## Import Model

- **Symbols:** each top-level `def`, `async def`, `class`, `NAME = ...`, `NAME: T = ...` and `type X = ...` becomes a symbol. Any other top-level statement becomes a `statement` symbol named `__stmt_<rank>`, for example `if __name__ == "__main__":` or `try: import ujson as json ...`.
  - A comment block directly above a definition stays attached to that symbol's body.
  - If a name is defined twice, the second definition gets the display name `f#1`.
- **Containers:** one per file. `__init__.py` files have `kind: "package"`.
- **`dep_order`:** first the parent `__init__.py` packages, which Python runs before the module (`side_effect_only: true`). Then the intra-repo modules the file imports.
- **`external_imports` (kept verbatim):** the shebang, the module docstring, `from __future__`, stdlib and third-party imports, and these intra-repo forms:
  - aliased imports
  - star imports
  - module imports
  - re-exports in `__init__.py`
  - imports whose names are not used
- **Derived imports:** an intra-repo `from .x import a, b` line is dropped when every name in it is used and resolves directly to a symbol in `x`. SACE then regenerates the line from `refs` on projection, as `from .x import a, b` inside a package or as an absolute import otherwise.
- **Edges (`refs`):** found by a scope analysis of each body:
  - calls give `Calls`
  - class bases give `Extends`
  - annotations, including forward-reference strings, give `TypeRef`
  - every other use gives `References`
  - `module.attr` chains through imported intra-repo modules resolve to the symbol they reach (for example `tax.DEFAULT_RATE`)
- **Hashes:** `body_hash`, `version_hash`, `contract_hash`, `container_hash` and `snapshot_id` are byte-identical to `crates/sace-model/src/lib.rs`.
- **Round trip:** project a snapshot, then import it again, and you get the same snapshot.

## Contracts

A contract surface is valid `.pyi` stub text, built from the body with `ast.unparse`:

```text
def calculate_tax(amount: float, rate: float) -> Money: ...
@dataclass(frozen=True)
class Money:
    cents: int
    currency: str = ...
    def add(self, other: 'Money') -> 'Money': ...
DEFAULT_RATE: float = ...
```

`validate_scoped` rejects a function or class whose body signature no longer matches its recorded contract. The diagnostic's suggestion holds the exact surface to pass as `contract_surface`. Without this check, a signature change could land without invalidating its callers.

## Validation (`validate_scoped`)

For every live Python symbol in `to_check`, the validator checks:

1. **Syntax and compile errors.** It runs `ast.parse` and then `compile`, so errors such as `return` outside a function or `await` outside `async` are caught. Each error maps to `symbol_id:line`, where the line counts from the start of the symbol body.
2. **Undefined names.** A name passes if it is a local, a parameter, a comprehension or `match` binding, a class-scope name, a `global`/`nonlocal` name, a member of the module, a verbatim import, a generated import or a builtin. The suggestion is either "did you mean" or "add a refs edge to `sym_…`".
3. **Call-site arity against intra-repo signatures.** It applies CPython's argument-binding rules: positional count, missing required positional or keyword-only arguments, unexpected or duplicate keywords, and positional-only parameters passed by keyword. It covers plain functions and constructors of plain classes, and calls through `module.attr` chains.
4. **Duplicate definitions** in the same scope, inside the body or against other members of the container. `@overload`, `@x.setter`, `@x.getter`, `@x.deleter` and `@f.register` are allowed.
5. **The name and the contract stay consistent.** The body must still bind `display_name`, and the signature must match the contract.
6. **The projected file compiles,** including its generated import header.

Every check runs on the AST alone. None of them needs an external tool.

If `pyright` or `mypy` is on `PATH`, the adapter lists it in `external_checkers_available` in the `validate_scoped` result. It never needs to run either one.

### What `DynamicPartial` skips

- **Undefined-name checks for a whole container:** turned off when the container has a star import from outside the repo, calls `globals()`, `vars()`, `locals()` or `exec()`, or uses `@enum.global_enum`.
- **Names guarded by `try: … except NameError:`:** never reported.
- **Arity checks:** skipped for call sites that use `*args` or `**kwargs`, for callees with signature-changing decorators, for dataclasses, metaclasses and classes with `__new__`, and for names rebound at runtime.
- **Attribute access on objects:** not checked, for example `obj.method()` or `self.x`.
- **Calls with no `refs` edge:** a later signature change does not re-check them.
  - `impacted` follows recorded `refs` only.
  - The SGP `edit` operations keep the symbol's existing `refs`. Suppose an agent adds a call to a function it had no edge to, and the name already resolves in the file (a same-file member, or an import generated for a sibling symbol). The new call passes validation, but it is not re-checked when the callee's signature later changes.
  - Use `resolve_and_extract` to compute the right `refs` for a new or edited body.

A one-off smoke test (not checked in) on about 9,000 real symbols (Python 3.14 stdlib packages, `pip` and its vendored libraries) produced no false positives. The only hits are names that really are undefined. Every one of those packages projects and re-imports to an identical snapshot.

## Environment Variables

- `SACE_EXCLUDE`: Comma-separated extra directory names to skip during `import_repo`.
- `SACE_RESPECT_GITIGNORE`: on by default. Inside a git worktree, `.py` files come from `git ls-files --cached --others --exclude-standard`, so ignored files are skipped. `0` / `false` use the recursive walk. The walk also skips `dist`, `target`, `cdk.out`, `coverage`, `.next` and `.turbo`.

`rename_symbol_body` `{ body, old_name, new_name }` returns `{ body, replacements }`. It uses `tokenize` to rename NAME tokens only. Attribute names (`obj.x`), keyword-argument names (`f(x=1)`), strings and comments are left alone. On Python 3.12+ this includes f-string replacement fields. Unit tests: `python3 -m unittest adapters/py/test_sace_adapter_py.py`.

## Tests

`crates/sace-sim/tests/it/py_adapter_e2e.rs` spawns the sidecar declaring `SoundnessMode::DynamicPartial`. The tests cover:

- import, `SqliteStore` persistence, projection and re-import, with exact hash parity and running the projected package
- concurrent edits to the same file, and a breaking signature change racing a stale caller: Agent D is rejected at `sym_quick_quote:2`
- a 3-way causal merge and a cross-branch semantic merge conflict
- the live SGP server with the Python stdio sidecar registered

```bash
cargo test -p sace-sim --test py_adapter_e2e
```

Set `SACE_PYTHON` to use an interpreter other than `python3`.
