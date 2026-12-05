import { test } from "node:test";
import assert from "node:assert/strict";
import * as fs from "node:fs";
import * as path from "node:path";
import { fileURLToPath } from "node:url";

import {
  QUINT_SYMBOL_KINDS,
  extractQuintFile,
  namespaceFor,
  parseSymbol,
  reconstructQuintFile,
  reindentBody,
  type QuintFileExtraction,
  type QuintSymbol,
} from "../extract.js";

/** `models/` of the SACE repo: `SACE_MODELS_DIR`, else the first ancestor (of this file, then of cwd) holding `models/commit.qnt`. */
function modelsDir(): string {
  const env = process.env["SACE_MODELS_DIR"];
  if (env) return env;
  for (const start of [path.dirname(fileURLToPath(import.meta.url)), process.cwd()]) {
    let dir = start;
    for (;;) {
      if (fs.existsSync(path.join(dir, "models", "commit.qnt"))) return path.join(dir, "models");
      const up = path.dirname(dir);
      if (up === dir) break;
      dir = up;
    }
  }
  throw new Error("models/ not found; set SACE_MODELS_DIR");
}

const MODELS = modelsDir();
const MODEL_FILES = fs
  .readdirSync(MODELS)
  .filter((f) => f.endsWith(".qnt"))
  .sort();

const extracted = new Map<string, { text: string; x: QuintFileExtraction }>();
function model(file: string): { text: string; x: QuintFileExtraction } {
  let e = extracted.get(file);
  if (!e) {
    const text = fs.readFileSync(path.join(MODELS, file), "utf8");
    e = { text, x: extractQuintFile(`models/${file}`, text) };
    extracted.set(file, e);
  }
  return e;
}
const sym = (x: QuintFileExtraction, key: string): QuintSymbol => {
  const s = x.symbols.find((v) => v.key === key);
  assert.ok(s, `missing ${key}; have ${x.symbols.map((v) => v.key).join(", ")}`);
  return s;
};
const stripSuffix = (d: string): string => d.replace(/ #\d+$/, "");

/** The 18 models of the initial release (more may be added; every `models/*.qnt` is tested). */
const ORIGINAL_MODELS = [
  "authoring.qnt", "commit.qnt", "delta.qnt", "delta_and_readpool.qnt", "extract.qnt",
  "fidelity_and_fast_slice.qnt", "gc.qnt", "memory.qnt", "merge.qnt", "network_tx_server.qnt",
  "polyglot.qnt", "rust_scale_and_safety.qnt", "rust_validator.qnt", "scale_and_discovery.qnt",
  "slice.qnt", "sync.qnt", "warnings.qnt", "workspace_dag.qnt",
];

test("all 18 original models are present", () => {
  for (const f of ORIGINAL_MODELS) assert.ok(MODEL_FILES.includes(f), `missing models/${f}`);
});

for (const file of MODEL_FILES) {
  test(`models/${file}: lossless, diagnostic-free, re-parseable extraction`, () => {
    const { text, x } = model(file);
    assert.equal(x.container_kind, "quint_file");
    assert.equal(x.language, "quint");
    assert.deepEqual(x.diagnostics, [], `diagnostics in ${file}`);
    assert.equal(reconstructQuintFile(x), text, "pieces must join back to the exact file");
    assert.ok(!x.pieces.some((p) => p.kind === "junk"), "no junk pieces");
    for (const p of x.pieces) {
      if (p.kind === "gap") assert.match(p.text, /^\s*$/, `gap must be whitespace: ${JSON.stringify(p.text)}`);
    }

    const lines = text.split("\n");
    // Modules: every `module` line at column 0.
    const moduleLines = lines.filter((l) => /^module\s+\w+\s*\{/.test(l)).length;
    assert.equal(x.modules.length, moduleLines);

    // Members: every declaration keyword at the 2-space member indent, plus one-liner module
    // members (`module m { import ... }`).
    const memberRe = /^ {2}(pure\s+val|pure\s+def|val|def|action|temporal|run|const|var|assume|type|import|export)\b/;
    const expectedMembers =
      lines.filter((l) => memberRe.test(l)).length +
      lines.filter((l) => /^module\s+\w+\s*\{\s*(import|export)\b/.test(l)).length;
    const members = x.symbols.filter((s) => s.parent_key !== null);
    assert.equal(members.length, expectedMembers, "member count");

    const keys = new Set<string>();
    x.symbols.forEach((s, k) => {
      assert.ok(!keys.has(s.key), `duplicate key ${s.key}`);
      keys.add(s.key);
      assert.equal(s.order_rank, k + 1, "order_rank is 1-based file order");
      assert.ok(QUINT_SYMBOL_KINDS.includes(s.kind));
      assert.equal(s.key, `${s.namespace}/${s.display_name}`);
      assert.equal(s.namespace, namespaceFor(s.module, s.kind));
      assert.equal(s.visibility, "public");

      // source_line points at the declaration keyword.
      const kwLine = lines[s.source_line - 1]!;
      const kw = s.kind === "pure_val" || s.kind === "pure_def" ? "pure" : s.kind === "instance" ? "import" : s.kind;
      assert.equal(text.slice(s.start, s.start + kw.length), kw, `${s.key} start`);
      assert.ok(kwLine.includes(kw), `${s.key}: line ${s.source_line} lacks \`${kw}\`: ${kwLine}`);
      assert.ok(s.body_line <= s.source_line && s.source_line <= s.end_line);

      if (s.parent_key !== null) {
        // Bodies reproduce the exact source text.
        assert.equal(reindentBody(s.body, s.indent), text.slice(s.owned_start, s.end), `${s.key} body`);
        assert.equal(s.body.split("\n").length, s.end_line - s.body_line + 1);
        assert.match(s.gap_before, /^\s*$/);
        const parent = sym(x, s.parent_key);
        assert.equal(parent.kind, "module");
        assert.equal(s.module, parent.name);
        assert.equal(s.qualified_name, `${parent.name}::${s.name}`);
      } else {
        const info = x.modules.find((m) => m.key === s.key)!;
        assert.equal(s.body, info.open_text + info.close_text);
        assert.ok(s.body.trimEnd().endsWith("}"), `${s.key} body owns the closing brace`);
      }

      // Every body re-parses into the same symbol.
      const parsed = parseSymbol(s.body, { module: s.module });
      assert.ok(parsed.ok, `${s.key}: ${JSON.stringify(parsed.syntax_error)}\n${s.body}`);
      assert.equal(parsed.kind, s.kind);
      assert.equal(parsed.namespace, s.namespace);
      assert.equal(parsed.display_name, stripSuffix(s.display_name));
      assert.equal(parsed.doc, s.doc);
      assert.equal(parsed.signature, s.signature);
    });

    // Module members are listed in order, and the module_open/member/close pieces nest.
    for (const m of x.modules) {
      const ms = x.symbols.filter((s) => s.parent_key === m.key).map((s) => s.key);
      assert.deepEqual(m.members, ms);
    }
  });
}

test("commit.qnt: module docs, namespaces, kinds, trailing comments and instances", () => {
  const { x } = model("commit.qnt");
  assert.equal(x.preamble, "// -*- mode: Bluespec; -*-\n\n");
  const commit = sym(x, "module/commit");
  assert.equal(commit.source_line, 16);
  assert.equal(commit.body_line, 3);
  assert.match(commit.doc, /^SACE Model 1 \(v2\): Language-Agnostic Core Commit Protocol/);
  assert.ok(commit.body.startsWith("/// SACE Model 1"));
  assert.ok(commit.body.endsWith("module commit {\n}"));

  const agents = sym(x, "commit::value/AGENTS");
  assert.equal(agents.kind, "const");
  assert.equal(agents.source_line, 20);
  assert.equal(agents.type_annotation, "Set[str]");
  // The section-header comment above it is owned by the first member.
  assert.ok(agents.body.startsWith("// ── Configuration"));
  assert.ok(agents.body.endsWith("const AGENTS: Set[str]"));
  assert.equal(agents.doc, "");

  const sound = sym(x, "commit::value/ADAPTER_SOUND");
  assert.equal(sound.body, "const ADAPTER_SOUND: bool  // true = static sound adapter; false = dynamic/partial adapter");
  assert.equal(sound.blank_lines_before, 0);

  assert.equal(sym(x, "commit::value/SYMS").kind, "pure_val");
  const phase = sym(x, "commit::type/Phase");
  assert.equal(phase.kind, "type");
  assert.equal(phase.signature, "type Phase = Idle | NeedsCheck | Checked");
  const entry = sym(x, "commit::type/Entry");
  assert.equal(entry.source_line, 37);
  assert.ok(entry.end_line > entry.source_line + 10, "multi-line record type");
  const gone = sym(x, "commit::value/gone");
  assert.equal(gone.kind, "pure_def");
  assert.deepEqual(gone.params, ["v: int"]);
  assert.equal(gone.type_annotation, "Entry");
  assert.equal(gone.signature, "pure def gone(v: int): Entry");

  const real = sym(x, "realSound::import/commit.*");
  assert.equal(real.kind, "instance");
  assert.equal(real.parent_key, "module/realSound");
  assert.deepEqual(real.import_target?.args.slice(0, 2), ['AGENTS = Set("A", "B")', "ADAPTER_SOUND = true"]);
  assert.equal(real.import_target?.member, "*");
  // The `// ── Configurations` banner between modules belongs to the next module.
  assert.ok(sym(x, "module/realSound").body.startsWith("// ── Configurations"));

  // One-liner modules.
  const bug = sym(x, "module/bugBlindReorder");
  assert.equal(bug.body, "module bugBlindReorder      { }");
  const bugImport = sym(x, "bugBlindReorder::import/commit.*");
  assert.equal(bugImport.source_line, 664);
  assert.equal(bugImport.indent, "");
  assert.equal(x.modules.length, 20);
  assert.equal(x.trailer, "\n");
});

test("warnings.qnt: temporal properties, multi-line docs and let-free continuation lines", () => {
  const { x } = model("warnings.qnt");
  const t = sym(x, "warnings::value/catchesUp");
  assert.equal(t.kind, "temporal");
  assert.equal(t.source_line, 137);
  assert.equal(t.end_line, 141);
  assert.match(t.doc, /^4\. An agent that keeps making tool calls/);
  assert.equal(t.doc.split("\n").length, 3);
  assert.equal(t.signature, "temporal catchesUp");
  // The section banner after it belongs to the next member, not to catchesUp.
  assert.ok(!t.body.includes("Sanity checks"));
  assert.ok(sym(x, "warnings::value/neverWarns").body.startsWith("// ── Sanity checks"));
});

test("network_tx_server.qnt: nested let bindings stay inside their member", () => {
  const { x } = model("network_tx_server.qnt");
  const nested = x.symbols.filter((s) => s.source_line === 135 || s.source_line === 294 || s.source_line === 331);
  assert.deepEqual(nested, [], "indented `val` inside a body is not a member");
  const owner = x.symbols.find((s) => s.parent_key && s.source_line < 135 && s.end_line >= 136);
  assert.ok(owner, "line 135 belongs to an enclosing member");
  assert.ok(owner.body.includes("val lapsed = x.lapsed or now >= x.lease"));
});

test("instance imports retain their line spans and preambles", () => {
  for (const file of ["delta_and_readpool.qnt", "authoring.qnt", "fidelity_and_fast_slice.qnt"]) {
    const { x } = model(file);
    const insts = x.symbols.filter((s) => s.kind === "instance");
    assert.ok(insts.length >= 4, `${file}: instances`);
    for (const s of insts) {
      assert.ok(s.body.endsWith(").*"));
      if (file === "fidelity_and_fast_slice.qnt" && s.import_target?.module === "delta_validation_core") {
        assert.equal(s.end_line, s.source_line, `${file}: ${s.key} is a single-line import`);
        assert.deepEqual(s.import_target.args, [
          s.module === "delta_validation_real" ? "BUG_TRUST_DIRTY = false" : "BUG_TRUST_DIRTY = true",
        ]);
      } else {
        assert.ok(s.end_line > s.source_line, `${file}: ${s.key} spans lines`);
        assert.ok((s.import_target?.args.length ?? 0) > 1);
      }
    }
    // The long `//` file header (separated from the first module by a blank line) is preamble.
    assert.ok(x.preamble.startsWith("// -*- mode: Bluespec; -*-"), file);
    assert.equal(x.symbols[0]!.owned_start, x.symbols[0]!.start, `${file}: first module owns no header`);
  }
});

test("two modules in one file never collide", () => {
  const src = `module a {
  type T = int
  val x: T = 1
}
module b {
  type T = str
  val x: T = "s"
  import a.*
  import a as A
}
`;
  const x = extractQuintFile("two.qnt", src);
  assert.deepEqual(x.diagnostics, []);
  assert.deepEqual(
    x.symbols.map((s) => s.key),
    [
      "module/a",
      "a::type/T",
      "a::value/x",
      "module/b",
      "b::type/T",
      "b::value/x",
      "b::import/a.*",
      "b::import/a as A",
    ],
  );
  assert.equal(sym(x, "b::import/a as A").name, "A");
  assert.equal(sym(x, "b::import/a.*").name, "a");
  assert.equal(reconstructQuintFile(x), src);
});

test("every construct: assume, var, action, run, temporal, export, from, block comments, `;`", () => {
  const src = `/* header block */

/// The bank.
module bank {
  /// Initial balance.
  const INIT: int
  assume _ = INIT >= 0
  assume positive = INIT > 0
  var balance: int /* trailing block */
  import basics.* from "./basics"
  import Bank(INIT = 3) as B3
  export basics.*
  pure val ZERO = 0; pure def double(x: int): int = x * 2
  def total = balance + ZERO
  action init = balance' = INIT
  action withdraw(n: int): bool = all {
    n <= balance,
    balance' = balance - n,
  }
  temporal alwaysNonNeg = always(balance >= 0)
  run withdrawTest =
    init
      .then(withdraw(1))
  pure def letIn(x: int): int =
    val y = x + 1
    y * 2
  val dup = 1
  val dup = 2

  // tail comment
}

// trailer comment
`;
  const x = extractQuintFile("bank.qnt", src);
  assert.deepEqual(x.diagnostics, []);
  assert.equal(reconstructQuintFile(x), src);
  assert.equal(x.preamble, "/* header block */\n\n");
  assert.equal(x.trailer, "\n\n// trailer comment\n");
  const kinds = x.symbols.map((s) => `${s.kind}:${s.display_name}`);
  assert.deepEqual(kinds, [
    "module:bank",
    "const:INIT",
    "assume:_",
    "assume:positive",
    "var:balance",
    "import:basics.*",
    "instance:Bank as B3",
    "export:basics.*",
    "pure_val:ZERO",
    "pure_def:double",
    "def:total",
    "action:init",
    "action:withdraw",
    "temporal:alwaysNonNeg",
    "run:withdrawTest",
    "pure_def:letIn",
    "val:dup",
    "val:dup #2",
  ]);
  assert.equal(sym(x, "module/bank").doc, "The bank.");
  assert.equal(sym(x, "module/bank").body, "/// The bank.\nmodule bank {\n\n  // tail comment\n}");
  assert.equal(sym(x, "bank::value/INIT").doc, "Initial balance.");
  assert.equal(sym(x, "bank::value/balance").body, "var balance: int /* trailing block */");
  assert.deepEqual(sym(x, "bank::import/basics.*").import_target, {
    module: "basics",
    member: "*",
    alias: null,
    from: "./basics",
    args: [],
  });
  assert.equal(sym(x, "bank::export/basics.*").kind, "export");
  assert.equal(sym(x, "bank::import/Bank as B3").name, "B3");
  assert.equal(sym(x, "bank::value/ZERO").body, "pure val ZERO = 0;");
  assert.equal(sym(x, "bank::value/double").source_line, 13);
  assert.equal(sym(x, "bank::value/withdraw").body, "action withdraw(n: int): bool = all {\n  n <= balance,\n  balance' = balance - n,\n}");
  assert.equal(sym(x, "bank::value/withdraw").indent, "  ");
  assert.equal(sym(x, "bank::value/letIn").body, "pure def letIn(x: int): int =\n  val y = x + 1\n  y * 2");
  assert.equal(sym(x, "bank::value/dup #2").blank_lines_before, 0);
  for (const s of x.symbols) {
    if (s.parent_key) assert.equal(reindentBody(s.body, s.indent), src.slice(s.owned_start, s.end));
  }
});

test("diagnostics: junk, unterminated modules, malformed declarations — still lossless", () => {
  const src = `garbage here
module m {
  oops
  val = 3
  const C
  pure def f(x) =
  val ok = 1
`;
  const x = extractQuintFile("bad.qnt", src);
  assert.equal(reconstructQuintFile(x), src);
  const msgs = x.diagnostics.map((d) => `${d.line}: ${d.message}`);
  assert.ok(msgs.some((m) => m.startsWith("1: unexpected `garbage`")), msgs.join("\n"));
  assert.ok(msgs.some((m) => m.startsWith("3: expected a declaration, found `oops`")), msgs.join("\n"));
  assert.ok(msgs.some((m) => m.startsWith("4: expected a name after `val`")), msgs.join("\n"));
  assert.ok(msgs.some((m) => m.startsWith("5: expected `:` and a type")), msgs.join("\n"));
  assert.ok(msgs.some((m) => m.includes("expected an expression after `=`")), msgs.join("\n"));
  assert.ok(msgs.some((m) => m.startsWith("2: unterminated module `m`")), msgs.join("\n"));
  assert.ok(x.symbols.some((s) => s.key === "m::value/ok"));
});

test("CRLF files stay lossless and bodies use LF", () => {
  const src = "module m {\r\n  /// d\r\n  val x = and {\r\n    true,\r\n  }\r\n}\r\n";
  const x = extractQuintFile("crlf.qnt", src);
  assert.deepEqual(x.diagnostics, []);
  assert.equal(x.eol, "\r\n");
  assert.equal(reconstructQuintFile(x), src);
  const v = sym(x, "m::value/x");
  assert.equal(v.body, "/// d\nval x = and {\n  true,\n}");
  assert.equal(v.doc, "d");
});

test("parseSymbol: single declarations for create_symbol / write_symbol", () => {
  const p = parseSymbol("/// Withdraw.\naction withdraw(n: int): bool = all {\n  n <= balance,\n  balance' = balance - n,\n}");
  assert.deepEqual(
    { ok: p.ok, kind: p.kind, ns: p.namespace, name: p.display_name, doc: p.doc, sig: p.signature },
    { ok: true, kind: "action", ns: "value", name: "withdraw", doc: "Withdraw.", sig: "action withdraw(n: int): bool" },
  );
  assert.equal(parseSymbol("type T = int", { module: "bank" }).namespace, "bank::type");
  assert.equal(parseSymbol("pure val Z = 0").kind, "pure_val");
  assert.equal(parseSymbol("pure def f(x: int): int = x").kind, "pure_def");
  assert.equal(parseSymbol("temporal p = always(true)").kind, "temporal");
  assert.equal(parseSymbol("run r = init.then(step)").kind, "run");
  assert.equal(parseSymbol("var v: int").kind, "var");
  assert.equal(parseSymbol("const C: int").kind, "const");
  assert.equal(parseSymbol("assume _ = C > 0").kind, "assume");
  assert.equal(parseSymbol("import M.*").kind, "import");
  assert.equal(parseSymbol("export M.*").kind, "export");
  const inst = parseSymbol('import M(N = 1).* from "./m"', { module: "x" });
  assert.equal(inst.kind, "instance");
  assert.equal(inst.namespace, "x::import");
  assert.equal(inst.display_name, "M.*");
  const mod = parseSymbol("/// Doc.\nmodule bank {\n  val x = 1\n  val y = 2\n}");
  assert.equal(mod.ok, true);
  assert.equal(mod.kind, "module");
  assert.equal(mod.namespace, "module");
  assert.equal(mod.doc, "Doc.");
  assert.equal(mod.module_members, 2);
});

test("parseSymbol: rejects zero, several, malformed and trailing-comment bodies", () => {
  const bad: [string, number, RegExp][] = [
    ["", 1, /found none/],
    ["// only a comment", 1, /found none/],
    ["val a = 1\nval b = 2", 1, /exactly one Quint declaration, found 2/],
    ["module a {}\nmodule b {}", 1, /found 2 modules/],
    ["val x = (1", 1, /unbalanced `\(`/],
    ["val x = 1 }", 1, /unbalanced `}`/],
    ["const C", 1, /expected `:` and a type/],
    ["pure def f(x) =", 1, /expected an expression after `=`/],
    ["val x = 1\n// after", 2, /comment after the declaration/],
    ['val s = "open', 1, /unterminated string/],
    ["oops", 1, /expected a declaration/],
    ["module m {}\n// after", 2, /after the module/],
  ];
  for (const [body, line, re] of bad) {
    const r = parseSymbol(body);
    assert.equal(r.ok, false, `accepted: ${JSON.stringify(body)}`);
    assert.match(r.syntax_error!.message, re, JSON.stringify(body));
    assert.equal(r.syntax_error!.line, line, `${JSON.stringify(body)}: ${r.syntax_error!.message}`);
  }
});
