---
description: Mandatory red-green-refactor Test-Driven Development workflow before implementing any new feature, bug fix, or regression fix
---

# Red-Green-Refactor TDD (Standard Rule of Thumb)

Every new feature, bug fix, or regression fix in `paw` follows **red → green → refactor** by default. Do not write production implementation code before you have a failing test that specifies the desired behavior or reproduces the bug.

## Required Loop

1. **Red — Write a failing test first.**
   - Target the public seam or behavioral boundary (not private internals).
   - Run the targeted test (`cargo test -p <crate> <test_name>`) and **observe it fail for the right reason** (missing behavior or reproduced bug, not an accidental compile error in unrelated code).
   - Never use tautological assertions that recompute the expected value the same way the production code does; assert against concrete expected outcomes from the spec or bug report.
2. **Green — Write the minimal production fix.**
   - Implement only what is needed to make the failing test pass without breaking existing tests.
   - Re-run the targeted test and confirm it passes.
   - Work in **vertical slices** (one test → one minimal implementation → repeat) rather than writing a bulk batch of speculative tests upfront.
3. **Refactor — Clean up under green tests.**
   - Simplify duplication, tighten types/error handling, and ensure `clippy::pedantic`, `paw-harness` rules, and `make verify` stay 100% green.

## When Red-First Cannot Literally Run Before Code

- **Brand-new types, traits, or CLI subcommands** that do not exist yet: write the test against the intended public signature first, let compilation fail (compile-red), add minimal stubs if needed to reach assertion-red, then implement to green.
- **Pure docs, comments, or formatting changes:** no new test required; still run `make verify`.

## Anti-Patterns to Reject in Review

- Adding tests *after* the fix without verifying they fail when the fix is absent.
- Weakening assertions, deleting existing tests, or adding `#[ignore]` to get a green build.
- Testing private helper internals instead of observable behavior through crate/module seams.
