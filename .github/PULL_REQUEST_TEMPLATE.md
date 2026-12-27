# Summary

<!-- First line: one clear sentence describing what this PR adds or fixes. -->

Fixes #<!-- or "Part of #N" if partial; make sure you claimed the issue by commenting before starting -->



## What Changed

<!-- Keep it short and explain why the change is this wide and no wider. -->



## Proofs & Tests

- [ ] Core protocol/storage/concurrency change: updated **Quint** model + planted negative bug, **Lean 4** proof (zero `sorry`), and **DST** test (or N/A)
- [ ] Added unit / regression / E2E tests covering the new behavior or bug fix
- [ ] No existing tests were weakened, skipped, or removed



## Verification

<!-- List exact commands that ran and passed, plus anything that did NOT run. Never report an unrun check as passed. -->

- [ ] Developed via SACE (`sgp`) on `main` (or justified rare branch per `AGENTS.md` §1.2)
- [ ] 3-Stage Red-Team Gate passed (Blind Reviewer → Hot-Context SACE Fixer if blocked → Fresh Round 2 Verifier; `AGENTS.md` §2.6 / `REVIEW.md` §2, or trivial docs/typo N/A)
- [ ] `cargo xtask ci`
- [ ] Touched adapter suite(s) (`adapters/rs`, `adapters/ts`, `adapters/py`, `adapters/php`)



## Contributor License Agreement

- [ ] I have read [`CLA.md`](../blob/main/CLA.md). Everyone who wrote part of this pull request has signed it, or will sign when the CLA check asks.
- [ ] This work is mine to contribute. My employer has agreed if it has a claim to it, and I listed any third-party code with its license below.

<!-- Third-party code and its license, or "None": -->
