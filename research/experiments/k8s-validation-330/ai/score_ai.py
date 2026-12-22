"""Score the AI arms with the same rule as the tools (score.py): a verdict alone is not a
detection, a finding must name the expected object and match the key's pattern.

    python3 -B ai/score_ai.py        # writes ai/summary.json
"""
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from score import score_arm  # noqa: E402 - path set above


def as_arm(review):
    cases = {}
    for entry in review:
        findings = []
        for finding in entry["findings"]:
            kind, _, name = finding["object"].partition("/")
            findings.append({"rule": finding.get("field", ""), "kind": kind, "name": name,
                             "message": finding["problem"]})
        cases[entry["case"]] = {"status": "ran", "findings": findings}
    return {"baseline_findings": [], "cases": cases}


def summarize(key):
    summary = {}
    for path in sorted((HERE / "results").glob("*.json")):
        scored = score_arm(as_arm(json.loads(path.read_text())), key)
        summary[path.stem] = {
            "detected": scored["detected"],
            "missed": [c for c, r in scored["cases"].items() if r["verdict"] == "missed"],
            "false_alarms": [c for c, r in scored["noise"]["controls"].items() if r["new_findings"]],
        }
    return summary


def main():
    summary = summarize(json.loads((HERE.parent / "answer-key.json").read_text())["cases"])
    (HERE / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
