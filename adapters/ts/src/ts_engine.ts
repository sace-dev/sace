import { execFileSync } from "node:child_process";
import * as crypto from "node:crypto";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { fileURLToPath } from "node:url";
import ts from "typescript";
import { ConfigWatch, ExportGraph, configuredAdapterLayout, ModuleResolver, collectSourceFiles, containerImportExtStyle, discoverWorkspacePackages, findSiblingDeclaration, getWorkspaceConfig, importBindingsOf, isJsSourcePath, isRelativeSpecifier, isSourcePath, isTsDeclarationPath, reexportsOf, readTsconfigChain, refreshWorkspaceConfigIfChanged, repoImportExtStyle, requireBindingsOf, resetWorkspaceConfig, resolveRepoRoot, selectSourceFiles, siblingDeclarationExports, toPosix, unresolvedBindings, usesNodeNextResolution } from "./workspace.js";
import type { Container, Contract, DepOrderEntry, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer, Snapshot, SymbolMapEntry, SymbolVersion } from "./protocol.js";
import type { ExportTarget, ImportBinding, ImportExtStyle, ModuleExports, ReexportDecl, WorkspaceConfig } from "./workspace.js";

type TsgoSyncApiModule = typeof import("@typescript/native-preview/unstable/sync");

let tsgoSyncApiModule: TsgoSyncApiModule | null = null;

try {
  tsgoSyncApiModule = await import("@typescript/native-preview/unstable/sync");
} catch {
  tsgoSyncApiModule = null;
}

function sha256Hex(input: string): string {
  return crypto.createHash("sha256").update(input, "utf8").digest("hex");
}

function makeContract(surface: string): Contract {
  return {
    contract_hash: sha256Hex(`typescript\0${surface}`),
    language: "typescript",
    surface,
  };
}

function computeBodyHash(body: string): string {
  return sha256Hex(`body:typescript\0${body}`);
}

function computeVersionHash(sv: Omit<SymbolVersion, "body_hash" | "version_hash">): {
  body_hash: string;
  version_hash: string;
} {
  const body_hash = computeBodyHash(sv.body);
  const payload = `ver:${sv.symbol_id}\0${sv.alive}\0${body_hash}\0${sv.kind}\0${sv.display_name}\0${sv.namespace}\0${sv.container_id}\0${sv.parent_id ?? ""}\0${sv.visibility}\0${sv.doc}\0${sv.contract.contract_hash}\0${sv.order_rank}`;
  return { body_hash, version_hash: sha256Hex(payload) };
}

function computeContainerHash(c: Omit<Container, "container_hash">): string {
  return sha256Hex(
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
}

function computeSnapshotId(
  symbols: Record<string, SymbolVersion>,
  containers: Record<string, Container>,
): string {
  const symRoots = Object.keys(symbols)
    .sort()
    .map((id) => [id, symbols[id]!.version_hash]);
  const ctrRoots = Object.keys(containers)
    .sort()
    .map((id) => [id, containers[id]!.container_hash]);
  return sha256Hex(JSON.stringify([symRoots, ctrRoots]));
}

function normalizeRelativeImport(fromFile: string, toFile: string, style: ImportExtStyle = "js"): string {
  const fromDir = path.posix.dirname(fromFile);
  let rel = path.posix.relative(fromDir, toFile);
  if (style === "ts") {
    // Keep the target's own source extension (`./assets.ts`, `./view.tsx`, `./cfg.mts`).
  } else {
    rel = rel.replace(/\.mts$/, ".mjs").replace(/\.cts$/, ".cjs");
    if (style === "js") {
      rel = rel.replace(/\.tsx?$/, ".js");
    } else {
      rel = rel.replace(/\.(?:tsx?|jsx?)$/, "");
      if (rel === "index") rel = ".";
      else if (rel.endsWith("/index")) rel = rel.slice(0, -"/index".length);
    }
  }
  if (rel === "" || rel === ".") rel = ".";
  // `.config/tool.js` (a dot-dir next to the importer) is a bare specifier without its `./`.
  if (rel !== "." && rel !== ".." && !rel.startsWith("./") && !rel.startsWith("../")) rel = `./${rel}`;
  return rel;
}

function normalizeDeclarationText(text: string): string {
  return text.replace(/\r\n/g, "\n").trim();
}

interface ExtractedDecl {
  symbolId: string;
  displayName: string;
  namespace: "value" | "type" | "both";
  kind: string;
  exported: boolean;
  node: ts.Node;
  /** Declaration text including the leading comments it owns (JSDoc, line comments). */
  bodyText: string;
  /** Cleaned text of the closest leading JSDoc block (`SymbolVersion.doc`), or "". */
  doc: string;
  contractSurface: string;
  orderRank: number;
  /**
   * Exact 1-based line of the declaration's first token in the ORIGINAL source file: after its
   * leading comments / JSDoc and counting every import, comment and blank line above it.
   */
  sourceLine: number;
  /** `export default function f` / `export default class C` (also exported under `default`). */
  isDefault?: boolean;
  /** `export default X;` of a local name `X`. */
  defaultAlias?: string | null;
  /** Names an exported non-simple statement declares (`export const { a, b } = o`, `export namespace N`). */
  extraExportedNames?: string[];
  /** CommonJS export names this statement assigns, each aliasing a local declaration or (`null`) itself. */
  cjsExports?: CjsExport[];
  /** `module.exports = <value>` that is not a static object literal (export names unknown). */
  cjsOpaque?: boolean;
  /** Later statements grouped into this symbol (overload signatures + implementation, issue #78). */
  extraNodes?: ts.Node[];
}

interface CjsExport {
  exported: string;
  local: string | null;
}

function bindingNames(name: ts.BindingName, out: string[] = []): string[] {
  if (ts.isIdentifier(name)) {
    out.push(name.text);
  } else {
    for (const el of name.elements) {
      if (ts.isBindingElement(el)) bindingNames(el.name, out);
    }
  }
  return out;
}

function otherDeclaredNames(stmt: ts.Statement): string[] {
  if (ts.isVariableStatement(stmt)) {
    return stmt.declarationList.declarations.flatMap((d) => bindingNames(d.name));
  }
  if ((ts.isModuleDeclaration(stmt) || ts.isImportEqualsDeclaration(stmt)) && ts.isIdentifier(stmt.name)) {
    return [stmt.name.text];
  }
  return [];
}

function calleeText(expr: ts.Expression): string | null {
  if (ts.isIdentifier(expr)) return expr.text;
  if (ts.isPropertyAccessExpression(expr)) {
    const left = calleeText(expr.expression);
    return left === null ? null : `${left}.${expr.name.text}`;
  }
  if (ts.isCallExpression(expr)) {
    const inner = calleeText(expr.expression);
    return inner === null ? null : `${inner}()`;
  }
  return null;
}

function topLevelCallLabel(stmt: ts.Statement): string | null {
  if (!ts.isExpressionStatement(stmt)) return null;
  let expr: ts.Expression = stmt.expression;
  while (ts.isAwaitExpression(expr) || ts.isParenthesizedExpression(expr) || ts.isVoidExpression(expr)) {
    expr = expr.expression;
  }
  if (!ts.isCallExpression(expr)) return null;
  const callee = calleeText(expr.expression);
  const first = expr.arguments[0];
  if (!callee || !first || !(ts.isStringLiteral(first) || ts.isNoSubstitutionTemplateLiteral(first))) return null;
  const text = first.text.replace(/\s+/g, " ").trim();
  const clipped = text.length > 80 ? `${text.slice(0, 77)}...` : text;
  return `${callee}(${JSON.stringify(clipped)})`;
}

function hasExportModifier(node: ts.Node): boolean {
  if (!ts.canHaveModifiers(node)) return false;
  const mods = ts.getModifiers(node);
  return Boolean(mods?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword));
}

function hasDefaultModifier(node: ts.Node): boolean {
  if (!ts.canHaveModifiers(node)) return false;
  const mods = ts.getModifiers(node);
  return Boolean(mods?.some((m) => m.kind === ts.SyntaxKind.DefaultKeyword));
}

function isDirectivePrologue(stmt: ts.Statement): boolean {
  return ts.isExpressionStatement(stmt) && ts.isStringLiteral(stmt.expression);
}

function syntacticFunctionContract(stmt: ts.FunctionDeclaration, sf: ts.SourceFile, name: string): string {
  const params = stmt.parameters.map((p) => p.getText(sf)).join(", ");
  const ret = stmt.type ? stmt.type.getText(sf) : "unknown";
  return `function ${name}: (${params}) => ${ret}`;
}

/** Type text of a parameter / declaration: its annotation, else its JSDoc `@param` / `@type` type. */
function jsTypeText(node: ts.ParameterDeclaration | ts.VariableDeclaration, sf: ts.SourceFile): string | null {
  const t = node.type ?? ts.getJSDocType(node);
  return t ? t.getText(sf) : null;
}

/** `(a: number, b?, ...rest)`: JavaScript parameter list with JSDoc `@param` types (no default values). */
function jsParamList(params: ts.NodeArray<ts.ParameterDeclaration>, sf: ts.SourceFile): string {
  return params
    .map((p) => {
      const optional = p.questionToken !== undefined || p.initializer !== undefined;
      const t = jsTypeText(p, sf);
      return `${p.dotDotDotToken ? "..." : ""}${p.name.getText(sf)}${optional ? "?" : ""}${t ? `: ${t}` : ""}`;
    })
    .join(", ");
}

/** Return type text: annotation, else JSDoc `@returns`, else `unknown`. */
function jsReturnText(fn: ts.SignatureDeclaration, sf: ts.SourceFile): string {
  const t = fn.type ?? ts.getJSDocReturnType(fn);
  return t ? t.getText(sf) : "unknown";
}

/** Syntactic (checker-free) type of a JavaScript value expression, for contracts. */
function jsSyntacticValueType(expr: ts.Expression, sf: ts.SourceFile): string {
  if (ts.isArrowFunction(expr) || ts.isFunctionExpression(expr)) {
    return `(${jsParamList(expr.parameters, sf)}) => ${jsReturnText(expr, sf)}`;
  }
  if (ts.isClassExpression(expr)) return `class ${expr.name?.text ?? ""}`.trimEnd();
  if (ts.isObjectLiteralExpression(expr)) {
    const names = expr.properties.map((p) => (p.name ? p.name.getText(sf) : p.getText(sf)));
    return `{ ${names.join(", ")} }`;
  }
  if (ts.isIdentifier(expr)) return `typeof ${expr.text}`;
  return "unknown";
}

/** `@typedef` / `@callback` tags of a statement's JSDoc (whitespace-collapsed), for its contract. */
function jsDocTypedefs(stmt: ts.Node, sf: ts.SourceFile): string[] {
  const out: string[] = [];
  for (const doc of (stmt as { jsDoc?: ts.JSDoc[] }).jsDoc ?? []) {
    for (const tag of doc.tags ?? []) {
      if (!ts.isJSDocTypedefTag(tag) && !ts.isJSDocCallbackTag(tag)) continue;
      const text = tag
        .getText(sf)
        .replace(/\r?\n\s*\*?\s?/g, " ")
        .replace(/\s+/g, " ")
        .replace(/\s*\*\/$/, "")
        .trim();
      out.push(text);
    }
  }
  return out;
}

/** `module.exports` / `exports` / `module.exports.x` / `exports.x` assignment target. */
function cjsExportTarget(expr: ts.Expression): { whole: boolean; name: string | null; text: string } | null {
  const isModuleExports = (e: ts.Expression): boolean =>
    ts.isPropertyAccessExpression(e) &&
    ts.isIdentifier(e.expression) &&
    e.expression.text === "module" &&
    e.name.text === "exports";
  if (isModuleExports(expr)) return { whole: true, name: null, text: "module.exports" };
  let obj: ts.Expression;
  let name: string;
  if (ts.isPropertyAccessExpression(expr)) {
    obj = expr.expression;
    name = expr.name.text;
  } else if (ts.isElementAccessExpression(expr) && ts.isStringLiteral(expr.argumentExpression)) {
    obj = expr.expression;
    name = expr.argumentExpression.text;
  } else {
    return null;
  }
  if (ts.isIdentifier(obj) && obj.text === "exports") return { whole: false, name, text: `exports.${name}` };
  if (isModuleExports(obj)) return { whole: false, name, text: `module.exports.${name}` };
  return null;
}

/** A top-level CommonJS export statement (`module.exports = ...;`, `exports.x = ...;`). */
function cjsExportStatement(
  stmt: ts.Statement,
): { target: { whole: boolean; name: string | null; text: string }; value: ts.Expression } | null {
  if (!ts.isExpressionStatement(stmt)) return null;
  const e = stmt.expression;
  if (!ts.isBinaryExpression(e) || e.operatorToken.kind !== ts.SyntaxKind.EqualsToken) return null;
  const target = cjsExportTarget(e.left);
  return target ? { target, value: e.right } : null;
}

/** Export names a `module.exports = value` statement defines (`null` local = the statement itself). */
function cjsWholeExports(value: ts.Expression): { exports: CjsExport[]; opaque: boolean } {
  const exports: CjsExport[] = [{ exported: "default", local: ts.isIdentifier(value) ? value.text : null }];
  if (!ts.isObjectLiteralExpression(value)) return { exports, opaque: true };
  let opaque = false;
  for (const p of value.properties) {
    if (ts.isShorthandPropertyAssignment(p)) {
      exports.push({ exported: p.name.text, local: p.name.text });
    } else if (ts.isPropertyAssignment(p) && (ts.isIdentifier(p.name) || ts.isStringLiteral(p.name))) {
      exports.push({ exported: p.name.text, local: ts.isIdentifier(p.initializer) ? p.initializer.text : null });
    } else if (
      (ts.isMethodDeclaration(p) || ts.isGetAccessorDeclaration(p) || ts.isSetAccessorDeclaration(p)) &&
      (ts.isIdentifier(p.name) || ts.isStringLiteral(p.name))
    ) {
      exports.push({ exported: p.name.text, local: null });
    } else {
      opaque = true; // spread / computed key
    }
  }
  return { exports, opaque };
}

const TS_CHECK_PRAGMA_RE = /@ts-(?:no)?check\b/;

/**
 * What a JavaScript file keeps outside its symbols: `header`, the shebang plus the file-leading
 * comments that must stay at the very top (all of them when the file starts with a directive or an
 * import — import lines never own comments — else up to the last `@ts-check` / `@ts-nocheck` pragma),
 * stored first in `external_imports`; and `requireImports`, the leading CommonJS `require`
 * declarations (before any other code), which are import lines rather than symbols.
 */
interface JsPrelude {
  header: string | null;
  /** Offset where the header ends (leading comments before it never go into a symbol body). */
  headerEnd: number;
  requireImports: Set<ts.Statement>;
}

const NO_JS_PRELUDE: JsPrelude = { header: null, headerEnd: 0, requireImports: new Set() };

function jsPreludeOf(sf: ts.SourceFile): JsPrelude {
  const requireImports = new Set<ts.Statement>();
  let inPrologue = true;
  for (const stmt of sf.statements) {
    if (inPrologue && isDirectivePrologue(stmt)) continue;
    inPrologue = false;
    if (ts.isImportDeclaration(stmt)) continue;
    if (!requireBindingsOf(stmt)) break;
    requireImports.add(stmt);
  }
  const text = sf.text;
  const shebang = /^#![^\n]*/.exec(text)?.[0] ?? "";
  const comments: ts.CommentRange[] = [];
  for (const r of ts.getLeadingCommentRanges(text, 0) ?? []) {
    if (text.slice(r.pos, r.end).includes(SACE_BANNER_MARKER)) break;
    comments.push(r);
  }
  const first = sf.statements[0];
  const firstIsImportLike =
    !first || isDirectivePrologue(first) || ts.isImportDeclaration(first) || requireImports.has(first);
  let kept = comments.length;
  if (!firstIsImportLike) {
    kept = 0;
    for (let i = 0; i < comments.length; i++) {
      if (TS_CHECK_PRAGMA_RE.test(text.slice(comments[i]!.pos, comments[i]!.end))) kept = i + 1;
    }
  }
  const headerEnd = kept > 0 ? comments[kept - 1]!.end : shebang.length;
  const header = headerEnd > 0 ? normalizeDeclarationText(text.slice(0, headerEnd)) : "";
  return { header: header || null, headerEnd, requireImports };
}

/** A header line of `external_imports` (shebang / leading comments), projected above everything. */
function isHeaderImportLine(line: string): boolean {
  const t = line.trimStart();
  return t.startsWith("#!") || t.startsWith("//") || t.startsWith("/*");
}

function isEmptyExportMarker(stmt: ts.Statement): boolean {
  return (
    ts.isExportDeclaration(stmt) &&
    !stmt.moduleSpecifier &&
    Boolean(stmt.exportClause && ts.isNamedExports(stmt.exportClause) && stmt.exportClause.elements.length === 0)
  );
}

function extractTopLevelDecls(
  sf: ts.SourceFile,
  relPath: string,
  checker?: ts.TypeChecker,
): { decls: ExtractedDecl[]; directives: string[]; requireImports: Set<ts.Statement> } {
  const decls: ExtractedDecl[] = [];
  const js = isJsSourcePath(relPath);
  const prelude = js ? jsPreludeOf(sf) : NO_JS_PRELUDE;
  const directives: string[] = prelude.header ? [prelude.header] : [];
  const usedIds = new Map<string, number>();
  const labelCounts = new Map<string, number>();
  let rank = 1;
  let inPrologue = true;
  // A standalone `export {};` (with no other non-directive statements) is the empty-module marker
  // emitted by `projectContainerMembers` when all symbols are tombstoned; ignore it so empty
  // modules round-trip cleanly without turning files like `declare global { ... }; export {};`
  // into global scripts.
  const onlyEmptyExportMarkers =
    !js && sf.statements.every((s) => isDirectivePrologue(s) || isEmptyExportMarker(s));

  const uniqueSymId = (ns: string, name: string): string => {
    const baseKey = `${relPath}:${ns}:${name}`;
    const count = usedIds.get(baseKey) ?? 0;
    usedIds.set(baseKey, count + 1);
    const key = count === 0 ? baseKey : `${baseKey}#${count}`;
    return `sym_${sha256Hex(key).slice(0, 12)}`;
  };
  // 1-based line of `node`'s first token (`getStart` skips leading trivia, JSDoc included).
  const lineOf = (node: ts.Node): number => sf.getLineAndCharacterOfPosition(node.getStart(sf)).line + 1;

  for (const stmt of sf.statements) {
    if (inPrologue && isDirectivePrologue(stmt)) {
      directives.push(normalizeDeclarationText(stmt.getText(sf)));
      continue;
    }
    inPrologue = false;

    if (ts.isImportDeclaration(stmt) || prelude.requireImports.has(stmt)) continue;
    if (onlyEmptyExportMarkers && isEmptyExportMarker(stmt)) continue;

    const trivia = leadingTriviaOf(sf, stmt, prelude.headerEnd);
    const rawText = normalizeDeclarationText(stmt.getText(sf));
    // Contracts stay comment-free (a doc edit never changes a contract); bodies keep the comments.
    const bodyText = normalizeDeclarationText(`${trivia.text}${rawText}`);
    const exported = hasExportModifier(stmt);
    const declCountBefore = decls.length;
    const cjs = js ? cjsExportStatement(stmt) : null;

    if (cjs) {
      // CommonJS export: `exports.name = value;` is addressable as `exports.name`, `module.exports = v;`
      // as `module.exports`.
      const { target, value } = cjs;
      let valueType: string;
      if (checker) valueType = checker.typeToString(checker.getTypeAtLocation(value));
      else valueType = jsSyntacticValueType(value, sf);
      const whole = target.whole ? cjsWholeExports(value) : null;
      decls.push({
        symbolId: uniqueSymId("value", target.text),
        displayName: target.text,
        namespace: "value",
        kind: "cjs_export",
        exported: true,
        node: stmt,
        bodyText,
        doc: trivia.doc,
        contractSurface: `cjs ${target.text}: ${valueType}`,
        orderRank: rank++,
        sourceLine: lineOf(stmt),
        cjsExports: whole
          ? whole.exports
          : [{ exported: target.name!, local: ts.isIdentifier(value) ? value.text : null }],
        cjsOpaque: whole?.opaque ?? false,
      });
    } else if (ts.isFunctionDeclaration(stmt) && (stmt.name || hasDefaultModifier(stmt))) {
      const name = stmt.name ? stmt.name.text : "default";
      let contractSurface: string;
      if (checker && stmt.name) {
        const sym = checker.getSymbolAtLocation(stmt.name);
        const sig = sym ? checker.typeToString(checker.getTypeOfSymbolAtLocation(sym, stmt)) : "unknown";
        contractSurface = `function ${name}: ${sig}`;
      } else if (js) {
        contractSurface = `function ${name}: (${jsParamList(stmt.parameters, sf)}) => ${jsReturnText(stmt, sf)}`;
      } else {
        contractSurface = syntacticFunctionContract(stmt, sf, name);
      }
      decls.push({
        symbolId: uniqueSymId("value", name),
        displayName: name,
        namespace: "value",
        kind: "function",
        exported,
        node: stmt,
        bodyText,
        doc: trivia.doc,
        contractSurface,
        orderRank: rank++,
        sourceLine: lineOf(stmt),
        isDefault: exported && hasDefaultModifier(stmt),
      });
    } else if (ts.isInterfaceDeclaration(stmt)) {
      const name = stmt.name.text;
      decls.push({
        symbolId: uniqueSymId("type", name),
        displayName: name,
        namespace: "type",
        kind: "interface",
        exported,
        node: stmt,
        bodyText,
        doc: trivia.doc,
        contractSurface: rawText,
        orderRank: rank++,
        sourceLine: lineOf(stmt),
      });
    } else if (ts.isTypeAliasDeclaration(stmt)) {
      const name = stmt.name.text;
      let t = stmt.type.getText(sf);
      if (checker) {
        const sym = checker.getSymbolAtLocation(stmt.name);
        if (sym) t = checker.typeToString(checker.getDeclaredTypeOfSymbol(sym));
      }
      decls.push({
        symbolId: uniqueSymId("type", name),
        displayName: name,
        namespace: "type",
        kind: "type",
        exported,
        node: stmt,
        bodyText,
        doc: trivia.doc,
        contractSurface: `type ${name} = ${t}`,
        orderRank: rank++,
        sourceLine: lineOf(stmt),
      });
    } else if (ts.isClassDeclaration(stmt) && (stmt.name || hasDefaultModifier(stmt))) {
      const name = stmt.name ? stmt.name.text : "default";
      let t = name;
      if (checker && stmt.name) {
        const sym = checker.getSymbolAtLocation(stmt.name);
        if (sym) t = checker.typeToString(checker.getTypeOfSymbolAtLocation(sym, stmt));
      }
      decls.push({
        symbolId: uniqueSymId("both", name),
        displayName: name,
        namespace: "both",
        kind: "class",
        exported,
        node: stmt,
        bodyText,
        doc: trivia.doc,
        contractSurface: `class ${name}: ${t}`,
        orderRank: rank++,
        sourceLine: lineOf(stmt),
        isDefault: exported && hasDefaultModifier(stmt),
      });
    } else if (ts.isEnumDeclaration(stmt)) {
      const name = stmt.name.text;
      decls.push({
        symbolId: uniqueSymId("both", name),
        displayName: name,
        namespace: "both",
        kind: "enum",
        exported,
        node: stmt,
        bodyText,
        doc: trivia.doc,
        contractSurface: rawText,
        orderRank: rank++,
        sourceLine: lineOf(stmt),
      });
    } else if (ts.isVariableStatement(stmt)) {
      const declList = stmt.declarationList;
      const kw =
        (declList.flags & ts.NodeFlags.Const) !== 0
          ? "const"
          : (declList.flags & ts.NodeFlags.Let) !== 0
            ? "let"
            : "var";
      const allSimple = declList.declarations.every((d) => ts.isIdentifier(d.name));
      if (allSimple) {
        for (const [i, d] of declList.declarations.entries()) {
          const name = (d.name as ts.Identifier).text;
          let t = d.type ? d.type.getText(sf) : "unknown";
          if (js && !checker) {
            t = jsTypeText(d, sf) ?? (d.initializer ? jsSyntacticValueType(d.initializer, sf) : "unknown");
          }
          if (checker) {
            const sym = checker.getSymbolAtLocation(d.name);
            if (sym) t = checker.typeToString(checker.getTypeOfSymbolAtLocation(sym, d));
          }
          const prefix = exported ? `export ${kw} ` : `${kw} `;
          // `const a = 1, b = 2` splits into one symbol per declarator; the comments go to the first.
          // A JavaScript single declaration keeps its statement verbatim (semicolon-free styles).
          const singleText =
            js && declList.declarations.length === 1
              ? bodyText
              : normalizeDeclarationText(`${i === 0 ? trivia.text : ""}${prefix}${d.getText(sf)};`);
          decls.push({
            symbolId: uniqueSymId("value", name),
            displayName: name,
            namespace: "value",
            kind: kw,
            exported,
            node: d,
            bodyText: singleText,
            doc: i === 0 ? trivia.doc : "",
            contractSurface: `${kw} ${name}: ${t}`,
            orderRank: rank++,
            // Later declarators of `const a = 1,\n  b = 2` start on their own line.
            sourceLine: lineOf(i === 0 ? stmt : d),
          });
        }
      } else {
        const idx = rank++;
        decls.push({
          symbolId: uniqueSymId("init", String(idx)),
          displayName: `__init_${idx}`,
          namespace: "value",
          kind: "initializer",
          exported,
          node: stmt,
          bodyText,
        doc: trivia.doc,
          contractSurface: rawText,
          orderRank: idx,
          sourceLine: lineOf(stmt),
          extraExportedNames: exported ? otherDeclaredNames(stmt) : [],
        });
      }
    } else {
      const idx = rank++;
      const kind = ts.isExportDeclaration(stmt)
        ? "reexport"
        : ts.isExportAssignment(stmt)
          ? "default_export"
          : "initializer";
      // Top-level test blocks / registrations get a readable, per-file unique name; `symbol_id`
      // derivation (`init:<rank>`) is unchanged.
      let displayName = `__init_${idx}`;
      const label = kind === "initializer" ? topLevelCallLabel(stmt) : null;
      if (label) {
        const n = (labelCounts.get(label) ?? 0) + 1;
        labelCounts.set(label, n);
        displayName = n === 1 ? label : `${label} #${n}`;
      }
      decls.push({
        symbolId: uniqueSymId("init", String(idx)),
        displayName,
        namespace: "value",
        kind,
        exported: exported || kind !== "initializer",
        node: stmt,
        bodyText,
        doc: trivia.doc,
        contractSurface: kind === "initializer" ? "initializer" : rawText,
        orderRank: idx,
        sourceLine: lineOf(stmt),
        defaultAlias:
          ts.isExportAssignment(stmt) && ts.isIdentifier(stmt.expression) ? stmt.expression.text : null,
        extraExportedNames: exported ? otherDeclaredNames(stmt) : [],
      });
    }
    if (js) {
      // JavaScript contracts also carry the export shape (named vs default) and JSDoc typedefs.
      const typedefs = jsDocTypedefs(stmt, sf);
      for (let i = declCountBefore; i < decls.length; i++) {
        const d = decls[i]!;
        if (d.kind === "cjs_export" || d.kind === "reexport" || d.kind === "default_export") {
          if (i === declCountBefore && typedefs.length > 0) d.contractSurface += ` ${typedefs.join(" ")}`;
          continue;
        }
        const shape = d.isDefault ? "export default " : d.exported ? "export " : "";
        d.contractSurface = `${shape}${d.contractSurface}`;
        if (i === declCountBefore && typedefs.length > 0) d.contractSurface += ` ${typedefs.join(" ")}`;
      }
    }
  }
  return { decls: disambiguateScopeKeys(groupOverloadDecls(decls, sf)), directives, requireImports: prelude.requireImports };
}

function collectTsFiles(rootDir: string, paths?: string[]): string[] {
  return paths === undefined ? collectSourceFiles(rootDir, isSourcePath) : selectSourceFiles(rootDir, paths, isSourcePath);
}

function containerIdForRel(relPath: string): string {
  return `ctr_${sha256Hex(relPath).slice(0, 12)}`;
}

function scriptKindOf(file: string): ts.ScriptKind {
  if (file.endsWith(".tsx")) return ts.ScriptKind.TSX;
  if (file.endsWith(".jsx")) return ts.ScriptKind.JSX;
  if (isJsSourcePath(file)) return ts.ScriptKind.JS;
  return ts.ScriptKind.TS;
}

function sortEdges(edges: Iterable<DependencyEdge>): DependencyEdge[] {
  return Array.from(edges).sort((a, b) => (a.to === b.to ? a.kind.localeCompare(b.kind) : a.to.localeCompare(b.to)));
}

function isSimpleDerivableNamedImport(stmt: ts.ImportDeclaration): string[] | null {
  const clause = stmt.importClause;
  if (!clause) return null; // side-effect import
  if (clause.name) return null; // has default import
  if (!clause.namedBindings || !ts.isNamedImports(clause.namedBindings)) return null; // namespace import `* as X`
  const names: string[] = [];
  for (const elem of clause.namedBindings.elements) {
    if (elem.propertyName) return null; // aliased `foo as bar`
    names.push(elem.name.text);
  }
  return names;
}

interface VerbatimImportBindings {
  /** Local names the verbatim import lines bind. */
  names: Set<string>;
  /** Target container -> export names (`default`, `*`, named) its verbatim import lines bind. */
  byCtr: Map<string, Set<string>>;
}

/** Repo-path resolver over a snapshot's containers (rebuilt when the container set changes size). */
const snapshotResolverCache = new WeakMap<
  Record<string, Container>,
  { count: number; resolver: ModuleResolver; ctrByPath: Map<string, string> }
>();

function snapshotPathResolver(snapshot: Snapshot): { resolver: ModuleResolver; ctrByPath: Map<string, string> } {
  const count = Object.keys(snapshot.containers).length;
  const hit = snapshotResolverCache.get(snapshot.containers);
  const cfg = activeWorkspaceConfig();
  if (hit && hit.count === count && hit.resolver.cfg === cfg) return hit;
  const ctrByPath = new Map<string, string>();
  for (const c of Object.values(snapshot.containers)) ctrByPath.set(c.path_meta, c.container_id);
  const paths = new Set(ctrByPath.keys());
  if (cfg) discoverWorkspacePackages(cfg, paths);
  const fresh = { count, resolver: new ModuleResolver(paths, cfg, configuredRepoRoot), ctrByPath };
  snapshotResolverCache.set(snapshot.containers, fresh);
  return fresh;
}

/**
 * What a container's verbatim (`external_imports`) ESM `import` and CommonJS `require` lines bind,
 * by local name and by resolved target container, so projection never derives a second import for a
 * name they already provide (default / aliased / namespace imports included).
 */
function verbatimImportBindings(importLines: string[], fromRel: string, snapshot: Snapshot): VerbatimImportBindings {
  const names = new Set<string>();
  const byCtr = new Map<string, Set<string>>();
  if (importLines.length === 0) return { names, byCtr };
  const sf = ts.createSourceFile("__imports__.ts", importLines.join("\n"), ts.ScriptTarget.ES2022, false);
  let res: { resolver: ModuleResolver; ctrByPath: Map<string, string> } | null = null;
  const ctrOf = (spec: string): string | null => {
    res ??= snapshotPathResolver(snapshot);
    const r = res.resolver.resolve(fromRel, spec);
    return r.kind === "file" ? (res.ctrByPath.get(r.rel) ?? null) : null;
  };
  const bind = (ctr: string | null, name: string): void => {
    if (!ctr) return;
    const set = byCtr.get(ctr);
    if (set) set.add(name);
    else byCtr.set(ctr, new Set([name]));
  };
  for (const stmt of sf.statements) {
    const reqs = requireBindingsOf(stmt);
    if (reqs) {
      for (const b of reqs) {
        names.add(b.local);
        bind(ctrOf(b.spec), b.imported === "*" ? "default" : b.imported);
      }
      continue;
    }
    if (!ts.isImportDeclaration(stmt) || !stmt.importClause || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
    const clause = stmt.importClause;
    const ctr = ctrOf(stmt.moduleSpecifier.text);
    if (clause.name) {
      names.add(clause.name.text);
      bind(ctr, "default");
    }
    if (clause.namedBindings) {
      if (ts.isNamespaceImport(clause.namedBindings)) {
        names.add(clause.namedBindings.name.text);
        bind(ctr, "*");
      } else if (ts.isNamedImports(clause.namedBindings)) {
        for (const el of clause.namedBindings.elements) {
          names.add(el.name.text);
          bind(ctr, (el.propertyName ?? el.name).text);
        }
      }
    }
  }
  return { names, byCtr };
}

/** Leading `//` / `/* *\/` comments of a body stripped (what the declaration itself starts with). */
function stripLeadingComments(body: string): string {
  return body.replace(/^(?:\s*(?:\/\/[^\n]*|\/\*[\s\S]*?\*\/))*\s*/, "");
}

/** Whether `target` is (or is aliased as) the default export of its container. */
function isDefaultExportSymbol(snapshot: Snapshot, target: SymbolVersion): boolean {
  if (/^export\s+default\b/.test(stripLeadingComments(target.body))) return true;
  const ctr = snapshot.containers[target.container_id];
  const ids = ctr?.members ?? [];
  for (const id of ids) {
    const m = snapshot.symbols[id];
    if (!m || !m.alive || m.container_id !== target.container_id) continue;
    const code = stripLeadingComments(m.body);
    const alias =
      /^export\s+default\s+([A-Za-z_$][\w$]*)\s*;?$/.exec(code) ?? /^module\.exports\s*=\s*([A-Za-z_$][\w$]*)\s*;?$/.exec(code);
    if (alias && alias[1] === bindingNameOf(target.display_name)) return true;
  }
  return false;
}

let lastImportUsedSyntacticContracts = false;

let configuredRepoRoot: string | null = process.env["SACE_REPO_ROOT"]
  ? resolveRepoRoot(process.env["SACE_REPO_ROOT"])
  : null;

function streamingThreshold(): number {
  const raw = Number.parseInt(process.env["SACE_TS_STREAMING_THRESHOLD"] ?? "", 10);
  return Number.isFinite(raw) && raw >= 0 ? raw : 250;
}

function activeWorkspaceConfig(): WorkspaceConfig | null {
  return configuredRepoRoot ? getWorkspaceConfig(configuredRepoRoot) : null;
}

function moduleKindOptions(cfg: WorkspaceConfig | null): ts.CompilerOptions {
  return usesNodeNextResolution(cfg)
    ? { module: ts.ModuleKind.NodeNext, moduleResolution: ts.ModuleResolutionKind.NodeNext }
    : { module: ts.ModuleKind.ESNext, moduleResolution: ts.ModuleResolutionKind.Bundler };
}

function tsExtensionOf(file: string): ts.Extension {
  if (file.endsWith(".tsx")) return ts.Extension.Tsx;
  if (file.endsWith(".jsx")) return ts.Extension.Jsx;
  if (file.endsWith(".mjs")) return ts.Extension.Mjs;
  if (file.endsWith(".cjs")) return ts.Extension.Cjs;
  if (file.endsWith(".js")) return ts.Extension.Js;
  if (file.endsWith(".mts")) return ts.Extension.Mts;
  if (file.endsWith(".cts")) return ts.Extension.Cts;
  return ts.Extension.Ts;
}

function installResolverHook(
  host: ts.CompilerHost,
  resolver: ModuleResolver,
  relOf: (fileName: string) => string | null,
  absOf: (rel: string) => string,
): void {
  host.resolveModuleNameLiterals = (literals, containingFile, redirectedReference, options, containingSourceFile) => {
    const fromRel = relOf(containingFile);
    return literals.map((lit) => {
      if (fromRel !== null) {
        const r = resolver.resolve(fromRel, lit.text);
        if (r.kind === "file" && !r.queryTransform) {
          const resolvedFileName = absOf(r.rel);
          return {
            resolvedModule: { resolvedFileName, extension: tsExtensionOf(resolvedFileName), isExternalLibraryImport: false },
          };
        }
      }
      return ts.resolveModuleName(
        lit.text,
        containingFile,
        options,
        host,
        undefined,
        redirectedReference,
        ts.getModeForUsageLocation(containingSourceFile, lit, options),
      );
    });
  };
}

const NON_SYMBOL_DECL_KINDS = new Set(["initializer", "reexport", "default_export", "cjs_export"]);

interface ExportableDecl {
  symbolId: string;
  displayName: string;
  namespace: string;
  kind: string;
  exported: boolean;
  isDefault?: boolean | undefined;
  defaultAlias?: string | null | undefined;
  extraExportedNames?: string[] | undefined;
  cjsExports?: CjsExport[] | undefined;
  cjsOpaque?: boolean | undefined;
}

function buildModuleExports(
  decls: readonly ExportableDecl[],
  reexports: ReexportDecl[],
  imports: Map<string, ImportBinding>,
  ambientExports?: ReadonlySet<string>,
): ModuleExports {
  const local = new Map<string, ExportTarget[]>();
  const declMap = new Map<string, ExportTarget[]>();
  const add = (m: Map<string, ExportTarget[]>, k: string, t: ExportTarget): void => {
    const list = m.get(k);
    if (list) list.push(t);
    else m.set(k, [t]);
  };
  for (const d of decls) {
    if (!NON_SYMBOL_DECL_KINDS.has(d.kind)) {
      const t = { id: d.symbolId, ns: d.namespace };
      const name = bindingNameOf(d.displayName);
      add(declMap, name, t);
      if (d.exported) add(local, name, t);
      if (d.isDefault) add(local, "default", t);
    }
    for (const n of d.extraExportedNames ?? []) {
      if (!local.has(n)) local.set(n, []);
    }
  }
  for (const d of decls) {
    if (d.kind !== "default_export" || local.has("default")) continue;
    local.set("default", (d.defaultAlias ? declMap.get(d.defaultAlias) : undefined) ?? []);
  }
  // CommonJS: `exports.x = ...` / `module.exports = { ... }` (later assignments win, like at runtime);
  // `require()` of the module (ESM `default`) is `module.exports` itself.
  let cjs = false;
  let opaque = false;
  for (const d of decls) {
    if (!d.cjsExports) continue;
    cjs = true;
    if (d.cjsOpaque) opaque = true;
    for (const e of d.cjsExports) {
      const aliased = e.local ? declMap.get(e.local) : undefined;
      local.set(e.exported, aliased ?? [{ id: d.symbolId, ns: "value" }]);
    }
  }
  if (cjs && !local.has("default")) local.set("default", []);
  const out: ModuleExports = { local, decls: declMap, reexports, imports };
  if (opaque) out.opaque = true;
  if (ambientExports && ambientExports.size > 0) out.ambientExports = ambientExports;
  return out;
}

/**
 * Edges the checker cannot see: uses of names bound by CommonJS `require` declarations or imported
 * from JavaScript modules (CommonJS exports have no declaration symbol), resolved through the export
 * graph. A whole-module `require` (`const m = require("./m")`) resolves `m` to `module.exports`.
 */
function syntacticBindingEdges(
  used: ReadonlyArray<{ name: string; kind: EdgeKind }>,
  bindings: ReadonlyMap<string, ImportBinding>,
  graph: ExportGraph,
  localNames: ReadonlySet<string>,
  ownId: string,
): DependencyEdge[] {
  const out = new Map<string, DependencyEdge>();
  for (const u of used) {
    if (localNames.has(u.name)) continue;
    const b = bindings.get(u.name);
    if (!b || typeof b.targetRel !== "string" || b.queryTransform) continue;
    if (!b.require && !isJsSourcePath(b.targetRel)) continue;
    const name = b.imported === "*" ? (b.require ? "default" : null) : b.imported;
    if (name === null) continue;
    const inTypePos = u.kind === "TypeRef";
    for (const t of graph.resolveExport(b.targetRel, name) ?? []) {
      if (t.id === ownId) continue;
      if (inTypePos && t.ns === "value") continue;
      if (!inTypePos && t.ns === "type") continue;
      out.set(`${t.id}:${u.kind}`, { to: t.id, kind: u.kind });
    }
  }
  return Array.from(out.values());
}

/**
 * Edges for bundler query-transformed imports of internal source files (`./worker.ts?raw`,
 * `./worker.ts?worker`): the bundler synthesizes the module's exports from the whole target file,
 * so referencing the binding depends on every live declaration in that file (preserving impact).
 */
function queryTransformEdges(
  used: ReadonlyArray<{ name: string; kind: EdgeKind }>,
  bindings: ReadonlyMap<string, ImportBinding>,
  targetDeclsOf: (rel: string) => readonly ExportableDecl[] | undefined,
  localNames: ReadonlySet<string>,
  ownId: string,
): DependencyEdge[] {
  const out = new Map<string, DependencyEdge>();
  for (const u of used) {
    if (localNames.has(u.name)) continue;
    const b = bindings.get(u.name);
    if (!b || !b.queryTransform || typeof b.targetRel !== "string") continue;
    const decls = targetDeclsOf(b.targetRel);
    if (!decls) continue;
    for (const d of decls) {
      if (d.symbolId === ownId) continue;
      out.set(`${d.symbolId}:References`, { to: d.symbolId, kind: "References" });
    }
  }
  return Array.from(out.values());
}

function localDeclNames(decls: readonly ExportableDecl[]): Set<string> {
  const out = new Set<string>();
  for (const d of decls) {
    if (!NON_SYMBOL_DECL_KINDS.has(d.kind)) out.add(bindingNameOf(d.displayName));
    for (const n of d.extraExportedNames ?? []) out.add(n);
  }
  return out;
}

function isNonReferenceName(node: ts.Identifier): boolean {
  const p = node.parent;
  if (!p) return false;
  if (ts.isPropertyAccessExpression(p) && p.name === node) return true;
  if (ts.isQualifiedName(p) && p.right === node) return true;
  if (
    (ts.isPropertyAssignment(p) ||
      ts.isPropertyDeclaration(p) ||
      ts.isPropertySignature(p) ||
      ts.isMethodDeclaration(p) ||
      ts.isMethodSignature(p) ||
      ts.isGetAccessorDeclaration(p) ||
      ts.isSetAccessorDeclaration(p) ||
      ts.isEnumMember(p)) &&
    p.name === node
  ) {
    return true;
  }
  if (ts.isJsxAttribute(p) && p.name === node) return true;
  if (ts.isBindingElement(p) && p.propertyName === node) return true;
  if (ts.isExportSpecifier(p) && p.propertyName !== undefined && p.name === node) return true;
  if (ts.isLabeledStatement(p) || ts.isBreakOrContinueStatement(p)) return true;
  return false;
}

function edgeKindAt(node: ts.Identifier): EdgeKind {
  if (isInTypePosition(node)) return "TypeRef";
  const p = node.parent;
  if ((ts.isCallExpression(p) || ts.isNewExpression(p)) && p.expression === node) return "Calls";
  if (ts.isTaggedTemplateExpression(p) && p.tag === node) return "Calls";
  return "References";
}

function usedIdentifiers(declNode: ts.Node): Array<{ name: string; kind: EdgeKind }> {
  const seen = new Map<string, { name: string; kind: EdgeKind }>();
  const ownName = isNamedDeclNode(declNode) ? declNode.name : undefined;
  const visit = (node: ts.Node): void => {
    // `export ... from` names belong to the target module: resolved through the export graph.
    if (ts.isExportDeclaration(node) && node.moduleSpecifier) return;
    if (ts.isIdentifier(node) && node !== ownName && !isNonReferenceName(node)) {
      const kind = edgeKindAt(node);
      const key = `${node.text}:${kind}`;
      if (!seen.has(key)) seen.set(key, { name: node.text, kind });
    }
    ts.forEachChild(node, visit);
  };
  visit(declNode);
  return Array.from(seen.values());
}

function unresolvedUseEdges(
  used: ReadonlyArray<{ name: string; kind: EdgeKind }>,
  unresolved: ReadonlyMap<string, string>,
  localNames: ReadonlySet<string>,
): DependencyEdge[] {
  if (unresolved.size === 0) return [];
  const out = new Map<string, DependencyEdge>();
  for (const u of used) {
    if (localNames.has(u.name)) continue;
    const key = unresolved.get(u.name);
    if (key) out.set(key, { to: key, kind: "Unresolved" });
  }
  return Array.from(out.values());
}

function reexportEdges(
  res: readonly ReexportDecl[],
  graph: ExportGraph,
): { resolved: DependencyEdge[]; unresolved: DependencyEdge[] } {
  const resolved = new Map<string, DependencyEdge>();
  const unresolved = new Map<string, DependencyEdge>();
  for (const re of res) {
    if (re.targetRel === undefined || re.external || re.queryTransform) continue;
    if (re.targetRel === null) {
      const names = re.star ? ["*"] : re.names.map((n) => n.imported);
      for (const n of names) {
        const key = `${re.spec}#${n}`;
        unresolved.set(key, { to: key, kind: "Unresolved" });
      }
      continue;
    }
    if (re.star) continue;
    for (const n of re.names) {
      const targets = graph.resolveExport(re.targetRel, n.imported);
      if (targets === null) {
        const key = `${re.spec}#${n.imported}`;
        unresolved.set(key, { to: key, kind: "Unresolved" });
        continue;
      }
      for (const t of targets) {
        if (t.ns !== "type") resolved.set(t.id, { to: t.id, kind: "References" });
      }
    }
  }
  return { resolved: Array.from(resolved.values()), unresolved: Array.from(unresolved.values()) };
}

export function importRepo(repoRoot: string, paths?: string[]): Snapshot {
  const absRoot = resolveRepoRoot(repoRoot);
  configuredRepoRoot = absRoot;
  resetWorkspaceConfig(absRoot);
  const files = collectTsFiles(absRoot, paths);
  repoImportExtStyle(getWorkspaceConfig(absRoot), files);

  const streaming = files.length > streamingThreshold();
  lastImportUsedSyntacticContracts = streaming;
  if (streaming) {
    return importRepoStreaming(absRoot, files);
  }
  return importRepoFullChecker(absRoot, files, files);
}

export function importFiles(repoRoot: string, relPaths: string[], workspacePaths?: string[]): Snapshot {
  const absRoot = resolveRepoRoot(repoRoot);
  refreshRepoConfigIfChanged(absRoot);
  const workspace = workspacePaths === undefined ? undefined : new Set(workspacePaths);
  const declarations = selectSourceFiles(absRoot, relPaths, (rel) => isTsDeclarationPath(rel) && (workspace?.has(rel) ?? true));
  const allFiles = [...collectTsFiles(absRoot, workspacePaths), ...declarations].sort();
  const permitted = new Set(allFiles);
  const wanted = new Set(selectSourceFiles(absRoot, relPaths, (rel) => isSourcePath(rel) || isTsDeclarationPath(rel))
    .filter((file) => permitted.has(file)));
  if (wanted.size === 0) return { snapshot_id: computeSnapshotId({}, {}), symbols: {}, containers: {} };

  // Mode follows WHOLE-repo size so contracts match what a full `importRepo` would produce.
  const streaming = allFiles.length > streamingThreshold();
  lastImportUsedSyntacticContracts = streaming;
  if (streaming) {
    return importRepoStreaming(absRoot, allFiles, wanted);
  }
  return importRepoFullChecker(absRoot, Array.from(wanted).sort(), allFiles, wanted);
}

function importRepoFullChecker(
  absRoot: string,
  rootFiles: string[],
  allFiles: string[],
  emitOnly?: Set<string>,
): Snapshot {
  const cfg = getWorkspaceConfig(absRoot);
  const relOfAbs = (f: string): string | null => {
    const rel = toPosix(path.relative(absRoot, path.resolve(f)));
    return rel.startsWith("..") || path.isAbsolute(rel) ? null : rel;
  };
  const allRel = new Set<string>();
  for (const f of allFiles) {
    const rel = relOfAbs(f);
    if (rel !== null) allRel.add(rel);
  }
  discoverWorkspacePackages(cfg, allRel);
  const resolver = new ModuleResolver(allRel, cfg, absRoot);

  const options: ts.CompilerOptions = {
    target: ts.ScriptTarget.ES2022,
    ...moduleKindOptions(cfg),
    jsx: ts.JsxEmit.ReactJSX,
    strict: true,
    noEmit: true,
    skipLibCheck: true,
    allowJs: true,
    checkJs: cfg.checkJs ?? false,
  };
  const host = ts.createCompilerHost(options);
  installResolverHook(host, resolver, relOfAbs, (rel) => path.join(absRoot, rel));

  let program = ts.createProgram(rootFiles, options, host);
  let checker = program.getTypeChecker();
  // Incremental mode: index every in-repo source file the program loaded (for edge resolution), but
  // emit containers/symbols only for `emitOnly`. Also pull in internal targets of sibling `.d.ts`
  // re-exports (since `installResolverHook` loads the `.js` sibling rather than the `.d.ts`).
  const programRepoFiles = (prog: ts.Program): string[] =>
    prog
      .getSourceFiles()
      .map((source) => path.resolve(source.fileName))
      .filter((file) => {
        const rel = relOfAbs(file);
        return rel !== null && allRel.has(rel);
      })
      .sort();

  let files = emitOnly ? programRepoFiles(program) : rootFiles;
  if (emitOnly) {
    const loadedAbs = new Set(files);
    const extraRoots: string[] = [];
    const seenExtra = new Set<string>();
    const enqueueExtra = (targetRel: string): void => {
      const abs = path.resolve(absRoot, targetRel);
      if (!loadedAbs.has(abs) && !seenExtra.has(abs)) {
        seenExtra.add(abs);
        extraRoots.push(abs);
        queue.push(targetRel);
      }
    };
    const queue = files.map((f) => relOfAbs(f)).filter((r): r is string => r !== null);
    while (queue.length > 0) {
      const rel = queue.pop()!;
      const sib = siblingDeclarationExports(rel, resolver);
      if (sib) {
        for (const re of sib.reexports) {
          if (typeof re.targetRel === "string") enqueueExtra(re.targetRel);
        }
      }
      const sf = program.getSourceFile(path.resolve(absRoot, rel));
      if (sf) {
        for (const b of importBindingsOf(sf, rel, resolver).values()) {
          if (b.queryTransform && typeof b.targetRel === "string") enqueueExtra(b.targetRel);
        }
      }
    }
    if (extraRoots.length > 0) {
      program = ts.createProgram([...rootFiles, ...extraRoots], options, host);
      checker = program.getTypeChecker();
      files = programRepoFiles(program);
    }
  }

  interface FileInfo {
    sf: ts.SourceFile;
    relPath: string;
    ctrId: string;
    decls: ExtractedDecl[];
    directives: string[];
    imports: Map<string, ImportBinding>;
    requireImports: Set<ts.Statement>;
  }
  const declsByFile = new Map<string, FileInfo>();
  const tsSymToSaceIds = new Map<ts.Symbol, string[]>();
  const declById = new Map<string, ExtractedDecl>();
  const ctrExportedNames = new Map<string, Set<string>>();
  const moduleExportsByRel = new Map<string, ModuleExports>();

  for (const absFile of files) {
    const sf = program.getSourceFile(absFile);
    if (!sf) continue;
    const relPath = toPosix(path.relative(absRoot, absFile));
    const ctrId = containerIdForRel(relPath);

    const { decls, directives, requireImports } = extractTopLevelDecls(sf, relPath, checker);
    const imports = importBindingsOf(sf, relPath, resolver);
    const siblingDecl = siblingDeclarationExports(relPath, resolver);
    const reexports = siblingDecl
      ? [...reexportsOf(sf.statements, relPath, resolver), ...siblingDecl.reexports]
      : reexportsOf(sf.statements, relPath, resolver);
    declsByFile.set(absFile, { sf, relPath, ctrId, decls, directives, imports, requireImports });
    moduleExportsByRel.set(relPath, buildModuleExports(decls, reexports, imports, siblingDecl?.names));

    const expNames = new Set<string>();
    for (const d of decls) {
      declById.set(d.symbolId, d);
      if (d.exported) expNames.add(bindingNameOf(d.displayName));

      if (isNamedDeclNode(d.node) && d.node.name) {
        const tsSym = checker.getSymbolAtLocation(d.node.name);
        if (tsSym) {
          const list = tsSymToSaceIds.get(tsSym) ?? [];
          list.push(d.symbolId);
          tsSymToSaceIds.set(tsSym, list);
        }
      }
    }
    ctrExportedNames.set(ctrId, expNames);
  }
  const declsByRel = new Map<string, ExtractedDecl[]>();
  for (const [, info] of declsByFile) declsByRel.set(info.relPath, info.decls);
  const graph = new ExportGraph(
    (rel) => moduleExportsByRel.get(rel),
    (fromRel, spec) => resolver.resolveExternalExports(fromRel, spec),
  );

  const symbols: Record<string, SymbolVersion> = {};
  const containers: Record<string, Container> = {};

  for (const [absFile, { sf, relPath, ctrId, decls, directives, imports, requireImports }] of declsByFile.entries()) {
    if (emitOnly && !emitOnly.has(path.resolve(absFile))) continue;
    const depOrder: DepOrderEntry[] = [];
    const seenDeps = new Set<string>();
    const addDep = (target: string, sideEffectOnly: boolean): void => {
      if (seenDeps.has(target)) return;
      seenDeps.add(target);
      depOrder.push({ container_id: target, side_effect_only: sideEffectOnly });
    };
    const externalImports: string[] = [...directives];
    const js = isJsSourcePath(relPath);

    for (const stmt of sf.statements) {
      if (requireImports.has(stmt)) {
        // CommonJS `require` import line: always verbatim, its resolved targets join `dep_order`.
        externalImports.push(normalizeDeclarationText(stmt.getText(sf)));
        for (const b of requireBindingsOf(stmt) ?? []) {
          const r = resolver.resolve(relPath, b.spec);
          if (r.kind === "file") addDep(containerIdForRel(r.rel), false);
        }
        continue;
      }
      if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
      const spec = stmt.moduleSpecifier.text;
      const r = resolver.resolve(relPath, spec);
      const rawImport = normalizeDeclarationText(stmt.getText(sf));

      if (r.kind !== "file") {
        // External package, `node:*` builtin, or an unresolvable relative / workspace import.
        externalImports.push(rawImport);
        continue;
      }
      const targetCtr = containerIdForRel(r.rel);

      if (!stmt.importClause) {
        if (isRelativeSpecifier(spec) && /\.[cm]?tsx?$/.test(spec)) {
          // `import "./setup.ts";` stays verbatim like every explicit TS-extension specifier; the
          // dependency is kept, but not as side-effect-only (projection would emit it again).
          externalImports.push(rawImport);
          addDep(targetCtr, false);
          continue;
        }
        // Local side-effect import (`import "./polyfill.js";`)
        addDep(targetCtr, true);
        continue;
      }

      // JavaScript keeps every import line verbatim (quote style, semicolons, specifier extension).
      const simpleNames = js ? null : isSimpleDerivableNamedImport(stmt);
      const targetExports = ctrExportedNames.get(targetCtr);
      // An explicit `.ts` / `.tsx` / `.mts` / `.cts` specifier (Node 24 type stripping,
      // `allowImportingTsExtensions`, `rewriteRelativeImportExtensions`) stays verbatim: derived
      // imports would be re-spelled in the repo-wide style (`./assets.js`).
      const derivable =
        !r.queryTransform &&
        isRelativeSpecifier(spec) &&
        !/\.[cm]?tsx?$/.test(spec) &&
        simpleNames !== null &&
        targetExports !== undefined &&
        simpleNames.length > 0 &&
        simpleNames.every((n) => targetExports.has(n));

      if (!derivable) {
        // Default, namespace (`* as X`), aliased (`A as B`), workspace alias, or barrel -> verbatim!
        externalImports.push(rawImport);
      }
      // Every resolved target joins `dep_order` (projection emits nothing for entries without
      // runtime names), so dependency-closure slices always carry barrels and alias targets.
      addDep(targetCtr, false);
    }
    const ownReexports = moduleExportsByRel.get(relPath)?.reexports ?? [];
    for (const re of ownReexports) {
      if (typeof re.targetRel === "string") addDep(containerIdForRel(re.targetRel), false);
    }

    const localNames = localDeclNames(decls);
    const unresolved = unresolvedBindings(imports, graph, localNames);

    const members: string[] = [];
    for (const d of decls) {
      members.push(d.symbolId);
      const edgeMap = new Map<string, DependencyEdge>();
      for (const n of declNodes(d)) {
        for (const e of checkerRefsForDecl(n, d.symbolId, checker, tsSymToSaceIds, (tid) => declById.get(tid)?.namespace)) {
          edgeMap.set(`${e.to}:${e.kind}`, e);
        }
      }
      const used = usedIdentifiersOfDecl(d);
      if (unresolved.size > 0) {
        for (const e of unresolvedUseEdges(used, unresolved, localNames)) {
          edgeMap.set(`${e.to}:${e.kind}`, e);
        }
      }
      for (const e of syntacticBindingEdges(used, imports, graph, localNames, d.symbolId)) {
        edgeMap.set(`${e.to}:${e.kind}`, e);
      }
      for (const e of queryTransformEdges(used, imports, (r) => declsByRel.get(r), localNames, d.symbolId)) {
        edgeMap.set(`${e.to}:${e.kind}`, e);
      }
      if (ts.isExportDeclaration(d.node)) {
        for (const e of reexportEdges(reexportsOf([d.node], relPath, resolver), graph).unresolved) {
          edgeMap.set(`${e.to}:${e.kind}`, e);
        }
      }
      const baseRecord = {
        symbol_id: d.symbolId,
        alive: true,
        language: "typescript",
        kind: d.kind,
        display_name: d.displayName,
        namespace: d.namespace,
        container_id: ctrId,
        parent_id: null,
        visibility: d.exported ? "exported" : "private",
        body: d.bodyText,
        doc: d.doc,
        contract: makeContract(d.contractSurface),
        refs: sortEdges(edgeMap.values()),
        order_rank: d.orderRank,
        // Exact original-source line (in no hash; the Rust `SymbolVersion` wire type drops it today).
        source_line: d.sourceLine,
        body_commit: "",
        meta_commit: "",
        last_commit: "",
        sym_ver: 0,
      };
      const hashes = computeVersionHash(baseRecord);
      symbols[d.symbolId] = { ...baseRecord, ...hashes };
    }

    const ctrBase = {
      container_id: ctrId,
      language: "typescript",
      kind: "module",
      path_meta: relPath,
      members,
      dep_order: depOrder,
      external_imports: externalImports,
      ordering_sensitive: true,
      order_ver: 0,
    };
    containers[ctrId] = {
      ...ctrBase,
      container_hash: computeContainerHash(ctrBase),
    };
  }

  return {
    snapshot_id: computeSnapshotId(symbols, containers),
    symbols,
    containers,
  };
}

function isNamedDeclNode(node: ts.Node): node is
  | ts.FunctionDeclaration
  | ts.InterfaceDeclaration
  | ts.TypeAliasDeclaration
  | ts.ClassDeclaration
  | ts.EnumDeclaration
  | ts.VariableDeclaration {
  return (
    ts.isFunctionDeclaration(node) ||
    ts.isInterfaceDeclaration(node) ||
    ts.isTypeAliasDeclaration(node) ||
    ts.isClassDeclaration(node) ||
    ts.isEnumDeclaration(node) ||
    ts.isVariableDeclaration(node)
  );
}

function checkerRefsForDecl(
  declNode: ts.Node,
  ownId: string,
  checker: ts.TypeChecker,
  tsSymToSaceIds: Map<ts.Symbol, string[]>,
  namespaceOf: (saceId: string) => string | undefined,
): DependencyEdge[] {
  const edgeMap = new Map<string, DependencyEdge>();
  const visit = (node: ts.Node): void => {
    if (ts.isIdentifier(node)) {
      const isOwnName = isNamedDeclNode(declNode) && declNode.name === node;
      if (!isOwnName) {
        // `{ helper }` names the local `helper` (the checker's symbol there is the property).
        let sym =
          ts.isShorthandPropertyAssignment(node.parent) && node.parent.name === node
            ? checker.getShorthandAssignmentValueSymbol(node.parent)
            : checker.getSymbolAtLocation(node);
        if (sym && (sym.flags & ts.SymbolFlags.Alias) !== 0) {
          sym = checker.getAliasedSymbol(sym);
        }
        const targetIds = sym ? tsSymToSaceIds.get(sym) : undefined;
        if (targetIds) {
          const inTypePos = isInTypePosition(node);
          const edgeKind = edgeKindAt(node);
          for (const tid of targetIds) {
            if (tid === ownId) continue;
            const ns = namespaceOf(tid);
            if (inTypePos && ns === "value") continue;
            if (!inTypePos && ns === "type") continue;
            edgeMap.set(`${tid}:${edgeKind}`, { to: tid, kind: edgeKind });
          }
        }
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(declNode);
  return sortEdges(edgeMap.values());
}

function importRepoStreaming(absRoot: string, files: string[], emitOnly?: Set<string>): Snapshot {
  const cfg = getWorkspaceConfig(absRoot);
  const allRel = new Set<string>();
  const absByRel = new Map<string, string>();
  const relList: string[] = [];
  for (const absFile of files) {
    const rel = toPosix(path.relative(absRoot, absFile));
    allRel.add(rel);
    absByRel.set(rel, path.resolve(absFile));
    relList.push(rel);
  }
  discoverWorkspacePackages(cfg, allRel);
  const resolver = new ModuleResolver(allRel, cfg, absRoot);

  interface PendingDecl extends ExportableDecl {
    bodyText: string;
    doc: string;
    contractSurface: string;
    orderRank: number;
    sourceLine: number;
    usedIdents: Array<{ name: string; kind: EdgeKind }>;
    /** `export ... from` facts of a `reexport` declaration. */
    ownReexports: ReexportDecl[];
  }

  interface PendingImport {
    raw: string;
    spec: string;
    targetRel: string | null | undefined;
    isTypeOnly: boolean;
    sideEffectOnly: boolean;
    simpleNames: string[] | null;
    /** Bundler query transform on an internal source file (always verbatim). */
    queryTransform?: boolean;
    /** Resolved targets of a CommonJS `require` import line (kept verbatim). */
    deps?: string[];
  }

  interface PendingFile {
    absFile: string;
    relPath: string;
    ctrId: string;
    directives: string[];
    decls: PendingDecl[];
    imports: PendingImport[];
    bindings: Map<string, ImportBinding>;
    reexports: ReexportDecl[];
    ambientExports?: ReadonlySet<string> | undefined;
  }

  const parsed = new Map<string, PendingFile | null>();
  const parseFile = (rel: string): PendingFile | null => {
    const cached = parsed.get(rel);
    if (cached !== undefined) return cached;
    const absFile = absByRel.get(rel)!;
    let text: string;
    try {
      text = fs.readFileSync(absFile, "utf8");
    } catch {
      parsed.set(rel, null);
      return null;
    }
    const sf = ts.createSourceFile(absFile, text, ts.ScriptTarget.ES2022, true, scriptKindOf(absFile));
    const { decls, directives, requireImports } = extractTopLevelDecls(sf, rel);
    const js = isJsSourcePath(rel);
    const pendingDecls: PendingDecl[] = decls.map((d) => ({
      symbolId: d.symbolId,
      displayName: d.displayName,
      namespace: d.namespace,
      kind: d.kind,
      exported: d.exported,
      isDefault: d.isDefault,
      defaultAlias: d.defaultAlias,
      extraExportedNames: d.extraExportedNames,
      cjsExports: d.cjsExports,
      cjsOpaque: d.cjsOpaque,
      bodyText: d.bodyText,
      doc: d.doc,
      contractSurface: d.contractSurface,
      orderRank: d.orderRank,
      sourceLine: d.sourceLine,
      usedIdents: usedIdentifiersOfDecl(d),
      ownReexports: ts.isExportDeclaration(d.node) ? reexportsOf([d.node], rel, resolver) : [],
    }));

    const imports: PendingImport[] = [];
    for (const stmt of sf.statements) {
      if (requireImports.has(stmt)) {
        const reqs = requireBindingsOf(stmt) ?? [];
        const deps: string[] = [];
        for (const b of reqs) {
          const r = resolver.resolve(rel, b.spec);
          if (r.kind === "file") deps.push(r.rel);
        }
        imports.push({
          raw: normalizeDeclarationText(stmt.getText(sf)),
          spec: reqs[0]?.spec ?? "",
          targetRel: undefined, // always verbatim
          isTypeOnly: false,
          sideEffectOnly: false,
          simpleNames: null,
          deps,
        });
        continue;
      }
      if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
      const spec = stmt.moduleSpecifier.text;
      const r = resolver.resolve(rel, spec);
      imports.push({
        raw: normalizeDeclarationText(stmt.getText(sf)),
        spec,
        targetRel: r.kind === "file" ? r.rel : r.kind === "unresolved" ? null : undefined,
        isTypeOnly: Boolean(stmt.importClause?.isTypeOnly),
        sideEffectOnly: !stmt.importClause,
        // JavaScript keeps every import line verbatim.
        simpleNames: js ? null : isSimpleDerivableNamedImport(stmt),
        ...(r.kind === "file" && r.queryTransform ? { queryTransform: true } : {}),
      });
    }
    const siblingDecl = siblingDeclarationExports(rel, resolver);
    const reexports = siblingDecl
      ? [...reexportsOf(sf.statements, rel, resolver), ...siblingDecl.reexports]
      : reexportsOf(sf.statements, rel, resolver);
    const pf: PendingFile = {
      absFile,
      relPath: rel,
      ctrId: containerIdForRel(rel),
      directives,
      decls: pendingDecls,
      imports,
      bindings: importBindingsOf(sf, rel, resolver),
      reexports,
      ambientExports: siblingDecl?.names,
    };
    parsed.set(rel, pf);
    // `sf` goes out of scope here and can be garbage-collected immediately!
    return pf;
  };

  // Incremental mode: parse the emitted files, their direct import targets, and (transitively) the
  // barrels those re-export through — never the whole repo.
  let emitRels: string[];
  if (emitOnly) {
    const emitSet = new Set<string>();
    for (const rel of relList) {
      if (emitOnly.has(absByRel.get(rel)!)) emitSet.add(rel);
    }
    emitRels = relList.filter((r) => emitSet.has(r));
    const queue = [...emitRels];
    const queued = new Set(queue);
    while (queue.length > 0) {
      const rel = queue.pop()!;
      const pf = parseFile(rel);
      if (!pf) continue;
      if (!emitSet.has(rel) && pf.reexports.length === 0) continue;
      const next = [
        ...pf.imports.map((i) => i.targetRel),
        ...pf.imports.flatMap((i) => i.deps ?? []),
        ...pf.reexports.map((r) => r.targetRel),
      ];
      for (const t of next) {
        if (typeof t === "string" && !queued.has(t)) {
          queued.add(t);
          queue.push(t);
        }
      }
    }
  } else {
    emitRels = relList;
    for (const rel of relList) parseFile(rel);
  }

  const moduleExportsCache = new Map<string, ModuleExports>();
  const graph = new ExportGraph(
    (rel) => {
      const hit = moduleExportsCache.get(rel);
      if (hit) return hit;
      const pf = parsed.get(rel);
      if (!pf) return undefined;
      const me = buildModuleExports(pf.decls, pf.reexports, pf.bindings, pf.ambientExports);
      moduleExportsCache.set(rel, me);
      return me;
    },
    (fromRel, spec) => resolver.resolveExternalExports(fromRel, spec),
  );
  const ownExportNamesCache = new Map<string, Set<string> | undefined>();
  const ownExportNames = (rel: string): Set<string> | undefined => {
    if (ownExportNamesCache.has(rel)) return ownExportNamesCache.get(rel);
    const target = parsed.get(rel);
    const names = target ? new Set(target.decls.filter((d) => d.exported).map((d) => bindingNameOf(d.displayName))) : undefined;
    ownExportNamesCache.set(rel, names);
    return names;
  };

  // Pass 2: Link edges + classify external_imports vs derived dep_order
  const symbols: Record<string, SymbolVersion> = {};
  const containers: Record<string, Container> = {};

  for (const rel of emitRels) {
    const pf = parsed.get(rel);
    if (!pf) continue;
    const depOrder: DepOrderEntry[] = [];
    const seenDeps = new Set<string>();
    const addDep = (target: string, sideEffectOnly: boolean): void => {
      if (seenDeps.has(target)) return;
      seenDeps.add(target);
      depOrder.push({ container_id: target, side_effect_only: sideEffectOnly });
    };
    const externalImports: string[] = [...pf.directives];

    for (const imp of pf.imports) {
      if (typeof imp.targetRel !== "string") {
        externalImports.push(imp.raw);
        for (const t of imp.deps ?? []) addDep(containerIdForRel(t), false);
        continue;
      }
      const targetCtr = containerIdForRel(imp.targetRel);
      if (imp.sideEffectOnly) {
        if (isRelativeSpecifier(imp.spec) && /\.[cm]?tsx?$/.test(imp.spec)) {
          // Verbatim, not side-effect-only (see `importRepoFullChecker`).
          externalImports.push(imp.raw);
          addDep(targetCtr, false);
          continue;
        }
        addDep(targetCtr, true);
        continue;
      }
      const targetOwnExports = ownExportNames(imp.targetRel);
      // Explicit TS-extension specifiers stay verbatim (see `importRepoFullChecker`).
      const derivable =
        !imp.queryTransform &&
        isRelativeSpecifier(imp.spec) &&
        !/\.[cm]?tsx?$/.test(imp.spec) &&
        imp.simpleNames !== null &&
        targetOwnExports !== undefined &&
        imp.simpleNames.length > 0 &&
        imp.simpleNames.every((n) => targetOwnExports.has(n));
      if (!derivable) externalImports.push(imp.raw);
      addDep(targetCtr, false);
    }
    for (const re of pf.reexports) {
      if (typeof re.targetRel === "string") addDep(containerIdForRel(re.targetRel), false);
    }

    const importedLookup = new Map<string, ExportTarget[]>();
    for (const [local, b] of pf.bindings) {
      if (typeof b.targetRel !== "string" || b.queryTransform) continue;
      // A whole-module CommonJS `require` binds `module.exports` (the ESM `default`).
      const imported = b.imported === "*" ? (b.require ? "default" : null) : b.imported;
      if (imported === null) continue;
      const hits = graph.resolveExport(b.targetRel, imported);
      if (hits && hits.length > 0) importedLookup.set(local, hits);
    }

    const localLookup = new Map<string, ExportTarget[]>();
    for (const d of pf.decls) {
      const name = bindingNameOf(d.displayName);
      const list = localLookup.get(name) ?? [];
      list.push({ id: d.symbolId, ns: d.namespace });
      localLookup.set(name, list);
    }
    const localNames = localDeclNames(pf.decls);
    const unresolved = unresolvedBindings(pf.bindings, graph, localNames);

    const members: string[] = [];
    for (const d of pf.decls) {
      members.push(d.symbolId);
      const edgeMap = new Map<string, DependencyEdge>();

      for (const u of d.usedIdents) {
        const targets = localLookup.get(u.name) ?? importedLookup.get(u.name);
        if (!targets) continue;
        const inTypePos = u.kind === "TypeRef";
        for (const t of targets) {
          if (t.id === d.symbolId) continue;
          if (inTypePos && t.ns === "value") continue;
          if (!inTypePos && t.ns === "type") continue;
          edgeMap.set(`${t.id}:${u.kind}`, { to: t.id, kind: u.kind });
        }
      }
      for (const e of unresolvedUseEdges(d.usedIdents, unresolved, localNames)) {
        edgeMap.set(`${e.to}:${e.kind}`, e);
      }
      for (const e of queryTransformEdges(d.usedIdents, pf.bindings, (r) => parsed.get(r)?.decls, localNames, d.symbolId)) {
        edgeMap.set(`${e.to}:${e.kind}`, e);
      }
      if (d.ownReexports.length > 0) {
        const re = reexportEdges(d.ownReexports, graph);
        for (const e of [...re.resolved, ...re.unresolved]) edgeMap.set(`${e.to}:${e.kind}`, e);
      }

      const baseRecord = {
        symbol_id: d.symbolId,
        alive: true,
        language: "typescript",
        kind: d.kind,
        display_name: d.displayName,
        namespace: d.namespace,
        container_id: pf.ctrId,
        parent_id: null,
        visibility: d.exported ? "exported" : "private",
        body: d.bodyText,
        doc: d.doc,
        contract: makeContract(d.contractSurface),
        refs: sortEdges(edgeMap.values()),
        order_rank: d.orderRank,
        // Exact original-source line (in no hash; the Rust `SymbolVersion` wire type drops it today).
        source_line: d.sourceLine,
        body_commit: "",
        meta_commit: "",
        last_commit: "",
        sym_ver: 0,
      };
      const hashes = computeVersionHash(baseRecord);
      symbols[d.symbolId] = { ...baseRecord, ...hashes };
    }

    const ctrBase = {
      container_id: pf.ctrId,
      language: "typescript",
      kind: "module",
      path_meta: pf.relPath,
      members,
      dep_order: depOrder,
      external_imports: externalImports,
      ordering_sensitive: true,
      order_ver: 0,
    };
    containers[pf.ctrId] = {
      ...ctrBase,
      container_hash: computeContainerHash(ctrBase),
    };
  }

  return {
    snapshot_id: computeSnapshotId(symbols, containers),
    symbols,
    containers,
  };
}

function isInTypePosition(node: ts.Node): boolean {
  let cur: ts.Node | undefined = node.parent;
  while (cur) {
    if (
      ts.isTypeReferenceNode(cur) ||
      ts.isTypeAliasDeclaration(cur) ||
      ts.isInterfaceDeclaration(cur) ||
      ts.isTypeNode(cur)
    ) {
      return true;
    }
    if (ts.isBlock(cur) || ts.isCallExpression(cur) || ts.isVariableDeclaration(cur)) {
      if (ts.isVariableDeclaration(cur) && cur.type && isDescendant(node, cur.type)) {
        return true;
      }
      return false;
    }
    cur = cur.parent;
  }
  return false;
}

function isDescendant(node: ts.Node, ancestor: ts.Node): boolean {
  let cur: ts.Node | undefined = node;
  while (cur) {
    if (cur === ancestor) return true;
    cur = cur.parent;
  }
  return false;
}

export function projectContainer(snapshot: Snapshot, containerId: string): ProjectedContainer {
  const liveMembers = Object.values(snapshot.symbols).filter(
    (sv) => sv.alive && sv.container_id === containerId,
  );
  return projectContainerMembers(snapshot, containerId, liveMembers, snapshot.snapshot_id);
}

function sortMembersForProjection(members: SymbolVersion[]): SymbolVersion[] {
  return members.sort((a, b) =>
    a.order_rank === b.order_rank ? a.symbol_id.localeCompare(b.symbol_id) : a.order_rank - b.order_rank,
  );
}

function projectContainerMembers(
  snapshot: Snapshot,
  containerId: string,
  liveMembersUnsorted: SymbolVersion[],
  headerLabel: string | null,
): ProjectedContainer {
  const ctr = snapshot.containers[containerId];
  if (!ctr) {
    throw new Error(`container not found: ${containerId}`);
  }
  const liveMembers = sortMembersForProjection([...liveMembersUnsorted]);

  const externalImports = ctr.external_imports ?? [];
  const headerLines: string[] = [];
  const directives: string[] = [];
  const nonDirectiveExternalImports: string[] = [];
  for (const line of externalImports) {
    const trimmed = line.trim();
    if (isHeaderImportLine(trimmed)) {
      headerLines.push(trimmed);
    } else if (/^["']use\s+\w+["'];?$/.test(trimmed)) {
      directives.push(trimmed);
    } else {
      nonDirectiveExternalImports.push(line);
    }
  }
  const verbatim = verbatimImportBindings(nonDirectiveExternalImports, ctr.path_meta, snapshot);
  const alreadyBound = verbatim.names;
  const jsCtr = isJsSourcePath(ctr.path_meta);
  // Derived intra-repo imports follow the repository's own specifier style: the container's stored
  // relative imports first, then the repo-wide style (tsconfig `moduleResolution` + sampled sources),
  // else NodeNext-style `.js`.
  const cfg = activeWorkspaceConfig();
  const extStyle: ImportExtStyle =
    containerImportExtStyle(nonDirectiveExternalImports) ?? (cfg ? repoImportExtStyle(cfg) : "js");

  // Collect cross-container runtime imports and type-only imports from member `refs`.
  const runtimeImportsByCtr = new Map<string, Set<string>>();
  const typeImportsByCtr = new Map<string, Set<string>>();

  for (const sv of liveMembers) {
    for (const edge of sv.refs) {
      if (edge.kind === "Unresolved") continue;
      const target = snapshot.symbols[edge.to];
      if (!target || !target.alive || target.container_id === containerId) continue;
      const bound = bindingNameOf(target.display_name);
      if (alreadyBound.has(bound)) continue;
      // CommonJS exports are only ever bound by verbatim `require` / `import` lines.
      if (target.kind === "cjs_export") continue;
      const boundHere = verbatim.byCtr.get(target.container_id);
      if (
        boundHere &&
        (boundHere.has(bound) || (boundHere.has("default") && isDefaultExportSymbol(snapshot, target)))
      ) {
        continue;
      }
      if (edge.kind === "TypeRef" || target.namespace === "type") {
        if (jsCtr) continue; // JavaScript has no `import type`

        const set = typeImportsByCtr.get(target.container_id) ?? new Set<string>();
        set.add(bound);
        typeImportsByCtr.set(target.container_id, set);
      } else {
        const set = runtimeImportsByCtr.get(target.container_id) ?? new Set<string>();
        set.add(bound);
        runtimeImportsByCtr.set(target.container_id, set);
      }
    }
  }

  const chunks: string[] = [];
  const maps: SymbolMapEntry[] = [];
  let byteOffset = 0;

  const pushGenerated = (text: string): void => {
    const len = Buffer.byteLength(text, "utf8");
    maps.push({ start_byte: byteOffset, end_byte: byteOffset + len, symbol_id: null, line_offset: 0 });
    chunks.push(text);
    byteOffset += len;
  };

  // Shebang / `@ts-check` header first: both only work at the very top of the file.
  for (const line of headerLines) {
    pushGenerated(`${line}\n`);
  }
  for (const dir of directives) {
    pushGenerated(`${dir}\n`);
  }
  pushGenerated(
    headerLabel === null
      ? `// ${SACE_BANNER_MARKER} — do not edit\n`
      : `// ${SACE_BANNER_MARKER} — snapshot ${headerLabel} — do not edit\n`,
  );

  let emittedHeaderLines = false;
  for (const ext of nonDirectiveExternalImports) {
    pushGenerated(`${ext}\n`);
    emittedHeaderLines = true;
  }

  const emittedRuntime = new Set<string>();
  const orderedRuntimeCtrs: Array<{ id: string; sideEffectOnly: boolean }> = [];
  for (const dep of ctr.dep_order) {
    if (dep.side_effect_only || runtimeImportsByCtr.has(dep.container_id)) {
      orderedRuntimeCtrs.push({ id: dep.container_id, sideEffectOnly: dep.side_effect_only });
      emittedRuntime.add(dep.container_id);
    }
  }
  for (const targetCtrId of Array.from(runtimeImportsByCtr.keys()).sort()) {
    if (!emittedRuntime.has(targetCtrId)) {
      orderedRuntimeCtrs.push({ id: targetCtrId, sideEffectOnly: false });
    }
  }

  for (const entry of orderedRuntimeCtrs) {
    const targetCtr = snapshot.containers[entry.id];
    if (!targetCtr) continue;
    const relSpec = normalizeRelativeImport(ctr.path_meta, targetCtr.path_meta, extStyle);
    const names = Array.from(runtimeImportsByCtr.get(entry.id) ?? []).sort();
    if (names.length === 0 && entry.sideEffectOnly) {
      pushGenerated(`import "${relSpec}";\n`);
      emittedHeaderLines = true;
    } else if (names.length > 0) {
      const typeSet = typeImportsByCtr.get(entry.id);
      if (typeSet) {
        for (const n of names) typeSet.delete(n);
      }
      pushGenerated(`import { ${names.join(", ")} } from "${relSpec}";\n`);
      emittedHeaderLines = true;
    }
  }

  for (const targetCtrId of Array.from(typeImportsByCtr.keys()).sort()) {
    const targetCtr = snapshot.containers[targetCtrId];
    if (!targetCtr) continue;
    const names = Array.from(typeImportsByCtr.get(targetCtrId) ?? []).sort();
    if (names.length === 0) continue;
    const relSpec = normalizeRelativeImport(ctr.path_meta, targetCtr.path_meta, extStyle);
    pushGenerated(`import type { ${names.join(", ")} } from "${relSpec}";\n`);
    emittedHeaderLines = true;
  }

  if (emittedHeaderLines) {
    pushGenerated("\n");
  }

  if (liveMembers.length === 0 && !emittedHeaderLines && !jsCtr) {
    // Keep empty projected TypeScript containers valid ES modules so `export * from "./mod"`
    // barrels and `isolatedModules` importers don't fail with TS2306 when all symbols are tombstoned.
    pushGenerated("export {};\n");
  }

  for (const sv of liveMembers) {
    const bodyWithNewline = `${sv.body}\n\n`;
    const len = Buffer.byteLength(bodyWithNewline, "utf8");
    maps.push({
      start_byte: byteOffset,
      end_byte: byteOffset + len,
      symbol_id: sv.symbol_id,
      line_offset: 1,
    });
    chunks.push(bodyWithNewline);
    byteOffset += len;
  }

  return {
    files: { [ctr.path_meta]: chunks.join("") },
    maps: { [ctr.path_meta]: maps },
  };
}

const VIRTUAL_ROOT = "/virtual";

function virtualCompilerOptions(cfg: WorkspaceConfig | null, hasJs = false): ts.CompilerOptions {
  const options: ts.CompilerOptions = {
    target: ts.ScriptTarget.ES2022,
    ...moduleKindOptions(cfg),
    jsx: ts.JsxEmit.ReactJSX,
    strict: true,
    noEmit: true,
    skipLibCheck: true,
  };
  // JavaScript containers: `allowJs` (else TS refuses them), `checkJs` only when the repo opts in
  // (per-file `// @ts-check` still applies); syntax errors are always reported.
  if (hasJs || cfg?.allowJs) options.allowJs = true;
  if (cfg?.checkJs) options.checkJs = true;
  return options;
}

function snapshotHasJs(snapshot: Snapshot): boolean {
  return Object.values(snapshot.containers).some((c) => isJsSourcePath(c.path_meta));
}

const realSourceFileCache = new Map<string, ts.SourceFile | undefined>();

interface VirtualProgram {
  program: ts.Program;
  virtualFiles: Map<string, string>;
  symbolMaps: Map<string, SymbolMapEntry[]>;
  /** The importers' resolver over the snapshot's container paths (aliases, packages, relative). */
  resolver: ModuleResolver;
}

function buildVirtualProgram(snapshot: Snapshot): VirtualProgram {
  const virtualRoot = VIRTUAL_ROOT;
  const virtualFiles = new Map<string, string>();
  const symbolMaps = new Map<string, SymbolMapEntry[]>();

  for (const ctrId of Object.keys(snapshot.containers).sort()) {
    const proj = projectContainer(snapshot, ctrId);
    for (const [relPath, content] of Object.entries(proj.files)) {
      const vPath = path.posix.join(virtualRoot, relPath);
      virtualFiles.set(vPath, content);
      symbolMaps.set(vPath, proj.maps[relPath] ?? []);
    }
  }

  const cfg = activeWorkspaceConfig();
  const options = virtualCompilerOptions(cfg, snapshotHasJs(snapshot));
  const relPaths = new Set<string>();
  for (const vPath of virtualFiles.keys()) relPaths.add(vPath.slice(virtualRoot.length + 1));
  if (cfg) discoverWorkspacePackages(cfg, relPaths);
  const resolver = new ModuleResolver(relPaths, cfg, configuredRepoRoot);

  const virtualDirs = new Set<string>([virtualRoot]);
  for (const vPath of virtualFiles.keys()) {
    let dir = path.posix.dirname(vPath);
    while (dir.length >= virtualRoot.length) {
      virtualDirs.add(dir);
      const parent = path.posix.dirname(dir);
      if (parent === dir) break;
      dir = parent;
    }
  }

  const defaultHost = ts.createCompilerHost(options);
  const host: ts.CompilerHost = {
    ...defaultHost,
    getCurrentDirectory: () => virtualRoot,
    fileExists: (fileName) => virtualFiles.has(fileName) || defaultHost.fileExists(fileName),
    directoryExists: (dirName) =>
      virtualDirs.has(dirName) || (defaultHost.directoryExists?.(dirName) ?? false),
    realpath: (p) => (virtualFiles.has(p) || virtualDirs.has(p) ? p : (defaultHost.realpath?.(p) ?? p)),
    readFile: (fileName) => virtualFiles.get(fileName) ?? defaultHost.readFile(fileName),
    getSourceFile: (fileName, languageVersion) => {
      const vContent = virtualFiles.get(fileName);
      if (vContent !== undefined) {
        return ts.createSourceFile(fileName, vContent, languageVersion, true, scriptKindOf(fileName));
      }
      const key = `${String(languageVersion)}\0${fileName}`;
      if (realSourceFileCache.has(key)) return realSourceFileCache.get(key);
      const sf = defaultHost.getSourceFile(fileName, languageVersion);
      realSourceFileCache.set(key, sf);
      return sf;
    },
    writeFile: () => {},
  };
  installResolverHook(
    host,
    resolver,
    (fileName) => (fileName.startsWith(`${virtualRoot}/`) ? fileName.slice(virtualRoot.length + 1) : null),
    (rel) => path.posix.join(virtualRoot, rel),
  );

  const rootNames = Array.from(virtualFiles.keys()).sort();
  const program = ts.createProgram(rootNames, options, host);
  return { program, virtualFiles, symbolMaps, resolver };
}

function hasLiveCheckTarget(snapshot: Snapshot, toCheck: string[]): boolean {
  return toCheck.some((sid) => {
    const sv = snapshot.symbols[sid];
    return Boolean(sv && sv.alive && snapshot.containers[sv.container_id]);
  });
}

export function validateScoped(snapshot: Snapshot, toCheck: string[]): Diagnostic[] {
  if (!hasLiveCheckTarget(snapshot, toCheck)) return [];
  refreshRepoConfigIfChanged();

  const virtualRoot = VIRTUAL_ROOT;
  const targetFiles = new Set<string>();

  const checkedSet = new Set(toCheck);
  for (const sid of toCheck) {
    const sv = snapshot.symbols[sid];
    if (sv && sv.alive) {
      const ctr = snapshot.containers[sv.container_id];
      if (ctr) targetFiles.add(path.posix.join(virtualRoot, ctr.path_meta));
    }
  }

  const { program, symbolMaps } = buildVirtualProgram(snapshot);

  const diagnostics: Diagnostic[] = [];
  for (const vPath of Array.from(targetFiles).sort()) {
    const sf = program.getSourceFile(vPath);
    if (!sf) continue;
    const rawDiags = ts.getPreEmitDiagnostics(program, sf);
    const mapEntries = symbolMaps.get(vPath) ?? [];

    for (const d of rawDiags) {
      const pos = d.start ?? 0;
      const text = sf.text;
      const relPath = vPath.slice(virtualRoot.length + 1);
      if (MISSING_MODULE_CODES.has(d.code) && isPreexistingMissingModule(snapshot, relPath, text, pos)) {
        continue;
      }
      if (isLooseJsDiagnostic(relPath, d.code)) continue;
      const bytePos = Buffer.byteLength(text.slice(0, pos), "utf8");
      const hit = mapEntries.find((m) => bytePos >= m.start_byte && bytePos < m.end_byte);
      const symId = hit?.symbol_id ?? "__generated__";

      if (symId !== "__generated__" && !checkedSet.has(symId)) continue;

      let lineInSym = 1;
      if (hit && hit.symbol_id) {
        const beforeInSym = text.slice(
          Buffer.from(text, "utf8").subarray(0, hit.start_byte).toString("utf8").length,
          pos,
        );
        lineInSym = beforeInSym.split("\n").length;
      }
      diagnostics.push({
        symbol_id: symId,
        line: lineInSym,
        message: ts.flattenDiagnosticMessageText(d.messageText, "\n"),
        suggestion: null,
      });
    }
  }

  return diagnostics;
}

export interface ParsedSymbol {
  ok: boolean;
  kind?: string;
  namespace?: string;
  display_name?: string;
  visibility?: string;
  contract?: Contract;
  /** Cleaned leading JSDoc of the declaration (`SymbolVersion.doc`). */
  doc?: string;
  syntax_error?: { line: number; message: string };
}

export function parseSymbol(body: string): ParsedSymbol {
  const parseDiagsOf = (f: ts.SourceFile): ts.DiagnosticWithLocation[] =>
    (f as unknown as { parseDiagnostics?: ts.DiagnosticWithLocation[] }).parseDiagnostics ?? [];
  let sf = ts.createSourceFile("__parse_symbol__.ts", body, ts.ScriptTarget.ES2022, true, ts.ScriptKind.TS);
  const parseDiags = parseDiagsOf(sf);
  if (parseDiags.length > 0) {
    // JSX bodies (React components of `.tsx` / `.jsx` files) only parse in the JSX variant.
    const tsx = ts.createSourceFile("__parse_symbol__.tsx", body, ts.ScriptTarget.ES2022, true, ts.ScriptKind.TSX);
    if (parseDiagsOf(tsx).length === 0) {
      sf = tsx;
    } else {
      const d = parseDiags[0]!;
      const line = sf.getLineAndCharacterOfPosition(d.start ?? 0).line + 1;
      return { ok: false, syntax_error: { line, message: ts.flattenDiagnosticMessageText(d.messageText, "\n") } };
    }
  }
  let { decls } = extractTopLevelDecls(sf, "__parse_symbol__.ts");
  if (decls.length === 1 && decls[0]!.kind === "initializer") {
    // `exports.x = ...;` / `module.exports = ...;` are CommonJS export symbols (JavaScript containers).
    const asJs = extractTopLevelDecls(sf, "__parse_symbol__.js").decls;
    if (asJs.length === 1 && asJs[0]!.kind === "cjs_export") decls = asJs;
  }
  if (decls.length !== 1) {
    return {
      ok: false,
      syntax_error: { line: 1, message: `expected exactly one top-level declaration, found ${decls.length}` },
    };
  }
  const d = decls[0]!;
  return {
    ok: true,
    kind: d.kind,
    namespace: d.namespace,
    display_name: d.displayName,
    visibility: d.exported ? "exported" : "private",
    contract: makeContract(d.contractSurface),
    doc: d.doc,
  };
}

export interface SymbolAnalysis {
  refs: DependencyEdge[];
  contract: Contract;
  /** Cleaned leading JSDoc of the re-analysed body (`SymbolVersion.doc`); omitted = keep stored. */
  doc?: string;
}

export function analyzeSymbol(snapshot: Snapshot, symbolId: string): SymbolAnalysis {
  const target = snapshot.symbols[symbolId];
  if (!target) throw new Error(`analyze_symbol: symbol not found in snapshot: ${symbolId}`);
  if (!target.alive) return { refs: [], contract: target.contract };
  const targetCtr = snapshot.containers[target.container_id];
  if (!targetCtr) throw new Error(`analyze_symbol: container not found: ${target.container_id}`);
  refreshRepoConfigIfChanged();

  const { program, symbolMaps, resolver } = buildVirtualProgram(snapshot);
  const checker = program.getTypeChecker();
  const useChecker = !lastImportUsedSyntacticContracts;

  const tsSymToSaceIds = new Map<ts.Symbol, string[]>();
  const targetDecls: ExtractedDecl[] = [];
  const targetPath = path.posix.join(VIRTUAL_ROOT, targetCtr.path_meta);
  const moduleExportsByRel = new Map<string, ModuleExports>();
  const declsByRel = new Map<string, ExportableDecl[]>();
  let targetSf: ts.SourceFile | undefined;
  let targetFileDecls: ExportableDecl[] = [];

  for (const [vPath, maps] of symbolMaps) {
    const sf = program.getSourceFile(vPath);
    if (!sf) continue;
    const relPath = vPath.slice(VIRTUAL_ROOT.length + 1);
    // Contracts are only needed for the target's file: other files are parsed for name mapping.
    const { decls } = extractTopLevelDecls(sf, relPath, useChecker && vPath === targetPath ? checker : undefined);
    const text = sf.text;
    const mapped: ExportableDecl[] = [];
    for (const d of decls) {
      const startByte = Buffer.byteLength(text.slice(0, d.node.getStart(sf)), "utf8");
      const hit = maps.find((m) => m.symbol_id !== null && startByte >= m.start_byte && startByte < m.end_byte);
      if (!hit || hit.symbol_id === null) continue;
      const saceId = hit.symbol_id;
      mapped.push({ ...d, symbolId: saceId });
      if (isNamedDeclNode(d.node)) {
        const tsSym = checker.getSymbolAtLocation(d.node.name as ts.Node);
        if (tsSym) {
          const list = tsSymToSaceIds.get(tsSym) ?? [];
          if (!list.includes(saceId)) list.push(saceId);
          tsSymToSaceIds.set(tsSym, list);
        }
      }
      if (vPath === targetPath && saceId === symbolId) targetDecls.push(d);
    }
    const imports = importBindingsOf(sf, relPath, resolver);
    const siblingDecl = siblingDeclarationExports(relPath, resolver);
    const reexports = siblingDecl
      ? [...reexportsOf(sf.statements, relPath, resolver), ...siblingDecl.reexports]
      : reexportsOf(sf.statements, relPath, resolver);
    declsByRel.set(relPath, mapped);
    moduleExportsByRel.set(relPath, buildModuleExports(mapped, reexports, imports, siblingDecl?.names));
    if (vPath === targetPath) {
      targetSf = sf;
      targetFileDecls = mapped;
    }
  }

  if (targetDecls.length === 0) {
    // The body declares nothing (e.g. only comments): it has no outgoing edges and its public face
    // is gone. A distinct contract makes the face change, so every caller is re-validated.
    return { refs: [], contract: makeContract(`${target.kind} ${target.display_name}: <no declaration>`) };
  }

  // Unresolved edges use the importers' exact syntactic rule, so a re-analysed unchanged body keeps
  // the `Unresolved` edges a fresh import gave it.
  const graph = new ExportGraph(
    (rel) => moduleExportsByRel.get(rel),
    (fromRel, spec) => resolver.resolveExternalExports(fromRel, spec),
  );
  const localNames = localDeclNames(targetFileDecls);
  const targetBindings = targetSf ? importBindingsOf(targetSf, targetCtr.path_meta, resolver) : new Map<string, ImportBinding>();
  const unresolved = targetSf ? unresolvedBindings(targetBindings, graph, localNames) : new Map<string, string>();

  const nsOf = (sid: string): string | undefined => snapshot.symbols[sid]?.namespace;
  const edges = new Map<string, DependencyEdge>();
  for (const d of targetDecls) {
    for (const n of declNodes(d)) {
      for (const e of checkerRefsForDecl(n, symbolId, checker, tsSymToSaceIds, nsOf)) {
        edges.set(`${e.to}:${e.kind}`, e);
      }
    }
    const used = usedIdentifiersOfDecl(d);
    for (const e of unresolvedUseEdges(used, unresolved, localNames)) {
      edges.set(`${e.to}:${e.kind}`, e);
    }
    for (const e of syntacticBindingEdges(used, targetBindings, graph, localNames, symbolId)) {
      edges.set(`${e.to}:${e.kind}`, e);
    }
    for (const e of queryTransformEdges(used, targetBindings, (r) => declsByRel.get(r), localNames, symbolId)) {
      edges.set(`${e.to}:${e.kind}`, e);
    }
    if (ts.isExportDeclaration(d.node)) {
      for (const e of reexportEdges(reexportsOf([d.node], targetCtr.path_meta, resolver), graph).unresolved) {
        edges.set(`${e.to}:${e.kind}`, e);
      }
    }
  }
  const refs = sortEdges(edges.values());
  const primary = targetDecls.find((d) => d.displayName === target.display_name) ?? targetDecls[0]!;
  // Same leading-JSDoc rule as `import_repo`, so editing / removing a doc comment re-syncs `doc`.
  return { refs, contract: makeContract(primary.contractSurface), doc: primary.doc };
}

interface DiscoveredRepoEnv {
  workspaceRoot: string;
  repoRelPrefix: string; // POSIX prefix of repoRoot inside workspaceRoot ("" if equal)
  nodeModulesDir: string | null;
  compilerOptions: Record<string, unknown>;
  /** Absolute directory `paths` targets are relative to (`baseUrl` if set, else the config that set `paths`). */
  pathsBase: string | null;
}

let tsgoWorkspaceDir: string | null = null;

let tsgoBoundRoot: string | null = null;

let tsgoRepoEnv: DiscoveredRepoEnv | null = null;

/** The tsconfig chain `tsgoRepoEnv` was read from (tsgo may use `tsconfig.lib.json`, which the workspace config does not read). */
let tsgoEnvWatch: ConfigWatch | null = null;

const tsgoWrittenFiles = new Map<string, string>();

/** Repo-relative directories already checked for a package-local `node_modules` in the current overlay. */
const tsgoNodeModulesChecked = new Set<string>();

/**
 * Mirror every package-local `node_modules` from `relFile`'s directory up to the repo root into the
 * overlay at the same relative position, so a projected file resolves packages exactly as it does on
 * disk (its own package's direct deps first, then the workspace install). Each directory is checked once
 * per overlay.
 */
function linkPackageNodeModules(wsDir: string, relFile: string, mapRel: (rel: string) => string): void {
  const repoRoot = configuredRepoRoot;
  if (!repoRoot) return;
  let dir = path.posix.dirname(toPosix(relFile));
  while (dir && dir !== "." && dir !== "/" && !tsgoNodeModulesChecked.has(dir)) {
    tsgoNodeModulesChecked.add(dir);
    const real = path.join(repoRoot, dir, "node_modules");
    if (fs.existsSync(real)) {
      const dest = path.join(wsDir, mapRel(dir), "node_modules");
      try {
        fs.mkdirSync(path.dirname(dest), { recursive: true });
        fs.symlinkSync(real, dest, "junction");
      } catch {
        // already linked
      }
    }
    dir = path.posix.dirname(dir);
  }
}

let tsgoWrittenConfig: string | null = null;

type ProjectionFingerprint = Array<string | number | boolean | null>;

interface OverlayCacheEntry {
  fingerprint: ProjectionFingerprint;
  projected: ProjectedContainer;
}

const tsgoOverlayCache = new Map<string, OverlayCacheEntry>();

const TSGO_MODE = (process.env["SACE_TSGO_MODE"] ?? "api").toLowerCase();

const TSGO_API_MAX_CONSECUTIVE_FAILURES = 3;

type TsgoApi = InstanceType<TsgoSyncApiModule["API"]>;

type TsgoApiSnapshot = ReturnType<TsgoApi["updateSnapshot"]>;

interface TsgoApiSession {
  api: TsgoApi;
  snapshot: TsgoApiSnapshot;
  wsDir: string;
  cfgPath: string;
}

let tsgoApiSession: TsgoApiSession | null = null;

let tsgoApiConsecutiveFailures = 0;

let tsgoLastBackend: "api" | "cli" | "tsc" = "cli";

function closeTsgoApiSession(): void {
  const session = tsgoApiSession;
  tsgoApiSession = null;
  if (!session) return;
  try {
    session.api.close();
  } catch {
    // the server may already be gone
  }
}

function findTsgoBinary(): string | null {
  const here = path.dirname(fileURLToPath(import.meta.url));
  const candidates = [
    path.resolve(here, "../node_modules/.bin/tsgo"),
    path.resolve(process.cwd(), "node_modules/.bin/tsgo"),
    path.resolve(process.cwd(), "adapters/ts/node_modules/.bin/tsgo"),
  ];
  for (const c of candidates) {
    if (fs.existsSync(c)) return c;
  }
  return null;
}

function readRawTsconfigChain(configPath: string, visited = new Set<string>(), watch?: ConfigWatch): Record<string, unknown> {
  const abs = path.resolve(configPath);
  if (visited.has(abs)) return {};
  watch?.track(abs);
  if (!fs.existsSync(abs)) return {};
  visited.add(abs);
  const parsed = ts.readConfigFile(abs, ts.sys.readFile);
  if (parsed.error || !parsed.config) return {};
  const cfg = parsed.config as { extends?: string | string[]; compilerOptions?: Record<string, unknown> };
  let merged: Record<string, unknown> = {};
  const extList = Array.isArray(cfg.extends) ? cfg.extends : cfg.extends ? [cfg.extends] : [];
  for (const ext of extList) {
    if (ext.startsWith(".")) {
      const candidate = path.resolve(path.dirname(abs), ext.endsWith(".json") ? ext : `${ext}.json`);
      merged = { ...merged, ...readRawTsconfigChain(candidate, visited, watch) };
    }
  }
  if (cfg.compilerOptions) {
    merged = { ...merged, ...cfg.compilerOptions };
  }
  return merged;
}

/**
 * The workspace `SACE_ADAPTER_ROOT` / `SACE_ADAPTER_PROJECT` name (the repo's `sace.toml`, #142), or
 * `null` when neither is set (walk-up discovery). The project defaults to the root's
 * `tsconfig.base.json`, then `tsconfig.json`; the root defaults to the project's directory.
 * `node_modules` is the workspace's own, else the one hoisted to `absRepo` (pnpm / yarn / npm / bun
 * workspaces install at the repo root).
 */
function configuredLayout(absRepo: string): { nearestTsconfig: string | null; workspaceRoot: string | null; nodeModulesDir: string | null } | null {
  const { root, project } = configuredAdapterLayout();
  if (!root && !project) return null;
  const workspaceRoot = root ?? path.dirname(project!);
  let nearestTsconfig = project && fs.existsSync(project) ? project : null;
  if (!nearestTsconfig) {
    for (const name of ["tsconfig.base.json", "tsconfig.json"]) {
      const candidate = path.join(workspaceRoot, name);
      if (fs.existsSync(candidate)) {
        nearestTsconfig = candidate;
        break;
      }
    }
  }
  const nodeModulesDir =
    [path.join(workspaceRoot, "node_modules"), path.join(absRepo, "node_modules")].find((d) => fs.existsSync(d)) ?? null;
  return { nearestTsconfig, workspaceRoot, nodeModulesDir };
}

function discoverRepoEnv(repoRoot: string | null, probePath?: string | null, watch?: ConfigWatch): DiscoveredRepoEnv | null {
  if (!repoRoot || !fs.existsSync(repoRoot)) return null;
  const absRepo = fs.realpathSync(resolveRepoRoot(repoRoot));
  const homeDir = fs.realpathSync(os.homedir());
  const tmpDir = fs.realpathSync(os.tmpdir());

  const walkUp = (startDir: string, stopDir: string | null): {
    nearestTsconfig: string | null;
    workspaceRoot: string | null;
    nodeModulesDir: string | null;
  } => {
    let cur = startDir;
    let nearestTsconfig: string | null = null;
    let workspaceRoot: string | null = null;
    let nodeModulesDir: string | null = null;
    for (let depth = 0; depth < 12; depth++) {
      if (cur === homeDir || cur === tmpDir || cur === path.dirname(cur)) break;
      if (!nearestTsconfig) {
        for (const name of ["tsconfig.lib.json", "tsconfig.json", "tsconfig.base.json"]) {
          const p = path.join(cur, name);
          if (fs.existsSync(p)) {
            nearestTsconfig = p;
            break;
          }
        }
      }
      if (fs.existsSync(path.join(cur, "tsconfig.base.json")) || fs.existsSync(path.join(cur, "nx.json"))) {
        workspaceRoot = cur;
      }
      // Keep the outermost `node_modules` (the workspace install, where hoisted `@types/*` live), not
      // the nearest: bun / pnpm give every package its own small `node_modules` of direct deps only.
      // Package-local ones are mirrored per directory by `linkPackageNodeModules`.
      if (fs.existsSync(path.join(cur, "node_modules")) && fs.existsSync(path.join(cur, "package.json"))) {
        nodeModulesDir = path.join(cur, "node_modules");
        if (!workspaceRoot) workspaceRoot = cur;
      }
      if (stopDir && cur === stopDir) break;
      if (fs.existsSync(path.join(cur, ".git"))) {
        if (!workspaceRoot && (nearestTsconfig || nodeModulesDir)) workspaceRoot = cur;
        break;
      }
      cur = path.dirname(cur);
    }
    return { nearestTsconfig, workspaceRoot, nodeModulesDir };
  };

  // `sace.toml` `[[adapters]] root` / `project` (#142), handed over by the server as absolute paths:
  // the workspace and its tsconfig are known, so nothing is guessed by walking up from a file.
  const layout = configuredLayout(absRepo);
  let found = layout ?? walkUp(absRepo, null);
  if (!layout && !found.nearestTsconfig && probePath) {
    const startDir = path.dirname(path.join(absRepo, probePath));
    if (fs.existsSync(startDir)) {
      found = walkUp(fs.realpathSync(startDir), absRepo);
    }
  }

  const { nearestTsconfig, workspaceRoot, nodeModulesDir } = found;
  if (!nearestTsconfig) return null;
  const rawOptions = readRawTsconfigChain(nearestTsconfig, new Set<string>(), watch);
  const chain = readTsconfigChain(nearestTsconfig, 0, new Set<string>(), watch);
  const pathsBase = chain.baseUrlAbs ?? chain.pathsBase;
  const candidateWsRoot = workspaceRoot ?? path.dirname(nearestTsconfig);
  const rel = toPosix(path.relative(candidateWsRoot, absRepo));
  if (rel.startsWith("..")) {
    return {
      workspaceRoot: absRepo,
      repoRelPrefix: "",
      nodeModulesDir,
      compilerOptions: rawOptions,
      pathsBase,
    };
  }

  return {
    workspaceRoot: candidateWsRoot,
    repoRelPrefix: rel === "." ? "" : rel,
    nodeModulesDir,
    compilerOptions: rawOptions,
    pathsBase,
  };
}

function ensureTsgoWorkspace(probePath?: string | null): { wsDir: string; env: DiscoveredRepoEnv | null } {
  const repoRoot = configuredRepoRoot;
  const envProbe = probePath ?? null;
  // A configured layout (#142) does not depend on the probed file, so the overlay is never rebuilt per directory.
  const layoutKey = [process.env["SACE_ADAPTER_ROOT"], process.env["SACE_ADAPTER_PROJECT"]].filter(Boolean).join("|");
  const boundKey = layoutKey
    ? `${repoRoot ?? ""}|@${layoutKey}`
    : `${repoRoot ?? ""}|${envProbe ? path.dirname(envProbe) : ""}`;
  if (tsgoWorkspaceDir && fs.existsSync(tsgoWorkspaceDir) && tsgoBoundRoot === boundKey) {
    return { wsDir: tsgoWorkspaceDir, env: tsgoRepoEnv };
  }
  closeTsgoApiSession();
  tsgoWrittenFiles.clear();
  tsgoNodeModulesChecked.clear();
  tsgoWrittenConfig = null;
  tsgoOverlayCache.clear();
  if (tsgoWorkspaceDir && fs.existsSync(tsgoWorkspaceDir)) {
    try {
      fs.rmSync(tsgoWorkspaceDir, { recursive: true, force: true });
    } catch {
      // ignore
    }
  }

  // Realpath: macOS `os.tmpdir()` is a symlink, and compiler-reported paths are real paths.
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "sace-tsgo-")));
  const envWatch = new ConfigWatch();
  const env = discoverRepoEnv(repoRoot, envProbe, envWatch);

  // Symlink `node_modules` from the real workspace into the scratch dir so `@types/node`,
  // `vitest`, `react`, and all npm packages resolve natively with zero copying!
  if (env?.nodeModulesDir) {
    try {
      fs.symlinkSync(env.nodeModulesDir, path.join(dir, "node_modules"), "dir");
    } catch {
      // ignore if already exists
    }
    const pkgDir = path.dirname(env.nodeModulesDir);
    const pkgJson = path.join(pkgDir, "package.json");
    if (fs.existsSync(pkgJson)) {
      const relPkg = toPosix(path.relative(env.workspaceRoot, pkgDir));
      const destPkgDir = relPkg && !relPkg.startsWith("..") && relPkg !== "." ? path.join(dir, relPkg) : dir;
      try {
        fs.mkdirSync(destPkgDir, { recursive: true });
        fs.symlinkSync(pkgJson, path.join(destPkgDir, "package.json"), "file");
      } catch {
        // ignore if already exists
      }
    }
  }

  tsgoWorkspaceDir = dir;
  tsgoBoundRoot = boundKey;
  tsgoRepoEnv = env;
  tsgoEnvWatch = envWatch;
  return { wsDir: dir, env };
}

export function shutdownAdapter(): void {
  closeTsgoApiSession();
  const dir = tsgoWorkspaceDir;
  tsgoWorkspaceDir = null;
  tsgoBoundRoot = null;
  tsgoWrittenFiles.clear();
  tsgoWrittenConfig = null;
  tsgoOverlayCache.clear();
  if (dir) {
    try {
      fs.rmSync(dir, { recursive: true, force: true });
    } catch {
      // best effort: never throw from a shutdown path
    }
  }
}

/**
 * Drop every cache derived from the repo's tsconfig chains, `package.json`s and lockfiles when one of
 * them changed on disk: the workspace config (`paths`, workspace `exports`), the on-disk TS2307
 * baselines, cached lib / `node_modules` source files, and the warm tsgo binding (its environment,
 * written `tsconfig.sace.json` and API session are rebuilt by the next tsgo check). Called at every
 * RPC entry that resolves modules, so a config edit applies on the very next call without restarting
 * the sidecar. Unchanged configs cost one `stat` per watched file and no reads.
 */
export function refreshRepoConfigIfChanged(repoRoot: string | null = configuredRepoRoot): boolean {
  if (!repoRoot) return false;
  const workspaceChanged = refreshWorkspaceConfigIfChanged(repoRoot);
  const tsgoEnvChanged = tsgoEnvWatch !== null && tsgoEnvWatch.changed();
  if (!workspaceChanged && !tsgoEnvChanged) return false;
  moduleBaselineCache.clear();
  realSourceFileCache.clear();
  tsgoBoundRoot = null;
  tsgoEnvWatch = null;
  process.stderr.write(`[sace-ts] config change under ${repoRoot}: reloaded tsconfig / package.json caches\n`);
  return true;
}

export function tsgoScratchDir(): string | null {
  return tsgoWorkspaceDir;
}

process.on("exit", shutdownAdapter);

for (const signal of ["SIGTERM", "SIGINT", "SIGHUP"] as const) {
  process.on(signal, () => {
    shutdownAdapter();
    process.exit(signal === "SIGINT" ? 130 : signal === "SIGHUP" ? 129 : 143);
  });
}

function writeTsgoConfig(
  wsDir: string,
  env: DiscoveredRepoEnv | null,
  targetFiles: string[],
  hasJs = false,
): { cfgPath: string; changed: boolean } {
  const cfgPath = path.join(wsDir, "tsconfig.sace.json");
  const text = buildTsgoConfigText(env, targetFiles, hasJs);
  if (text === tsgoWrittenConfig && fs.existsSync(cfgPath)) {
    return { cfgPath, changed: false };
  }
  fs.writeFileSync(cfgPath, text, "utf8");
  tsgoWrittenConfig = text;
  return { cfgPath, changed: true };
}

function buildTsgoConfigText(env: DiscoveredRepoEnv | null, targetFiles: string[], hasJs = false): string {
  if (!env) {
    const wsCfg = activeWorkspaceConfig();
    const nodeNext = usesNodeNextResolution(wsCfg);
    const compilerOptions: Record<string, unknown> = {
      target: "ES2022",
      module: nodeNext ? "NodeNext" : "ESNext",
      moduleResolution: nodeNext ? "NodeNext" : "Bundler",
      jsx: "react-jsx",
      strict: true,
      noEmit: true,
      // No tsconfig to honour: accept explicit `./x.ts` specifiers (Node type stripping runs
      // `.ts` files without one). Allowed because `noEmit` is set.
      allowImportingTsExtensions: true,
      skipLibCheck: true,
    };
    if (hasJs || wsCfg?.allowJs) compilerOptions["allowJs"] = true;
    if (wsCfg?.checkJs) compilerOptions["checkJs"] = true;
    return JSON.stringify({ compilerOptions, files: targetFiles }, null, 2);
  }

  const opts: Record<string, unknown> = { ...env.compilerOptions };
  // JavaScript containers need `allowJs` (the repo's own `checkJs` / `// @ts-check` decide checking).
  if (hasJs) opts["allowJs"] = true;
  // Strip build/project-reference/TS7-removed flags that conflict with standalone `tsgo --noEmit`
  delete opts["rootDir"];
  delete opts["outDir"];
  delete opts["tsBuildInfoFile"];
  delete opts["composite"];
  delete opts["incremental"];
  delete opts["declaration"];
  delete opts["declarationMap"];
  delete opts["isolatedDeclarations"];
  delete opts["emitDeclarationOnly"];
  delete opts["sourceMap"];
  delete opts["baseUrl"]; // Removed in TypeScript 7 (`tsgo` TS5102); paths resolve relative to tsconfig dir

  // TypeScript 7 (`tsgo`) no longer auto-includes `@types/*` unless listed in `types`.
  if (!opts["types"] && env.nodeModulesDir && fs.existsSync(path.join(env.nodeModulesDir, "@types", "node"))) {
    opts["types"] = ["node"];
  }

  opts["noEmit"] = true;
  opts["skipLibCheck"] = true;
  opts["skipDefaultLibCheck"] = true;
  // Overlay `wsDir` (edited projected files) on top of the real `workspaceRoot` (untouched siblings)!
  opts["rootDirs"] = [".", env.workspaceRoot];

  // Remap monorepo `paths` so every alias checks `wsDir` first, then falls back to the real file.
  // Targets are relative to `pathsBase` (`baseUrl`, else the config that set `paths`), which sits
  // below `workspaceRoot` when the TypeScript workspace is a subdirectory of the repo (`frontend/`).
  if (opts["paths"] && typeof opts["paths"] === "object") {
    const origPaths = opts["paths"] as Record<string, string[]>;
    const base = env.pathsBase ?? env.workspaceRoot;
    const baseInWs = toPosix(path.relative(env.workspaceRoot, base));
    const remapped: Record<string, string[]> = {};
    for (const [alias, targets] of Object.entries(origPaths)) {
      const expanded: string[] = [];
      for (const t of targets) {
        if (path.isAbsolute(t)) {
          expanded.push(t);
          continue;
        }
        const cleaned = t.replace(/^\.\//, "");
        if (!baseInWs.startsWith("..")) expanded.push(`./${path.posix.join(baseInWs, cleaned)}`);
        expanded.push(path.join(base, cleaned));
      }
      remapped[alias] = expanded;
    }
    opts["paths"] = remapped;
  }

  return JSON.stringify(
    {
      compilerOptions: opts,
      files: targetFiles,
    },
    null,
    2,
  );
}

function projectionFingerprint(
  snapshot: Snapshot,
  ctr: Container,
  members: SymbolVersion[],
): ProjectionFingerprint {
  const fp: ProjectionFingerprint = [ctr.container_id, ctr.path_meta];
  const ctrPath = (id: string): string | null => snapshot.containers[id]?.path_meta ?? null;
  const ext = ctr.external_imports ?? [];
  fp.push(ext.length, ...ext);
  fp.push(ctr.dep_order.length);
  for (const dep of ctr.dep_order) {
    fp.push(dep.container_id, dep.side_effect_only, ctrPath(dep.container_id));
  }
  fp.push(members.length);
  for (const sv of members) {
    fp.push(sv.symbol_id, sv.order_rank, sv.body, sv.refs.length);
    for (const edge of sv.refs) {
      const t = snapshot.symbols[edge.to];
      fp.push(edge.to, edge.kind);
      if (t) {
        fp.push(t.alive, t.container_id, t.display_name, t.namespace, ctrPath(t.container_id));
      } else {
        fp.push(null);
      }
    }
  }
  return fp;
}

function sameFingerprint(a: ProjectionFingerprint, b: ProjectionFingerprint): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    if (a[i] !== b[i]) return false;
  }
  return true;
}

interface TsgoOverlayState {
  wsDir: string;
  env: DiscoveredRepoEnv | null;
  cfgPath: string;
  checkedSet: Set<string>;
  targetWsPaths: Set<string>;
  symbolMaps: Map<string, SymbolMapEntry[]>;
  fileTexts: Map<string, string>;
  /** The overlay snapshot (for the pre-existing `TS2307` baseline). */
  snapshot: Snapshot;
  /** Absolute paths changed / created / deleted in the overlay dir by this call. */
  changed: string[];
  created: string[];
  deleted: string[];
}

function syncTsgoOverlay(snapshot: Snapshot, toCheck: string[]): TsgoOverlayState {
  let probePath: string | null = null;
  for (const sid of toCheck) {
    const cid = snapshot.symbols[sid]?.container_id;
    const p = cid ? snapshot.containers[cid]?.path_meta : undefined;
    if (p) {
      probePath = p;
      break;
    }
  }
  const { wsDir, env } = ensureTsgoWorkspace(probePath);
  const prefix = env?.repoRelPrefix ?? "";
  const mapRel = (relPath: string): string => (prefix ? path.posix.join(prefix, relPath) : relPath);

  const checkedSet = new Set(toCheck);
  const targetWsPaths = new Set<string>();
  const symbolMaps = new Map<string, SymbolMapEntry[]>();
  const fileTexts = new Map<string, string>();
  const currentWsPaths = new Set<string>();
  const changed: string[] = [];
  const created: string[] = [];
  const deleted: string[] = [];

  for (const sid of toCheck) {
    const sv = snapshot.symbols[sid];
    if (sv && sv.alive) {
      const ctr = snapshot.containers[sv.container_id];
      if (ctr) targetWsPaths.add(mapRel(ctr.path_meta));
    }
  }

  // One O(N) grouping pass instead of an O(N) member scan per container.
  const membersByCtr = new Map<string, SymbolVersion[]>();
  for (const sv of Object.values(snapshot.symbols)) {
    if (!sv.alive) continue;
    const list = membersByCtr.get(sv.container_id);
    if (list) list.push(sv);
    else membersByCtr.set(sv.container_id, [sv]);
  }

  const ctrIds = Object.keys(snapshot.containers).sort();
  for (const ctrId of ctrIds) {
    const ctr = snapshot.containers[ctrId]!;
    const members = sortMembersForProjection(membersByCtr.get(ctrId) ?? []);
    const fingerprint = projectionFingerprint(snapshot, ctr, members);
    const cached = tsgoOverlayCache.get(ctrId);
    let proj: ProjectedContainer;
    if (cached && sameFingerprint(cached.fingerprint, fingerprint)) {
      proj = cached.projected;
    } else {
      proj = projectContainerMembers(snapshot, ctrId, members, null);
      tsgoOverlayCache.set(ctrId, { fingerprint, projected: proj });
    }
    for (const [relPath, content] of Object.entries(proj.files)) {
      const wsRel = mapRel(relPath);
      currentWsPaths.add(wsRel);
      symbolMaps.set(wsRel, proj.maps[relPath] ?? []);
      fileTexts.set(wsRel, content);
      linkPackageNodeModules(wsDir, relPath, mapRel);
      const onDisk = tsgoWrittenFiles.get(wsRel);
      if (onDisk !== content) {
        const outPath = path.join(wsDir, wsRel);
        fs.mkdirSync(path.dirname(outPath), { recursive: true });
        fs.writeFileSync(outPath, content, "utf8");
        tsgoWrittenFiles.set(wsRel, content);
        (onDisk === undefined ? created : changed).push(outPath);
      }
      // Mirror any sibling `.d.ts` / `.d.mts` / `.d.cts` beside a projected JS container so `tsgo`
      // does not shadow the declaration file with an untyped overlay `.js` copy.
      const sib = findSiblingDeclaration(configuredRepoRoot, relPath);
      if (sib) {
        try {
          const sibContent = fs.readFileSync(sib.abs, "utf8");
          const sibWsRel = mapRel(sib.rel);
          currentWsPaths.add(sibWsRel);
          const sibOnDisk = tsgoWrittenFiles.get(sibWsRel);
          if (sibOnDisk !== sibContent) {
            const sibOutPath = path.join(wsDir, sibWsRel);
            fs.mkdirSync(path.dirname(sibOutPath), { recursive: true });
            fs.writeFileSync(sibOutPath, sibContent, "utf8");
            tsgoWrittenFiles.set(sibWsRel, sibContent);
            (sibOnDisk === undefined ? created : changed).push(sibOutPath);
          }
        } catch {
          // unreadable sibling declaration
        }
      }
    }
  }
  if (tsgoOverlayCache.size > ctrIds.length) {
    const live = new Set(ctrIds);
    for (const id of Array.from(tsgoOverlayCache.keys())) {
      if (!live.has(id)) tsgoOverlayCache.delete(id);
    }
  }

  // Remove stale files from previous slices so untouched workspace files aren't shadowed
  for (const oldWsRel of Array.from(tsgoWrittenFiles.keys())) {
    if (!currentWsPaths.has(oldWsRel)) {
      const outPath = path.join(wsDir, oldWsRel);
      try {
        fs.rmSync(outPath, { force: true });
      } catch {
        // ignore
      }
      tsgoWrittenFiles.delete(oldWsRel);
      deleted.push(outPath);
    }
  }

  // For standalone (no workspace env) pass all projected files; for real monorepos pass ONLY target files!
  const filesForConfig = env ? Array.from(targetWsPaths).sort() : Array.from(currentWsPaths).sort();
  const cfg = writeTsgoConfig(wsDir, env, filesForConfig, snapshotHasJs(snapshot));
  if (cfg.changed) changed.push(cfg.cfgPath);

  return {
    wsDir,
    env,
    cfgPath: cfg.cfgPath,
    checkedSet,
    targetWsPaths,
    symbolMaps,
    fileTexts,
    snapshot,
    changed,
    created,
    deleted,
  };
}

function mapOverlayDiagnostic(
  st: TsgoOverlayState,
  wsRel: string,
  charPos: number,
  message: string,
): Diagnostic | null {
  const text = st.fileTexts.get(wsRel) ?? "";
  const code = Number(/^TS(\d+):/.exec(message)?.[1] ?? NaN);
  if (MISSING_MODULE_CODES.has(code)) {
    const rel = overlayRepoRelPath(st, wsRel);
    if (rel !== null && isPreexistingMissingModule(st.snapshot, rel, text, charPos)) return null;
  }
  const relForJs = overlayRepoRelPath(st, wsRel);
  if (relForJs !== null && isLooseJsDiagnostic(relForJs, code)) return null;
  const bytePos = Buffer.byteLength(text.slice(0, charPos), "utf8");
  const mapEntries = st.symbolMaps.get(wsRel) ?? [];
  const hit = mapEntries.find((entry) => bytePos >= entry.start_byte && bytePos < entry.end_byte);
  const symId = hit?.symbol_id ?? "__generated__";
  if (symId !== "__generated__" && !st.checkedSet.has(symId)) return null;

  let lineInSym = 1;
  if (hit && hit.symbol_id) {
    const symStartChars = Buffer.from(text, "utf8").subarray(0, hit.start_byte).toString("utf8").length;
    lineInSym = text.slice(symStartChars, charPos).split("\n").length;
  }
  return { symbol_id: symId, line: lineInSym, message, suggestion: null };
}

function overlayRelPath(st: TsgoOverlayState, fileName: string): string | null {
  const abs = path.isAbsolute(fileName) ? fileName : path.resolve(st.wsDir, fileName);
  // Fast path: `wsDir` is already a real path, so names under it need no filesystem calls.
  if (abs.startsWith(`${st.wsDir}${path.sep}`)) return toPosix(path.relative(st.wsDir, abs));
  const real = fs.existsSync(abs) ? fs.realpathSync(abs) : abs;
  const rel = toPosix(path.relative(st.wsDir, real));
  return rel.startsWith("..") || path.isAbsolute(rel) ? null : rel;
}

function lineOfOffset(text: string, offset: number): number {
  return text.slice(0, Math.max(0, offset)).split("\n").length;
}

function validateViaTsgoApi(st: TsgoOverlayState): Diagnostic[] {
  const mod = tsgoSyncApiModule;
  if (!mod) throw new Error("tsgo sync API module unavailable");

  let session = tsgoApiSession;
  if (session && (session.wsDir !== st.wsDir || session.cfgPath !== st.cfgPath)) {
    closeTsgoApiSession();
    session = null;
  }
  if (!session) {
    // No `tsserverPath`: the API resolves the native binary of the same package directly
    // (`node_modules/.bin/tsgo` is a Node wrapper script).
    const api = new mod.API({ cwd: st.wsDir });
    try {
      const snapshot = api.updateSnapshot({ openProjects: [st.cfgPath] });
      session = { api, snapshot, wsDir: st.wsDir, cfgPath: st.cfgPath };
      tsgoApiSession = session;
    } catch (err) {
      try {
        api.close();
      } catch {
        // ignore
      }
      throw err;
    }
  } else {
    // Exact list of what THIS call changed in the overlay dir (including `tsconfig.sace.json`,
    // whose `files` list changes with the check set; `invalidateAll` alone does not reload it).
    if (st.changed.length + st.created.length + st.deleted.length > 0) {
      const prev = session.snapshot;
      session.snapshot = session.api.updateSnapshot({
        fileChanges: { changed: st.changed, created: st.created, deleted: st.deleted },
      });
      prev.dispose();
    }
    if (st.env) {
      // Monorepo overlay: siblings resolve from the REAL workspace via `rootDirs`, and those
      // files may change outside SACE. Re-read everything from disk so the warm session is never
      // staler than a cold `tsgo --noEmit` run (measured ~1.3x a precise change list on a
      // 226-file program, still ~4x faster than a cold CLI run).
      const prev = session.snapshot;
      session.snapshot = session.api.updateSnapshot({ fileChanges: { invalidateAll: true } });
      prev.dispose();
    }
  }

  const project = session.snapshot.getProject(st.cfgPath);
  if (!project) throw new Error(`tsgo API: project ${st.cfgPath} not loaded`);
  const program = project.program;

  const programFiles = new Set(program.getSourceFileNames());
  let inProgramSlow: Set<string> | null = null;
  const targetInProgram = (wsRel: string): boolean => {
    if (programFiles.has(path.join(st.wsDir, wsRel))) return true;
    if (!inProgramSlow) {
      inProgramSlow = new Set<string>();
      for (const name of programFiles) {
        const rel = overlayRelPath(st, name);
        if (rel !== null) inProgramSlow.add(rel);
      }
    }
    return inProgramSlow.has(wsRel);
  };

  const errorCategory = mod.DiagnosticCategory.Error;
  type ApiDiagnostic = ReturnType<typeof program.getSemanticDiagnostics>[number];
  const raw: ApiDiagnostic[] = [
    ...program.getConfigFileParsingDiagnostics(),
    ...program.getProgramDiagnostics(),
    ...program.getGlobalDiagnostics(),
  ];
  for (const wsRel of Array.from(st.targetWsPaths).sort()) {
    // FAIL-CLOSED: never report "no errors" for a target file the program does not contain.
    if (!targetInProgram(wsRel)) throw new Error(`tsgo API: target ${wsRel} missing from program`);
    const abs = path.join(st.wsDir, wsRel);
    raw.push(...program.getSyntacticDiagnostics(abs), ...program.getSemanticDiagnostics(abs));
  }

  const cfgText = tsgoWrittenConfig ?? "";
  const seen = new Set<string>();
  const diagnostics: Diagnostic[] = [];
  for (const d of raw) {
    if (d.category !== errorCategory) continue;
    const key = `${d.fileName ?? ""}\0${d.pos}\0${d.code}\0${d.text}`;
    if (seen.has(key)) continue;
    seen.add(key);
    const message = `TS${d.code}: ${d.text}`;

    // FAIL-CLOSED: global/options/config errors (no file, or our generated config) always reject.
    if (!d.fileName) {
      diagnostics.push({ symbol_id: "__tsconfig__", line: 1, message, suggestion: null });
      continue;
    }
    if (path.basename(d.fileName) === "tsconfig.sace.json") {
      diagnostics.push({
        symbol_id: "__tsconfig__",
        line: lineOfOffset(cfgText, d.pos),
        message,
        suggestion: null,
      });
      continue;
    }
    const wsRel = overlayRelPath(st, d.fileName);
    if (wsRel === null || !st.targetWsPaths.has(wsRel)) continue;
    const mapped = mapOverlayDiagnostic(st, wsRel, d.pos, message);
    if (mapped) diagnostics.push(mapped);
  }
  return diagnostics;
}

/**
 * The command that runs the `node_modules/.bin/tsgo` wrapper `bin` with `args`. On Windows that
 * wrapper is a POSIX sh script (beside a `.cmd` shim Node refuses to spawn without a shell), so
 * the package's JS entry runs under this Node instead.
 */
export function tsgoInvocation(bin: string, args: string[], platform: NodeJS.Platform = process.platform): [string, string[]] {
  if (platform === "win32") {
    const entry = path.resolve(path.dirname(bin), "../@typescript/native-preview/bin/tsgo");
    if (fs.existsSync(entry)) return [process.execPath, [entry, ...args]];
  }
  return [bin, args];
}

function validateViaTsgoCli(st: TsgoOverlayState, tsgoBin: string): Diagnostic[] {
  let output = "";
  try {
    const [file, args] = tsgoInvocation(tsgoBin, ["--noEmit", "--pretty", "false", "-p", st.cfgPath]);
    execFileSync(file, args, {
      cwd: st.wsDir,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });
    return [];
  } catch (err: unknown) {
    const e = err as { stdout?: string; stderr?: string };
    output = `${e.stdout ?? ""}\n${e.stderr ?? ""}`;
  }

  const diagnostics: Diagnostic[] = [];
  const lineRe = /^(.+?)\((\d+),(\d+)\):\s+error\s+(TS\d+):\s+(.*)$/;
  const globalErrRe = /^error\s+(TS\d+):\s+(.*)$/;
  let sawAnyFileDiag = false;

  for (const rawLine of output.split(/\r?\n/)) {
    const trimmed = rawLine.trim();
    if (!trimmed) continue;

    // FAIL-CLOSED: Global/CLI/tsconfig errors without a file path MUST NEVER silently pass!
    const gm = globalErrRe.exec(trimmed);
    if (gm) {
      diagnostics.push({
        symbol_id: "__tsconfig__",
        line: 1,
        message: `${gm[1]!}: ${gm[2]!}`,
        suggestion: null,
      });
      continue;
    }

    const m = lineRe.exec(trimmed);
    if (!m) continue;
    const rawFile = m[1]!;
    const lineNum = Number.parseInt(m[2]!, 10);
    const colNum = Number.parseInt(m[3]!, 10);
    const msg = `${m[4]!}: ${m[5]!}`;

    // FAIL-CLOSED: Errors in our generated `tsconfig.sace.json` MUST reject, never fail open!
    if (path.basename(rawFile) === "tsconfig.sace.json") {
      diagnostics.push({
        symbol_id: "__tsconfig__",
        line: lineNum,
        message: msg,
        suggestion: null,
      });
      continue;
    }
    sawAnyFileDiag = true;

    const wsRel = overlayRelPath(st, rawFile);
    if (wsRel === null || !st.targetWsPaths.has(wsRel)) continue;

    const lines = (st.fileTexts.get(wsRel) ?? "").split("\n");
    let charPos = 0;
    for (let i = 0; i < Math.min(lineNum - 1, lines.length); i++) {
      charPos += lines[i]!.length + 1;
    }
    charPos += Math.max(0, colNum - 1);

    const mapped = mapOverlayDiagnostic(st, wsRel, charPos, msg);
    if (mapped) diagnostics.push(mapped);
  }

  // FAIL-CLOSED: If tsgo exited non-zero and produced zero recognizable file diagnostics at all,
  // reject with the raw compiler output rather than silently approving!
  if (!sawAnyFileDiag && diagnostics.length === 0) {
    diagnostics.push({
      symbol_id: "__adapter__",
      line: 1,
      message: `tsgo exited non-zero with unrecognized output: ${output.trim().slice(0, 400)}`,
      suggestion: null,
    });
  }

  return diagnostics;
}

export function validateScopedTsgo(snapshot: Snapshot, toCheck: string[]): Diagnostic[] {
  // Never hand tsgo an empty `files` list (TS18002 "The 'files' list in config file is empty").
  if (!hasLiveCheckTarget(snapshot, toCheck)) return [];
  refreshRepoConfigIfChanged();
  const tsgoBin = findTsgoBinary();
  if (!tsgoBin) {
    tsgoLastBackend = "tsc";
    return validateScoped(snapshot, toCheck);
  }

  const st = syncTsgoOverlay(snapshot, toCheck);

  if (TSGO_MODE === "api-only") {
    try {
      const diags = validateViaTsgoApi(st);
      tsgoLastBackend = "api";
      return diags;
    } catch (err) {
      closeTsgoApiSession();
      const msg = err instanceof Error ? err.message : String(err);
      throw new Error(`warm tsgo session failed (SACE_TSGO_MODE=api-only): ${msg}`);
    }
  }

  if (
    TSGO_MODE !== "cli" &&
    tsgoSyncApiModule &&
    tsgoApiConsecutiveFailures < TSGO_API_MAX_CONSECUTIVE_FAILURES
  ) {
    try {
      const diags = validateViaTsgoApi(st);
      tsgoApiConsecutiveFailures = 0;
      tsgoLastBackend = "api";
      return diags;
    } catch (err) {
      tsgoApiConsecutiveFailures++;
      closeTsgoApiSession();
      const msg = err instanceof Error ? err.message : String(err);
      process.stderr.write(`[sace-ts] warm tsgo session failed (${msg}); falling back to tsgo --noEmit\n`);
    }
  }

  tsgoLastBackend = "cli";
  return validateViaTsgoCli(st, tsgoBin);
}

export function lastTsgoBackend(): "api" | "cli" | "tsc" {
  return tsgoLastBackend;
}

export function impactedBy(snapshot: Snapshot, targetId: string): string[] {
  const out = new Set<string>();
  for (const sv of Object.values(snapshot.symbols)) {
    if (!sv.alive) continue;
    if (sv.refs.some((e) => e.to === targetId && e.kind !== "Unresolved")) {
      out.add(sv.symbol_id);
    }
    if (sv.parent_id === targetId) {
      out.add(sv.symbol_id);
    }
  }
  return Array.from(out).sort();
}

/**
 * Marker that starts the projection banner line. Built from parts so that no source line spells it
 * out: SACE's banner stripper (`run_tests`, surgical export) drops every line containing it.
 */
const SACE_BANNER_MARKER = ["GENERATED", "BY", "SACE"].join(" ");

/**
 * Text of one JSDoc block without its delimiters and per-line `*` gutters. Lines carrying a
 * `@sace-contract` directive are dropped: directives must stay in the body (`cross_lang` rejects
 * them in `doc`), and the body keeps the whole comment anyway.
 */
function cleanJsDoc(raw: string): string {
  const inner = raw.slice(3, raw.length - 2).replace(/\r\n/g, "\n");
  const lines = inner.split("\n").map((l) => l.replace(/^\s*\*(?: |$)/, "").replace(/\s+$/, ""));
  return lines
    .filter((l) => !l.includes("@sace-contract"))
    .join("\n")
    .trim();
}

/**
 * Leading comments a top-level statement owns, verbatim from the first owned comment up to the
 * statement (blank lines between them kept), plus `doc`: the cleaned text of the closest JSDoc
 * block among them. Never includes a previous statement's same-line trailing comment (TypeScript
 * only collects leading comments after a line break) nor the projection banner or anything above
 * it, so import -> project -> re-import reproduces identical bodies.
 */
function leadingTriviaOf(sf: ts.SourceFile, stmt: ts.Node, headerEnd = 0): { text: string; doc: string } {
  const text = sf.text;
  let kept: ts.CommentRange[] = [];
  for (const r of ts.getLeadingCommentRanges(text, stmt.getFullStart()) ?? []) {
    // Comments of a JavaScript file header (shebang / `@ts-check` block) belong to the container.
    if (r.pos < headerEnd) continue;
    if (text.slice(r.pos, r.end).includes(SACE_BANNER_MARKER)) {
      kept = [];
      continue;
    }
    kept.push(r);
  }
  const first = kept[0];
  if (!first) return { text: "", doc: "" };
  let doc = "";
  for (let i = kept.length - 1; i >= 0; i--) {
    const raw = text.slice(kept[i]!.pos, kept[i]!.end);
    if (raw.startsWith("/**") && raw !== "/**/") {
      doc = cleanJsDoc(raw);
      break;
    }
  }
  return { text: text.slice(first.pos, stmt.getStart(sf)), doc };
}

/** `TS2307`: "Cannot find module 'x' or its corresponding type declarations." */
const TS_CANNOT_FIND_MODULE = 2307;

/**
 * Codes reported on the specifier of a module that cannot be found: `TS2307`, and `TS2591` ("Cannot
 * find name 'node:fs'. Do you need to install type definitions for node?") that tsgo reports for a
 * `require` of a Node builtin without `@types/node`.
 */
const MISSING_MODULE_CODES: ReadonlySet<number> = new Set([TS_CANNOT_FIND_MODULE, 2591]);

/** "... implicitly has an 'any' type" family (`noImplicitAny`). */
const IMPLICIT_ANY_CODES: ReadonlySet<number> = new Set([7005, 7006, 7008, 7010, 7011, 7019, 7031, 7034]);

/**
 * `noImplicitAny` errors in a (`// @ts-check` / `checkJs`) JavaScript file when the repository never
 * enabled `noImplicitAny` / `strict` itself: the scoped check's defaults are strict for TypeScript,
 * but checked JavaScript follows the repository's own strictness.
 */
function isLooseJsDiagnostic(relPath: string, code: number): boolean {
  return IMPLICIT_ANY_CODES.has(code) && isJsSourcePath(relPath) && activeWorkspaceConfig()?.noImplicitAny !== true;
}

/** What the ON-DISK base file of a container says about its unresolvable module imports. */
interface ModuleBaseline {
  mtimeMs: number;
  size: number;
  /** Normalized text of every top-level `import ... from` / `export ... from` statement. */
  importTexts: Set<string>;
  /** Specifiers the file fails to resolve (`TS2307`) under a real check, or `null` if the check failed. */
  missing: Set<string> | null;
}

/** abs path -> baseline, reused while the file's mtime and size are unchanged. */
const moduleBaselineCache = new Map<string, ModuleBaseline>();

/**
 * The top-level `import ... from` / `export ... from` statement of `text` whose module specifier
 * covers `charPos` (its specifier and normalized statement text), or `null` for any other position.
 */
function moduleSpecifierStatementAt(
  fileName: string,
  text: string,
  charPos: number,
): { spec: string; text: string } | null {
  const sf = ts.createSourceFile(fileName, text, ts.ScriptTarget.ES2022, true, scriptKindOf(fileName));
  for (const stmt of sf.statements) {
    if (charPos < stmt.getStart(sf) || charPos >= stmt.end) continue;
    if (requireBindingsOf(stmt) && ts.isVariableStatement(stmt)) {
      // CommonJS `require("x")` import line: the specifier is the call's only argument.
      for (const d of stmt.declarationList.declarations) {
        let init = d.initializer;
        if (init && ts.isPropertyAccessExpression(init)) init = init.expression;
        const arg = init && ts.isCallExpression(init) ? init.arguments[0] : undefined;
        if (arg && (ts.isStringLiteral(arg) || ts.isNoSubstitutionTemplateLiteral(arg)) && charPos >= arg.pos && charPos < arg.end) {
          return { spec: arg.text, text: normalizeDeclarationText(stmt.getText(sf)) };
        }
      }
      return null;
    }
    const specNode = ts.isImportDeclaration(stmt) || ts.isExportDeclaration(stmt) ? stmt.moduleSpecifier : undefined;
    if (!specNode || !ts.isStringLiteral(specNode)) return null;
    if (charPos < specNode.pos || charPos >= specNode.end) return null;
    return { spec: specNode.text, text: normalizeDeclarationText(stmt.getText(sf)) };
  }
  return null;
}

/**
 * Specifiers the on-disk file `absFile` fails to resolve (`TS2307`), from a real TypeScript check of
 * that file with the repository's own nearest `tsconfig.json` (its `extends` chain, `paths`, and
 * every file it includes, so ambient `declare module`s count), or the in-memory defaults when the
 * repository has none. Throws when the config cannot be read (callers then never suppress).
 */
function checkOnDiskMissingModules(absFile: string): Set<string> {
  const realFile = fs.realpathSync(absFile);
  const ceiling = fs.realpathSync(discoverRepoEnv(configuredRepoRoot)?.workspaceRoot ?? configuredRepoRoot ?? path.dirname(realFile));
  const found = ts.findConfigFile(path.dirname(realFile), ts.sys.fileExists);
  const cfgPath = found ? fs.realpathSync(found) : null;
  let options: ts.CompilerOptions = virtualCompilerOptions(activeWorkspaceConfig());
  let rootNames = [realFile];
  if (cfgPath && !path.relative(ceiling, cfgPath).startsWith("..")) {
    const parsed = ts.getParsedCommandLineOfConfigFile(cfgPath, {}, {
      ...ts.sys,
      onUnRecoverableConfigFileDiagnostic: (d) => {
        throw new Error(`${cfgPath}: ${ts.flattenDiagnosticMessageText(d.messageText, "\n")}`);
      },
    });
    if (!parsed) throw new Error(`cannot read ${cfgPath}`);
    options = parsed.options;
    rootNames = [realFile, ...parsed.fileNames.filter((f) => path.resolve(f) !== realFile)];
  }
  const jsOptions = isJsSourcePath(realFile) ? { allowJs: true } : {};
  const programOptions: ts.CompilerOptions = { ...options, ...jsOptions, noEmit: true, skipLibCheck: true };
  // Without a tsconfig, automatic `@types` come from the host's current directory: use the repo
  // root, never the sidecar's process cwd (which made the baseline depend on where it was started).
  const host = ts.createCompilerHost(programOptions);
  const typesDir = cfgPath ? path.dirname(cfgPath) : (configuredRepoRoot ?? path.dirname(realFile));
  host.getCurrentDirectory = () => typesDir;
  const program = ts.createProgram(rootNames, programOptions, host);
  const sf = program.getSourceFile(realFile);
  if (!sf) throw new Error(`on-disk check: ${realFile} missing from its own program`);
  const missing = new Set<string>();
  for (const d of [...program.getSyntacticDiagnostics(sf), ...program.getSemanticDiagnostics(sf)]) {
    if (!MISSING_MODULE_CODES.has(d.code) || d.start === undefined || d.length === undefined) continue;
    missing.add(sf.text.slice(d.start, d.start + d.length).replace(/^["'`]|["'`]$/g, ""));
  }
  return missing;
}

/** The on-disk baseline of repo-relative `relPath` (cached per mtime + size), or `null` without one. */
function onDiskModuleBaseline(relPath: string): ModuleBaseline | null {
  if (!configuredRepoRoot) return null;
  const abs = path.join(configuredRepoRoot, relPath);
  let st: fs.Stats;
  try {
    st = fs.statSync(abs);
  } catch {
    return null;
  }
  if (!st.isFile()) return null;
  const cached = moduleBaselineCache.get(abs);
  if (cached && cached.mtimeMs === st.mtimeMs && cached.size === st.size) return cached;
  const sf = ts.createSourceFile(abs, fs.readFileSync(abs, "utf8"), ts.ScriptTarget.ES2022, true, scriptKindOf(abs));
  const importTexts = new Set<string>();
  for (const stmt of sf.statements) {
    if (((ts.isImportDeclaration(stmt) || ts.isExportDeclaration(stmt)) && stmt.moduleSpecifier) || requireBindingsOf(stmt)) {
      importTexts.add(normalizeDeclarationText(stmt.getText(sf)));
    }
  }
  let missing: Set<string> | null = null;
  try {
    missing = checkOnDiskMissingModules(abs);
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    process.stderr.write(`[sace-ts] on-disk TS2307 baseline for ${relPath} failed (${msg}); reporting every TS2307\n`);
  }
  const entry: ModuleBaseline = { mtimeMs: st.mtimeMs, size: st.size, importTexts, missing };
  moduleBaselineCache.set(abs, entry);
  return entry;
}

/**
 * Sound baseline for PRE-EXISTING unbuilt external modules (e.g. a workspace wasm package with no
 * `node_modules`, which makes every edit of its importer fail with `TS2307`). `true` ONLY for a
 * `TS2307` located on the module specifier of a top-level import/export statement that
 *   1. is non-relative (`./`, `../`, `/` are always reported),
 *   2. does not resolve to a container of `snapshot`,
 *   3. appears verbatim in the on-disk base file of the same container, and
 *   4. fails with the same `TS2307` when that on-disk file is checked with the repo's own tsconfig.
 * Every other diagnostic, and every `TS2307` of a new or edited import line, is still reported.
 */
function isPreexistingMissingModule(
  snapshot: Snapshot,
  relPath: string,
  overlayText: string,
  charPos: number,
): boolean {
  const hit = moduleSpecifierStatementAt(relPath, overlayText, charPos);
  if (!hit || isRelativeSpecifier(hit.spec) || hit.spec.startsWith(".") || path.isAbsolute(hit.spec)) return false;
  const cfg = activeWorkspaceConfig();
  const relPaths = new Set(Object.values(snapshot.containers).map((c) => c.path_meta));
  if (cfg) discoverWorkspacePackages(cfg, relPaths);
  if (new ModuleResolver(relPaths, cfg, configuredRepoRoot).resolve(relPath, hit.spec).kind === "file") return false;
  const base = onDiskModuleBaseline(relPath);
  if (!base || !base.missing || !base.importTexts.has(hit.text) || !base.missing.has(hit.spec)) return false;
  process.stderr.write(`[sace-ts] ${relPath}: TS2307 for '${hit.spec}' is pre-existing (the on-disk file fails the same way); not attributed to this edit\n`);
  return true;
}

/** Repo-relative path of overlay file `wsRel` (strips the monorepo prefix), or `null` outside the repo. */
function overlayRepoRelPath(st: TsgoOverlayState, wsRel: string): string | null {
  const prefix = st.env?.repoRelPrefix ?? "";
  if (!prefix) return wsRel;
  return wsRel.startsWith(`${prefix}/`) ? wsRel.slice(prefix.length + 1) : null;
}

/**
 * Issue #78: a run of consecutive same-name `function` declarations whose every member but the
 * last is a body-less overload signature (`function f(a: number): number; function f(a: string):
 * string; function f(a: any) { ... }`, or an all-`declare` run) is ONE symbol: the exact source
 * text from the first signature's leading comments to the last statement, the first signature's
 * id, rank, line and doc, and every signature in its contract.
 */
function groupOverloadDecls(decls: ExtractedDecl[], sf: ts.SourceFile): ExtractedDecl[] {
  const out: ExtractedDecl[] = [];
  for (const d of decls) {
    const prev = out[out.length - 1];
    const prevLast = prev ? (prev.extraNodes?.[prev.extraNodes.length - 1] ?? prev.node) : undefined;
    if (
      prev &&
      prevLast &&
      d.kind === "function" &&
      prev.kind === "function" &&
      d.displayName === prev.displayName &&
      ts.isFunctionDeclaration(prevLast) &&
      prevLast.body === undefined &&
      ts.isFunctionDeclaration(d.node)
    ) {
      prev.bodyText = normalizeDeclarationText(`${prev.bodyText}${sf.text.slice(prevLast.end, d.node.end)}`);
      prev.extraNodes = [...(prev.extraNodes ?? []), d.node];
      const surfaces = prev.contractSurface.split("\n");
      if (!surfaces.includes(d.contractSurface)) prev.contractSurface = [...surfaces, d.contractSurface].join("\n");
      prev.exported = prev.exported || d.exported;
      if (!prev.doc) prev.doc = d.doc;
      continue;
    }
    out.push(d);
  }
  return out;
}

/**
 * Issue #78: legal TypeScript declaration merging that is not contiguous (`interface Foo` declared
 * twice, a repeated `enum E`, repeated `exports.x = ...`) would give several symbols one scope key.
 * Every later one is named `Foo#1`, `Foo#2`, ... (the importer convention, like Rust `impl_X#1`);
 * its TypeScript binding name stays `Foo` (see [`bindingNameOf`]).
 */
function disambiguateScopeKeys(decls: ExtractedDecl[]): ExtractedDecl[] {
  const seen = new Map<string, number>();
  for (const d of decls) {
    const key = `${d.namespace}\0${d.displayName}`;
    const n = seen.get(key) ?? 0;
    seen.set(key, n + 1);
    if (n > 0) d.displayName = `${d.displayName}#${n}`;
  }
  return decls;
}

/** The TypeScript name a symbol binds: its display name without a `#N` duplicate suffix. */
function bindingNameOf(displayName: string): string {
  return displayName.replace(/#\d+$/, "");
}

/** Every statement a declaration covers (a grouped overload set has several). */
function declNodes(d: { node: ts.Node; extraNodes?: ts.Node[] | undefined }): ts.Node[] {
  return d.extraNodes ? [d.node, ...d.extraNodes] : [d.node];
}

/** `usedIdentifiers` over every statement of a declaration, de-duplicated. */
function usedIdentifiersOfDecl(d: { node: ts.Node; extraNodes?: ts.Node[] | undefined }): Array<{ name: string; kind: EdgeKind }> {
  const seen = new Map<string, { name: string; kind: EdgeKind }>();
  for (const n of declNodes(d)) {
    for (const u of usedIdentifiers(n)) seen.set(`${u.name}:${u.kind}`, u);
  }
  return Array.from(seen.values());
}

