"""Unit tests for the Python adapter's `rename_symbol_body` and gitignore-aware file listing.

Run: `python3 -m unittest adapters/py/test_sace_adapter_py.py`
"""
import ast
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


sys.path.insert(0, str(Path(__file__).resolve().parent))


import sace_adapter_py as adapter


class RenameSymbolBodyTest(unittest.TestCase):
    def rename(self, body: str, old: str = "calc", new: str = "compute") -> dict:
        return adapter.rename_symbol_body({"body": body, "old_name": old, "new_name": new})

    def test_renames_only_name_tokens(self):
        body = (
            "def total(items):\n"
            '    """calc in a docstring"""\n'
            "    # calc in a comment\n"
            "    return calc(items) + obj.calc + calc_extra + fn(calc=1) + len('calc')\n"
        )
        r = self.rename(body)
        self.assertEqual(r["replacements"], 1)
        self.assertEqual(
            r["body"],
            "def total(items):\n"
            '    """calc in a docstring"""\n'
            "    # calc in a comment\n"
            "    return compute(items) + obj.calc + calc_extra + fn(calc=1) + len('calc')\n",
        )

    def test_definition_and_import_lines(self):
        self.assertEqual(self.rename("def calc(x):\n    return calc(x - 1)\n")["body"],
                         "def compute(x):\n    return compute(x - 1)\n")
        self.assertEqual(self.rename("from .money import calc, Money\n")["body"],
                         "from .money import compute, Money\n")

    @unittest.skipUnless(sys.version_info >= (3, 12), "f-string interiors are tokenized on 3.12+")
    def test_fstring_replacement_fields(self):
        self.assertEqual(self.rename('x = f"calc={calc(1)}"\n')["body"], 'x = f"calc={compute(1)}"\n')

    def test_rejects_invalid_names(self):
        with self.assertRaises(ValueError):
            self.rename("calc()\n", new="class")
        self.assertEqual(self.rename("other()\n"), {"body": "other()\n", "replacements": 0})


class BoundaryLinesTest(unittest.TestCase):
    """`provides` / `consumes` keys appended to contract surfaces for `sace_engine::bridges`."""

    def test_fastapi_flask_and_django_routes(self):
        body = (
            "@router.get('/api/orders/{order_id}')\n"
            "@app.route('/legacy/<int:id>', methods=['GET', 'POST'])\n"
            "async def show(order_id: int):\n"
            "    return await db.fetch(order_id)\n"
        )
        self.assertEqual(adapter.boundary_lines(body), [
            "provides http:GET:/api/orders/{order_id}",
            "provides http:GET:/legacy/{p}",
            "provides http:POST:/legacy/{p}",
        ])
        urls = "urlpatterns = [\n    path('orders/<int:pk>/', views.detail),\n    re_path(r'^health$', views.health),\n]\n"
        self.assertEqual(adapter.boundary_lines(urls), [
            "provides http:*:/health",
            "provides http:*:/orders/{p}/",
        ])
        # A test client call is not a route.
        self.assertEqual(adapter.boundary_lines("def t(client):\n    client.get('/api/orders')\n"), [])

    def test_env_reads_and_sql_literals(self):
        body = (
            "def charge(amount):\n"
            '    """Select the card from the wallet."""\n'
            "    key = os.environ['STRIPE_KEY']\n"
            "    region = os.getenv('REGION', 'eu') or environ.get('FALLBACK')\n"
            "    name = 'TABLE'  # not SQL\n"
            '    db.execute(f"SELECT id FROM orders o JOIN customers c ON c.id = o.cid WHERE o.id = {amount}")\n'
            '    db.execute("""\n        INSERT INTO audit_log (k) VALUES (%s)\n    """, [key])\n'
            "    os.environ.get(name)\n"
        )
        self.assertEqual(adapter.boundary_lines(body), [
            "consumes env:FALLBACK",
            "consumes env:REGION",
            "consumes env:STRIPE_KEY",
            "consumes sql:table:audit_log",
            "consumes sql:table:customers",
            "consumes sql:table:orders",
        ])
        self.assertEqual(adapter.sql_table_keys("select * from a, b x where x.id = 1"), {"sql:table:a", "sql:table:b"})
        self.assertEqual(adapter.sql_table_keys("Updated from the server"), set())
        self.assertEqual(adapter.sql_table_keys("SELECT * FROM (SELECT 1) t"), set())

    def test_contract_carries_lines_and_stays_compatible(self):
        body = "def charge():\n    return os.environ['STRIPE_KEY']\n"
        surface = adapter.contract_surface(body, "function", "charge")
        self.assertEqual(surface, "def charge(): ...\nconsumes env:STRIPE_KEY")
        self.assertEqual(adapter.strip_boundary_lines(surface), "def charge(): ...")
        old = adapter.make_contract("def charge(): ...")
        new = adapter.make_contract(surface)
        self.assertNotEqual(adapter.classify_compat(old, new), "Breaking")
        self.assertEqual(adapter.boundary_lines("def broken(:\n"), [])
        # Imports keep their verbatim face.
        self.assertEqual(adapter.contract_surface("import os\n", "import", ""), "import os")


@unittest.skipUnless(shutil.which("git"), "git not installed")
class GitignoreTest(unittest.TestCase):
    def test_collect_respects_gitignore_and_env_switch(self):
        root = Path(tempfile.mkdtemp(prefix="sace-py-gitignore-"))
        try:
            for rel, text in {
                ".gitignore": "generated/\n",
                "pkg/__init__.py": "",
                "pkg/app.py": "X = 1\n",
                "generated/big.py": "Y = 1\n",
                "cdk.out/asset.py": "Z = 1\n",
            }.items():
                p = root / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text(text, encoding="utf-8")
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            rels = lambda: [p.relative_to(root).as_posix() for p in adapter.collect_py_files(root)]  # noqa: E731
            self.assertEqual(rels(), ["cdk.out/asset.py", "pkg/__init__.py", "pkg/app.py"])
            os.environ["SACE_RESPECT_GITIGNORE"] = "0"
            try:
                self.assertEqual(rels(), ["cdk.out/asset.py", "generated/big.py", "pkg/__init__.py", "pkg/app.py"])
            finally:
                del os.environ["SACE_RESPECT_GITIGNORE"]
        finally:
            shutil.rmtree(root, ignore_errors=True)


class ImportOrderDocAndIdTest(unittest.TestCase):
    """Order-preserving projection (no import hoisting above ``sys.path``), docstrings in ``doc``,
    readable deterministic symbol ids."""

    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="sace-py-order-"))
        self.addCleanup(shutil.rmtree, self.root, True)
        # Built from parts so SACE's contract scanner never treats this test file as a binding.
        self.directive = " ".join(("@sace-contract", "Quote", "consumer"))
        files = {
            "pkg/__init__.py": "",
            "pkg/helpers.py": (
                '"""Helpers module docstring."""\n\n\n'
                "def helper(x):\n"
                '    """Double ``x``.\n\n    Second paragraph.\n    """\n'
                "    return 2 * x\n\n\n"
                "class Box:\n"
                '    """A box."""\n\n'
                "    def __init__(self, v):\n"
                "        self.v = v\n\n\n"
                "class Quote:\n"
                f'    """Quote.\n\n    {self.directive}\n    """\n\n'
                "    total: int = 0\n\n\n"
                "def f():\n    return 1\n\n\n"
                "def f():  # noqa: F811\n    return 2\n"
            ),
            # Worth's `test_frame_budget.py` shape: the intra-repo import only works AFTER sys.path.
            "tests/test_frame.py": (
                "import os\n"
                "import sys\n\n"
                "sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), '..'))\n\n"
                "from pkg.helpers import helper\n"
                "import pkg.helpers as hmod\n\n\n"
                "def check():\n"
                "    return helper(2) + hmod.helper(1)\n\n\n"
                "print(check())\n"
            ),
            "pkg/a_b.py": "def g():\n    return 1\n",
            "pkg/a/b.py": "def g():\n    return 2\n",
        }
        for rel, text in files.items():
            p = self.root / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(text, encoding="utf-8")
        self.snap = adapter.import_repo(str(self.root))

    def by_name(self, path: str) -> dict:
        ctr = next(c for c in self.snap["containers"].values() if c["path_meta"] == path)
        members = [self.snap["symbols"][s] for s in ctr["members"]]
        return {sv["display_name"]: sv for sv in members}

    def ctr(self, path: str) -> dict:
        return next(c for c in self.snap["containers"].values() if c["path_meta"] == path)

    def test_imports_after_sys_path_stay_in_place(self):
        ctr = self.ctr("tests/test_frame.py")
        self.assertEqual(ctr["external_imports"], ["import os", "import sys"])
        members = sorted((self.snap["symbols"][s] for s in ctr["members"]), key=lambda s: s["order_rank"])
        self.assertEqual(
            [(m["kind"], m["body"].split("\n")[0][:30]) for m in members],
            [
                ("statement", "sys.path.insert(0, os.path.joi"),
                ("import", "from pkg.helpers import helper"),
                ("import", "import pkg.helpers as hmod"),
                ("function", "def check():"),
                ("statement", "print(check())"),
            ],
        )
        proj = adapter.project_container(self.snap, ctr["container_id"])["files"]["tests/test_frame.py"]
        self.assertLess(proj.index("sys.path.insert"), proj.index("from pkg.helpers import helper"))
        self.assertEqual(proj.count("from pkg.helpers import helper"), 1, proj)
        self.assertEqual(proj.count("import pkg.helpers as hmod"), 1, proj)

        # The projected tree really runs: the import resolves only because sys.path came first.
        out = Path(tempfile.mkdtemp(prefix="sace-py-order-out-"))
        self.addCleanup(shutil.rmtree, out, True)
        for c in self.snap["containers"].values():
            for rel, text in adapter.project_container(self.snap, c["container_id"])["files"].items():
                (out / rel).parent.mkdir(parents=True, exist_ok=True)
                (out / rel).write_text(text, encoding="utf-8")
        run = subprocess.run([sys.executable, "-I", str(out / "tests/test_frame.py")], capture_output=True, text=True)
        self.assertEqual((run.returncode, run.stdout.strip()), (0, "6"), run.stderr)

        # Edges: users of in-place import names point at the real target AND at the import member.
        names = self.by_name("tests/test_frame.py")
        helper = self.by_name("pkg/helpers.py")["helper"]["symbol_id"]
        check_refs = {(e["to"], e["kind"]) for e in names["check"]["refs"]}
        self.assertIn((helper, "Calls"), check_refs)
        self.assertIn((names["__import_2"]["symbol_id"], "References"), check_refs)
        self.assertIn((names["__import_3"]["symbol_id"], "References"), check_refs)
        self.assertEqual(names["__import_2"]["refs"], [{"to": helper, "kind": "References"}])
        self.assertIn(names["__import_2"]["symbol_id"], adapter.impacted(self.snap, helper))
        self.assertIn(names["check"]["symbol_id"], adapter.impacted(self.snap, names["__import_2"]["symbol_id"]))
        self.assertEqual(adapter.validate_scoped(self.snap, [m["symbol_id"] for m in names.values()]), [])

        # Re-importing the projected tree is a fixpoint (kinds, bodies, order, docs, ids).
        again = adapter.import_repo(str(out))
        key = lambda snap: sorted(  # noqa: E731
            (sv["symbol_id"], sv["kind"], sv["body"], sv["doc"], sv["order_rank"]) for sv in snap["symbols"].values()
        )
        self.assertEqual(key(again), key(self.snap))

    def test_docstrings_fill_doc(self):
        names = self.by_name("pkg/helpers.py")
        self.assertEqual(names["helper"]["doc"], "Double ``x``.\n\nSecond paragraph.")
        self.assertEqual(names["Box"]["doc"], "A box.")
        self.assertEqual(names["Quote"]["doc"], "Quote.", "a contract directive never reaches `doc`")
        self.assertIn(self.directive, names["Quote"]["body"], "the directive stays in the body")
        self.assertEqual(names["f"]["doc"], "")
        # The module docstring stays in the header (containers have no `doc` field).
        self.assertEqual(self.ctr("pkg/helpers.py")["external_imports"], ['"""Helpers module docstring."""'])
        parsed = adapter.parse_symbol({"body": names["helper"]["body"]})
        self.assertEqual((parsed["kind"], parsed["doc"]), ("function", names["helper"]["doc"]))
        self.assertEqual(adapter.parse_symbol({"body": "from pkg.helpers import helper\n"})["kind"], "import")
        # A doc is part of `version_hash`, exactly like the Rust model computes it.
        sv = dict(names["helper"])
        self.assertEqual(adapter.finalize_symbol(dict(sv))["version_hash"], sv["version_hash"])

    def test_analyze_symbol_resyncs_doc(self):
        # Parity: re-analysing every unchanged imported body reproduces its imported `doc`.
        for sid, sv in self.snap["symbols"].items():
            if sv.get("alive"):
                got = adapter.analyze_symbol({"snapshot": self.snap, "symbol_id": sid})
                self.assertEqual(got.get("doc"), sv["doc"], sid)

        def analyze(body: str) -> dict:
            snap = dict(self.snap)
            snap["symbols"] = dict(snap["symbols"])
            sv = dict(self.by_name("pkg/helpers.py")["helper"], body=body)
            snap["symbols"][sv["symbol_id"]] = sv
            return adapter.analyze_symbol({"snapshot": snap, "symbol_id": sv["symbol_id"]})

        # Editing the docstring via `write_symbol` changes `doc` (and not the contract).
        base = analyze(self.by_name("pkg/helpers.py")["helper"]["body"])
        edited = analyze('def helper(x):\n    """Triple-checks zebrafish ``x``."""\n    return 2 * x')
        self.assertEqual(edited["doc"], "Triple-checks zebrafish ``x``.")
        self.assertEqual(edited["contract"], base["contract"])
        # Removing the docstring clears it (an empty string, never "keep the stale doc").
        self.assertEqual(analyze("def helper(x):\n    return 2 * x")["doc"], "")
        # A directive in a docstring never reaches `doc` (same rule as import).
        directive_body = f'def helper(x):\n    """Doubles.\n\n    {self.directive}\n    """\n    return 2 * x'
        self.assertEqual(analyze(directive_body)["doc"], "Doubles.")
        # `create_symbol`'s `parse_symbol` reports the same doc.
        self.assertEqual(adapter.parse_symbol({"body": directive_body})["doc"], "Doubles.")

    def test_readable_deterministic_symbol_ids(self):
        names = self.by_name("pkg/helpers.py")
        self.assertEqual(names["helper"]["symbol_id"], "sym_py_pkg_helpers__helper")
        self.assertEqual(names["Box"]["symbol_id"], "sym_py_pkg_helpers__Box")
        self.assertEqual(names["f"]["symbol_id"], "sym_py_pkg_helpers__f")
        self.assertEqual(names["f#1"]["symbol_id"], "sym_py_pkg_helpers__f_1")
        self.assertEqual(self.by_name("tests/test_frame.py")["__stmt_1"]["symbol_id"], "sym_py_tests_test_frame____stmt_1")
        # `pkg/a/b.py` and `pkg/a_b.py` share the slug `pkg_a_b`: one keeps it, the other gets a
        # deterministic suffix.
        ids = sorted([self.by_name("pkg/a/b.py")["g"]["symbol_id"], self.by_name("pkg/a_b.py")["g"]["symbol_id"]])
        self.assertEqual(ids[0], "sym_py_pkg_a_b__g")
        self.assertRegex(ids[1], r"^sym_py_pkg_a_b__g_[0-9a-f]{8}$")
        again = adapter.import_repo(str(self.root))
        self.assertEqual(sorted(again["symbols"]), sorted(self.snap["symbols"]))
        self.assertEqual(again["snapshot_id"], self.snap["snapshot_id"])


class ProjectionLayoutTest(unittest.TestCase):
    """Issue #283: EOF blank lines, docstring / `# noqa` header pinning, PEP 8 import groups and
    spacing in the stdio sidecar's projection."""

    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="sace-py-layout-"))
        self.addCleanup(shutil.rmtree, self.root, True)
        files = {
            "pkg/__init__.py": "",
            "pkg/graph.py": "def build(x):\n    return x\n",
            "scripts/module_graph.py": (
                "#!/usr/bin/env python3\n"
                "# -*- coding: utf-8 -*-\n"
                '"""Module graph."""\n'
                "from __future__ import annotations\n\n"
                "import sys\n\n"
                "sys.path.insert(0, '.')\n"
                "from pkg.graph import build  # noqa: E402\n\n\n"
                "def run():\n"
                "    return build(sys.argv)\n\n\n"
                "def last():\n"
                "    return 2\n"
            ),
            "pkg/split.py": "import os\nfrom .graph import build\n\n\ndef run():\n    return build(os.sep)\n",
        }
        for rel, text in files.items():
            p = self.root / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(text, encoding="utf-8")
        self.snap = adapter.import_repo(str(self.root))

    def ctr(self, path: str) -> dict:
        return next(c for c in self.snap["containers"].values() if c["path_meta"] == path)

    def project(self, path: str) -> str:
        return adapter.project_container(self.snap, self.ctr(path)["container_id"])["files"][path]

    def members(self, path: str) -> list:
        ctr = self.ctr(path)
        return sorted((self.snap["symbols"][s] for s in ctr["members"]), key=lambda s: s["order_rank"])

    def body_after_banner(self, text: str) -> str:
        lines = text.split("\n")
        banner = next(i for i, line in enumerate(lines) if line.startswith(adapter.GENERATED_MARKER))
        return "\n".join(lines[banner + 1:])

    def assert_diff_check_clean(self, text: str):
        """What `git diff --check` flags in a new file: trailing whitespace, blank lines at EOF."""
        self.assertTrue(text.endswith("\n") and not text.endswith("\n\n"), repr(text[-20:]))
        for n, line in enumerate(text.split("\n"), start=1):
            self.assertEqual(line, line.rstrip(), f"trailing whitespace on line {n}")

    def test_eof_has_exactly_one_newline_even_after_deleting_the_last_symbol(self):
        path = "scripts/module_graph.py"
        self.assert_diff_check_clean(self.project(path))
        last = next(m for m in self.members(path) if m["display_name"] == "last")
        last["alive"] = False
        run = next(m for m in self.members(path) if m["display_name"] == "run")
        run["body"] += "\n\n\n"
        text = self.project(path)
        self.assert_diff_check_clean(text)
        self.assertTrue(text.endswith("    return build(sys.argv)\n"), text)

    def test_docstring_coding_and_noqa_stay_pinned_when_an_import_is_added(self):
        path = "scripts/module_graph.py"
        noqa = next(m for m in self.members(path) if m["kind"] == "import")
        self.assertEqual(noqa["body"], "from pkg.graph import build  # noqa: E402")
        ctr = self.ctr(path)
        self.assertEqual(ctr["external_imports"][:3], [
            "#!/usr/bin/env python3", "# -*- coding: utf-8 -*-", '"""Module graph."""',
        ])
        # An agent's `update_container_imports` appends; a replace may even put imports first.
        ctr["external_imports"] = ["import json"] + ctr["external_imports"] + ["import re"]
        text = self.project(path)
        lines = text.split("\n")
        self.assertEqual(lines[0], "#!/usr/bin/env python3")
        self.assertEqual(lines[1], "# -*- coding: utf-8 -*-")
        tree = ast.parse(text)
        self.assertEqual(ast.get_docstring(tree), "Module graph.", text)
        self.assertIsInstance(tree.body[1], ast.ImportFrom)
        self.assertEqual(tree.body[1].module, "__future__")
        self.assertIn("from pkg.graph import build  # noqa: E402\n", text)
        for line in ("import json\n", "import sys\n", "import re\n"):
            self.assertLess(text.index("from __future__"), text.index(line), text)
            self.assertLess(text.index(line), text.index("sys.path.insert"), text)

    def test_an_authored_docstring_member_precedes_the_imports(self):
        path = "pkg/split.py"
        ctr = self.ctr(path)
        doc = dict(self.members(path)[0], symbol_id="sym_doc", kind="statement", display_name="__stmt_0",
                   body='"""Split helpers."""\n\n', order_rank=0)
        self.snap["symbols"]["sym_doc"] = doc
        ctr["members"] = ["sym_doc"] + ctr["members"]
        tree = ast.parse(self.project(path))
        self.assertEqual(ast.get_docstring(tree), "Split helpers.")

    def test_stdlib_imports_are_grouped_before_third_party_and_local(self):
        path = "pkg/split.py"
        ctr = self.ctr(path)
        # `from .graph import build` is regenerated from edges, after the external imports.
        self.assertEqual(ctr["external_imports"], ["import os"])
        ctr["external_imports"] = ctr["external_imports"] + ["from pkg import graph", "import requests",
                                                           "from pathlib import Path"]
        text = self.body_after_banner(self.project(path))
        self.assertTrue(text.startswith(
            "import os\nfrom pathlib import Path\nimport requests\nfrom pkg import graph\nfrom .graph import build\n"
        ), text)

    def test_new_modules_use_pep8_blank_lines(self):
        path = "pkg/split.py"
        ctr = self.ctr(path)
        run = self.members(path)[0]
        base = dict(run, kind="variable", body="", doc="")
        added = [
            dict(base, symbol_id="sym_a", display_name="A", body="A = 1\n\n\n"),
            dict(base, symbol_id="sym_b", display_name="B", body="B = 2"),
            dict(base, symbol_id="sym_f", display_name="f", kind="function", body="def f():\n    return A\n\n"),
            dict(base, symbol_id="sym_c", display_name="C", kind="class", body="class C:\n    x = 1\n"),
            dict(base, symbol_id="sym_d", display_name="D", body="D = 3\n\n\n\n"),
        ]
        for rank, sv in enumerate(added, start=1):
            sv["order_rank"] = rank
            self.snap["symbols"][sv["symbol_id"]] = sv
        run["alive"] = False
        ctr["members"] = [sv["symbol_id"] for sv in added]
        text = self.project(path)
        self.assertEqual(
            self.body_after_banner(text),
            # `run` (the only user of the regenerated `from .graph import build`) is gone.
            "import os\n\n"
            "A = 1\nB = 2\n\n\n"
            "def f():\n    return A\n\n\n"
            "class C:\n    x = 1\n\n\n"
            "D = 3\n",
        )
        self.assert_diff_check_clean(text)
        ast.parse(text)


if __name__ == "__main__":
    unittest.main()
