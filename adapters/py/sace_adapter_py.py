#!/usr/bin/env python3
"""SACE Adapter #2: Python ``LanguageAdapter`` stdio sidecar (SACE v3 §3).

Speaks the same line-delimited JSON-RPC protocol as ``adapters/ts/src/protocol.ts`` and
``crates/sace-adapter-stdio/src/lib.rs``: one request ``{"id", "method", "params"}`` per stdin line,
one response ``{"id", "ok", "result" | "error"}`` per stdout line.

Pure Python 3 standard library. No pip installs. The validator is a static analysis built on
``ast``: it never imports or runs the code it checks.

Soundness mode: ``DynamicPartial``. Statically resolvable edges (bare names, intra-repo imports,
``module.attr`` chains through imported modules) are checked exactly. Dynamic constructs
(``*args`` / ``**kwargs`` call sites, decorated callees, star imports from outside the repo,
``getattr``, monkey-patching) are skipped rather than guessed at.
"""
from __future__ import annotations
import ast
import builtins
import difflib
import hashlib
import json
import os
import re
import io
import keyword
import shutil
import subprocess
import sys
import tokenize
import traceback
from pathlib import Path, PurePosixPath


LANGUAGE = "python"


# Built from parts so that no source line spells the marker out: SACE's banner stripper
# (`run_tests`, surgical export) drops every line that contains it.
GENERATED_MARKER = "# " + " ".join(("GENERATED", "BY", "SACE"))


VCS_METADATA = {".git", ".hg", ".svn"}
PACKAGE_DIRS = {"__pycache__", "node_modules", ".pnpm-store", ".terraform", ".terragrunt-cache"}


CODING_COOKIE_RE = re.compile(r"^[ \t\f]*#.*?coding[:=][ \t]*[-\w.]+")


# Symbol kinds that carry a checkable signature-style contract.
SIGNATURE_KINDS = {"function", "async_function", "class"}


# Symbol kinds whose body must keep binding `display_name` (other modules import it by that name).
NAMED_KINDS = SIGNATURE_KINDS | {"variable", "type_alias"}


# Kinds that cannot be imported by name from another module (`import`: an in-place import
# statement that follows an executable statement and is kept at its position).
NON_IMPORTABLE_KINDS = {"statement", "unparsed", "import"}


BUILTIN_NAMES = set(dir(builtins))


MODULE_IMPLICIT_NAMES = {
    "__name__", "__file__", "__doc__", "__package__", "__spec__", "__loader__",
    "__builtins__", "__path__", "__cached__", "__annotations__", "__dict__",
}


# Decorators that keep the wrapped function's call signature intact.
SIGNATURE_PRESERVING_DECORATORS = {
    "staticmethod", "lru_cache", "cache", "functools.lru_cache", "functools.cache",
    "typing.final", "final", "typing.override", "override", "abstractmethod",
    "abc.abstractmethod",
}


# Calls that can create module globals invisibly; their presence disables undefined-name checks.
DYNAMIC_NAMESPACE_CALLS = {"globals", "exec", "vars", "locals"}


USAGE_CALL, USAGE_BASE, USAGE_TYPE, USAGE_LOAD = "call", "base", "type", "load"


EDGE_KIND_FOR_USAGE = {
    USAGE_CALL: "Calls",
    USAGE_BASE: "Extends",
    USAGE_TYPE: "TypeRef",
    USAGE_LOAD: "References",
}


COMPREHENSION_TYPES = (ast.ListComp, ast.SetComp, ast.GeneratorExp, ast.DictComp)


FUNCTION_TYPES = (ast.FunctionDef, ast.AsyncFunctionDef)


DEF_TYPES = (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)


TYPE_ALIAS_TYPE = getattr(ast, "TypeAlias", None)


MATCH_NAME_TYPES = tuple(t for t in (getattr(ast, "MatchAs", None), getattr(ast, "MatchStar", None)) if t)


MATCH_MAPPING_TYPE = getattr(ast, "MatchMapping", None)


def log(message: str) -> None:
    sys.stderr.write(f"[sace-adapter-py] {message}\n")
    sys.stderr.flush()


def sha256_hex(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def canonical_json(value) -> str:
    """Same bytes as `serde_json::to_vec` for strings, bools, ints, lists and ordered objects."""
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def make_contract(surface: str) -> dict:
    return {
        "contract_hash": sha256_hex(f"{LANGUAGE}\0{surface}"),
        "language": LANGUAGE,
        "surface": surface,
    }


def compute_body_hash(language: str, body: str) -> str:
    return sha256_hex(f"body:{language}\0{body}")


def finalize_symbol(sv: dict) -> dict:
    sv["body_hash"] = compute_body_hash(sv["language"], sv["body"])
    alive = "true" if sv["alive"] else "false"
    payload = (
        f"ver:{sv['symbol_id']}\0{alive}\0{sv['body_hash']}\0{sv['kind']}\0{sv['display_name']}\0"
        f"{sv['namespace']}\0{sv['container_id']}\0{sv['parent_id'] or ''}\0{sv['visibility']}\0"
        f"{sv['doc']}\0{sv['contract']['contract_hash']}\0{sv['order_rank']}"
    )
    sv["version_hash"] = sha256_hex(payload)
    return sv


def finalize_container(ctr: dict) -> dict:
    ctr["container_hash"] = sha256_hex(
        canonical_json(
            [
                ctr["container_id"],
                ctr["language"],
                ctr["kind"],
                ctr["path_meta"],
                ctr["members"],
                [
                    {"container_id": d["container_id"], "side_effect_only": d["side_effect_only"]}
                    for d in ctr["dep_order"]
                ],
                ctr["external_imports"],
                ctr["ordering_sensitive"],
                ctr["order_ver"],
            ]
        )
    )
    return ctr


def compute_snapshot_id(symbols: dict, containers: dict) -> str:
    sym_roots = [[sid, symbols[sid]["version_hash"]] for sid in sorted(symbols)]
    ctr_roots = [[cid, containers[cid]["container_hash"]] for cid in sorted(containers)]
    return sha256_hex(canonical_json([sym_roots, ctr_roots]))


def container_id_for_path(rel_path: str) -> str:
    return f"ctr_{sha256_hex(rel_path)[:12]}"


def base_name(display_name: str) -> str:
    """Duplicate top-level definitions get display names `f`, `f#1`, ...; Python binds `f`."""
    return display_name.split("#", 1)[0]


class ModuleIndex:
    """Maps containers to dotted module names and back.

    A directory counts as a regular package when its `__init__.py` container is in the snapshot,
    or when a container lists that `__init__.py` as a `side_effect_only` dep_order entry. The second
    rule keeps module names correct on the closure slices that `sace-adapter-stdio` sends for big repos.
    """

    def __init__(self, containers: dict):
        self.containers = containers
        self.path_of = {cid: c.get("path_meta", "") for cid, c in containers.items()}
        self.cid_by_path = {p: cid for cid, p in self.path_of.items()}
        self.present_init_dirs = {
            str(PurePosixPath(p).parent) for p in self.path_of.values() if PurePosixPath(p).name == "__init__.py"
        }
        self.parts_of: dict[str, list[str]] = {}
        self.by_name: dict[str, str] = {}
        secondary: list[tuple[str, str]] = []
        for cid in sorted(containers, key=lambda c: (self.path_of[c], c)):
            parts = self._module_parts(cid)
            self.parts_of[cid] = parts
            if parts:
                self.by_name.setdefault(".".join(parts), cid)
            repo_parts = self._repo_parts(self.path_of[cid])
            if repo_parts:
                secondary.append((".".join(repo_parts), cid))
                if repo_parts[0] == "src" and len(repo_parts) > 1:
                    secondary.append((".".join(repo_parts[1:]), cid))
        for name, cid in secondary:
            self.by_name.setdefault(name, cid)

    @staticmethod
    def _repo_parts(path: str) -> list[str]:
        p = PurePosixPath(path)
        parts = list(p.parent.parts) if str(p.parent) != "." else []
        if p.stem != "__init__":
            parts.append(p.stem)
        return parts

    def _is_package_dir(self, directory: PurePosixPath, ancestor_ids: set) -> bool:
        if str(directory) in (".", ""):
            return False
        if str(directory) in self.present_init_dirs:
            return True
        return container_id_for_path(f"{directory}/__init__.py") in ancestor_ids

    def _module_parts(self, cid: str) -> list[str]:
        path = PurePosixPath(self.path_of[cid])
        ctr = self.containers.get(cid) or {}
        ancestor_ids = {d.get("container_id") for d in ctr.get("dep_order", []) if d.get("side_effect_only")}
        packages: list[str] = []
        directory = path.parent
        while self._is_package_dir(directory, ancestor_ids):
            packages.insert(0, directory.name)
            directory = directory.parent
        if path.stem == "__init__":
            return packages
        return packages + [path.stem]

    def module_parts(self, cid: str) -> list[str]:
        return self.parts_of.get(cid, [])

    def package_parts(self, cid: str) -> list[str]:
        parts = self.module_parts(cid)
        if PurePosixPath(self.path_of.get(cid, "")).stem == "__init__":
            return parts
        return parts[:-1]

    def resolve_from(self, src_cid: str, level: int, module: str | None) -> str | None:
        """Absolute dotted module name for `from <level dots><module> import ...` inside `src_cid`."""
        if not level:
            return module or None
        pkg = self.package_parts(src_cid)
        if level - 1 > len(pkg):
            return None
        base = pkg[: len(pkg) - (level - 1)]
        if module:
            base = base + module.split(".")
        return ".".join(base) if base else None

    def container_for(self, dotted: str | None) -> str | None:
        if not dotted:
            return None
        return self.by_name.get(dotted)

    def import_spec(self, src_cid: str, tgt_cid: str) -> str:
        """Relative spec inside a shared package, absolute dotted name otherwise."""
        src_pkg = self.package_parts(src_cid)
        tgt = self.module_parts(tgt_cid)
        common = 0
        while common < len(src_pkg) and common < len(tgt) and src_pkg[common] == tgt[common]:
            common += 1
        if src_pkg and common >= 1:
            level = len(src_pkg) - common + 1
            return "." * level + ".".join(tgt[common:])
        return ".".join(tgt) if tgt else PurePosixPath(self.path_of.get(tgt_cid, "")).stem

    def package_ancestors(self, rel_path: str) -> list[str]:
        """`__init__.py` paths that Python executes before `rel_path`, outermost first."""
        out: list[str] = []
        p = PurePosixPath(rel_path)
        directory = p.parent
        while str(directory) not in (".", "") and str(directory) in self.present_init_dirs:
            init_path = f"{directory}/__init__.py"
            if init_path != rel_path:
                out.insert(0, init_path)
            directory = directory.parent
        return out


def all_args(args: ast.arguments) -> list[ast.arg]:
    out = list(args.posonlyargs) + list(args.args)
    if args.vararg:
        out.append(args.vararg)
    out.extend(args.kwonlyargs)
    if args.kwarg:
        out.append(args.kwarg)
    return out


def collect_scope_bindings(stmts: list) -> tuple[set, set, set, bool]:
    """Names bound in one scope by `stmts` (nested function/class/lambda bodies excluded)."""
    names: set = set()
    globs: set = set()
    nonlocs: set = set()
    star = False

    def walk(node, in_comp: bool) -> None:
        nonlocal star
        if isinstance(node, FUNCTION_TYPES):
            names.add(node.name)
            for d in node.decorator_list:
                walk(d, in_comp)
            for d in node.args.defaults:
                walk(d, in_comp)
            for d in node.args.kw_defaults:
                if d is not None:
                    walk(d, in_comp)
            return
        if isinstance(node, ast.ClassDef):
            names.add(node.name)
            for d in node.decorator_list + node.bases:
                walk(d, in_comp)
            for k in node.keywords:
                walk(k.value, in_comp)
            return
        if isinstance(node, ast.Lambda):
            for d in node.args.defaults:
                walk(d, in_comp)
            return
        if isinstance(node, COMPREHENSION_TYPES):
            for g in node.generators:
                walk(g.iter, True)
                for cond in g.ifs:
                    walk(cond, True)
            elts = [node.key, node.value] if isinstance(node, ast.DictComp) else [node.elt]
            for e in elts:
                walk(e, True)
            return
        if isinstance(node, ast.NamedExpr):
            if isinstance(node.target, ast.Name):
                names.add(node.target.id)
            walk(node.value, in_comp)
            return
        if isinstance(node, ast.Name):
            if not in_comp and isinstance(node.ctx, (ast.Store, ast.Del)):
                names.add(node.id)
            return
        if isinstance(node, ast.Import):
            for alias in node.names:
                names.add(alias.asname or alias.name.split(".")[0])
            return
        if isinstance(node, ast.ImportFrom):
            for alias in node.names:
                if alias.name == "*":
                    star = True
                else:
                    names.add(alias.asname or alias.name)
            return
        if isinstance(node, ast.Global):
            globs.update(node.names)
            return
        if isinstance(node, ast.Nonlocal):
            nonlocs.update(node.names)
            return
        if TYPE_ALIAS_TYPE is not None and isinstance(node, TYPE_ALIAS_TYPE):
            if isinstance(node.name, ast.Name):
                names.add(node.name.id)
            return
        if isinstance(node, ast.ExceptHandler) and node.name:
            names.add(node.name)
        if MATCH_NAME_TYPES and isinstance(node, MATCH_NAME_TYPES) and node.name:
            names.add(node.name)
        if MATCH_MAPPING_TYPE is not None and isinstance(node, MATCH_MAPPING_TYPE) and node.rest:
            names.add(node.rest)
        for child in ast.iter_child_nodes(node):
            walk(child, in_comp)

    for stmt in stmts:
        walk(stmt, False)
    names -= globs
    names -= nonlocs
    return names, globs, nonlocs, star


def comprehension_target_names(target) -> set:
    out = set()
    for node in ast.walk(target):
        if isinstance(node, ast.Name):
            out.add(node.id)
    return out


def _handler_catches_name_error(handler: ast.ExceptHandler) -> bool:
    if handler.type is None:
        return True
    types = handler.type.elts if isinstance(handler.type, ast.Tuple) else [handler.type]
    return any(isinstance(t, ast.Name) and t.id in ("NameError", "BaseException", "Exception") for t in types)


class Frame:
    __slots__ = ("kind", "names", "globs", "nonlocs")

    def __init__(self, kind: str, names: set, globs: set = frozenset(), nonlocs: set = frozenset()):
        self.kind = kind
        self.names = names
        self.globs = globs
        self.nonlocs = nonlocs


class Resolver:
    """Walks one symbol body (module-level code) and records every name that escapes to module scope.

    escapes:   (name, usage, line, soft). `soft` marks names that came from string annotations;
               they produce edges but never "undefined name" errors.
    calls:     (ast.Call, ("name", N) | ("attr", root, attrs)) for calls whose callee escapes.
    attr_refs: (root, attrs, usage, line) for `module.attr...` chains whose root escapes.
    """

    def __init__(self):
        self.frames: list[Frame] = []
        self.escapes: list[tuple] = []
        self.calls: list[tuple] = []
        self.attr_refs: list[tuple] = []
        self.in_annotation = 0
        self.soft = 0
        self.soft_line = 0
        self.name_error_guard = 0
        self.name_error_probes: set = set()

    def run(self, tree: ast.Module) -> "Resolver":
        for stmt in tree.body:
            self.visit(stmt)
        # A name probed under `try: name / except NameError:` is optional everywhere in this body.
        probed = {name for name, _, _, soft in self.escapes if soft and name in self.name_error_probes}
        if probed:
            self.escapes = [(n, u, l, soft or n in probed) for n, u, l, soft in self.escapes]
        return self

    # -- name resolution --------------------------------------------------------------------

    def resolve(self, name: str, usage: str, node) -> bool:
        """True when `name` escapes every function/class scope (resolved at module level)."""
        n = len(self.frames)
        for i in range(n - 1, -1, -1):
            frame = self.frames[i]
            if frame.kind == "class" and i != n - 1:
                continue  # class scopes are invisible to nested scopes
            if name in frame.globs:
                break
            if name in frame.nonlocs:
                continue
            if name in frame.names:
                return False
            if frame.kind == "function" and name == "__class__":
                return False
            if frame.kind == "class" and name in ("__module__", "__qualname__"):
                return False
        line = self.soft_line if self.soft else getattr(node, "lineno", 1)
        if self.name_error_guard:
            self.name_error_probes.add(name)
        self.escapes.append((name, usage, line, bool(self.soft)))
        return True

    def _usage(self, default: str) -> str:
        return USAGE_TYPE if self.in_annotation else default

    @staticmethod
    def attr_chain(node):
        attrs = []
        cur = node
        while isinstance(cur, ast.Attribute):
            attrs.append(cur.attr)
            cur = cur.value
        if isinstance(cur, ast.Name):
            return cur, list(reversed(attrs))
        return None

    # -- visitors ---------------------------------------------------------------------------

    def visit(self, node) -> None:
        method = getattr(self, "visit_" + type(node).__name__, None)
        if method is not None:
            method(node)
        else:
            self.generic_visit(node)

    def generic_visit(self, node) -> None:
        for child in ast.iter_child_nodes(node):
            self.visit(child)

    def visit_Name(self, node: ast.Name) -> None:
        if isinstance(node.ctx, ast.Load):
            self.resolve(node.id, self._usage(USAGE_LOAD), node)

    def _visit_chain(self, node, usage: str, call=None) -> None:
        chain = self.attr_chain(node)
        if chain is None:
            self.visit(node.value)
            return
        root, attrs = chain
        if self.resolve(root.id, self._usage(USAGE_LOAD), root):
            line = self.soft_line if self.soft else getattr(node, "lineno", 1)
            self.attr_refs.append((root.id, attrs, usage, line))
            if call is not None and not self.soft:
                self.calls.append((call, ("attr", root.id, attrs)))

    def visit_Attribute(self, node: ast.Attribute) -> None:
        self._visit_chain(node, self._usage(USAGE_LOAD))

    def visit_Call(self, node: ast.Call) -> None:
        func = node.func
        if isinstance(func, ast.Name):
            if self.resolve(func.id, self._usage(USAGE_CALL), func) and not self.soft:
                self.calls.append((node, ("name", func.id)))
        elif isinstance(func, ast.Attribute):
            self._visit_chain(func, self._usage(USAGE_CALL), call=node)
        else:
            self.visit(func)
        for arg in node.args:
            self.visit(arg)
        for kw in node.keywords:
            self.visit(kw.value)

    def visit_annotation(self, node) -> None:
        self.in_annotation += 1
        try:
            self.visit(node)
        finally:
            self.in_annotation -= 1

    def visit_Constant(self, node: ast.Constant) -> None:
        # Forward-reference string annotations (`-> "Money"`): soft edges only.
        if self.in_annotation and isinstance(node.value, str) and not self.soft:
            try:
                expr = ast.parse(node.value.strip(), mode="eval")
            except (SyntaxError, ValueError):
                return
            self.soft += 1
            self.soft_line = getattr(node, "lineno", 1)
            try:
                self.visit(expr.body)
            finally:
                self.soft -= 1

    def visit_Subscript(self, node: ast.Subscript) -> None:
        if self.in_annotation:
            chain = self.attr_chain(node.value) if isinstance(node.value, ast.Attribute) else None
            head = node.value.id if isinstance(node.value, ast.Name) else (chain[1][-1] if chain else "")
            if head == "Literal":
                self.visit(node.value)  # Literal["USD"] holds values, not names
                return
        self.generic_visit(node)

    def _push_type_params(self, node) -> bool:
        params = getattr(node, "type_params", None) or []
        if not params:
            return False
        self.frames.append(Frame("function", {p.name for p in params if hasattr(p, "name")}))
        return True

    def _visit_function(self, node) -> None:
        for d in node.decorator_list:
            self.visit(d)
        for d in node.args.defaults:
            self.visit(d)
        for d in node.args.kw_defaults:
            if d is not None:
                self.visit(d)
        pushed = self._push_type_params(node)
        for a in all_args(node.args):
            if a.annotation is not None:
                self.visit_annotation(a.annotation)
        if node.returns is not None:
            self.visit_annotation(node.returns)
        names, globs, nonlocs, _ = collect_scope_bindings(node.body)
        names |= {a.arg for a in all_args(node.args)}
        self.frames.append(Frame("function", names, globs, nonlocs))
        for stmt in node.body:
            self.visit(stmt)
        self.frames.pop()
        if pushed:
            self.frames.pop()

    visit_FunctionDef = _visit_function
    visit_AsyncFunctionDef = _visit_function

    def visit_Lambda(self, node: ast.Lambda) -> None:
        for d in node.args.defaults:
            self.visit(d)
        for d in node.args.kw_defaults:
            if d is not None:
                self.visit(d)
        self.frames.append(Frame("function", {a.arg for a in all_args(node.args)}))
        self.visit(node.body)
        self.frames.pop()

    def visit_ClassDef(self, node: ast.ClassDef) -> None:
        for d in node.decorator_list:
            self.visit(d)
        pushed = self._push_type_params(node)
        for b in node.bases:
            if isinstance(b, ast.Name):
                self.resolve(b.id, USAGE_BASE, b)
            elif isinstance(b, ast.Attribute):
                self._visit_chain(b, USAGE_BASE)
            else:
                self.visit(b)
        for k in node.keywords:
            self.visit(k.value)
        names, globs, nonlocs, _ = collect_scope_bindings(node.body)
        self.frames.append(Frame("class", names, globs, nonlocs))
        for stmt in node.body:
            self.visit(stmt)
        self.frames.pop()
        if pushed:
            self.frames.pop()

    def _visit_comprehension(self, node, elts: list) -> None:
        gens = node.generators
        self.visit(gens[0].iter)
        names = set()
        for g in gens:
            names |= comprehension_target_names(g.target)
        self.frames.append(Frame("function", names))
        for i, g in enumerate(gens):
            if i > 0:
                self.visit(g.iter)
            for cond in g.ifs:
                self.visit(cond)
        for e in elts:
            self.visit(e)
        self.frames.pop()

    def visit_ListComp(self, node) -> None:
        self._visit_comprehension(node, [node.elt])

    visit_SetComp = visit_ListComp
    visit_GeneratorExp = visit_ListComp

    def visit_DictComp(self, node) -> None:
        self._visit_comprehension(node, [node.key, node.value])

    def visit_AnnAssign(self, node: ast.AnnAssign) -> None:
        if not isinstance(node.target, ast.Name):
            self.visit(node.target)
        self.visit_annotation(node.annotation)
        if node.value is not None:
            self.visit(node.value)

    def visit_TypeAlias(self, node) -> None:
        pushed = self._push_type_params(node)
        self.visit_annotation(node.value)
        if pushed:
            self.frames.pop()

    def visit_Try(self, node) -> None:
        guarded = any(_handler_catches_name_error(h) for h in node.handlers)
        if guarded:
            self.soft += 1
            self.name_error_guard += 1
            self.soft_line = getattr(node, "lineno", 1)
        try:
            for stmt in node.body:
                self.visit(stmt)
        finally:
            if guarded:
                self.soft -= 1
                self.name_error_guard -= 1
        for h in node.handlers:
            self.visit(h)
        for stmt in node.orelse + node.finalbody:
            self.visit(stmt)

    visit_TryStar = visit_Try

    def visit_Global(self, node) -> None:
        return

    visit_Nonlocal = visit_Global
    visit_Import = visit_Global
    visit_ImportFrom = visit_Global


class BodyInfo:
    __slots__ = (
        "tree", "error", "bound", "global_bound", "escapes", "calls", "attr_refs", "defs", "star_import",
        "dynamic_namespace",
    )

    def __init__(self, body: str):
        self.tree = None
        self.error = None
        self.bound: set = set()
        self.global_bound: set = set()
        self.escapes: list = []
        self.calls: list = []
        self.attr_refs: list = []
        self.defs: list = []
        self.star_import = False
        self.dynamic_namespace = False
        try:
            self.tree = ast.parse(body)
        except SyntaxError as e:
            self.error = e
            return
        except (ValueError, RecursionError, MemoryError) as e:
            self.error = SyntaxError(str(e))
            return
        self.bound, _, _, self.star_import = collect_scope_bindings(self.tree.body)
        for node in ast.walk(self.tree):
            # `global X` inside a function (e.g. lazy `__getattr__` imports) binds module-level X.
            if isinstance(node, ast.Global):
                self.global_bound |= set(node.names)
            # `@enum.global_enum` copies enum members into module globals.
            elif isinstance(node, ast.ClassDef) and any(
                _decorator_name(d).split(".")[-1] == "global_enum" for d in node.decorator_list
            ):
                self.dynamic_namespace = True
            # `globals().update(...)`, `exec(...)`, `vars()[...] = ...` write names we cannot see.
            elif (
                isinstance(node, ast.Call)
                and isinstance(node.func, ast.Name)
                and node.func.id in DYNAMIC_NAMESPACE_CALLS
            ):
                self.dynamic_namespace = True
        self.defs = [s for s in self.tree.body if isinstance(s, DEF_TYPES)]
        try:
            r = Resolver().run(self.tree)
            self.escapes, self.calls, self.attr_refs = r.escapes, r.calls, r.attr_refs
        except RecursionError:
            log("scope analysis hit recursion limit; skipping semantic facts for one body")

    def needed_names(self) -> set:
        return {name for name, _, _, _ in self.escapes}


_BODY_CACHE: dict[str, BodyInfo] = {}


def body_info(body: str) -> BodyInfo:
    info = _BODY_CACHE.get(body)
    if info is None:
        if len(_BODY_CACHE) > 20000:
            _BODY_CACHE.clear()
        info = BodyInfo(body)
        _BODY_CACHE[body] = info
    return info


def _type_params_text(node) -> str:
    params = getattr(node, "type_params", None) or []
    return f"[{', '.join(ast.unparse(p) for p in params)}]" if params else ""


def function_stub(node, indent: str = "") -> str:
    keyword = "async def" if isinstance(node, ast.AsyncFunctionDef) else "def"
    decorators = "".join(f"{indent}@{ast.unparse(d)}\n" for d in node.decorator_list)
    ret = f" -> {ast.unparse(node.returns)}" if node.returns is not None else ""
    return f"{decorators}{indent}{keyword} {node.name}{_type_params_text(node)}({ast.unparse(node.args)}){ret}: ..."


def class_stub(node: ast.ClassDef, indent: str = "") -> str:
    decorators = "".join(f"{indent}@{ast.unparse(d)}\n" for d in node.decorator_list)
    bases = [ast.unparse(b) for b in node.bases] + [ast.unparse(k) for k in node.keywords]
    head = f"{decorators}{indent}class {node.name}{_type_params_text(node)}"
    if bases:
        head += f"({', '.join(bases)})"
    head += ":"
    inner = indent + "    "
    lines = []
    for stmt in node.body:
        if isinstance(stmt, FUNCTION_TYPES):
            lines.append(function_stub(stmt, inner))
        elif isinstance(stmt, ast.ClassDef):
            lines.append(class_stub(stmt, inner))
        elif isinstance(stmt, ast.AnnAssign) and isinstance(stmt.target, ast.Name):
            default = " = ..." if stmt.value is not None else ""
            lines.append(f"{inner}{stmt.target.id}: {ast.unparse(stmt.annotation)}{default}")
        elif isinstance(stmt, ast.Assign):
            for t in stmt.targets:
                if isinstance(t, ast.Name):
                    lines.append(f"{inner}{t.id} = ...")
    if not lines:
        return head + " ..."
    return head + "\n" + "\n".join(lines)


def _inferred_type(value) -> str | None:
    if isinstance(value, ast.Constant):
        return "None" if value.value is None else type(value.value).__name__
    simple = {
        ast.List: "list", ast.ListComp: "list", ast.Tuple: "tuple", ast.Dict: "dict",
        ast.DictComp: "dict", ast.Set: "set", ast.SetComp: "set", ast.JoinedStr: "str",
    }
    for t, name in simple.items():
        if isinstance(value, t):
            return name
    return None


def primary_node(tree: ast.Module, kind: str, name: str):
    """The statement in a symbol body that binds the symbol's own name."""
    found = None
    for stmt in tree.body:
        if kind in SIGNATURE_KINDS and isinstance(stmt, DEF_TYPES) and stmt.name == name:
            found = stmt
        elif kind == "variable":
            if isinstance(stmt, ast.Assign) and any(isinstance(t, ast.Name) and t.id == name for t in stmt.targets):
                found = stmt
            elif isinstance(stmt, ast.AnnAssign) and isinstance(stmt.target, ast.Name) and stmt.target.id == name:
                found = stmt
        elif kind == "type_alias" and TYPE_ALIAS_TYPE is not None and isinstance(stmt, TYPE_ALIAS_TYPE):
            if isinstance(stmt.name, ast.Name) and stmt.name.id == name:
                found = stmt
    return found


def surface_for_node(node, kind: str, name: str) -> str:
    if isinstance(node, FUNCTION_TYPES):
        return function_stub(node)
    if isinstance(node, ast.ClassDef):
        return class_stub(node)
    if isinstance(node, ast.AnnAssign):
        default = " = ..." if node.value is not None else ""
        return f"{name}: {ast.unparse(node.annotation)}{default}"
    if isinstance(node, ast.Assign):
        inferred = _inferred_type(node.value)
        return f"{name}: {inferred}" if inferred else f"{name} = ..."
    if TYPE_ALIAS_TYPE is not None and isinstance(node, TYPE_ALIAS_TYPE):
        return ast.unparse(node)
    return "..."


def surface_from_body(body: str, kind: str, display_name: str) -> str:
    if kind == "statement":
        return "..."
    if kind == "import":
        # Its text is its face: editing the import re-validates every member that uses its names.
        tree = body_info(body).tree
        return ast.unparse(tree) if tree is not None else "<unparsed>"
    info = body_info(body)
    if info.tree is None:
        return "<unparsed>"
    name = base_name(display_name)
    node = primary_node(info.tree, kind, name)
    if node is None:
        return "..."
    return surface_for_node(node, kind, name)


# Boundary keys (`sace_engine::bridges`): `provides http:<VERB>:<path>` for FastAPI / Flask /
# Django routes, `consumes env:<NAME>` for `os.environ` / `os.getenv` reads and `consumes
# sql:table:<table>` for SQL string literals, appended to the contract surface so the engine
# links them to their providers / consumers in any language.
HTTP_VERBS = ("get", "post", "put", "patch", "delete", "head", "options")


ROUTE_DECORATORS = set(HTTP_VERBS) | {"route", "api_route", "websocket"}


ROUTE_CALLS = {"add_url_rule", "add_api_route"}


DJANGO_ROUTE_CALLS = {"path", "re_path", "url"}


ENV_GET_CALLS = {"getenv", "get", "setdefault", "pop"}


SQL_START = ("select", "insert", "update", "delete", "with", "merge", "replace", "upsert")


BOUNDARY_PREFIXES = ("provides ", "consumes ")


def _str_value(node) -> str | None:
    """A string literal (an f-string's interpolations become `{p}`), else None."""
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return node.value
    if isinstance(node, ast.JoinedStr):
        parts = []
        for v in node.values:
            if isinstance(v, ast.Constant) and isinstance(v.value, str):
                parts.append(v.value)
            else:
                parts.append("{p}")
        return "".join(parts)
    return None


def _route_key(method: str, raw: str, relative: bool = False) -> str | None:
    path = raw.strip()
    if relative:
        path = "/" + path.lstrip("^").rstrip("$").lstrip("/")
    if not path.startswith("/") or any(c.isspace() for c in path) or len(path) > 512:
        return None
    segs = []
    for seg in path.split("/"):
        if any(c in seg for c in "()[]\\?*+|") or (seg.startswith("<") and seg.endswith(">")):
            seg = "{p}"
        segs.append(seg)
    verb = method.upper() if method.lower() in HTTP_VERBS else "*"
    return f"http:{verb}:{'/'.join(segs)}"


def _env_key(name: str | None) -> str | None:
    if name and len(name) <= 128 and (name[0].isalpha() or name[0] == "_") and all(c.isalnum() or c in "_." for c in name) and name.isascii():
        return f"env:{name}"
    return None


def sql_table_keys(text: str) -> set:
    """`sql:table:` keys of one SQL statement text (FROM / JOIN / INTO / UPDATE targets), the same
    rules as `sace_engine::bridges::sql_tables_of_statement`."""
    out = set()
    words = [w for w in re.split(r"[\s;(),]+", text) if w]
    if not words or words[0].lower() not in SQL_START:
        return out
    lower = text.lower()
    ident_chars = set("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_$.\"`[]")
    for kw in ("from", "join", "into", "update"):
        start = 0
        while True:
            at = lower.find(kw, start)
            if at < 0:
                break
            start = at + len(kw)
            before_ok = at == 0 or not (lower[at - 1].isalnum() or lower[at - 1] == "_")
            if not before_ok or start >= len(text) or not text[start].isspace():
                continue
            rest = text[start:]
            while True:
                t = rest.lstrip()
                n = 0
                while n < len(t) and t[n] in ident_chars:
                    n += 1
                name, after = t[:n], t[n:].lstrip()
                if not name or (kw != "into" and after.startswith("(")):
                    break
                if name.lower() in ("select", "lateral", "only"):
                    break
                last = name.split(".")[-1].strip('"`[]')
                if last and (last[0].isalpha() or last[0] == "_") and all(c.isalnum() or c in "_$" for c in last) and last.isascii():
                    out.add(f"sql:table:{last.lower()}")
                if kw != "from":
                    break
                m = re.search(r"[,();]", after)
                end = m.start() if m else len(after)
                if after[end:end + 1] == "," and len(after[:end].split()) <= 2:
                    rest = after[end + 1:]
                else:
                    break
    return out


def boundary_lines(body: str) -> list[str]:
    """Sorted `provides` / `consumes` boundary lines of a symbol body (empty when unparsable)."""
    tree = body_info(body).tree
    if tree is None:
        return []
    facts = set()
    # Bare string statements (docstrings) are prose, never queries.
    prose = {id(n.value) for n in ast.walk(tree) if isinstance(n, ast.Expr) and isinstance(n.value, ast.Constant)}
    for node in ast.walk(tree):
        if isinstance(node, DEF_TYPES):
            for dec in node.decorator_list:
                if not (isinstance(dec, ast.Call) and isinstance(dec.func, ast.Attribute) and dec.func.attr in ROUTE_DECORATORS and dec.args):
                    continue
                path = _str_value(dec.args[0])
                if path is None:
                    continue
                if dec.func.attr in HTTP_VERBS:
                    methods = [dec.func.attr]
                elif dec.func.attr == "websocket":
                    methods = ["get"]
                else:
                    methods = ["get"]
                    for kw in dec.keywords:
                        if kw.arg == "methods" and isinstance(kw.value, (ast.List, ast.Tuple, ast.Set)):
                            listed = [_str_value(e) for e in kw.value.elts]
                            methods = [m for m in listed if m] or methods
                for m in methods:
                    key = _route_key(m, path)
                    if key:
                        facts.add(("provides", key))
        if isinstance(node, ast.Call):
            f = node.func
            fname = f.attr if isinstance(f, ast.Attribute) else f.id if isinstance(f, ast.Name) else None
            first = _str_value(node.args[0]) if node.args else None
            if fname in ROUTE_CALLS and first is not None:
                methods = ["*"]
                for kw in node.keywords:
                    if kw.arg == "methods" and isinstance(kw.value, (ast.List, ast.Tuple, ast.Set)):
                        methods = [m for m in (_str_value(e) for e in kw.value.elts) if m] or methods
                for m in methods:
                    key = _route_key(m, first)
                    if key:
                        facts.add(("provides", key))
            elif fname in DJANGO_ROUTE_CALLS and isinstance(f, ast.Name) and first is not None and len(node.args) >= 2:
                key = _route_key("*", first, relative=True)
                if key:
                    facts.add(("provides", key))
            # os.getenv("X") / getenv("X") / os.environ.get("X") / environ.setdefault("X", ...)
            env_call = (fname == "getenv") or (
                fname in ENV_GET_CALLS and isinstance(f, ast.Attribute)
                and ((isinstance(f.value, ast.Attribute) and f.value.attr == "environ")
                     or (isinstance(f.value, ast.Name) and f.value.id == "environ"))
            )
            if env_call:
                key = _env_key(first)
                if key:
                    facts.add(("consumes", key))
        if isinstance(node, ast.Subscript):
            v = node.value
            if (isinstance(v, ast.Attribute) and v.attr == "environ") or (isinstance(v, ast.Name) and v.id == "environ"):
                key = _env_key(_str_value(node.slice))
                if key:
                    facts.add(("consumes", key))
        text = _str_value(node) if isinstance(node, (ast.Constant, ast.JoinedStr)) and id(node) not in prose else None
        if text and any(w in text.lower() for w in ("select", "insert", "update", "delete")):
            for key in sql_table_keys(text):
                facts.add(("consumes", key))
    return [f"{role} {key}" for role, key in sorted(facts)]


def strip_boundary_lines(surface: str) -> str:
    """`surface` without its boundary lines (the native Python face)."""
    return "\n".join(l for l in surface.split("\n") if not l.startswith(BOUNDARY_PREFIXES))


def contract_surface(body: str, kind: str, display_name: str) -> str:
    """The stored contract surface: the native face plus its boundary lines."""
    surface = surface_from_body(body, kind, display_name)
    if kind == "import":
        return surface
    lines = boundary_lines(body)
    return "\n".join([surface] + lines) if lines else surface


class SnapshotView:
    def __init__(self, snapshot: dict):
        self.snapshot_id = snapshot.get("snapshot_id", "")
        self.symbols: dict = snapshot.get("symbols") or {}
        self.containers: dict = snapshot.get("containers") or {}
        self.index = ModuleIndex(self.containers)
        self._members: dict[str, list] = {cid: [] for cid in self.containers}
        for sid in sorted(self.symbols):
            sv = self.symbols[sid]
            if sv.get("alive") and sv.get("container_id") in self._members:
                self._members[sv["container_id"]].append(sv)
        for cid in self._members:
            self._members[cid].sort(key=lambda s: (s.get("order_rank", 0), s["symbol_id"]))
        self._member_bindings: dict[str, dict] = {}
        self._ctx: dict[str, "ContainerContext"] = {}
        self._building: set = set()

    def members(self, cid: str) -> list:
        return self._members.get(cid, [])

    def member_bindings(self, cid: str) -> dict:
        """name -> symbol_id for names bound by the container's own live members (last wins)."""
        cached = self._member_bindings.get(cid)
        if cached is not None:
            return cached
        out: dict = {}
        for sv in self.members(cid):
            if sv.get("kind") == "import":
                continue  # bound to the imported targets by `ContainerContext`, like header imports
            info = body_info(sv.get("body", ""))
            names = info.bound if info.tree is not None else set()
            if info.tree is None or (sv.get("kind") in NAMED_KINDS and not names):
                names = names | {base_name(sv["display_name"])}
            for n in sorted(names):
                out[n] = sv["symbol_id"]
        # Names only assigned through `global X` inside functions: a binding of last resort.
        for sv in self.members(cid):
            if sv.get("kind") == "import":
                continue
            for n in sorted(body_info(sv.get("body", "")).global_bound):
                out.setdefault(n, sv["symbol_id"])
        self._member_bindings[cid] = out
        return out

    def ctx(self, cid: str):
        hit = self._ctx.get(cid)
        if hit is not None:
            return hit
        if cid in self._building or cid not in self.containers:
            return None
        self._building.add(cid)
        try:
            built = ContainerContext(self, cid)
        finally:
            self._building.discard(cid)
        self._ctx[cid] = built
        return built

    def export_lookup(self, cid: str, name: str) -> str | None:
        mb = self.member_bindings(cid)
        if name in mb:
            return mb[name]
        c = self.ctx(cid)
        if c is None:
            return None
        b = c.bindings.get(name)
        if b and b[0] == "symbol":
            return b[1]
        return None

    def star_exports(self, cid: str) -> dict:
        out = {}
        c = self.ctx(cid)
        if c is not None:
            for n, b in c.bindings.items():
                if b[0] == "symbol" and not n.startswith("_"):
                    out[n] = b[1]
        for n, sid in self.member_bindings(cid).items():
            if not n.startswith("_"):
                out[n] = sid
        return out


class ContainerContext:
    """Every module-level name binding of one projected `.py` file.

    Precedence matches runtime order in the projected file: verbatim `external_imports`, then
    imports SACE generates from `refs`, then the container's own members. In-place `import`
    members (imports after an executable statement such as `sys.path.insert(...)`) bind their
    names exactly like header imports, but stay at their position in the file.
    """

    def __init__(self, view: SnapshotView, cid: str):
        self.view = view
        self.cid = cid
        ctr = view.containers[cid]
        self.path = ctr.get("path_meta", "")
        index = view.index
        self.member_names = view.member_bindings(cid)
        self.external: dict = {}
        self.external_bind_counts: dict = {}
        self.import_entries: list = []  # (entry_index, stmt, [(bound, binding)], resolved_base, src_cid)
        self.star_external = False
        # Bodies with their own top-level `from x import *` (inside a statement symbol), or that
        # write module globals dynamically: the module namespace is not statically known.
        self.dynamic_namespace = False
        for sv in view.members(cid):
            member_info = body_info(sv.get("body", ""))
            if member_info.star_import:
                self.star_external = True
            if member_info.dynamic_namespace:
                self.dynamic_namespace = True

        # (symbol_id, stmt, [(bound, binding)], resolved_base, src_cid) of in-place `import` members.
        self.member_import_entries: list = []
        # name -> symbol_id of the in-place `import` member that binds it (users get an edge to it,
        # so deleting or editing that import re-validates them).
        self.import_binder: dict = {}
        sources: list = []
        for idx, entry in enumerate(ctr.get("external_imports") or []):
            if entry.startswith("#!"):
                continue
            try:
                sources.append((idx, ast.parse(entry), self.import_entries))
            except (SyntaxError, ValueError):
                continue
        for sv in view.members(cid):
            if sv.get("kind") == "import":
                member_tree = body_info(sv.get("body", "")).tree
                if member_tree is not None:
                    sources.append((sv["symbol_id"], member_tree, self.member_import_entries))

        for idx, tree, entries in sources:
            for stmt in tree.body:
                if isinstance(stmt, ast.Import):
                    bound_list = []
                    for alias in stmt.names:
                        if alias.asname:
                            bound, module = alias.asname, alias.name
                        else:
                            bound = alias.name.split(".")[0]
                            module = bound
                        binding = ("module", module)
                        self._bind(bound, binding)
                        bound_list.append((bound, alias.name, binding))
                    entries.append((idx, stmt, bound_list, None, None))
                elif isinstance(stmt, ast.ImportFrom):
                    base = index.resolve_from(cid, stmt.level, stmt.module)
                    src_cid = index.container_for(base)
                    bound_list = []
                    for alias in stmt.names:
                        if alias.name == "*":
                            src_ctx = view.ctx(src_cid) if src_cid and src_cid != cid else None
                            if src_ctx is None or src_ctx.star_external or src_ctx.dynamic_namespace:
                                self.star_external = True
                            if src_cid and src_cid != cid:
                                for n, sid in sorted(view.star_exports(src_cid).items()):
                                    self._bind(n, ("symbol", sid))
                            continue
                        bound = alias.asname or alias.name
                        binding = None
                        if src_cid and src_cid != cid:
                            sid = view.export_lookup(src_cid, alias.name)
                            if sid:
                                binding = ("symbol", sid)
                        if binding is None and base and index.container_for(f"{base}.{alias.name}"):
                            binding = ("module", f"{base}.{alias.name}")
                        if binding is None:
                            binding = ("external", f"{base or stmt.module or ''}.{alias.name}")
                        self._bind(bound, binding)
                        bound_list.append((bound, alias.name, binding))
                    entries.append((idx, stmt, bound_list, base, src_cid))
                else:
                    continue
                if entries is self.member_import_entries:
                    for bound, _orig, _binding in bound_list:
                        self.import_binder[bound] = idx

        # Imports SACE generates from `refs`: a name the members use freely, that nothing else binds,
        # and that some member's edge resolves to a symbol in another container.
        self.edge_names: dict = {}
        for sv in view.members(cid):
            for edge in sv.get("refs") or []:
                if edge.get("kind") == "Unresolved":
                    continue
                target = view.symbols.get(edge.get("to"))
                if not target or not target.get("alive") or target.get("container_id") == cid:
                    continue
                if target.get("container_id") not in view.containers:
                    continue
                if target.get("kind") in NON_IMPORTABLE_KINDS:
                    continue
                name = base_name(target.get("display_name", ""))
                if not name.isidentifier():
                    continue
                key = (index.path_of.get(target["container_id"], ""), target["symbol_id"])
                prev = self.edge_names.get(name)
                if prev is None or key < prev[0]:
                    self.edge_names[name] = (key, target["symbol_id"])
        self.edge_names = {n: v[1] for n, v in self.edge_names.items()}

        self.needed: set = set()
        for sv in view.members(cid):
            self.needed |= body_info(sv.get("body", "")).needed_names()

        self.generated: dict = {}
        for name in sorted(self.needed):
            if name in self.member_names or name in self.external:
                continue
            if name in self.edge_names:
                self.generated[name] = self.edge_names[name]

        self.bindings: dict = dict(self.external)
        for n, sid in self.generated.items():
            self.bindings[n] = ("symbol", sid)
        for n, sid in self.member_names.items():
            self.bindings[n] = ("symbol", sid)

    def _bind(self, name: str, binding: tuple) -> None:
        self.external[name] = binding
        self.external_bind_counts[name] = self.external_bind_counts.get(name, 0) + 1

    def classify(self, name: str):
        b = self.bindings.get(name)
        if b is not None:
            return b
        if name in BUILTIN_NAMES or name in MODULE_IMPLICIT_NAMES:
            return ("builtin", name)
        return None

    def resolve_attr(self, root: str, attrs: list):
        """(symbol_id, index into attrs) for `root.a.b...` through an imported intra-repo module."""
        b = self.bindings.get(root)
        if not b or b[0] != "module":
            return None
        index = self.view.index
        best = None
        for k in range(len(attrs)):
            dotted = ".".join([b[1]] + attrs[:k])
            c = index.container_for(dotted)
            if c:
                best = (c, k)
        if best is None:
            return None
        c, k = best
        sid = self.view.export_lookup(c, attrs[k])
        return (sid, k) if sid else None

    def refs_for(self, sv: dict) -> list:
        info = body_info(sv.get("body", ""))
        own = sv["symbol_id"]
        edges: set = set()
        for name, usage, _line, _soft in info.escapes:
            b = self.bindings.get(name)
            if b and b[0] == "symbol" and b[1] != own:
                edges.add((b[1], EDGE_KIND_FOR_USAGE[usage]))
            binder = self.import_binder.get(name)
            if binder and binder != own and name not in self.member_names:
                edges.add((binder, "References"))
        if sv.get("kind") == "import":
            # An in-place import references what it imports (rename / impact see its import line).
            for entry_sid, _stmt, bound_list, _base, _src in self.member_import_entries:
                if entry_sid != own:
                    continue
                for _bound, _orig, binding in bound_list:
                    if binding[0] == "symbol" and binding[1] != own:
                        edges.add((binding[1], "References"))
        for root, attrs, usage, _line in info.attr_refs:
            hit = self.resolve_attr(root, attrs)
            if not hit:
                continue
            sid, k = hit
            if sid == own:
                continue
            last = k == len(attrs) - 1
            if usage == USAGE_CALL and last:
                kind = "Calls"
            elif usage == USAGE_BASE and last:
                kind = "Extends"
            elif usage == USAGE_TYPE:
                kind = "TypeRef"
            else:
                kind = "References"
            edges.add((sid, kind))
        return [{"to": to, "kind": kind} for to, kind in sorted(edges)]

    def generated_import_lines(self) -> list[str]:
        by_ctr: dict = {}
        for name, sid in self.generated.items():
            tgt = self.view.symbols[sid]["container_id"]
            by_ctr.setdefault(tgt, set()).add(name)
        ctr = self.view.containers[self.cid]
        order = {d["container_id"]: i for i, d in enumerate(ctr.get("dep_order") or [])}
        index = self.view.index
        ordered = sorted(by_ctr, key=lambda c: (order.get(c, len(order)), index.path_of.get(c, ""), c))
        return [f"from {index.import_spec(self.cid, c)} import {', '.join(sorted(by_ctr[c]))}" for c in ordered]


def respect_gitignore() -> bool:
    """`SACE_RESPECT_GITIGNORE` (default ON; `0` / `false` / `no` / `off` disable it)."""
    return os.environ.get("SACE_RESPECT_GITIGNORE", "").strip().lower() not in ("0", "false", "no", "off")


def git_list_files(root: Path) -> list[str] | None:
    """Repo-relative paths git tracks or would track under `root` (honours every `.gitignore`,
    `.git/info/exclude` and global excludes), or None when not in a git worktree / git fails /
    gitignore support is off."""
    if not respect_gitignore():
        return None
    try:
        proc = subprocess.run(
            ["git", "-C", str(root), "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            check=False,
        )
    except OSError:
        return None
    if proc.returncode != 0:
        return None
    names = sorted({n for n in proc.stdout.decode("utf-8", errors="surrogateescape").split("\0") if n})
    return names


def select_py_files(root: Path, manifest: list[str]) -> list[Path]:
    out = set()
    real_root = root.resolve()
    for rel in manifest:
        if not isinstance(rel, str) or not rel.endswith(".py") or "\\" in rel or ":" in rel:
            continue
        if any(part in ("", ".", "..") or part.lower() in VCS_METADATA for part in rel.split("/")):
            continue
        path = root / rel
        try:
            if path.is_file() and path.resolve() == real_root / rel:
                out.add(path)
        except OSError:
            continue
    return sorted(out)


def collect_py_files(root: Path) -> list[Path]:
    """Standalone fallback. A managed import uses the host's approved file manifest."""
    extra = {s.strip() for s in os.environ.get("SACE_EXCLUDE", "").split(",") if s.strip()}
    listed = git_list_files(root)
    if listed is not None:
        return select_py_files(root, [rel for rel in listed if not extra.intersection(rel.split("/")[:-1])])

    candidates = []
    for dirpath, dirnames, filenames in os.walk(root):
        parent = Path(dirpath)
        dirnames[:] = sorted(
            d for d in dirnames
            if d not in extra and d.lower() not in VCS_METADATA and d not in PACKAGE_DIRS
            and not (parent.name == ".yarn" and d == "cache")
            and not (parent / d / "pyvenv.cfg").is_file()
        )
        candidates.extend((parent / f).relative_to(root).as_posix() for f in filenames if f.endswith(".py"))
    return select_py_files(root, candidates)


def split_module(source: str):
    """Split one file into (header entries, import entries, declaration records)."""
    tree = ast.parse(source)
    src_bytes = source.encode("utf-8")
    line_offsets = [0]
    for i, b in enumerate(src_bytes):
        if b == 0x0A:
            line_offsets.append(i + 1)
    lines = source.split("\n")

    def is_file_header_comment(line_no: int, text: str) -> bool:
        stripped = text.strip()
        if stripped.startswith(GENERATED_MARKER):
            return True
        if line_no == 1 and stripped.startswith("#!"):
            return True
        return line_no <= 2 and bool(CODING_COOKIE_RE.match(text))

    header: list[str] = []
    if lines and lines[0].startswith("#!"):
        header.append(lines[0].rstrip())
    # A PEP 263 coding cookie (line 1 or 2) stays pinned right after the shebang.
    for line_no, raw in enumerate(lines[:2], start=1):
        if CODING_COOKIE_RE.match(raw) and not raw.startswith("#!"):
            header.append(raw.rstrip())
            break

    imports: list[str] = []
    decls: list[dict] = []
    prev_end_line = 0
    # Imports before the first executable statement are header imports; any later import (e.g.
    # after `sys.path.insert(...)`) stays in place as an ordered `import` member, never hoisted.
    leading = True
    for idx, stmt in enumerate(tree.body):
        decorators = getattr(stmt, "decorator_list", None) or []
        if decorators:
            start_line = min(d.lineno for d in decorators)
            start_col = 0
        else:
            start_line, start_col = stmt.lineno, stmt.col_offset
        end_line, end_col = stmt.end_lineno, stmt.end_col_offset
        end = line_offsets[end_line - 1] + end_col
        # A trailing comment on the statement's last line (`# noqa: E402`, `# type: ignore`) is
        # part of the statement: `end_col_offset` stops before it (issue #283).
        line_end = line_offsets[end_line] - 1 if end_line < len(line_offsets) else len(src_bytes)
        rest = src_bytes[end:line_end]
        if rest.strip().startswith(b"#"):
            end = line_end
        text = src_bytes[line_offsets[start_line - 1] + start_col : end].decode("utf-8")
        if start_col == 0:
            first_comment = start_line
            j = start_line - 1
            while j >= 1 and j > prev_end_line:
                raw = lines[j - 1]
                if raw.strip().startswith("#") and not is_file_header_comment(j, raw):
                    first_comment = j
                    j -= 1
                else:
                    break
            if first_comment < start_line:
                comments = "\n".join(l.rstrip() for l in lines[first_comment - 1 : start_line - 1])
                text = comments + "\n" + text
        prev_end_line = end_line
        text = text.strip()

        if (
            idx == 0
            and isinstance(stmt, ast.Expr)
            and isinstance(stmt.value, ast.Constant)
            and isinstance(stmt.value.value, str)
        ):
            header.append(text)
            continue
        if isinstance(stmt, (ast.Import, ast.ImportFrom)):
            if leading:
                imports.append(text)
            else:
                decls.append({"kind": "import", "name": None, "body": text, "doc": ""})
            continue
        leading = False

        if isinstance(stmt, ast.FunctionDef):
            kind, name = "function", stmt.name
        elif isinstance(stmt, ast.AsyncFunctionDef):
            kind, name = "async_function", stmt.name
        elif isinstance(stmt, ast.ClassDef):
            kind, name = "class", stmt.name
        elif isinstance(stmt, ast.Assign) and len(stmt.targets) == 1 and isinstance(stmt.targets[0], ast.Name):
            kind, name = "variable", stmt.targets[0].id
        elif isinstance(stmt, ast.AnnAssign) and isinstance(stmt.target, ast.Name):
            kind, name = "variable", stmt.target.id
        elif TYPE_ALIAS_TYPE is not None and isinstance(stmt, TYPE_ALIAS_TYPE) and isinstance(stmt.name, ast.Name):
            kind, name = "type_alias", stmt.name.id
        else:
            kind, name = "statement", None
        decls.append({"kind": kind, "name": name, "body": text, "doc": docstring_of(stmt)})
    return header, imports, decls


def import_repo(repo_root: str, manifest: list[str] | None = None) -> dict:
    root = Path(repo_root).resolve()
    files = collect_py_files(root) if manifest is None else select_py_files(root, manifest)

    prov_symbols: dict = {}
    prov_containers: dict = {}
    file_imports: dict = {}  # cid -> number of import entries after the header
    file_header_len: dict = {}
    # One id namespace across files, like the Rust importer (`a/b.py` and `a_b.py` share a slug).
    taken_ids: set = set()

    for f in files:
        rel = f.relative_to(root).as_posix()
        cid = container_id_for_path(rel)
        raw = f.read_bytes().decode("utf-8", errors="replace")
        if raw.startswith("﻿"):
            raw = raw[1:]
        source = raw.replace("\r\n", "\n").replace("\r", "\n")
        try:
            header, imports, decls = split_module(source)
        except (SyntaxError, ValueError, RecursionError) as e:
            log(f"{rel}: cannot parse ({e}); importing it as one opaque `unparsed` symbol")
            header, imports = [], []
            decls = [{"kind": "unparsed", "name": None, "body": source.strip()}]

        fslug = path_slug(rel)
        name_counts: dict = {}
        members: list = []
        for rank, d in enumerate(decls, start=1):
            if d["name"] is None:
                display = f"__import_{rank}" if d["kind"] == "import" else f"__stmt_{rank}"
                key = f"{rel}:stmt:{rank}"
            else:
                count = name_counts.get(d["name"], 0)
                name_counts[d["name"]] = count + 1
                display = d["name"] if count == 0 else f"{d['name']}#{count}"
                key = f"{rel}:value:{display}"
            sid = unique_symbol_id(taken_ids, f"sym_py_{fslug}__{name_slug(display)}", key)
            visibility = "private" if (d["name"] or "_").startswith("_") else "exported"
            sv = {
                "symbol_id": sid,
                "alive": True,
                "language": LANGUAGE,
                "kind": d["kind"],
                "display_name": display,
                "namespace": "value",
                "container_id": cid,
                "parent_id": None,
                "visibility": visibility,
                "body": d["body"],
                "doc": d.get("doc", ""),
                "contract": make_contract(contract_surface(d["body"], d["kind"], display)),
                "refs": [],
                "order_rank": rank,
                "body_hash": "",
                "version_hash": "",
                "body_commit": "",
                "meta_commit": "",
                "last_commit": "",
                "sym_ver": 0,
            }
            prov_symbols[sid] = sv
            members.append(sid)

        prov_containers[cid] = {
            "container_id": cid,
            "language": LANGUAGE,
            "kind": "package" if PurePosixPath(rel).name == "__init__.py" else "module",
            "path_meta": rel,
            "members": members,
            "dep_order": [],
            "external_imports": header + imports,
            "ordering_sensitive": True,
            "order_ver": 0,
            "container_hash": "",
        }
        file_header_len[cid] = len(header)
        file_imports[cid] = len(imports)

    # Package ancestors first so module names (and relative imports) resolve.
    index = ModuleIndex(prov_containers)
    for cid, ctr in prov_containers.items():
        ancestors = [index.cid_by_path[p] for p in index.package_ancestors(ctr["path_meta"]) if p in index.cid_by_path]
        ctr["dep_order"] = [{"container_id": a, "side_effect_only": True} for a in ancestors]

    view = SnapshotView({"snapshot_id": "", "symbols": prov_symbols, "containers": prov_containers})

    # Pass 1: resolve every member's edges against the verbatim import table.
    for cid in sorted(prov_containers):
        ctx = view.ctx(cid)
        for sv in view.members(cid):
            sv["refs"] = ctx.refs_for(sv)

    # Pass 2: decide which intra-repo `from x import a, b` lines SACE can regenerate from edges.
    symbols: dict = {}
    containers: dict = {}
    for cid in sorted(prov_containers):
        ctr = prov_containers[cid]
        ctx = view.ctx(cid)
        members = view.members(cid)
        edge_names: dict = {}
        for sv in members:
            for e in sv["refs"]:
                t = prov_symbols.get(e["to"])
                if t and t["container_id"] != cid and t["kind"] not in NON_IMPORTABLE_KINDS:
                    edge_names.setdefault(base_name(t["display_name"]), set()).add(t["symbol_id"])
        all_names = ""
        for sv in members:
            if sv["display_name"] == "__all__":
                all_names += sv["body"]

        derived_entries: set = set()
        dep_targets_by_entry: dict = {}
        is_package = ctr["kind"] == "package"
        entries_text = ctr.get("external_imports") or []
        for idx, stmt, bound_list, base, src_cid in ctx.import_entries:
            dep_targets = dep_targets_by_entry.setdefault(idx, [])
            if isinstance(stmt, ast.Import):
                for alias in stmt.names:
                    parts = alias.name.split(".")
                    for k in range(1, len(parts) + 1):
                        c = index.container_for(".".join(parts[:k]))
                        if c:
                            dep_targets.append(c)
                continue
            if src_cid:
                dep_targets.append(src_cid)
            for _bound, orig, binding in bound_list:
                if binding[0] == "module":
                    c = index.container_for(binding[1])
                    if c:
                        dep_targets.append(c)
            if is_package or not src_cid or src_cid == cid:
                continue
            if any(a.name == "*" or (a.asname and a.asname != a.name) for a in stmt.names):
                continue
            # A commented line (`# noqa: E402`, `# type: ignore`) is kept verbatim, never regenerated.
            if idx < len(entries_text) and "#" in entries_text[idx]:
                continue
            src_members = view.member_bindings(src_cid)
            ok = bool(bound_list)
            for bound, orig, binding in bound_list:
                sid = binding[1] if binding[0] == "symbol" else None
                target = prov_symbols.get(sid) if sid else None
                if (
                    target is None
                    or src_members.get(orig) != sid
                    or target["kind"] in NON_IMPORTABLE_KINDS
                    or base_name(target["display_name"]) != orig
                    or bound in ctx.member_names
                    or bound not in ctx.needed
                    or ctx.external_bind_counts.get(bound, 0) != 1
                    or edge_names.get(bound) != {sid}
                    or (all_names and (f'"{bound}"' in all_names or f"'{bound}'" in all_names))
                ):
                    ok = False
                    break
            if ok:
                derived_entries.add(idx)

        seen = set()
        dep_order = []
        for d in ctr["dep_order"]:
            seen.add(d["container_id"])
            dep_order.append(d)
        verbatim_first = sorted(dep_targets_by_entry, key=lambda i: (i in derived_entries, i))
        member_targets = []
        for _sid, stmt, bound_list, _base, src_cid in ctx.member_import_entries:
            if isinstance(stmt, ast.Import):
                for alias in stmt.names:
                    parts = alias.name.split(".")
                    member_targets += [index.container_for(".".join(parts[:k])) for k in range(1, len(parts) + 1)]
            else:
                member_targets.append(src_cid)
                member_targets += [index.container_for(b[1]) for _n, _o, b in bound_list if b[0] == "module"]
        for c in [c for i in verbatim_first for c in dep_targets_by_entry[i]] + member_targets:
            if c and c != cid and c not in seen:
                seen.add(c)
                dep_order.append({"container_id": c, "side_effect_only": False})

        external = [e for i, e in enumerate(ctr["external_imports"]) if i not in derived_entries]
        final_ctr = dict(ctr)
        final_ctr["dep_order"] = dep_order
        final_ctr["external_imports"] = external
        containers[cid] = finalize_container(final_ctr)
        for sv in members:
            symbols[sv["symbol_id"]] = finalize_symbol(dict(sv))

    return {
        "snapshot_id": compute_snapshot_id(symbols, containers),
        "symbols": symbols,
        "containers": containers,
    }


# PEP 8 header groups, in rendering order (issue #283).
HEADER_SHEBANG, HEADER_CODING, HEADER_DOCSTRING, HEADER_FUTURE = 0, 1, 2, 3
HEADER_STDLIB, HEADER_THIRD_PARTY, HEADER_LOCAL, HEADER_OTHER = 4, 5, 6, 7
STDLIB_MODULES = frozenset(getattr(sys, "stdlib_module_names", ())) | {"__future__"}
DEF_LIKE_KINDS = frozenset({"function", "async_function", "class"})


def repo_module_names(view: "SnapshotView") -> set:
    """Top-level names the repo itself provides: every directory and file stem of a container."""
    names: set = set()
    for ctr in view.containers.values():
        stem = re.sub(r"\.pyi?$", "", ctr.get("path_meta") or "")
        names.update(p for p in stem.split("/") if p and p != "__init__")
    return names


def header_group(entry: str, local: set) -> int:
    """PEP 8 position of one `external_imports` entry: shebang, coding cookie, module docstring,
    `from __future__`, stdlib, third-party, local imports, then anything else."""
    stripped = entry.lstrip()
    if stripped.startswith("#!"):
        return HEADER_SHEBANG
    if CODING_COOKIE_RE.match(entry) and "\n" not in entry.strip():
        return HEADER_CODING
    try:
        body = ast.parse(entry).body
    except (SyntaxError, ValueError):
        return HEADER_OTHER
    if not body:
        return HEADER_OTHER
    stmt = body[0]
    if isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Constant) and isinstance(stmt.value.value, str):
        return HEADER_DOCSTRING
    if isinstance(stmt, ast.ImportFrom):
        if stmt.level:
            return HEADER_LOCAL
        module = stmt.module or ""
    elif isinstance(stmt, ast.Import):
        module = stmt.names[0].name
    else:
        return HEADER_OTHER
    top = module.split(".")[0]
    if top == "__future__":
        return HEADER_FUTURE
    if top in STDLIB_MODULES:
        return HEADER_STDLIB
    return HEADER_LOCAL if top in local else HEADER_THIRD_PARTY


def order_header(entries: list, local: set) -> list:
    """`(group, entry)` of `entries` in PEP 8 order: each entry goes right before the first
    already-placed entry of a later group, so entries of one group keep their relative order and
    an already ordered header is unchanged."""
    placed: list = []
    for entry in entries:
        group = header_group(entry, local)
        at = next((i for i, (g, _e) in enumerate(placed) if g > group), len(placed))
        placed.insert(at, (group, entry))
    return placed


def is_docstring_body(body: str) -> bool:
    try:
        tree = ast.parse(body)
    except (SyntaxError, ValueError):
        return False
    return (
        len(tree.body) == 1
        and isinstance(tree.body[0], ast.Expr)
        and isinstance(tree.body[0].value, ast.Constant)
        and isinstance(tree.body[0].value.value, str)
    )


def project_container(snapshot: dict, container_id: str, view: SnapshotView | None = None) -> dict:
    view = view or SnapshotView(snapshot)
    ctr = view.containers.get(container_id)
    if ctr is None:
        raise KeyError(f"container not found: {container_id}")
    ctx = view.ctx(container_id)
    path = ctr["path_meta"]
    externals = ctr.get("external_imports") or []
    placed = order_header(externals, repo_module_names(view))
    members = view.members(container_id)
    # An authored module docstring member stays the module's first statement (`__doc__`).
    docstring = members[0] if members and members[0].get("kind") == "statement" and is_docstring_body(
        members[0]["body"]
    ) else None
    if docstring is not None:
        members = members[1:]

    chunks: list[str] = []
    maps: list[dict] = []
    offset = 0

    def push(text: str, symbol_id) -> None:
        nonlocal offset
        n = len(text.encode("utf-8"))
        maps.append({
            "start_byte": offset,
            "end_byte": offset + n,
            "symbol_id": symbol_id,
            "line_offset": 1 if symbol_id else 0,
        })
        chunks.append(text)
        offset += n

    # Shebang and coding cookie stay on lines 1-2, ahead of the banner.
    for group, entry in placed:
        if group <= HEADER_CODING:
            push(f"{entry.strip()}\n", None)
    push(f"{GENERATED_MARKER} — snapshot {view.snapshot_id} — do not edit\n", None)
    if docstring is not None:
        push(f"{docstring['body'].rstrip()}\n", docstring["symbol_id"])
    for group, entry in placed:
        if group > HEADER_CODING:
            push(f"{entry.rstrip()}\n", None)
    for line in ctx.generated_import_lines():
        push(f"{line}\n", None)
    # PEP 8 spacing: two blank lines around a top-level def / class, one after the header, none
    # between consecutive simple statements; every body ends in exactly one line break.
    previous_def = None
    for sv in members:
        def_like = sv.get("kind") in DEF_LIKE_KINDS
        if previous_def is None:
            push("\n\n" if def_like else "\n", None)
        elif previous_def or def_like:
            push("\n\n", None)
        push(f"{sv['body'].rstrip()}\n", sv["symbol_id"])
        previous_def = def_like
    return {"files": {path: "".join(chunks)}, "maps": {path: maps}}


def _plural(n: int, word: str) -> str:
    return f"{n} {word}" if n == 1 else f"{n} {word}s"


def _name_list(names: list) -> str:
    quoted = [f"'{n}'" for n in names]
    if len(quoted) == 1:
        return quoted[0]
    if len(quoted) == 2:
        return f"{quoted[0]} and {quoted[1]}"
    return ", ".join(quoted[:-1]) + f", and {quoted[-1]}"


def _decorator_name(d) -> str:
    target = d.func if isinstance(d, ast.Call) else d
    try:
        return ast.unparse(target)
    except Exception:  # noqa: BLE001
        return "?"


def callable_signature(target_sv: dict):
    """(ast.arguments, drop_first_param, label) for a statically checkable callee, else None."""
    info = body_info(target_sv.get("body", ""))
    if info.tree is None:
        return None
    name = base_name(target_sv.get("display_name", ""))
    node = None
    for stmt in info.tree.body:
        if isinstance(stmt, DEF_TYPES) and stmt.name == name:
            node = stmt
    if node is None:
        return None
    if isinstance(node, FUNCTION_TYPES):
        if any(_decorator_name(d) not in SIGNATURE_PRESERVING_DECORATORS for d in node.decorator_list):
            return None
        return node.args, False, f"{name}()"
    # Classes: only plain classes whose constructor signature is fully visible.
    if node.decorator_list or node.keywords:
        return None
    init = None
    for stmt in node.body:
        if isinstance(stmt, FUNCTION_TYPES) and stmt.name == "__new__":
            return None
        if isinstance(stmt, FUNCTION_TYPES) and stmt.name == "__init__":
            init = stmt
    if init is None:
        if any(not (isinstance(b, ast.Name) and b.id == "object") for b in node.bases):
            return None
        return ast.arguments(posonlyargs=[], args=[], vararg=None, kwonlyargs=[], kw_defaults=[], kwarg=None, defaults=[]), False, f"{name}()"
    if init.decorator_list:
        return None
    return init.args, True, f"{name}.__init__()"


def check_call_arity(call: ast.Call, args: ast.arguments, drop_first: bool, label: str) -> str | None:
    if any(isinstance(a, ast.Starred) for a in call.args) or any(k.arg is None for k in call.keywords):
        return None  # *args / **kwargs at the call site: dynamic
    posonly = [a.arg for a in args.posonlyargs]
    regular = [a.arg for a in args.args]
    positional = posonly + regular
    n_defaults = len(args.defaults)
    required = positional[: len(positional) - n_defaults] if n_defaults else list(positional)
    if drop_first and positional:
        first = positional[0]
        positional = positional[1:]
        if posonly:
            posonly = posonly[1:]
        required = [p for p in required if p != first]
    kwonly = [a.arg for a in args.kwonlyargs]
    kw_required = [a.arg for a, d in zip(args.kwonlyargs, args.kw_defaults) if d is None]

    given = len(call.args)
    if given > len(positional) and args.vararg is None:
        if len(required) == len(positional):
            takes = _plural(len(positional), "positional argument")
        else:
            takes = f"from {len(required)} to {len(positional)} positional arguments"
        were = "was" if given == 1 else "were"
        return f"{label} takes {takes} but {given} {were} given"
    bound = set(positional[:given])
    posonly_as_kw = []
    for kw in call.keywords:
        name = kw.arg
        if name in posonly and args.kwarg is None:
            posonly_as_kw.append(name)
            continue
        if name in bound:
            return f"{label} got multiple values for argument '{name}'"
        if name in positional or name in kwonly:
            bound.add(name)
        elif args.kwarg is None:
            return f"{label} got an unexpected keyword argument '{name}'"
    if posonly_as_kw:
        return f"{label} got some positional-only arguments passed as keyword arguments: {', '.join(repr(n) for n in posonly_as_kw)}"
    missing = [p for p in required if p not in bound]
    if missing:
        return f"{label} missing {_plural(len(missing), 'required positional argument')}: {_name_list(missing)}"
    missing_kw = [k for k in kw_required if k not in bound]
    if missing_kw:
        return f"{label} missing {_plural(len(missing_kw), 'required keyword-only argument')}: {_name_list(missing_kw)}"
    return None


def _overload_like(node) -> bool:
    for d in node.decorator_list:
        name = _decorator_name(d)
        if name.split(".")[-1] in ("overload", "setter", "getter", "deleter", "register"):
            return True
    return False


def duplicate_defs_in_body(tree: ast.Module) -> list[tuple[int, str]]:
    out = []

    def check_block(stmts: list) -> None:
        first_seen: dict = {}
        for stmt in stmts:
            if isinstance(stmt, DEF_TYPES):
                prev = first_seen.get(stmt.name)
                if prev is not None and not _overload_like(stmt) and not _overload_like(prev):
                    out.append((stmt.lineno, f"duplicate definition of `{stmt.name}` in the same scope (first defined at line {prev.lineno})"))
                first_seen[stmt.name] = stmt
        for stmt in stmts:
            if isinstance(stmt, DEF_TYPES):
                check_block(stmt.body)

    check_block(tree.body)
    return out


class Validator:
    def __init__(self, snapshot: dict):
        self.view = SnapshotView(snapshot)

    def diag(self, sid: str, line: int, message: str, suggestion=None) -> dict:
        return {"symbol_id": sid, "line": max(1, int(line or 1)), "message": message, "suggestion": suggestion}

    def check_symbol(self, sv: dict, ctx: ContainerContext) -> list[dict]:
        sid = sv["symbol_id"]
        body = sv.get("body", "")
        info = body_info(body)
        if info.tree is None:
            e = info.error
            return [self.diag(sid, getattr(e, "lineno", 1) or 1, f"SyntaxError: {getattr(e, 'msg', None) or e}")]
        try:
            compile(info.tree, f"<sace:{sid}>", "exec", dont_inherit=True)
        except SyntaxError as e:
            return [self.diag(sid, e.lineno or 1, f"SyntaxError: {e.msg}")]
        except (ValueError, RecursionError) as e:
            return [self.diag(sid, 1, f"SyntaxError: {e}")]

        diags: list[dict] = []
        kind = sv.get("kind", "")
        name = base_name(sv.get("display_name", ""))

        # Name & contract consistency (other modules import this symbol by `display_name`).
        if kind in NAMED_KINDS and name.isidentifier():
            node = primary_node(info.tree, kind, name)
            if node is None and name not in info.bound:
                bound = ", ".join(sorted(f"`{n}`" for n in info.bound)) or "nothing"
                diags.append(self.diag(sid, 1, f"symbol `{name}` ({kind}) no longer binds `{name}`; its body binds {bound}",
                                       "rename the symbol with rename_symbol, or keep the original name in the body"))
            elif node is not None and kind in SIGNATURE_KINDS and sv.get("contract", {}).get("language") == LANGUAGE:
                surface = surface_for_node(node, kind, name)
                recorded = strip_boundary_lines(sv["contract"].get("surface", ""))
                if recorded != surface:
                    diags.append(self.diag(
                        sid, node.lineno,
                        f"stale contract for `{name}`: the body declares `{surface}` but the recorded contract is `{recorded}`",
                        f"set contract_surface to: {surface}",
                    ))

        # Undefined names (skipped when a star import from outside the repo hides the namespace).
        if not ctx.star_external and not ctx.dynamic_namespace:
            reported = set()
            for ref_name, _usage, line, soft in info.escapes:
                if soft or ctx.classify(ref_name) is not None or (ref_name, line) in reported:
                    continue
                reported.add((ref_name, line))
                diags.append(self.diag(sid, line, f"undefined name `{ref_name}`", self.suggest_for_undefined(ref_name, ctx)))

        # Call-site arity against intra-repo signatures.
        for call, target in info.calls:
            callee_sid = None
            label_name = None
            if target[0] == "name":
                b = ctx.bindings.get(target[1])
                if b and b[0] == "symbol":
                    callee_sid, label_name = b[1], target[1]
            else:
                hit = ctx.resolve_attr(target[1], target[2])
                if hit and hit[1] == len(target[2]) - 1:
                    callee_sid, label_name = hit[0], ".".join([target[1]] + target[2])
            if not callee_sid or callee_sid == sid:
                continue
            callee = self.view.symbols.get(callee_sid)
            if not callee or not callee.get("alive") or callee.get("language") != LANGUAGE:
                continue
            called = target[2][-1] if target[0] == "attr" else target[1]
            if called != base_name(callee.get("display_name", "")):
                continue  # rebound / aliased at runtime: dynamic, skip
            sig = callable_signature(callee)
            if sig is None:
                continue
            problem = check_call_arity(call, *sig)
            if problem:
                surface = surface_from_body(callee["body"], callee.get("kind", ""), callee["display_name"])
                diags.append(self.diag(
                    sid, call.lineno,
                    f"call to `{label_name}` ({callee_sid}) does not match its signature: {problem}",
                    f"update this call to match `{surface.splitlines()[-1]}`",
                ))

        # Duplicate definitions: inside the body, and against sibling members of the container.
        for line, message in duplicate_defs_in_body(info.tree):
            diags.append(self.diag(sid, line, message))
        own_defs = {d.name: d for d in info.defs if not _overload_like(d)}
        if own_defs:
            for other in self.view.members(ctx.cid):
                if other["symbol_id"] == sid:
                    continue
                other_info = body_info(other.get("body", ""))
                for d in other_info.defs:
                    if d.name in own_defs and not _overload_like(d):
                        diags.append(self.diag(
                            sid, own_defs[d.name].lineno,
                            f"duplicate top-level definition of `{d.name}`: also defined by `{other['symbol_id']}` in {ctx.path}",
                            "delete or rename one of the definitions",
                        ))
        return diags

    def suggest_for_undefined(self, name: str, ctx: ContainerContext):
        elsewhere = []
        for other in self.view.symbols.values():
            if (
                other.get("alive")
                and other.get("language") == LANGUAGE
                and base_name(other.get("display_name", "")) == name
                and other.get("kind") not in NON_IMPORTABLE_KINDS
                and other.get("container_id") != ctx.cid
            ):
                elsewhere.append(other)
        if elsewhere:
            tgt = sorted(elsewhere, key=lambda s: s["symbol_id"])[0]
            path = self.view.index.path_of.get(tgt["container_id"], tgt["container_id"])
            return f"add a refs edge to `{tgt['symbol_id']}` ({path}) so SACE generates the import"
        visible = set(ctx.bindings) | set(ctx.edge_names) | BUILTIN_NAMES
        visible |= {
            base_name(s.get("display_name", ""))
            for s in self.view.symbols.values()
            if s.get("alive") and s.get("kind") not in NON_IMPORTABLE_KINDS
        }
        visible = sorted(visible)
        close = difflib.get_close_matches(name, visible, n=1, cutoff=0.75)
        if close:
            return f"did you mean `{close[0]}`?"
        return None

    def run(self, to_check: list) -> list[dict]:
        checked = set(to_check)
        by_ctr: dict = {}
        for sid in sorted(checked):
            sv = self.view.symbols.get(sid)
            if not sv or not sv.get("alive") or sv.get("language") != LANGUAGE:
                continue
            if sv.get("container_id") not in self.view.containers:
                continue
            by_ctr.setdefault(sv["container_id"], []).append(sv)

        diags: list[dict] = []
        for cid in sorted(by_ctr):
            ctx = self.view.ctx(cid)
            if ctx is None:
                continue
            syntax_bad = set()
            for sv in by_ctr[cid]:
                try:
                    found = self.check_symbol(sv, ctx)
                except Exception:  # noqa: BLE001 - fail open on analyzer bugs, never crash the sidecar
                    log(f"semantic check crashed on {sv['symbol_id']}:\n{traceback.format_exc()}")
                    found = []
                if any(d["message"].startswith("SyntaxError") for d in found):
                    syntax_bad.add(sv["symbol_id"])
                diags.extend(found)
            diags.extend(self.check_projected_file(cid, checked, syntax_bad))
        return diags

    def check_projected_file(self, cid: str, checked: set, already_bad: set) -> list[dict]:
        if any(sid in already_bad for sid in (sv["symbol_id"] for sv in self.view.members(cid))):
            return []
        proj = project_container({}, cid, view=self.view)
        (path, source), = proj["files"].items()
        try:
            compile(source, path, "exec", dont_inherit=True)
            return []
        except SyntaxError as e:
            line, msg = e.lineno or 1, e.msg
        except (ValueError, RecursionError) as e:
            return [self.diag("__generated__", 1, f"projected file {path} does not compile: {e}")]
        data = source.encode("utf-8")
        line_starts = [0] + [i + 1 for i, b in enumerate(data) if b == 0x0A]
        err_byte = line_starts[min(line, len(line_starts)) - 1]
        for entry in proj["maps"][path]:
            if entry["start_byte"] <= err_byte < entry["end_byte"]:
                sym = entry["symbol_id"]
                if sym is None:
                    return [self.diag("__generated__", line, f"projected file {path} does not compile at line {line}: {msg}")]
                if sym in checked:
                    sym_line = data[entry["start_byte"] : err_byte].count(b"\n") + 1
                    return [self.diag(sym, sym_line, f"SyntaxError: {msg}")]
                return []
        return [self.diag("__generated__", line, f"projected file {path} does not compile at line {line}: {msg}")]


def validate_scoped(snapshot: dict, to_check: list) -> list[dict]:
    if not to_check:
        return []
    return Validator(snapshot).run(to_check)


def impacted(snapshot: dict, target: str) -> list[str]:
    out = set()
    for sv in (snapshot.get("symbols") or {}).values():
        if not sv.get("alive"):
            continue
        if any(e.get("to") == target and e.get("kind") != "Unresolved" for e in sv.get("refs") or []):
            out.add(sv["symbol_id"])
        if sv.get("parent_id") == target:
            out.add(sv["symbol_id"])
    return sorted(out)


def _parse_stub(surface: str):
    try:
        tree = ast.parse(surface)
    except (SyntaxError, ValueError):
        return None
    return tree.body[-1] if tree.body else None


def _dump(node) -> str:
    return ast.dump(node) if node is not None else ""


def _function_compat(old, new) -> str:
    if type(old) is not type(new) or old.name != new.name:
        return "Breaking"
    if [_dump(d) for d in old.decorator_list] != [_dump(d) for d in new.decorator_list]:
        return "Breaking"
    if _dump(old.returns) != _dump(new.returns):
        return "Breaking"
    oa, na = old.args, new.args

    def positional(a):
        params = list(a.posonlyargs) + list(a.args)
        n_def = len(a.defaults)
        return [(p, i >= len(params) - n_def) for i, p in enumerate(params)]

    old_pos, new_pos = positional(oa), positional(na)
    if len(new_pos) < len(old_pos):
        return "Breaking"
    for (op, o_opt), (np_, n_opt) in zip(old_pos, new_pos):
        if op.arg != np_.arg or _dump(op.annotation) != _dump(np_.annotation):
            return "Breaking"
        if o_opt and not n_opt:
            return "Breaking"
    extras = new_pos[len(old_pos):]
    if extras and (oa.vararg is not None or any(not opt for _, opt in extras)):
        return "Breaking"
    if (oa.vararg is not None) and na.vararg is None:
        return "Breaking"
    if (oa.kwarg is not None) and na.kwarg is None:
        return "Breaking"
    new_kw = {a.arg: (a, d) for a, d in zip(na.kwonlyargs, na.kw_defaults)}
    new_pos_names = {p.arg for p, _ in new_pos}
    for a, d in zip(oa.kwonlyargs, oa.kw_defaults):
        if a.arg in new_kw:
            na_arg, nd = new_kw[a.arg]
            if _dump(a.annotation) != _dump(na_arg.annotation) or (d is not None and nd is None):
                return "Breaking"
        elif a.arg not in new_pos_names:
            return "Breaking"
    old_kw_names = {a.arg for a in oa.kwonlyargs}
    for a, d in zip(na.kwonlyargs, na.kw_defaults):
        if a.arg not in old_kw_names and d is None:
            return "Breaking"
    return "Compatible"


def classify_compat(old: dict, new: dict) -> str:
    if old.get("contract_hash") == new.get("contract_hash"):
        return "Identical"
    if old.get("language") != LANGUAGE or new.get("language") != LANGUAGE:
        return "Unknown"
    o = _parse_stub(strip_boundary_lines(old.get("surface", "")))
    n = _parse_stub(strip_boundary_lines(new.get("surface", "")))
    if o is None or n is None:
        return "Unknown"
    if isinstance(o, FUNCTION_TYPES) and isinstance(n, FUNCTION_TYPES):
        return _function_compat(o, n)
    if isinstance(o, ast.ClassDef) and isinstance(n, ast.ClassDef):
        if o.name != n.name or [_dump(b) for b in o.bases] != [_dump(b) for b in n.bases]:
            return "Breaking"
        new_members = {}
        for stmt in n.body:
            if isinstance(stmt, DEF_TYPES):
                new_members[stmt.name] = stmt
            elif isinstance(stmt, ast.AnnAssign) and isinstance(stmt.target, ast.Name):
                new_members[stmt.target.id] = stmt
        for stmt in o.body:
            if isinstance(stmt, FUNCTION_TYPES):
                other = new_members.get(stmt.name)
                if other is None or not isinstance(other, FUNCTION_TYPES) or _function_compat(stmt, other) == "Breaking":
                    return "Breaking"
            elif isinstance(stmt, ast.AnnAssign) and isinstance(stmt.target, ast.Name):
                other = new_members.get(stmt.target.id)
                if not isinstance(other, ast.AnnAssign) or _dump(other.annotation) != _dump(stmt.annotation):
                    return "Breaking"
                if stmt.value is not None and other.value is None:
                    return "Breaking"
        return "Compatible"
    if isinstance(o, ast.AnnAssign) and isinstance(n, ast.AnnAssign):
        return "Compatible" if _dump(o.annotation) == _dump(n.annotation) else "Breaking"
    return "Breaking"


def compute_derived_writes(snapshot: dict, writes: dict) -> dict:
    # Python has no inferred cross-symbol contracts at module scope: a write never changes another
    # symbol's public face, so there is nothing to derive.
    return {}


def import_files(repo_root: str, files: list, manifest: list[str] | None = None) -> dict:
    """Incremental import (`sync_from_git`, `create_*` id derivation): only `files` (repo-relative).

    Ids are derived from paths and names only, so they equal a full import of the same root; refs
    resolve against the whole tree on disk.
    """
    full = import_repo(repo_root, manifest)
    wanted = set()
    for f in files:
        rel = str(f).replace("\\", "/")
        while rel.startswith("./"):
            rel = rel[2:]
        wanted.add(rel)
    containers = {k: v for k, v in full["containers"].items() if v["path_meta"] in wanted}
    symbols = {k: v for k, v in full["symbols"].items() if v["container_id"] in containers}
    return {"snapshot_id": compute_snapshot_id(symbols, containers), "symbols": symbols, "containers": containers}


def parse_symbol(params: dict) -> dict:
    body = str(params.get("body", ""))
    info = body_info(body)
    if info.tree is None:
        e = info.error
        return {"ok": False, "syntax_error": {"line": getattr(e, "lineno", 1) or 1, "message": getattr(e, "msg", str(e))}}
    stmts = info.tree.body
    kind, name = "statement", None
    if len(stmts) == 1:
        s = stmts[0]
        if isinstance(s, ast.FunctionDef):
            kind, name = "function", s.name
        elif isinstance(s, ast.AsyncFunctionDef):
            kind, name = "async_function", s.name
        elif isinstance(s, ast.ClassDef):
            kind, name = "class", s.name
        elif isinstance(s, ast.Assign) and len(s.targets) == 1 and isinstance(s.targets[0], ast.Name):
            kind, name = "variable", s.targets[0].id
        elif isinstance(s, ast.AnnAssign) and isinstance(s.target, ast.Name):
            kind, name = "variable", s.target.id
        elif isinstance(s, (ast.Import, ast.ImportFrom)):
            kind = "import"
    surface = contract_surface(body, kind, name or "")
    return {
        "ok": True,
        "kind": kind,
        "namespace": "value",
        "display_name": name,
        # Same rule `import_repo` applies to every imported declaration.
        "visibility": "private" if (name or "_").startswith("_") else "exported",
        "bound_names": sorted(info.bound),
        "free_names": sorted(info.needed_names()),
        "contract": make_contract(surface),
        "doc": docstring_of(stmts[0]) if len(stmts) == 1 else "",
    }


def extract_contract(params: dict) -> dict:
    body = str(params.get("body", ""))
    kind = str(params.get("kind") or parse_symbol({"body": body}).get("kind") or "statement")
    display = str(params.get("display_name") or parse_symbol({"body": body}).get("display_name") or "")
    return {"contract": make_contract(contract_surface(body, kind, display))}


def resolve_and_extract(params: dict) -> dict:
    """Resolve a (possibly new) symbol's free names into `refs` against its container."""
    snapshot = dict(params.get("snapshot") or {})
    symbol = params.get("symbol")
    if symbol is None:
        sid = str(params.get("symbol_id", ""))
        symbol = (snapshot.get("symbols") or {}).get(sid)
        if symbol is None:
            raise KeyError(f"symbol not found: {sid}")
    symbols = dict(snapshot.get("symbols") or {})
    symbols[symbol["symbol_id"]] = symbol
    snapshot["symbols"] = symbols
    view = SnapshotView(snapshot)
    ctx = view.ctx(symbol["container_id"])
    if ctx is None:
        raise KeyError(f"container not found: {symbol['container_id']}")
    refs = ctx.refs_for(symbol)
    info = body_info(symbol.get("body", ""))
    unresolved = sorted({n for n, _, _, soft in info.escapes if not soft and ctx.classify(n) is None})
    candidates = {}
    for n in unresolved:
        hits = sorted(
            s["symbol_id"] for s in view.symbols.values()
            if s.get("alive") and base_name(s.get("display_name", "")) == n and s.get("kind") not in NON_IMPORTABLE_KINDS
        )
        if hits:
            candidates[n] = hits
    contract = make_contract(contract_surface(symbol.get("body", ""), symbol.get("kind", ""), symbol.get("display_name", "")))
    return {"refs": refs, "unresolved": unresolved, "candidates": candidates, "contract": contract}


def analyze_symbol(params: dict) -> dict:
    """Re-extract one (edited) symbol's `refs` and `contract` from its body (SACE v3 §3.1).

    Uses exactly the binding tables and surface rules `import_repo` uses, so re-analysing an
    unchanged body reproduces its imported refs and contract. The symbol inside `snapshot` still
    carries its previous `refs`, so names its container imports only for this symbol stay bound.
    """
    snapshot = params.get("snapshot") or {}
    sid = str(params.get("symbol_id", ""))
    symbol = (snapshot.get("symbols") or {}).get(sid)
    if symbol is None:
        raise KeyError(f"analyze_symbol: symbol not found in snapshot: {sid}")
    if not symbol.get("alive"):
        return {"refs": [], "contract": symbol.get("contract")}
    view = SnapshotView(snapshot)
    ctx = view.ctx(symbol["container_id"])
    if ctx is None:
        raise KeyError(f"analyze_symbol: container not found: {symbol['container_id']}")
    refs = ctx.refs_for(symbol)
    surface = contract_surface(symbol.get("body", ""), symbol.get("kind", ""), symbol.get("display_name", ""))
    result = {"refs": refs, "contract": make_contract(surface)}
    # Same docstring rule as `import_repo` / `parse_symbol`, so editing or removing a docstring
    # re-syncs `SymbolVersion.doc` (an unparseable body omits it: the stored doc is kept).
    tree = body_info(symbol.get("body", "")).tree
    if tree is not None:
        result["doc"] = docstring_of(tree.body[0]) if len(tree.body) == 1 else ""
    return result


_EXTERNAL_CHECKERS = None


def external_checkers() -> list[str]:
    """Optional type checkers found on PATH. Reported only; the built-in validator never needs them."""
    global _EXTERNAL_CHECKERS
    if _EXTERNAL_CHECKERS is None:
        _EXTERNAL_CHECKERS = [name for name in ("pyright", "mypy") if shutil.which(name)]
    return _EXTERNAL_CHECKERS


def rename_symbol_body(params: dict) -> dict:
    """Token-aware rename of `old_name` -> `new_name` inside one body (or import line).

    Uses the `tokenize` module, so only genuine NAME tokens change: never string literals,
    comments, attribute names (`obj.old_name`), keyword-argument names (`f(old_name=1)`), or longer
    identifiers containing `old_name`. On Python 3.12+ f-string replacement fields are tokenized
    too, so `f"{old_name}"` is renamed while the literal text around it is not. All other bytes
    (whitespace, comments, formatting) are preserved exactly.
    """
    body = str(params.get("body", ""))
    old = str(params.get("old_name", ""))
    new = str(params.get("new_name", ""))
    if not old or old == new or old not in body:
        return {"body": body, "replacements": 0}
    if not new.isidentifier() or keyword.iskeyword(new):
        raise ValueError(f"rename_symbol_body: `{new}` is not a valid Python identifier")

    line_starts = [0]
    for line in body.splitlines(keepends=True):
        line_starts.append(line_starts[-1] + len(line))

    def offset(pos) -> int:
        row, col = pos
        return line_starts[row - 1] + col

    edits = []
    prev = None  # previous significant token
    paren_stack = []  # "(" entries remember whether they opened a call's argument list
    try:
        tokens = list(tokenize.generate_tokens(io.StringIO(body).readline))
    except (tokenize.TokenError, SyntaxError) as e:
        raise ValueError(f"rename_symbol_body: cannot tokenize body: {e}") from e
    significant = [t for t in tokens if t.type not in (tokenize.NL, tokenize.NEWLINE, tokenize.COMMENT,
                                                       tokenize.INDENT, tokenize.DEDENT, tokenize.ENDMARKER)]
    for i, tok in enumerate(significant):
        if tok.type == tokenize.OP:
            if tok.string in "([{":
                is_call = tok.string == "(" and prev is not None and (
                    prev.type == tokenize.NAME and not keyword.iskeyword(prev.string)
                    or prev.string in (")", "]")
                )
                paren_stack.append(is_call)
            elif tok.string in ")]}" and paren_stack:
                paren_stack.pop()
        elif tok.type == tokenize.NAME and tok.string == old:
            nxt = significant[i + 1] if i + 1 < len(significant) else None
            after_dot = prev is not None and prev.type == tokenize.OP and prev.string == "."
            in_call_args = bool(paren_stack) and paren_stack[-1]
            is_kwarg = (
                in_call_args
                and nxt is not None
                and nxt.type == tokenize.OP
                and nxt.string == "="
                and prev is not None
                and prev.type == tokenize.OP
                and prev.string in ("(", ",")
            )
            if not after_dot and not is_kwarg:
                edits.append((offset(tok.start), offset(tok.end)))
        prev = tok
    out = body
    for start, end in sorted(edits, reverse=True):
        out = out[:start] + new + out[end:]
    return {"body": out, "replacements": len(edits)}


def handle_request(req: dict) -> dict:
    rid = req.get("id", 0)
    method = req.get("method")
    params = req.get("params") or {}
    try:
        if method == "import_repo":
            result = import_repo(str(params.get("repo_root", "")), params.get("files"))
        elif method == "import_files":
            result = import_files(str(params.get("repo_root", "")), list(params.get("files") or []), params.get("workspace_files"))
        elif method == "project_container":
            result = project_container(params.get("snapshot") or {}, str(params.get("container_id", "")))
        elif method == "validate_scoped":
            diagnostics = validate_scoped(params.get("snapshot") or {}, list(params.get("to_check") or []))
            result = {
                "diagnostics": diagnostics,
                "engine": "python-ast",
                "soundness": "DynamicPartial",
                "external_checkers_available": external_checkers(),
            }
        elif method == "impacted":
            result = {"impacted": impacted(params.get("snapshot") or {}, str(params.get("target", "")))}
        elif method == "compute_derived_writes":
            result = {"derived_writes": compute_derived_writes(params.get("snapshot") or {}, params.get("writes") or {})}
        elif method == "classify_compat":
            result = {"compat": classify_compat(params.get("old") or {}, params.get("new") or {})}
        elif method == "parse_symbol":
            result = parse_symbol(params)
        elif method == "extract_contract":
            result = extract_contract(params)
        elif method == "resolve_and_extract":
            result = resolve_and_extract(params)
        elif method == "analyze_symbol":
            result = analyze_symbol(params)
        elif method == "rename_symbol_body":
            result = rename_symbol_body(params)
        else:
            return {"id": rid, "ok": False, "error": f"unknown method: {method}"}
        return {"id": rid, "ok": True, "result": result}
    except Exception:  # noqa: BLE001 - every failure becomes an ok:false response
        tb = traceback.format_exc()
        if method in ("impacted", "classify_compat", "compute_derived_writes"):
            log(f"{method} failed (the SACE core will treat this as an empty result):\n{tb}")
        return {"id": rid, "ok": False, "error": tb}


def main() -> None:
    sys.setrecursionlimit(max(sys.getrecursionlimit(), 20000))
    out = sys.stdout.buffer
    for raw in sys.stdin.buffer:
        line = raw.decode("utf-8", errors="replace").strip()
        if not line:
            continue
        try:
            req = json.loads(line)
            resp = handle_request(req)
        except Exception as e:  # noqa: BLE001
            resp = {"id": 0, "ok": False, "error": f"invalid request: {e}"}
        try:
            payload = json.dumps(resp, ensure_ascii=False)
        except (TypeError, ValueError) as e:
            payload = json.dumps({"id": resp.get("id", 0), "ok": False, "error": f"unserializable result: {e}"})
        out.write(payload.encode("utf-8") + b"\n")
        out.flush()


def clean_doc(doc) -> str:
    """Docstring text for ``SymbolVersion.doc``. Lines carrying a contract directive are dropped:
    directives must live in the body (``cross_lang`` rejects them in ``doc``), which keeps them."""
    if not doc:
        return ""
    return "\n".join(line for line in doc.split("\n") if "@sace-contract" not in line).strip()


def docstring_of(stmt) -> str:
    """Cleaned docstring of a top-level function / class statement, else ``""``."""
    if isinstance(stmt, DEF_TYPES):
        return clean_doc(ast.get_docstring(stmt))
    return ""


def path_slug(rel_path: str) -> str:
    """The Rust importer's ``sanitize`` of a repo path without ``.py``: every run of characters
    outside ``[A-Za-z0-9_]`` becomes one ``_``, then leading / trailing ``_`` are trimmed."""
    stem = rel_path[:-3] if rel_path.endswith(".py") else rel_path
    out: list[str] = []
    for c in stem:
        if (c.isascii() and c.isalnum()) or c == "_":
            out.append(c)
        elif not out or out[-1] != "_":
            out.append("_")
    return "".join(out).strip("_") or "x"


def name_slug(display_name: str) -> str:
    """Symbol-id slug of a display name: identifiers stay as they are (``_private``, ``__all__``
    keep their underscores), any other character (``f#1``) becomes ``_``."""
    return re.sub(r"[^A-Za-z0-9_]", "_", display_name) or "x"


def unique_symbol_id(taken: set, candidate: str, salt: str) -> str:
    """Readable ``sym_<path>__<name>`` id, or (on a collision across files) the Rust importer's
    deterministic ``<candidate>_<sha256(salt#n)[:8]>`` suffix."""
    if candidate not in taken:
        taken.add(candidate)
        return candidate
    n = 0
    while True:
        alt = f"{candidate}_{sha256_hex(f'{salt}#{n}')[:8]}"
        if alt not in taken:
            taken.add(alt)
            return alt
        n += 1


if __name__ == "__main__":
    main()
