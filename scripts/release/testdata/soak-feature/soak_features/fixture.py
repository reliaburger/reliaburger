"""A soak feature's checks, for the feature layer's tests only
(test_soak_feature_layer.py). It reads the `fixture.txt` its collect hook
writes, counts the reads and owes one `tick` a cycle."""
import sustained_check


def findings(state, snapshot, now, fault_window):
    text = sustained_check.read(snapshot, "fixture.txt")
    if text is None:
        return []
    state["reads"] = state.get("reads", 0) + 1
    if text.strip() == "ok":
        return []
    return [sustained_check.finding("fixture", "info" if fault_window else "fail",
                                    f"fixture.txt says {text.strip()!r}", "rb-a-1")]


def required(metadata):
    return {"feature:fixture:tick": 8 if metadata.get("tier") == "final" else 4}


def gates(state, metadata, elapsed):
    reads = state.get("reads", 0)
    return [dict(feature="Fixture", check="fixture.txt read at every check", observed=str(reads),
                 required="≥ 2", verdict="PASS" if reads >= 2 else "FAIL")]
