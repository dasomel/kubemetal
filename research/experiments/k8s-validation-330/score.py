"""The detection rule, shared by every arm.

A case is detected only if at least one finding is (1) new compared with the unmodified
stack and (2) about the injected defect: attached to one of the key's expected objects AND
its rule id, title or message matches the key's pattern. Both tool-independent parts live in
answer-key.json, so a disputed verdict can be re-scored from the raw findings.
"""
import re
from collections import Counter


def fingerprint(finding):
    return (finding["rule"], finding["kind"], finding["name"], finding["message"])


def new_findings(findings, baseline):
    seen = Counter(map(fingerprint, baseline))
    fresh = []
    for finding in findings:
        key = fingerprint(finding)
        if seen[key]:
            seen[key] -= 1
        else:
            fresh.append(finding)
    return fresh


def concerns(finding, expected):
    target = f"{finding['kind']}/{finding['name']}"
    text = f"{finding['rule']} {finding.get('title', '')} {finding['message']}"
    return target in expected["objects"] and bool(re.search(expected["pattern"], text, re.I))


def score_arm(arm, key):
    """`arm` is a result document from runner.py, `key` the answer key's `cases` mapping."""
    baseline = arm["baseline_findings"]
    rows, noise_controls, off_target = {}, {}, 0
    detected = missed = not_applicable = 0
    for name, entry in sorted(key.items()):
        result = arm["cases"][name]
        applicable = result["status"] == "ran"
        base = result.get("baseline_findings", baseline)
        fresh = new_findings(result["findings"], base) if applicable else []
        if entry["defect"] is None:
            if applicable:
                noise_controls[name] = {"control": entry["control"], "new_findings": len(fresh),
                                        "rules": sorted(f["rule"] for f in fresh)}
            continue
        if not applicable:
            not_applicable += 1
            rows[name] = {"defect": entry["defect"], "verdict": "not_applicable",
                          "reason": result["reason"]}
            continue
        hits = [f for f in fresh if concerns(f, entry["expected"])]
        off_target += len(fresh) - len(hits)
        detected += bool(hits)
        missed += not hits
        rows[name] = {"defect": entry["defect"], "verdict": "detected" if hits else "missed",
                      "matched_rules": sorted({f["rule"] for f in hits}), "new_findings": len(fresh)}
    return {"detected": detected, "missed": missed, "not_applicable": not_applicable,
            "noise": {"baseline_findings": len(baseline), "controls": noise_controls,
                      "controls_new_total": sum(c["new_findings"] for c in noise_controls.values()),
                      "off_target_new_on_defects": off_target},
            "cases": rows}
