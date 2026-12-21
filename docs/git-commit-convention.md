# Git Commit Convention

Write the entire subject in English. Use one uppercase type letter in brackets, followed by a concise imperative description starting with a lowercase verb. Omit the final period and keep the subject within 72 characters when practical.

```text
[TYPE] concise English description
```

## Choosing a type

Keep each commit focused on one primary intent. Choose the type by that intent regardless of how many files change. A feature with tests and documentation still uses `A`. A fix with a regression test uses `F`.

| Type | Use |
| --- | --- |
| `A` Add | Add a feature, API, module, file, or document. |
| `D` Delete | Remove a feature, API, module, file, or discontinued support. |
| `U` Update | Improve existing behaviour, configuration, dependencies, or documentation outside a defect fix. |
| `F` Fix | Correct a defect, regression, crash, or incorrect behaviour. |
| `M` Merge | Preserve the identity of a manually created merge commit. Do not create one for a fast-forward merge. |
| `R` Refactor | Move or rename files, or restructure the implementation without changing observable behaviour. |
| `T` Test | Add or adjust tests only, keeping product behaviour unchanged. |
| `P` Performance | Improve performance, memory use, artifact size, or build time. State a target or measurement. Avoid this type for unverified micro-optimizations. |
| `C` Chore | Maintain builds, CI, developer tools, or repository metadata without changing product behaviour. |

## Body and breaking changes

An optional body must be in English, separated from the subject by a blank line. Explain the rationale, important effects, migration requirements, or validation. Include the following line for a breaking change.

```text
BREAKING CHANGE: describe the required migration
```

## Examples

```text
[A] add daily usage exports
[U] simplify the LiteToken setup guide
[F] prevent duplicate imports after log rotation
[T] cover Codex archive replay
```
