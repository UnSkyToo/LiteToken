# Git Commit Convention

This file is the source of truth for VibeEngine commit-message format. The root [`AGENTS.md`](../AGENTS.md) provides only the entry point and does not duplicate the complete rules.

Commit subjects must use this format:

```text
[TYPE] concise English description
```

Allowed `TYPE` values:

| Type | Meaning | Use |
| --- | --- | --- |
| `A` | Add | Add a feature, API, module, file, or document. |
| `D` | Delete | Remove a feature, API, module, file, or discontinued support. |
| `U` | Update | Update existing behaviour, configuration, dependencies, or documentation when the change is not a defect fix. |
| `F` | Fix | Fix a defect, regression, crash, or incorrect behaviour. |
| `M` | Merge | Create a merge commit whose merge identity must be preserved. |
| `R` | Refactor | Restructure existing implementation without changing observable behaviour. |
| `T` | Test | Add or adjust tests without changing product behaviour. |
| `P` | Performance | Deliberately improve performance, memory use, artifact size, or build time. |
| `C` | Chore | Maintain builds, CI, development tools, or repository metadata without changing product behaviour. |

Subject rules:

- The entire subject must be in English, and `TYPE` must be one uppercase letter from the table.
- Use a concise imperative description beginning with a lowercase verb such as `add`, `update`, `fix`, or `remove`.
- Do not end the subject with a period. Keep the total length at or below 72 characters when practical.
- Each commit expresses one primary intent. Choose the type by that intent, not by the number of changed files.
- A feature that also includes tests and documentation uses `A`. A defect fix that includes a regression test uses `F`. Use `T` only when tests alone change.
- A small improvement to existing content usually uses `U`. Use `R` for a pure move, rename, or implementation cleanup with no observable behaviour change.
- `P` requires a stated performance target or measurement; do not label unverified micro-optimization as performance work.
- Use `M` for a manually created merge commit. Do not manufacture a merge commit for a fast-forward merge.

An optional body must also be in English and separated from the subject by a blank line. Explain rationale, important effects, migration requirements, or validation rather than repeating the diff line by line.

For a breaking change, add this line to the body:

```text
BREAKING CHANGE: describe the required migration
```

Examples:

```text
[A] add scene object model
[D] remove legacy prefab loader
[U] clarify AI inspection requirements
[F] fix cyclic scene validation
[R] simplify object reference storage
[T] cover invalid parent references
[P] reduce sprite batch allocations
[C] update CI build matrix
[M] merge release branch
```
