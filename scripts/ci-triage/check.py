"""Run the actual workflow step locally with stubbed git, cargo, m4m and board."""
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap

driver = Path(sys.argv[1]).resolve(strict=True)
workflow = Path(".github/workflows/ci.yml").read_text()
step = workflow.split("- name: Triage a red gate with ilogpipe", 1)[1]
# GitHub decides this one, so only the source can be checked here.
assert "if: ${{ !cancelled() }}\n" in step.split("        run: |", 1)[0]
script = textwrap.dedent(step.split("        run: |", 1)[1].split("\n      - ", 1)[0])
script = script.replace("${{ matrix.os }}", "offline")


def check(answer, exits="001", retry=0, expected=1, calls=(), key="dummy"):
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)

        def stub(name, body):
            file = root / name
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text("#!/bin/sh\n" + body + "\n")
            file.chmod(0o700)

        stub("git", "exit 0")
        stub("cargo", """
case "$1" in
    build) exit 0 ;;
    run) exec "$DRIVER" ;;
    fmt|clippy|test) echo "$1" >> "$HOME/calls"; exit "$RETRY" ;;
    *) exit 99 ;;
esac""")
        stub("ccr-config/target/debug/m4m", """
[ "$*" = --json ] && [ -z "$AI_BOARD_KEY$CCR_CONFIG_TOKEN" ] || exit 2
cat >> "$HOME/judged"
cat "$HOME/answer" """)
        stub("ccr-config/target/release/cc_claude", 'cp "$5" "$HOME/post"')
        for name in ["format", "clippy", "tests"]:
            (root / f"ci-{name}.log").write_text("PRIVATE connection reset /private/keys\n")
        (root / "answer").write_text(answer)
        (root / "calls").touch()
        env = dict(PATH=f"{temp}:/usr/bin:/bin", HOME=temp, RUNNER_TEMP=temp,
                   DRIVER=str(driver), RETRY=str(retry), CCR_CONFIG_TOKEN="dummy",
                   OPENROUTER_API_KEY=key, AI_BOARD_KEY="dummy",
                   GITHUB_STEP_SUMMARY=str(root / "summary"))
        env.update(zip(["format_exit", "clippy_exit", "tests_exit"], exits))
        result = subprocess.run(["bash", "-eo", "pipefail", "-c", script],
                                env=env, cwd=root, capture_output=True, timeout=20)
        assert result.returncode == expected, (answer, result)
        assert (root / "calls").read_text().splitlines() == list(calls)
        judged = len(exits) == 3 and exits != "000" and bool(key)
        for name in ["judged", "post", "summary"]:
            file = root / name
            assert file.exists() == (judged or name == "summary"), (name, result)
            if file.exists():
                assert "PRIVATE" not in file.read_text()
        if judged:
            assert (root / "judged").read_text().count("network=1") == exits.count("1")


again = '{"reason":"PRIVATE", "verdict": "RETRYABLE"}'
check(again, "000", expected=0)
check(again, "00")
check(again, key="")
check(again, expected=0, calls=["test"])
check(again, "111", retry=1, calls=["fmt", "clippy", "test"])
for invalid in ["OK", "ATTENTION", "BLOCK", "UNKNOWN"]:
    check('{"verdict":"' + invalid + '"}')
check("PRIVATE invalid")
print("Offline triage checks passed")
