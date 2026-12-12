---
name: coder-review
description: |
  CODER review phase: Validate work against criteria, run quality gates, approve or request changes.
  Use when: (1) "review this", "check my work", (2) "before commit", "pre-merge",
  (3) Task marked complete, (4) Pre-ship validation, (5) "validate", "ready to ship".
---

# CODER Review Phase

**Schema**: coder-shared ^1.0.0

## Purpose

Validate completed work against criteria and quality gates.

## When to Use

- Task reported complete
- Before committing changes
- Pre-merge validation
- Quality gate verification

## Process

### 1. Gather Context

Check for state token:
```
[CODER-STATE v:1.0]
phase: review
task_id: T1
status: complete
scope: [files]
criteria: "[success criteria]"
[/CODER-STATE]
```

### 2. Run Quality Gates

| Gate | Command | Fallback |
|------|---------|----------|
| Test | `npm test` / `pytest` / `go test` | Manual review |
| Lint | `npm run lint` / `ruff` / `golangci-lint` | Check patterns |
| Types | `npm run typecheck` / `mypy` | Verify signatures |
| Build | `npm run build` / `go build` | Check imports |

**Stack resolution**:
1. Use `coder.yaml` if present with `stack:` and `commands:`
2. Known stacks (typescript, python, go, rust): Use defaults above
3. Unknown stack: Require `coder.yaml` with `stack: custom` and commands defined
4. No config + unknown stack: Skip gates with note, prompt to add config

**Gate status icons**:
| Icon | Meaning |
|------|---------|
| ✅ | Passed |
| ❌ | Failed (blocks approval) |
| ⏭️ | Skipped - not configured |
| ⚠️ | Optional gate failed (non-blocking) |

**Optional gates** (`required: false` in coder.yaml):
- Run and report result
- Show with ⚠️ if failed
- Do NOT block approval

### 3. Functional Check

- [ ] Code runs without errors
- [ ] Feature works as specified in criteria
- [ ] Edge cases handled

### 4. Scope Check

- [ ] Only planned files modified
- [ ] No scope creep
- [ ] Interfaces unchanged (or approved)

### 5. Security Check

- [ ] No hardcoded secrets
- [ ] Input validation present
- [ ] No obvious vulnerabilities

### 6. Persona Audit

Review as skeptical senior developer:
> "What edge cases are missed? What will break in production?
> What's the hidden complexity? What would I reject in code review?"

### 7. Output

```markdown
## Review: [Feature/Task]

**Verdict**: APPROVED | CHANGES REQUESTED

### Gates

| Gate | Status | Method | Notes |
|------|--------|--------|-------|
| Functional | ✅ | Manual | Works as expected |
| Test | ✅ | npm test | 42 passed |
| Lint | ✅ | npm run lint | Clean |
| Types | ⏭️ | - | Not configured |
| Build | ✅ | npm run build | Success |
| Scope | ✅ | Diff | No creep |
| Security | ✅ | Manual | No issues |

### Issues Found
1. [P1] [Blocker issue]
2. [P2] [Important issue]

### Recommendations
- [Optional improvements]
```

## Verdicts

| Verdict | Meaning | Action |
|---------|---------|--------|
| APPROVED | All required gates pass | Ready to commit |
| CHANGES REQUESTED | Issues found | Back to worker |

## Priority Levels

| Level | Meaning | Blocks? |
|-------|---------|---------|
| P1 | Blocker | Yes |
| P2 | Important | Recommend fix |
| P3 | Minor | Optional |

## Lite Review

For simple tasks:

```markdown
**Review T1**: ✅ APPROVED
- Functional: Works
- No security concerns

Ready to commit.
```

## Templates

See [../coder-shared/templates/review-output.md](../coder-shared/templates/review-output.md)
