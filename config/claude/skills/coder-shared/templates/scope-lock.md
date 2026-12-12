# Scope Detection Protocol

## Step 1: Ask First

Before any implementation:
> "Which files will this task modify? Please list them, or say 'unknown'."

## Step 2: Handle Response

| Response | Action |
|----------|--------|
| Lists ≤3 files | Lite mode |
| Lists >3 files | Full mode (require plan) |
| "Unknown" | Heuristic scan |
| No response | Default to plan mode |

## Step 3: Heuristic Scan

If scope unknown, run automated scan:

**Parameters**:
- Depth: Medium (imports 2 levels)
- Cap: 25 files maximum
- Timeout: 15 seconds
- Exclusions: binaries, files >1MB, node_modules, vendor, venv, lock files

**Step 3a: Gather Search Context**

Ask user:
> "What keywords, function names, or patterns should I search for?"

If user provides terms, use them. If not, infer from task description.

**Step 3b: Detect File Patterns**

| Stack | Extensions |
|-------|------------|
| typescript | `*.ts,*.tsx,*.js,*.jsx` |
| python | `*.py` |
| go | `*.go` |
| rust | `*.rs` |
| unknown | Ask user or use `*` |

**Step 3c: Run Search**

Use ripgrep (rg) with exclusions:
```bash
rg -l "<search_terms>" --type-add 'code:*.{ts,tsx,js,py,go,rs}' -t code \
   --glob '!node_modules' --glob '!vendor' --glob '!venv' \
   --glob '!*.lock' --glob '!dist' --glob '!build' \
   --max-filesize 1M | head -25
```

Or with basic grep:
```bash
grep -rl "<search_terms>" . \
   --include="*.<ext>" \
   --exclude-dir={node_modules,vendor,venv,dist,build} \
   | head -25
```

Replace `<search_terms>` with user-provided keywords.
Replace `<ext>` with stack-appropriate extensions.

**Present findings**:
> "Based on searching for '[terms]', these files may be affected: [list].
> Confirm scope or switch to /coder-plan?"

## Step 4: Lock Scope

Once confirmed, create scope lock:

```
[SCOPE-LOCK]
files: [file1.ts, file2.ts]
confirmed_by: user|heuristic
mode: lite|full
[/SCOPE-LOCK]
```

## Enforcement

- Refuse modifications outside locked scope
- Re-confirmation required to expand scope
- In Adaptive mode: Allow expansion with audit note
