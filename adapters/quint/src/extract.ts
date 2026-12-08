/**
 * Quint (`.qnt`) declaration extractor for the SACE Quint adapter (issue #9).
 *
 * One `.qnt` file is one container (`container_kind: "quint_file"`) holding one or more
 * `module <Name> { ... }` blocks. Extraction is a dependency-free lexer plus a structural pass
 * that tracks bracket depth. It never runs the Quint toolchain, so it is fast and deterministic.
 *
 * Partition (lossless by construction):
 *   file == preamble
 *         + for each module: gap + module_open + Σ(gap + member) + module_close
 *         + trailer
 * `pieces` is exactly that sequence and `reconstructQuintFile` joins it back byte for byte.
 *
 * Symbols:
 *   - `module`: body is the module text with its members cut out (`module m {\n}`, or
 *     `module m { }` for a one-liner), so it owns its header, closing `}` and any comments after
 *     its last member. It re-parses as an (empty) module.
 *   - members (`type`, `const`, `assume`, `var`, `pure_val`, `pure_def`, `val`, `def`, `action`,
 *     `temporal`, `run`, `import`, `export`, `instance`): body is the leading comments the member
 *     owns (every comment since the previous member) + the declaration + same-line trailing
 *     comments, dedented by the member's indent (`reindentBody(body, indent)` restores the exact
 *     original text). `parent_key` points at the enclosing module.
 *   - `namespace` is module-qualified (`<module>::value`, `<module>::type`, `<module>::import`,
 *     `<module>::export`; modules use `module`), so equal names in two modules of one file never
 *     collide, and `import M.*` / `export M.*` in one module stay distinct.
 *
 * Member boundaries: a member starts at a declaration keyword at module depth (outside every
 * bracket). `import` / `export` / `const` / `var` / `assume` / `type` / `module` always start
 * one. `val` / `def` / `pure val` / `pure def` / `action` / `temporal` / `run` start one when
 * they follow `;`, or when they are the first token on their line at a column no deeper than
 * the current member's keyword. Deeper ones are brace-less `let`-in bindings of the current
 * member.
 */

import * as crypto from "node:crypto";
import * as fs from "node:fs";
import * as nodePath from "node:path";
import { extractContract } from "./contracts.js";
import { splitQuintSource } from "./project.js";
import type { Container, DepOrderEntry, DependencyEdge, Snapshot, SymbolVersion } from "./protocol.js";
import { extractAllRefs } from "./refs.js";

export const QUINT_LANGUAGE = "quint";
export const QUINT_CONTAINER_KIND = "quint_file";
export const QUINT_FILE_EXTENSION = ".qnt";
/** Namespace of module symbols. */
export const QUINT_MODULE_NAMESPACE = "module";

export type QuintSymbolKind =
  | "module"
  | "type"
  | "const"
  | "assume"
  | "var"
  | "pure_val"
  | "pure_def"
  | "val"
  | "def"
  | "action"
  | "temporal"
  | "run"
  | "import"
  | "export"
  | "instance";

export const QUINT_SYMBOL_KINDS: readonly QuintSymbolKind[] = [
  "module",
  "type",
  "const",
  "assume",
  "var",
  "pure_val",
  "pure_def",
  "val",
  "def",
  "action",
  "temporal",
  "run",
  "import",
  "export",
  "instance",
];

/** Operator-definition kinds (`qualifier name(params): T = expr`). */
export const QUINT_OPDEF_KINDS: readonly QuintSymbolKind[] = [
  "pure_val",
  "pure_def",
  "val",
  "def",
  "action",
  "temporal",
  "run",
];

/** Namespace group of a kind, before module qualification. */
export type QuintNamespaceGroup = "module" | "value" | "type" | "import" | "export";

export function namespaceGroupOf(kind: QuintSymbolKind): QuintNamespaceGroup {
  if (kind === "module") return "module";
  if (kind === "type") return "type";
  if (kind === "import" || kind === "instance") return "import";
  if (kind === "export") return "export";
  return "value";
}

/**
 * Module-qualified namespace of a declaration of `kind` inside module `moduleName`
 * (`bank::value`, `bank::type`, `bank::import` for import / instance, `bank::export`). Module
 * symbols always use `module`.
 */
export function namespaceFor(moduleName: string, kind: QuintSymbolKind): string {
  const group = namespaceGroupOf(kind);
  return group === "module" ? QUINT_MODULE_NAMESPACE : `${moduleName}::${group}`;
}

// ───────────────────────────────── Lexer ─────────────────────────────────

export type QuintTokenKind = "ident" | "number" | "string" | "punct" | "line_comment" | "block_comment";

export interface QuintToken {
  kind: QuintTokenKind;
  text: string;
  /** UTF-16 offset of the first character. */
  start: number;
  /** UTF-16 offset one past the last character. */
  end: number;
}

export interface QuintLexError {
  offset: number;
  message: string;
}

export interface QuintLexResult {
  /** Significant tokens (no comments) in source order. */
  tokens: QuintToken[];
  /** `//` and `/* *\/` comments in source order. */
  comments: QuintToken[];
  errors: QuintLexError[];
}

const PUNCT_MULTI: readonly string[] = ["...", "->", "=>", "==", "!=", "<=", ">=", "::", "&&", "||", "++"];
const IDENT_RE = /[A-Za-z_][A-Za-z0-9_]*/y;
const NUMBER_RE = /0x[0-9a-fA-F_]+|[0-9][0-9_]*/y;

/**
 * Tokenize Quint source. Strings follow the Quint grammar (`"` ... `"`, no escapes, may span
 * lines). Block comments do not nest. Unknown characters become one-character `punct` tokens
 * (the Quint checker reports them).
 */
export function tokenize(text: string): QuintLexResult {
  const tokens: QuintToken[] = [];
  const comments: QuintToken[] = [];
  const errors: QuintLexError[] = [];
  const n = text.length;
  let i = 0;
  while (i < n) {
    const c = text.charCodeAt(i);
    // Whitespace (incl. BOM / form feed / NBSP).
    if (c === 32 || c === 9 || c === 10 || c === 13 || c === 12 || c === 11 || c === 0xfeff || c === 0xa0) {
      i++;
      continue;
    }
    if (c === 47 /* / */ && text.charCodeAt(i + 1) === 47) {
      let e = text.indexOf("\n", i);
      if (e < 0) e = n;
      if (e > i && text.charCodeAt(e - 1) === 13) e--;
      comments.push({ kind: "line_comment", text: text.slice(i, e), start: i, end: e });
      i = e;
      continue;
    }
    if (c === 47 && text.charCodeAt(i + 1) === 42 /* * */) {
      const j = text.indexOf("*/", i + 2);
      const e = j < 0 ? n : j + 2;
      if (j < 0) errors.push({ offset: i, message: "unterminated block comment" });
      comments.push({ kind: "block_comment", text: text.slice(i, e), start: i, end: e });
      i = e;
      continue;
    }
    if (c === 34 /* " */) {
      const j = text.indexOf('"', i + 1);
      const e = j < 0 ? n : j + 1;
      if (j < 0) errors.push({ offset: i, message: "unterminated string literal" });
      tokens.push({ kind: "string", text: text.slice(i, e), start: i, end: e });
      i = e;
      continue;
    }
    IDENT_RE.lastIndex = i;
    let m = IDENT_RE.exec(text);
    if (m) {
      tokens.push({ kind: "ident", text: m[0], start: i, end: i + m[0].length });
      i += m[0].length;
      continue;
    }
    NUMBER_RE.lastIndex = i;
    m = NUMBER_RE.exec(text);
    if (m) {
      tokens.push({ kind: "number", text: m[0], start: i, end: i + m[0].length });
      i += m[0].length;
      continue;
    }
    let p = PUNCT_MULTI.find((op) => text.startsWith(op, i));
    if (!p) {
      const cp = text.codePointAt(i)!;
      p = String.fromCodePoint(cp);
    }
    tokens.push({ kind: "punct", text: p, start: i, end: i + p.length });
    i += p.length;
  }
  return { tokens, comments, errors };
}

class LineMap {
  private readonly starts: number[] = [0];
  constructor(text: string) {
    for (let i = 0; i < text.length; i++) if (text.charCodeAt(i) === 10) this.starts.push(i + 1);
  }
  /** 1-based line of `offset`. */
  line(offset: number): number {
    let lo = 0;
    let hi = this.starts.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (this.starts[mid]! <= offset) lo = mid;
      else hi = mid - 1;
    }
    return lo + 1;
  }
  lineStart(line: number): number {
    return this.starts[line - 1] ?? 0;
  }
}

// ──────────────────────────────── Output ────────────────────────────────

export interface QuintDiagnostic {
  /** 1-based line in the extracted text. */
  line: number;
  message: string;
  /** `key` of the symbol the diagnostic belongs to, when there is one. */
  symbol_key?: string;
}

export interface QuintImportTarget {
  /** Imported / exported module (`M` in `import M(...).* from "f"`). */
  module: string;
  /** `"*"`, a member name, or null (`import M as N`). */
  member: string | null;
  alias: string | null;
  /** Unquoted `from "..."` path, or null. */
  from: string | null;
  /** Normalized instantiation arguments (`N = 1`), empty without `(...)`. */
  args: string[];
}

export interface QuintSymbol {
  /** `${namespace}/${display_name}`, unique within the file. */
  key: string;
  kind: QuintSymbolKind;
  /** Bound name (`withdraw`; the alias / member / module of an import). */
  name: string;
  /** `name`, a readable import form (`M.*`, `M.x`, `M as N`), plus ` #n` for duplicates. */
  display_name: string;
  namespace: string;
  /** Enclosing module (the module's own name for module symbols). */
  module: string;
  /** `module::name` for members, the module name for modules. */
  qualified_name: string;
  /** Key of the enclosing module symbol, null for modules. */
  parent_key: string | null;
  /** Quint has no visibility modifiers: every top-level declaration is importable. */
  visibility: "public";
  /** SACE body (LF line endings, dedented by `indent`); see the module docs. */
  body: string;
  /** Indent stripped from body lines 2..n (`""` when the text was not uniformly indented). */
  indent: string;
  /** Cleaned `///` block directly above the declaration keyword, or "". */
  doc: string;
  /** Comment-free, whitespace-normalized declaration head (text before the top-level `=` of
   *  operator definitions; the whole declaration for type/const/var/assume/import forms). */
  signature: string;
  /** Normalized parameters of an operator definition, null when it has no `(...)`. */
  params: string[] | null;
  /** Normalized type annotation (`: T` of an opdef, the type of a const / var), or null. */
  type_annotation: string | null;
  /** Import / export / instance details. */
  import_target: QuintImportTarget | null;
  /** 1-based line of the declaration keyword (`pure` of `pure def`, `module`, ...). */
  source_line: number;
  /** 1-based line of the first body character (first owned comment, else the keyword). */
  body_line: number;
  /** 1-based last line of the declaration (modules: the closing `}`). */
  end_line: number;
  /** Offset of the declaration keyword. */
  start: number;
  /** Offset of the first owned comment (== `start` without comments). */
  owned_start: number;
  /** Offset one past the declaration (incl. same-line trailing comments; modules: after `}`). */
  end: number;
  /** 1-based rank in file order (module, its members, next module, ...). */
  order_rank: number;
  /** Exact text between the previous piece and this symbol (whitespace; modules: "" for the first). */
  gap_before: string;
  /** Blank lines in `gap_before`. */
  blank_lines_before: number;
}

export interface QuintModuleInfo {
  key: string;
  name: string;
  /** Member keys in source order. */
  members: string[];
  /** Exact text from the module's owned comments through `{` (+ same-line comments). */
  open_text: string;
  /** Exact text from the end of the last member through `}` (+ same-line comments); "" if unterminated. */
  close_text: string;
}

export type QuintPieceKind = "preamble" | "gap" | "module_open" | "member" | "module_close" | "junk" | "trailer";

export interface QuintPiece {
  kind: QuintPieceKind;
  text: string;
  /** Symbol key for `module_open` / `member` / `module_close`. */
  symbol?: string;
}

export interface QuintFileExtraction {
  language: "quint";
  container_kind: "quint_file";
  path: string;
  /** Dominant line ending of the file. */
  eol: "\n" | "\r\n";
  /** Text before the first module that no module owns (file header comments). */
  preamble: string;
  /** Text after the last module. */
  trailer: string;
  modules: QuintModuleInfo[];
  /** Every symbol in file order (`order_rank` 1..n). */
  symbols: QuintSymbol[];
  /** Lossless partition of the file; `pieces.map(p => p.text).join("")` is the input. */
  pieces: QuintPiece[];
  diagnostics: QuintDiagnostic[];
}

export interface QuintExtractOptions {
  /**
   * The first module owns every comment above it (default: only the comment block directly
   * above it; comments separated from it by a blank line stay in `preamble`).
   */
  firstModuleOwnsAllLeadingComments?: boolean;
}

// ─────────────────────────────── Extraction ───────────────────────────────

const HARD_STARTS: ReadonlySet<string> = new Set(["import", "export", "const", "var", "assume", "type", "module"]);
const SOFT_STARTS: ReadonlySet<string> = new Set(["val", "def", "action", "temporal", "run", "pure"]);
const RESERVED: ReadonlySet<string> = new Set([
  "module", "import", "export", "from", "as", "const", "var", "assume", "type", "val", "def", "pure",
  "action", "temporal", "run", "nondet", "if", "else", "and", "or", "iff", "implies", "all", "any", "match",
]);
const OPENERS = "([{";
const CLOSERS = ")]}";

interface RawMember {
  first: number;
  end: number;
  junk: boolean;
}

interface RawModule {
  kw: number;
  open: number;
  close: number;
  members: RawMember[];
}

type RawTop = { type: "module"; m: RawModule } | { type: "junk"; first: number; end: number };

interface DeclShape {
  kind: QuintSymbolKind;
  name: string;
  displayBase: string;
  signature: string;
  params: string[] | null;
  typeAnnotation: string | null;
  importTarget: QuintImportTarget | null;
  errors: { offset: number; message: string }[];
}

/** Extract every module and declaration of one `.qnt` file. */
export function extractQuintFile(path: string, text: string, options: QuintExtractOptions = {}): QuintFileExtraction {
  const lex = tokenize(text);
  const lm = new LineMap(text);
  const sig = lex.tokens;
  const comments = lex.comments;
  const diagnostics: QuintDiagnostic[] = lex.errors.map((e) => ({ line: lm.line(e.offset), message: e.message }));
  const diag = (offset: number, message: string, symbol_key?: string): void => {
    diagnostics.push(symbol_key ? { line: lm.line(offset), message, symbol_key } : { line: lm.line(offset), message });
  };

  const lineOfTok = (t: QuintToken): number => lm.line(t.start);
  const colOf = (t: QuintToken): number => t.start - lm.lineStart(lineOfTok(t));
  const firstOnLine = (idx: number): boolean => idx === 0 || lm.line(Math.max(sig[idx - 1]!.end - 1, 0)) < lineOfTok(sig[idx]!);
  const isWord = (t: QuintToken | undefined, w: string): boolean => !!t && t.kind === "ident" && t.text === w;
  const isPunct = (t: QuintToken | undefined, p: string): boolean => !!t && t.kind === "punct" && t.text === p;

  const startsMember = (j: number, cur: RawMember | null): boolean => {
    const t = sig[j]!;
    if (t.kind !== "ident") return false;
    const prev = sig[j - 1];
    if (isPunct(prev, ".") || isPunct(prev, "::")) return false;
    if (HARD_STARTS.has(t.text)) return true;
    if (!SOFT_STARTS.has(t.text)) return false;
    if (t.text === "pure" && !(isWord(sig[j + 1], "val") || isWord(sig[j + 1], "def"))) return false;
    if (isWord(prev, "pure") && j - 1 >= 0 && cur && cur.first === j - 1) return false;
    if (cur === null || cur.junk) return true;
    if (isPunct(prev, ";")) return true;
    return firstOnLine(j) && colOf(t) <= colOf(sig[cur.first]!);
  };

  // ── Structural pass ──
  const tops: RawTop[] = [];
  let i = 0;
  while (i < sig.length) {
    const t = sig[i]!;
    if (isWord(t, "module") && sig[i + 1]?.kind === "ident" && isPunct(sig[i + 2], "{")) {
      const m: RawModule = { kw: i, open: i + 2, close: -1, members: [] };
      let depth = 0;
      let cur: RawMember | null = null;
      let j = i + 3;
      for (; j < sig.length; j++) {
        const u = sig[j]!;
        if (depth === 0 && isPunct(u, "}")) {
          m.close = j;
          break;
        }
        if (depth === 0 && startsMember(j, cur)) {
          if (cur) {
            cur.end = j;
            m.members.push(cur);
          }
          cur = { first: j, end: -1, junk: false };
        } else if (cur === null) {
          cur = { first: j, end: -1, junk: true };
          diag(u.start, `expected a declaration, found \`${u.text}\``);
        }
        if (u.kind === "punct" && u.text.length === 1) {
          if (OPENERS.includes(u.text)) depth++;
          else if (CLOSERS.includes(u.text)) {
            if (depth > 0) depth--;
            else diag(u.start, `unbalanced \`${u.text}\``);
          }
        }
      }
      if (cur) {
        cur.end = j;
        m.members.push(cur);
      }
      if (m.close < 0) diag(t.start, `unterminated module \`${sig[i + 1]!.text}\`: missing \`}\``);
      tops.push({ type: "module", m });
      i = m.close < 0 ? sig.length : m.close + 1;
      continue;
    }
    // Junk at file level: up to the next `module` at bracket depth 0.
    diag(
      t.start,
      isWord(t, "module") ? "expected `module <Name> {`" : `unexpected \`${t.text}\` outside of a module`,
    );
    let depth = 0;
    let j = i;
    for (; j < sig.length; j++) {
      const u = sig[j]!;
      if (j > i && depth === 0 && isWord(u, "module")) break;
      if (u.kind === "punct" && u.text.length === 1) {
        if (OPENERS.includes(u.text)) depth++;
        else if (CLOSERS.includes(u.text) && depth > 0) depth--;
      }
    }
    tops.push({ type: "junk", first: i, end: j });
    i = j;
  }

  // ── Trivia helpers ──
  const firstCommentAtOrAfter = (offset: number): number => {
    let lo = 0;
    let hi = comments.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (comments[mid]!.start < offset) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  };
  /** Extend `end` over comments that start on the same line (only spaces / tabs before them). */
  const extendTrailing = (end: number): number => {
    let k = firstCommentAtOrAfter(end);
    while (k < comments.length) {
      const c = comments[k]!;
      if (!/^[ \t]*$/.test(text.slice(end, c.start))) break;
      end = c.end;
      k++;
    }
    return end;
  };
  /** Start of the comments in [from, declStart) a declaration owns. */
  const ownedStartOf = (from: number, declStart: number, contiguousOnly: boolean): number => {
    let k = firstCommentAtOrAfter(from);
    const inRange: QuintToken[] = [];
    for (; k < comments.length && comments[k]!.end <= declStart; k++) inRange.push(comments[k]!);
    if (inRange.length === 0) return declStart;
    if (!contiguousOnly) return inRange[0]!.start;
    let s = declStart;
    for (let r = inRange.length - 1; r >= 0; r--) {
      const c = inRange[r]!;
      const between = text.slice(c.end, s);
      if (!/^\s*$/.test(between) || (between.match(/\n/g)?.length ?? 0) > 1) break;
      s = c.start;
    }
    return s;
  };
  const docOf = (ownedStart: number, kwStart: number): string => {
    const lines: string[] = [];
    let s = kwStart;
    let k = firstCommentAtOrAfter(ownedStart);
    const inRange: QuintToken[] = [];
    for (; k < comments.length && comments[k]!.end <= kwStart; k++) inRange.push(comments[k]!);
    for (let r = inRange.length - 1; r >= 0; r--) {
      const c = inRange[r]!;
      const between = text.slice(c.end, s);
      if (c.kind !== "line_comment" || !c.text.startsWith("///") || c.text.startsWith("////")) break;
      if (!/^\s*$/.test(between) || (between.match(/\n/g)?.length ?? 0) > 1) break;
      lines.unshift(c.text.slice(3).replace(/^ /, "").replace(/\s+$/, ""));
      s = c.start;
    }
    return lines.join("\n").trim();
  };
  const indentAt = (offset: number): string => {
    const ls = lm.lineStart(lm.line(offset));
    const before = text.slice(ls, offset);
    return /^[ \t]*$/.test(before) ? before : "";
  };
  const joinTokens = (a: number, b: number): string => {
    let s = "";
    for (let k = a; k < b; k++) {
      if (k > a && sig[k]!.start > sig[k - 1]!.end) s += " ";
      s += sig[k]!.text;
    }
    return s;
  };
  const matching = (k: number, end: number): number => {
    let depth = 0;
    for (let q = k; q < end; q++) {
      const u = sig[q]!;
      if (u.kind !== "punct" || u.text.length !== 1) continue;
      if (OPENERS.includes(u.text)) depth++;
      else if (CLOSERS.includes(u.text)) {
        depth--;
        if (depth === 0) return q;
      }
    }
    return -1;
  };
  const findTopLevel = (a: number, b: number, p: string): number => {
    let depth = 0;
    for (let q = a; q < b; q++) {
      const u = sig[q]!;
      if (u.kind !== "punct") continue;
      if (depth === 0 && u.text === p) return q;
      if (u.text.length === 1) {
        if (OPENERS.includes(u.text)) depth++;
        else if (CLOSERS.includes(u.text) && depth > 0) depth--;
      }
    }
    return -1;
  };
  const splitTopLevel = (a: number, b: number): string[] => {
    const out: string[] = [];
    let s = a;
    let depth = 0;
    for (let q = a; q < b; q++) {
      const u = sig[q]!;
      if (u.kind === "punct" && u.text.length === 1) {
        if (OPENERS.includes(u.text)) depth++;
        else if (CLOSERS.includes(u.text) && depth > 0) depth--;
        else if (u.text === "," && depth === 0) {
          if (q > s) out.push(joinTokens(s, q));
          s = q + 1;
        }
      }
    }
    if (b > s) out.push(joinTokens(s, b));
    return out;
  };
  const readQualId = (k: number, end: number): { text: string; next: number } | null => {
    const t = sig[k];
    if (k >= end || !t || t.kind !== "ident" || RESERVED.has(t.text)) return null;
    let s = t.text;
    let q = k + 1;
    while (q + 1 < end && isPunct(sig[q], "::") && sig[q + 1]!.kind === "ident") {
      s += `::${sig[q + 1]!.text}`;
      q += 2;
    }
    return { text: s, next: q };
  };

  const shapeOf = (a: number, end: number): DeclShape => {
    const errors: { offset: number; message: string }[] = [];
    const t0 = sig[a]!;
    const err = (k: number, message: string): void => {
      errors.push({ offset: (k < end ? sig[k]! : sig[end - 1] ?? t0).start, message });
    };
    const expect = (k: number, what: string): void => {
      const u = sig[k];
      err(k, k < end && u ? `expected ${what}, found \`${u.text}\`` : `expected ${what} after \`${joinTokens(a, end)}\``);
    };
    const shape: DeclShape = {
      kind: "val",
      name: "",
      displayBase: "",
      signature: joinTokens(a, end),
      params: null,
      typeAnnotation: null,
      importTarget: null,
      errors,
    };
    const kw = t0.text;
    if (kw === "import" || kw === "export") {
      let k = a + 1;
      const mod = readQualId(k, end);
      const target: QuintImportTarget = { module: "", member: null, alias: null, from: null, args: [] };
      let hasArgs = false;
      if (!mod) expect(k, "a module name");
      else {
        target.module = mod.text;
        k = mod.next;
        if (k < end && isPunct(sig[k], "(")) {
          const close = matching(k, end);
          hasArgs = true;
          if (close < 0) {
            err(k, "unbalanced `(`");
            k = end;
          } else {
            target.args = splitTopLevel(k + 1, close);
            k = close + 1;
          }
        }
        if (k < end && isPunct(sig[k], ".")) {
          const nx = sig[k + 1];
          if (k + 1 < end && nx && (isPunct(nx, "*") || nx.kind === "ident")) {
            target.member = nx.text;
            k += 2;
          } else {
            expect(k + 1, "`*` or a name after `.`");
            k = end;
          }
        }
        if (k < end && isWord(sig[k], "as")) {
          if (k + 1 < end && sig[k + 1]!.kind === "ident") {
            target.alias = sig[k + 1]!.text;
            k += 2;
          } else {
            expect(k + 1, "a name after `as`");
            k = end;
          }
        }
        if (k < end && isWord(sig[k], "from")) {
          if (k + 1 < end && sig[k + 1]!.kind === "string") {
            target.from = sig[k + 1]!.text.slice(1, -1);
            k += 2;
          } else {
            expect(k + 1, "a string path after `from`");
            k = end;
          }
        }
        if (k < end) err(k, `unexpected \`${sig[k]!.text}\` in \`${kw}\``);
      }
      shape.kind = kw === "export" ? "export" : hasArgs ? "instance" : "import";
      shape.importTarget = target;
      shape.name = target.alias ?? (target.member && target.member !== "*" ? target.member : target.module);
      let display = target.module;
      if (target.member) display += `.${target.member}`;
      if (target.alias) display += ` as ${target.alias}`;
      shape.displayBase = display;
      return shape;
    }
    if (kw === "module") {
      shape.kind = "module";
      const nm = readQualId(a + 1, end);
      shape.name = nm?.text ?? "";
      shape.displayBase = shape.name;
      shape.signature = `module ${shape.name}`;
      err(a, "nested modules are not supported by Quint");
      return shape;
    }
    if (kw === "const" || kw === "var") {
      shape.kind = kw;
      const nm = readQualId(a + 1, end);
      if (!nm) {
        expect(a + 1, `a name after \`${kw}\``);
        return shape;
      }
      shape.name = nm.text;
      shape.displayBase = nm.text;
      if (!isPunct(sig[nm.next], ":") || nm.next >= end) expect(nm.next, "`:` and a type");
      else if (nm.next + 1 >= end) expect(nm.next + 1, "a type after `:`");
      else shape.typeAnnotation = joinTokens(nm.next + 1, end);
      return shape;
    }
    if (kw === "assume") {
      shape.kind = "assume";
      const t1 = sig[a + 1];
      let k = a + 1;
      if (a + 1 < end && t1 && t1.kind === "ident" && (t1.text === "_" || !RESERVED.has(t1.text))) {
        shape.name = t1.text;
        k = a + 2;
      } else expect(a + 1, "a name or `_` after `assume`");
      shape.displayBase = shape.name;
      if (!(k < end && isPunct(sig[k], "="))) expect(k, "`=`");
      else if (k + 1 >= end) expect(k + 1, "an expression after `=`");
      return shape;
    }
    if (kw === "type") {
      shape.kind = "type";
      const nm = readQualId(a + 1, end);
      if (!nm) {
        expect(a + 1, "a name after `type`");
        return shape;
      }
      shape.name = nm.text;
      shape.displayBase = nm.text;
      let k = nm.next;
      if (k < end && isPunct(sig[k], "[")) {
        const close = matching(k, end);
        if (close < 0) {
          err(k, "unbalanced `[`");
          return shape;
        }
        k = close + 1;
      }
      if (k < end) {
        if (!isPunct(sig[k], "=")) err(k, `unexpected \`${sig[k]!.text}\` in \`type ${nm.text}\``);
        else if (k + 1 >= end) expect(k + 1, "a type after `=`");
      }
      return shape;
    }
    // Operator definitions.
    let k = a + 1;
    if (kw === "pure") {
      shape.kind = sig[a + 1]!.text === "val" ? "pure_val" : "pure_def";
      k = a + 2;
    } else {
      shape.kind = kw as QuintSymbolKind;
    }
    const qual = joinTokens(a, k);
    const nm = readQualId(k, end);
    if (!nm) {
      expect(k, `a name after \`${qual}\``);
      return shape;
    }
    shape.name = nm.text;
    shape.displayBase = nm.text;
    k = nm.next;
    if (k < end && isPunct(sig[k], "[")) {
      const close = matching(k, end);
      if (close < 0) {
        err(k, "unbalanced `[`");
        return shape;
      }
      k = close + 1;
    }
    if (k < end && isPunct(sig[k], "(")) {
      const close = matching(k, end);
      if (close < 0) {
        err(k, "unbalanced `(`");
        return shape;
      }
      shape.params = splitTopLevel(k + 1, close);
      k = close + 1;
    }
    const eq = findTopLevel(k, end, "=");
    if (k < end && isPunct(sig[k], ":")) {
      const annEnd = eq < 0 ? end : eq;
      if (annEnd <= k + 1) expect(k + 1, "a type after `:`");
      else shape.typeAnnotation = joinTokens(k + 1, annEnd);
    } else if (k < end && k !== eq) {
      err(k, `unexpected \`${sig[k]!.text}\` in \`${qual} ${nm.text}\``);
    }
    if (eq < 0) expect(end, "`=`");
    else {
      shape.signature = joinTokens(a, eq);
      if (eq + 1 >= end) expect(eq + 1, "an expression after `=`");
    }
    return shape;
  };

  // ── Emit pieces & symbols ──
  const pieces: QuintPiece[] = [];
  const symbols: QuintSymbol[] = [];
  const modules: QuintModuleInfo[] = [];
  const seen = new Map<string, number>();
  let cursor = 0;
  let rank = 0;
  let sawModule = false;

  const pushGap = (start: number): string => {
    if (start <= cursor) return "";
    const g = text.slice(cursor, start);
    pieces.push({ kind: pieces.length === 0 ? "preamble" : "gap", text: g });
    cursor = start;
    return g;
  };
  const uniqueDisplay = (namespace: string, base: string): string => {
    const k = `${namespace}\u0000${base}`;
    const n = (seen.get(k) ?? 0) + 1;
    seen.set(k, n);
    return n === 1 ? base : `${base} #${n}`;
  };
  const blankLines = (gap: string): number => Math.max(0, (gap.match(/\n/g)?.length ?? 0) - 1);

  for (const top of tops) {
    if (top.type === "junk") {
      const s = sig[top.first]!.start;
      const e = extendTrailing(sig[top.end - 1]!.end);
      pushGap(s);
      pieces.push({ kind: "junk", text: text.slice(s, e) });
      cursor = e;
      continue;
    }
    const m = top.m;
    const kwTok = sig[m.kw]!;
    const name = sig[m.kw + 1]!.text;
    const contiguous = !sawModule && !options.firstModuleOwnsAllLeadingComments;
    sawModule = true;
    const ownedStart = ownedStartOf(cursor, kwTok.start, contiguous);
    const isFirstPiece = pieces.length === 0;
    const gapRaw = pushGap(ownedStart);
    const gapBefore = isFirstPiece ? "" : gapRaw;
    const openEnd = extendTrailing(sig[m.open]!.end);
    const display = uniqueDisplay(QUINT_MODULE_NAMESPACE, name);
    const modKey = `${QUINT_MODULE_NAMESPACE}/${display}`;
    const openText = text.slice(ownedStart, openEnd);
    pieces.push({ kind: "module_open", text: openText, symbol: modKey });
    cursor = openEnd;
    const modSym: QuintSymbol = {
      key: modKey,
      kind: "module",
      name,
      display_name: display,
      namespace: QUINT_MODULE_NAMESPACE,
      module: name,
      qualified_name: name,
      parent_key: null,
      visibility: "public",
      body: "",
      indent: "",
      doc: docOf(ownedStart, kwTok.start),
      signature: `module ${name}`,
      params: null,
      type_annotation: null,
      import_target: null,
      source_line: lm.line(kwTok.start),
      body_line: lm.line(ownedStart),
      end_line: 0,
      start: kwTok.start,
      owned_start: ownedStart,
      end: 0,
      order_rank: ++rank,
      gap_before: gapBefore,
      blank_lines_before: isFirstPiece ? 0 : blankLines(gapBefore),
    };
    symbols.push(modSym);
    const info: QuintModuleInfo = { key: modKey, name, members: [], open_text: openText, close_text: "" };
    modules.push(info);

    for (const mb of m.members) {
      const first = sig[mb.first]!;
      const declEnd = extendTrailing(sig[mb.end - 1]!.end);
      const owned = ownedStartOf(cursor, first.start, false);
      const gap = pushGap(owned);
      if (mb.junk) {
        pieces.push({ kind: "junk", text: text.slice(owned, declEnd) });
        cursor = declEnd;
        continue;
      }
      const shape = shapeOf(mb.first, mb.end);
      const namespace = namespaceFor(name, shape.kind);
      const memberDisplay = uniqueDisplay(namespace, shape.displayBase);
      const key = `${namespace}/${memberDisplay}`;
      const indent = indentAt(owned);
      const { body, indent: usedIndent } = dedentBody(text.slice(owned, declEnd), indent);
      pieces.push({ kind: "member", text: text.slice(owned, declEnd), symbol: key });
      cursor = declEnd;
      for (const e of shape.errors) diag(e.offset, e.message, key);
      info.members.push(key);
      symbols.push({
        key,
        kind: shape.kind,
        name: shape.name,
        display_name: memberDisplay,
        namespace,
        module: name,
        qualified_name: `${name}::${shape.name}`,
        parent_key: modKey,
        visibility: "public",
        body,
        indent: usedIndent,
        doc: docOf(owned, first.start),
        signature: shape.signature,
        params: shape.params,
        type_annotation: shape.typeAnnotation,
        import_target: shape.importTarget,
        source_line: lm.line(first.start),
        body_line: lm.line(owned),
        end_line: lm.line(Math.max(declEnd - 1, first.start)),
        start: first.start,
        owned_start: owned,
        end: declEnd,
        order_rank: ++rank,
        gap_before: gap,
        blank_lines_before: blankLines(gap),
      });
    }

    let closeEnd = cursor;
    if (m.close >= 0) {
      closeEnd = extendTrailing(sig[m.close]!.end);
      info.close_text = text.slice(cursor, closeEnd);
      pieces.push({ kind: "module_close", text: info.close_text, symbol: modKey });
      cursor = closeEnd;
    } else {
      pieces.push({ kind: "module_close", text: "", symbol: modKey });
    }
    const modIndent = indentAt(ownedStart);
    const { body, indent: usedIndent } = dedentBody(openText + info.close_text, modIndent);
    modSym.body = body;
    modSym.indent = usedIndent;
    modSym.end = closeEnd;
    modSym.end_line = lm.line(Math.max(closeEnd - 1, kwTok.start));
  }

  const trailer = text.slice(cursor);
  if (trailer.length > 0) pieces.push({ kind: "trailer", text: trailer });
  const preamble = pieces[0]?.kind === "preamble" ? pieces[0].text : "";
  const crlf = (text.match(/\r\n/g)?.length ?? 0) * 2 > (text.match(/\n/g)?.length ?? 0);

  diagnostics.sort((x, y) => x.line - y.line);
  return {
    language: "quint",
    container_kind: "quint_file",
    path,
    eol: crlf ? "\r\n" : "\n",
    preamble,
    trailer,
    modules,
    symbols,
    pieces,
    diagnostics,
  };
}

/** Exact file text of an extraction (inverse of `extractQuintFile`). */
export function reconstructQuintFile(x: QuintFileExtraction): string {
  return x.pieces.map((p) => p.text).join("");
}

/**
 * Normalize CRLF to LF and strip `indent` from lines 2..n. Falls back to `indent: ""` (no
 * dedent) when that would not be reversible by `reindentBody`.
 */
export function dedentBody(raw: string, indent: string): { body: string; indent: string } {
  const text = raw.replace(/\r\n/g, "\n");
  if (indent === "") return { body: text, indent: "" };
  const lines = text.split("\n");
  const out: string[] = [lines[0]!];
  for (let k = 1; k < lines.length; k++) {
    const l = lines[k]!;
    if (l === "") out.push("");
    else if (l.startsWith(indent) && l.length > indent.length) out.push(l.slice(indent.length));
    else return { body: text, indent: "" };
  }
  return { body: out.join("\n"), indent };
}

/** Re-apply `indent` to lines 2..n of a body (inverse of `dedentBody`). */
export function reindentBody(body: string, indent: string): string {
  if (indent === "") return body;
  return body
    .split("\n")
    .map((l, k) => (k === 0 || l === "" ? l : indent + l))
    .join("\n");
}

// ─────────────────────────────── parseSymbol ───────────────────────────────

export interface QuintParseOptions {
  /** Module the declaration is destined for: qualifies `namespace` (`bank::value`). */
  module?: string;
}

/** `ParsedSymbol` of the stdio protocol (`crates/sace-engine/src/adapter.rs`) plus Quint extras. */
export interface QuintParsedSymbol {
  ok: boolean;
  kind?: QuintSymbolKind;
  /**
   * Module-qualified when `options.module` is given or for modules; otherwise the bare group
   * (`value` / `type` / `import` / `export`), which the caller qualifies with `namespaceFor`.
   */
  namespace?: string;
  display_name?: string;
  visibility?: string;
  doc?: string;
  syntax_error?: { line: number; message: string };
  /** Extras (ignored by the Rust side). */
  name?: string;
  signature?: string;
  params?: string[] | null;
  type_annotation?: string | null;
  import_target?: QuintImportTarget | null;
  /** Member count of a parsed module. */
  module_members?: number;
}

const PARSE_WRAPPER = "__sace_parse_symbol__";

/**
 * Parse ONE declaration (`create_symbol` / `write_symbol`) with the rules of `extractQuintFile`:
 * either a whole `module M { ... }` or a single member declaration (leading comments allowed).
 * Rejects zero or several declarations, syntax / shape errors, and comments after the
 * declaration (they would not stay with the symbol on re-import).
 */
export function parseSymbol(body: string, options: QuintParseOptions = {}): QuintParsedSymbol {
  const fail = (line: number, message: string): QuintParsedSymbol => ({
    ok: false,
    syntax_error: { line: Math.max(1, line), message },
  });
  const lex = tokenize(body);
  const lineAt = (offset: number): number => body.slice(0, offset).split("\n").length;
  const lexErr = lex.errors[0];
  if (lexErr) return fail(lineAt(lexErr.offset), lexErr.message);
  const first = lex.tokens[0];
  if (!first) return fail(1, "expected exactly one Quint declaration, found none");
  // Bracket balance first: an early `}` would otherwise close the parse wrapper.
  const stack: QuintToken[] = [];
  for (const t of lex.tokens) {
    if (t.kind !== "punct" || t.text.length !== 1) continue;
    if (OPENERS.includes(t.text)) stack.push(t);
    else if (CLOSERS.includes(t.text)) {
      const open = stack.pop();
      if (!open || OPENERS.indexOf(open.text) !== CLOSERS.indexOf(t.text)) {
        return fail(lineAt(t.start), `unbalanced \`${t.text}\``);
      }
    }
  }
  const unclosed = stack[stack.length - 1];
  if (unclosed) return fail(lineAt(unclosed.start), `unbalanced \`${unclosed.text}\`: missing its closing bracket`);

  if (first.kind === "ident" && first.text === "module") {
    const x = extractQuintFile("<parse_symbol>", body, { firstModuleOwnsAllLeadingComments: true });
    const d = x.diagnostics[0];
    if (d) return fail(d.line, d.message);
    if (x.modules.length !== 1) {
      return fail(1, `expected exactly one Quint declaration, found ${x.modules.length} modules`);
    }
    if (x.trailer.trim() !== "") {
      return fail(lineAt(body.length - x.trailer.length + x.trailer.search(/\S/)), "unexpected text after the module's closing `}`");
    }
    const m = x.symbols[0]!;
    return {
      ok: true,
      kind: "module",
      namespace: QUINT_MODULE_NAMESPACE,
      display_name: m.display_name,
      visibility: m.visibility,
      doc: m.doc,
      name: m.name,
      signature: m.signature,
      params: null,
      type_annotation: null,
      import_target: null,
      module_members: x.modules[0]!.members.length,
    };
  }

  const wrapped = `module ${PARSE_WRAPPER} {\n${body}\n}\n`;
  const x = extractQuintFile("<parse_symbol>", wrapped);
  const d = x.diagnostics[0];
  if (d) return fail(d.line - 1, d.message);
  const members = x.symbols.filter((s) => s.parent_key !== null);
  if (x.modules.length !== 1 || members.length !== 1) {
    const n = members.length + (x.modules.length > 1 ? x.modules.length - 1 : 0);
    return fail(1, `expected exactly one Quint declaration, found ${n}`);
  }
  const closeText = x.modules[0]!.close_text;
  if (closeText.trim() !== "}") {
    const offset = members[0]!.end + closeText.search(/\S/);
    return fail(wrapped.slice(0, offset).split("\n").length - 1, "unexpected comment after the declaration (comments belong above it)");
  }
  const s = members[0]!;
  return {
    ok: true,
    kind: s.kind,
    namespace: options.module ? namespaceFor(options.module, s.kind) : namespaceGroupOf(s.kind),
    display_name: s.display_name,
    visibility: s.visibility,
    doc: s.doc,
    name: s.name,
    signature: s.signature,
    params: s.params,
    type_annotation: s.type_annotation,
    import_target: s.import_target,
  };
}

// ─────────────────────────────── Repository import ───────────────────────────────

/*
 * `import_repo` / `import_files` build a wire `Snapshot` (`crates/sace-model`). Symbol bodies and
 * boundaries come from `splitQuintSource` (`project.ts`), which verifies that `project_container`
 * reproduces every imported file byte for byte. Kind, display name, namespace and doc come from
 * `extractQuintFile`, the same rules `parseSymbol` applies to edited bodies, so an import and a
 * later re-parse of an unchanged body agree. The two passes must agree declaration by declaration;
 * a file where they do not is rejected (fail closed) instead of being imported lossily.
 */

/** Directory names never descended into by `importRepo`. */
const VCS_METADATA = new Set([".git", ".hg", ".svn"]);
const PACKAGE_DIRS = new Set(["node_modules", ".pnpm-store", "__pycache__", ".terraform", ".terragrunt-cache"]);

function sha256Hex(input: string): string {
  return crypto.createHash("sha256").update(input, "utf8").digest("hex");
}

/** `SymbolVersion::compute_body_hash`. */
export function quintBodyHash(body: string): string {
  return sha256Hex(`body:${QUINT_LANGUAGE}\0${body}`);
}

/** `SymbolVersion::rehash` (the record's `body_hash` and `version_hash`). */
export function rehashSymbol(sv: Omit<SymbolVersion, "body_hash" | "version_hash">): SymbolVersion {
  const body_hash = quintBodyHash(sv.body);
  const payload = `ver:${sv.symbol_id}\0${sv.alive}\0${body_hash}\0${sv.kind}\0${sv.display_name}\0${sv.namespace}\0${sv.container_id}\0${sv.parent_id ?? ""}\0${sv.visibility}\0${sv.doc}\0${sv.contract.contract_hash}\0${sv.order_rank}`;
  return { ...sv, body_hash, version_hash: sha256Hex(payload) };
}

/** `Container::rehash` (serde tuple encoding = JSON array). */
export function rehashContainer(c: Omit<Container, "container_hash">): Container {
  const container_hash = sha256Hex(
    JSON.stringify([
      c.container_id,
      c.language,
      c.kind,
      c.path_meta,
      c.members,
      c.dep_order,
      c.external_imports ?? [],
      c.ordering_sensitive,
      c.order_ver,
    ]),
  );
  return { ...c, container_hash };
}

/** `Snapshot::compute_id`. */
export function computeSnapshotId(symbols: Record<string, SymbolVersion>, containers: Record<string, Container>): string {
  const symRoots = Object.keys(symbols)
    .sort()
    .map((id) => [id, (symbols[id] as SymbolVersion).version_hash]);
  const ctrRoots = Object.keys(containers)
    .sort()
    .map((id) => [id, (containers[id] as Container).container_hash]);
  return sha256Hex(JSON.stringify([symRoots, ctrRoots]));
}

/** Stable container id of a repo-relative `.qnt` path. */
export function quintContainerId(relPath: string): string {
  return `ctr_${sha256Hex(relPath).slice(0, 12)}`;
}

/** Stable symbol id of declaration `key` (`namespace/display_name`, unique per file). */
export function quintSymbolId(relPath: string, key: string): string {
  return `sym_${sha256Hex(`${QUINT_LANGUAGE}:${relPath}:${key}`).slice(0, 12)}`;
}

function toPosix(p: string): string {
  return p.split(nodePath.sep).join("/");
}

/** Standalone walk for Quint files. The SACE host provides the canonical import manifest. */
export function collectQuintFiles(root: string): string[] {
  const out: string[] = [];
  const walk = (dir: string): void => {
    let entries: fs.Dirent[];
    try {
      entries = fs.readdirSync(dir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const e of entries) {
      if (VCS_METADATA.has(e.name.toLowerCase())) continue;
      const abs = nodePath.join(dir, e.name);
      if (e.isDirectory()) {
        if (!PACKAGE_DIRS.has(e.name) && !(e.name === "cache" && nodePath.basename(dir) === ".yarn")) walk(abs);
      } else if (e.isFile() && e.name.endsWith(QUINT_FILE_EXTENSION)) {
        out.push(toPosix(nodePath.relative(root, abs)));
      }
    }
  };
  walk(root);
  return out.sort();
}

interface ImportedFile {
  container: Omit<Container, "container_hash" | "dep_order">;
  symbols: Omit<SymbolVersion, "body_hash" | "version_hash" | "refs">[];
  /** Raw `from "..."` targets of the file's imports / exports. */
  fromPaths: string[];
}

/** Split one file into wire records (no refs / hashes yet). Throws when it cannot be imported losslessly. */
export function importQuintFile(relPath: string, text: string): ImportedFile {
  const containerId = quintContainerId(relPath);
  let split;
  try {
    split = splitQuintSource(text);
  } catch (err) {
    throw new Error(`${relPath}: ${err instanceof Error ? err.message : String(err)}`);
  }
  const x = extractQuintFile(relPath, text);
  const firstDiag = x.diagnostics[0];
  if (firstDiag) throw new Error(`${relPath}:${firstDiag.line}: ${firstDiag.message}`);

  const pieces: { kind: string; body: string; doc: string; line: number; parent: number | null }[] = [];
  split.modules.forEach((m) => {
    const at = pieces.length;
    pieces.push({ kind: "module", body: m.body, doc: m.doc, line: m.decl_line, parent: null });
    for (const mem of m.members) pieces.push({ kind: mem.kind, body: mem.body, doc: mem.doc, line: mem.decl_line, parent: at });
  });
  if (pieces.length !== x.symbols.length) {
    throw new Error(`${relPath}: declaration boundaries disagree (${pieces.length} split vs ${x.symbols.length} extracted)`);
  }

  const ids = x.symbols.map((s) => quintSymbolId(relPath, s.key));
  if (new Set(ids).size !== ids.length) throw new Error(`${relPath}: duplicate declaration keys`);
  const symbols: ImportedFile["symbols"] = [];
  const fromPaths: string[] = [];
  pieces.forEach((p, i) => {
    const s = x.symbols[i] as QuintSymbol;
    if (s.kind !== p.kind) {
      throw new Error(`${relPath}:${p.line}: declaration kinds disagree (\`${p.kind}\` vs \`${s.kind}\`)`);
    }
    if (s.import_target?.from) fromPaths.push(s.import_target.from);
    symbols.push({
      symbol_id: ids[i] as string,
      alive: true,
      language: QUINT_LANGUAGE,
      kind: s.kind,
      display_name: s.display_name,
      namespace: s.namespace,
      container_id: containerId,
      parent_id: p.parent === null ? null : (ids[p.parent] as string),
      visibility: s.visibility,
      body: p.body,
      doc: s.doc,
      contract: extractContract(p.body),
      order_rank: i,
      source_line: p.line,
      body_commit: "",
      meta_commit: "",
      last_commit: "",
      sym_ver: 0,
    });
  });
  return {
    container: {
      container_id: containerId,
      language: QUINT_LANGUAGE,
      kind: QUINT_CONTAINER_KIND,
      path_meta: relPath,
      members: ids,
      external_imports: [],
      // Quint resolves declarations order-independently (toposort): order never changes meaning.
      ordering_sensitive: false,
      order_ver: 0,
    },
    symbols,
    fromPaths,
  };
}

/** `import ... from "<p>"` in `fromFile` → repo-relative target path (`.qnt` appended when absent). */
export function resolveFromPath(fromFile: string, importPath: string): string {
  const dir = nodePath.posix.dirname(fromFile);
  let joined = nodePath.posix.normalize(nodePath.posix.join(dir, importPath.replace(/\\/g, "/")));
  if (!joined.endsWith(QUINT_FILE_EXTENSION)) joined += QUINT_FILE_EXTENSION;
  while (joined.startsWith("./")) joined = joined.slice(2);
  return joined;
}

/** Build a sealed snapshot (refs, dep_order, hashes, id) from per-file imports. */
function assembleSnapshot(files: ImportedFile[]): Snapshot {
  const byPath = new Map(files.map((f) => [f.container.path_meta, f.container.container_id]));
  const raw: Record<string, SymbolVersion> = {};
  const rawContainers: Record<string, { container_id: string; path_meta: string }> = {};
  for (const f of files) {
    rawContainers[f.container.container_id] = f.container;
    for (const s of f.symbols) raw[s.symbol_id] = { ...s, refs: [], body_hash: "", version_hash: "" } as SymbolVersion;
  }
  const refs = extractAllRefs({ symbols: raw, containers: rawContainers });
  const symbols: Record<string, SymbolVersion> = {};
  for (const id of Object.keys(raw).sort()) {
    const sv = raw[id] as SymbolVersion;
    const edges: DependencyEdge[] = (refs.get(id)?.edges ?? []).map((e) => ({ to: e.to, kind: e.kind }));
    const { body_hash: _b, version_hash: _v, ...rest } = { ...sv, refs: edges };
    symbols[id] = rehashSymbol(rest);
  }
  const containers: Record<string, Container> = {};
  for (const f of files) {
    const deps = new Set<string>();
    for (const p of f.fromPaths) {
      const target = byPath.get(resolveFromPath(f.container.path_meta, p));
      if (target !== undefined && target !== f.container.container_id) deps.add(target);
    }
    const dep_order: DepOrderEntry[] = Array.from(deps)
      .sort()
      .map((container_id) => ({ container_id, side_effect_only: false }));
    containers[f.container.container_id] = rehashContainer({ ...f.container, dep_order });
  }
  return { snapshot_id: computeSnapshotId(symbols, containers), symbols, containers };
}

function readRepoFile(root: string, rel: string): string {
  return fs.readFileSync(nodePath.join(root, rel), "utf8");
}

/** `import_repo`: every `.qnt` file under `repoRoot`, one `quint_file` container each. */
export function importRepo(repoRoot: string, files?: string[]): Snapshot {
  const root = nodePath.resolve(repoRoot);
  if (!fs.statSync(root).isDirectory()) throw new Error(`import_repo: not a directory: ${repoRoot}`);
  return importFiles(root, files ?? collectQuintFiles(root));
}

/**
 * `import_files`: only the given repo-relative files (non-`.qnt` and missing paths are skipped).
 * References into files outside the set stay `Unresolved`; the engine merges the result into
 * a snapshot that holds them.
 */
export function importFiles(repoRoot: string, files: string[]): Snapshot {
  const root = nodePath.resolve(repoRoot);
  const realRoot = fs.realpathSync(root);
  const wanted = Array.from(
    new Set(
      files
        .map((f) => toPosix(f).replace(/^\.\//, ""))
        .filter((f) => {
          if (!f.endsWith(QUINT_FILE_EXTENSION) || f.includes(":") || f.includes("\\")) return false;
          if (f.split("/").some((part) => part === "" || part === "." || part === ".." || VCS_METADATA.has(part.toLowerCase()))) return false;
          const absolute = nodePath.join(root, f);
          try {
            return fs.lstatSync(absolute).isFile() && fs.realpathSync(absolute) === nodePath.join(realRoot, f);
          } catch {
            return false;
          }
        }),
    ),
  ).sort();
  return assembleSnapshot(wanted.map((rel) => importQuintFile(rel, readRepoFile(root, rel))));
}
