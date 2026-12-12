# Review Output Template

## Format

```markdown
## Review: [Feature/Task Name]

**Verdict**: APPROVED | CHANGES REQUESTED

### Gates

| Gate | Status | Method | Notes |
|------|--------|--------|-------|
| Functional | ✅/❌ | Manual/Command | [Details] |
| Test | ✅/❌/⏭️ | [command] | [Result] |
| Lint | ✅/❌/⏭️ | [command] | [Result] |
| Types | ✅/❌/⏭️ | [command] | [Result] |
| Build | ✅/❌/⏭️ | [command] | [Result] |
| Scope | ✅/❌ | Diff check | [Creep?] |
| Security | ✅/❌ | Manual | [Issues?] |

### Issues Found
1. [P1/P2/P3] [Issue description + location + suggested fix]

### Recommendations
- [Optional improvements, follow-up tasks]
```

## Gate Status Icons

| Icon | Meaning |
|------|---------|
| ✅ | Passed |
| ❌ | Failed |
| ⏭️ | Skipped (not configured) |
| ⚠️ | Warning (optional gate failed) |

## Verdicts

| Verdict | Meaning |
|---------|---------|
| APPROVED | All required gates pass, ready to commit |
| CHANGES REQUESTED | Issues must be fixed before commit |

## Priority Levels

| Level | Meaning |
|-------|---------|
| P1 | Blocker - must fix |
| P2 | Important - should fix |
| P3 | Minor - nice to fix |

## Lite Review

For simple tasks:

```markdown
**Review T1**: ✅ APPROVED
- Functional: Works as expected
- No security concerns

Ready to commit.
```
