"""Build the blinded inputs of the AI arms: the stack plus one text file per change.

    python3 -B ai/inputs.py <new directory>
"""
import difflib
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent


def change_text(case, base):
    parts = []
    for path in sorted(case.iterdir()):
        text = path.read_text()
        if path.name != "stack.yaml":
            parts.append(f"new file {path.name}:\n{text}")
            continue
        diff = difflib.unified_diff(base.splitlines(True), text.splitlines(True),
                                    "a/stack.yaml", "b/stack.yaml", n=6)
        parts.append("".join(diff) or "stack.yaml: unchanged\n")
    return "\n".join(parts)


def main(out):
    base = (HERE / "base.yaml").read_text()
    changes = out / "changes"
    changes.mkdir(parents=True)
    (out / "stack.yaml").write_text(base)
    for case in sorted((HERE / "cases").iterdir()):
        (changes / f"{case.name}.txt").write_text(change_text(case, base))


if __name__ == "__main__":
    main(Path(sys.argv[1]))
