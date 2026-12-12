# CODER Integrations

## Git Pre-Commit Hook

Add to `.git/hooks/pre-commit` (make executable with `chmod +x`):

```bash
#!/bin/bash
# CODER pre-commit hook - Remind to run review

echo "🔍 CODER Pre-Commit Check"
echo ""

# Check for uncommitted CODER state tokens in staged files
if git diff --cached --name-only | xargs grep -l "CODER-STATE\|CODER-LITE" 2>/dev/null; then
    echo "⚠️  Found CODER state tokens in staged files."
    echo "   Consider removing before commit or including in PR description."
    echo ""
fi

# Remind about review
echo "✅ Checklist before commit:"
echo "   [ ] Tests pass"
echo "   [ ] Lint clean"
echo "   [ ] /coder-review completed (or manually verified)"
echo ""
read -p "Proceed with commit? (y/n) " -n 1 -r
echo ""
if [[ ! $REPLY =~ ^[Yy]$ ]]; then
    echo "Commit aborted."
    exit 1
fi

exit 0
```

## GitHub PR Template

Add to `.github/PULL_REQUEST_TEMPLATE.md`:

```markdown
## Summary

<!-- Brief description of changes -->

## CODER Context

<!-- If using CODER workflow, include relevant state -->

**Tasks Completed**:
- [ ] T1: [Description]
- [ ] T2: [Description]

**Review Status**:
- [ ] /coder-review passed
- [ ] All quality gates green

<details>
<summary>CODER State (if applicable)</summary>

<!-- Paste final state token here for continuity -->
```
[CODER-STATE v:1.0]
phase: review
task_id: T#
status: complete
scope: [files]
criteria: "..."
[/CODER-STATE]
```

</details>

## Test Plan

<!-- How was this tested? -->

- [ ] Unit tests pass
- [ ] Manual testing completed
- [ ] Edge cases verified

## Checklist

- [ ] Code follows project conventions
- [ ] No hardcoded secrets
- [ ] Documentation updated (if needed)
```

## VS Code Tasks (Optional)

Add to `.vscode/tasks.json`:

```json
{
  "version": "2.0.0",
  "tasks": [
    {
      "label": "CODER: Run Tests",
      "type": "shell",
      "command": "npm test",
      "problemMatcher": [],
      "group": "test"
    },
    {
      "label": "CODER: Lint",
      "type": "shell",
      "command": "npm run lint",
      "problemMatcher": ["$eslint-stylish"]
    },
    {
      "label": "CODER: Type Check",
      "type": "shell",
      "command": "npm run typecheck",
      "problemMatcher": ["$tsc"]
    },
    {
      "label": "CODER: All Gates",
      "type": "shell",
      "command": "npm run lint && npm run typecheck && npm test && npm run build",
      "problemMatcher": [],
      "group": {
        "kind": "build",
        "isDefault": true
      }
    }
  ]
}
```

## coder.yaml Example

Full project configuration:

```yaml
# coder.yaml - CODER workflow configuration
version: 1

stack: typescript  # typescript | python | go | rust | custom

commands:
  test: "npm test"
  lint: "npm run lint"
  types: "npm run typecheck"
  build: "npm run build"

gates:
  - name: "e2e"
    command: "npm run test:e2e"
    required: false
  - name: "security"
    command: "npm audit"
    required: true

workflow:
  plan_threshold: 3        # Files before requiring plan
  require_review: true     # Enforce review phase
  lite_mode: true          # Allow lite tokens
  team_mode: false         # Multi-contributor mode
  state_persistence: "pr_description"  # pr_description | local_file | none

onboarding:
  onboarded: true
  onboard_date: "2025-01-19"
  mode: "full"             # full | adaptive | minimal
```
