# Contributing to SACE

SACE (*Symbol-Addressed Code Engine*, pronounced "sayce") is MIT-licensed. Contributions from both humans and AI coding agents are welcome. Read [`AGENTS.md`](./AGENTS.md) and [`docs/MAIN_FIRST_WORKFLOW.md`](./docs/MAIN_FIRST_WORKFLOW.md) if you are using an AI agent to work directly on SACE `main`.

## Maintainers

- **Bryton Cooper** (`@brytoncooper`)
- **Spencer Hepworth** (`@recnepspencer`)

Pull requests targeting `main` require at least one maintainer approval (`.github/CODEOWNERS`) and a green CI run.

## Repository Rules (Enforced by CI)

1. **Zero `unsafe` code:** `unsafe_code = "forbid"` applies across all workspace crates.
2. **Zero Clippy warnings:** `cargo clippy --workspace --all-targets -- -D warnings` with pedantic lints (`unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `dbg_macro`, `wildcard_imports` denied in production code).
3. **Harness boundary:** `test = false` crates (`sace-model`, `sace-adapter-stdio`, `sace-sim` lib) must not contain `#[cfg(test)]` modules (`cargo xtask check-harness`).
4. **Minimal-dependency bias:** Strongly prefer Rust/language stdlib and existing workspace crates over adding new third-party dependencies. `rusqlite` and `zstd` belong only in `crates/sace-store-sqlite` (`deny.toml`). Any proposed new dependency must justify why stdlib is insufficient, use a permissive license (MIT, Apache-2.0, BSD, ISC, Zlib, or Public Domain; no GPL, LGPL, or AGPL), and get maintainer approval.
5. **Language-agnostic core:** Never put language-specific logic (TypeScript, Rust, PHP/Laravel, Python, etc.) in `sace-model` or `sace-engine`. See [`docs/WRITING_AN_ADAPTER.md`](./docs/WRITING_AN_ADAPTER.md).
6. **Clean PR boundaries:** Keep each PR focused on one issue. Do not modify `.github/workflows/` inside a feature or bug-fix PR (CI changes belong in their own PR). Never commit scratch files, `.claude/`, `.cursor/`, secrets, or pass `--no-verify`.

## Local Verification Commands

```bash
# Full workspace CI: fmt, check-harness, check-clippy-config, clippy, TS build, workspace tests, Lean 4
cargo xtask ci

# Standalone adapters & fuzz
cargo clippy --manifest-path adapters/rs/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path adapters/rs/Cargo.toml
(cd adapters/ts && npm test)
python3 -m unittest adapters/py/test_sace_adapter_py.py
(cd adapters/php && php tests/run.php)
cargo test --manifest-path fuzz/Cargo.toml --lib

# Quint models (when touching models/ or core protocol)
(cd models && ./check.sh all)
```

## Contributor License Agreement

You sign the [Contributor License Agreement](./CLA.md) once, before your first contribution is merged. You can open a pull request without signing.

- **You keep the copyright** in what you write.
- **Bryton Cooper gets a permanent license** to use it for anything, including commercial and closed-source products, and to license it under other terms.
- **Bryton Cooper owns the project.** Contributing does not give you a share in it or a right to payment.

**To sign,** wait for the CLA check to comment on your pull request. Read the agreement, then reply with this exact line:

```text
I have read the CLA version 1.0 and I hereby sign it.
```

Your signature covers all your past and future contributions to every SAL and SACE project. Each author and co-author of a pull request has to sign. AI tools cannot sign: the person who submits their output does.

Your GitHub account, comment and date are kept as the record, which is public in a public repository. If your employer may own your work, get its permission first. To sign for an organization, open an issue.

Contributions are also released to the public under the repository's [MIT License](./LICENSE).



## Claiming Issues Before Starting Work

To avoid duplicate pull requests and wasted effort:

1. **Check before coding:** Read the issue comments and search open and closed pull requests for `#N` to make sure nobody is already working on it or has already fixed it.
2. **Claim by commenting:** Leave a short comment on the issue before starting (for example, `Working on this.`). An open pull request referencing `Fixes #N` or `Part of #N` also counts as a claim. Reactions or messages outside GitHub do not count as claims.
3. **24-hour liveness:** A comment-only claim stays live for 24 hours unless you show visible progress (a draft PR, pushed commit, or status update). After 24 hours with no progress, another contributor may take over by commenting on the issue.
4. **Handoffs and credit:** If you stop or get stuck, leave a short note on the issue with what you learned. If you build on someone else's draft or commits, keep their authorship or credit them with `Co-authored-by`.
5. **Do not duplicate live claims:** Do not open a competing pull request on an issue with an active claim.



## Proof and Verification Standard (Quint, Lean 4, and DST)

Do not write code and hope it works. SACE is a concurrent database and protocol engine, so correctness claims must be backed by proof and deterministic tests:

1. **Core protocol, storage, concurrency, branching, merge, GC, auth, or engine changes MUST include:**
   - **Quint model + planted bug** (`models/*.qnt`, passing `./models/check.sh`) verifying state-machine invariants and proving the planted bug triggers a violation.
   - **Lean 4 unbounded proof** (`proofs/SACE/*.lean`, passing `lake build` and `cargo xtask check-sorry` with zero `sorry`, `admit`, or custom axioms).
   - **Deterministic Simulation Test (DST) or property test** (`crates/sace-sim/tests/it/`).
2. **SACE-native `main`-first development & 3-Stage Red-Team Gate:** Non-trivial PRs should be developed directly on SACE `main` via `sgp` (slicing clean PRs with `sgp pr` or `sgp pr --export-dir`; see [`docs/MAIN_FIRST_WORKFLOW.md`](./docs/MAIN_FIRST_WORKFLOW.md)) and pass the 3-stage Red-Team Gate ([`AGENTS.md`](./AGENTS.md) §2.6 / [`REVIEW.md`](./REVIEW.md) §2) before requesting merge: Stage 1 blind, fresh-context, read-only reviewer (proof-of-harm burden only) → on `BLOCK`, Stage 2 hot-context promote-to-fixer strictly via `sgp` → Stage 3 fresh-context, read-only Round 2 verifier (scope-locked, max 2 rounds). External teams can adopt the same pipeline with `sace connect --red-team` and `sace agent template <reviewer|fixer|verifier>`.
3. **Bug fixes MUST add a regression test** that fails without the fix. Parser, decoder, or crash fixes must also add their trigger input to hostile-input or fuzz tests (`fuzz/`).
4. **Real-world layout corpus:** Every real-world layout bug must add a sample repo to the layout corpus (`crates/sace-server/tests/layout_corpus_*.rs`) alongside the fix, exercising import, comment-only validation on an untouched symbol (zero false diagnostics), symbol edit/commit, and surgical `export_git` with a byte-exact `git diff`.
5. **Never weaken or skip tests:** Never delete, weaken, or `#[ignore]` an existing test to make a check pass. Never report a check that did not run as passed.
6. **No silent stubs:** Never present partial or placeholder behavior as working. If something is out of scope, fail explicitly with a clear error and state what remains in the PR description.
