# State Token Templates

## Full Token (>3 files or complex tasks)

```
[CODER-STATE v:1.0]
phase: plan|work|review
task_id: T1
status: pending|in_progress|complete|blocked
scope: [file1.ts, file2.ts, file3.ts, file4.ts]
criteria: "Description of success criteria"
checkpoint: next_phase
dependencies: [T0]
assigned: worker_id
relaxed: []
[/CODER-STATE]
```

### Fields

| Field | Required | Description |
|-------|----------|-------------|
| v | Yes | Schema version (1.0) |
| phase | Yes | Current phase: plan, work, review |
| task_id | Yes | Task identifier (T1, T2, etc.) |
| status | Yes | pending, in_progress, complete, blocked |
| scope | Yes | List of files in scope |
| criteria | Yes | Success criteria description |
| checkpoint | No | Next phase or task |
| dependencies | No | List of prerequisite task IDs |
| assigned | No | Worker identifier |
| relaxed | No | List of relaxation events (Adaptive mode) |

## Lite Token (≤3 files, simple tasks)

```
[CODER-LITE task:T1 scope:file1.ts,file2.ts status:done phase:work criteria:"fix typo"]
```

### Fields

| Field | Required | Description |
|-------|----------|-------------|
| task | Yes | Task ID or "-" for unnamed |
| scope | Yes | Comma-separated file list |
| status | Yes | pending, done, blocked |
| phase | Yes | work or review |
| criteria | Yes* | Required before marking done |

*Criteria required for review/completion verification.

## Version Handling

- Full tokens include `v:1.0`
- Lite tokens omit version (inferred from structure)
- Incompatible versions: Prompt user to migrate

## Relaxation Events

When Adaptive/Minimal mode softens enforcement, log in `relaxed`:

```
relaxed: [refusal_downgraded, scope_expanded, review_skipped, plan_bypassed]
```
