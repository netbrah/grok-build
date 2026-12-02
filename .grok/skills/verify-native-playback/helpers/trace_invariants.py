"""Safety predicates over observed states, separate from trace reachability."""
UNKNOWN = "UNKNOWN"


def check_invariants(trace):
    checks = []

    def add(name, holds, witness):
        checks.append({"property": name, "verdict": UNKNOWN if holds is None else "PASS" if holds else "FAIL",
                       "witness": witness})

    for step in trace.get("steps", []):
        if step.get("op") != "turn":
            continue
        mode, raw, d2 = (step.get(key, UNKNOWN) for key in ("mode", "raw", "d2"))
        if mode == "Selected":
            if step.get("b", UNKNOWN) != UNKNOWN:
                add("NativePlayback.SelectedOnlyMessages", step["b"] == "msgs", step.get("request", trace["id"]))
            if d2 != UNKNOWN and d2 != "any":
                add("NativePlayback.NoD2UnderSelected", d2 == "F", step.get("request", trace["id"]))
            if raw not in (UNKNOWN, "any") and d2 not in (UNKNOWN, "any"):
                add("NativePlayback.NoMixedSend", not (raw == "T" and d2 == "T"), step.get("request", trace["id"]))
        elif mode == "Inactive" and raw not in (UNKNOWN, "any"):
            add("NativePlayback.NoRawOnInactive", raw == "F", step.get("request", trace["id"]))
    observations = trace.get("observations", {})
    for state in observations.get("states", []):
        if state.get("term") == "cancelled":
            known = state.get("grp", UNKNOWN) != UNKNOWN and isinstance(state.get("waiting"), list)
            add("AbandonedCancel.MarkerConsistent",
                state["grp"] == "abandoned" and not state["waiting"] if known else None, state)
    pending, target = None, None
    for action in observations.get("actions", []):
        op = action.get("action")
        if op == "MidSwitch":
            target = action.get("target")
            add("CipherSwitch.MidSwitchArms", action.get("pending") is True if "pending" in action else None, action)
        elif op == "Send" and pending:
            known_target = target not in (None, UNKNOWN) and action.get("target") not in (None, UNKNOWN)
            add("CipherSwitch.LatestTarget", action["target"] == target if known_target else None, action)
            if action.get("pending") is False:
                outcome = action.get("outcome", UNKNOWN)
                add("CipherSwitch.PendingClearAfterSettled", outcome == "ok" if outcome != UNKNOWN else None, action)
                if outcome == "ok":
                    target = None
        elif op == "SideSend" and pending:
            add("CipherSwitch.SideSendPreservesPending", action.get("pending") is True if "pending" in action else None, action)
        if "pending" in action:
            pending = action["pending"] if isinstance(action["pending"], bool) else None
    for protected in observations.get("protected", []):
        add("ProtectedBytes." + protected["field"],
            protected.get("actual") == protected.get("expected") if protected.get("context") == "same-model" else None,
            protected)
    for request in observations.get("results", []):
        ids = request["ids"]
        add("AbandonedCancel.NoDupResultShipped", len(ids) == len(set(ids)), request["request"])
    native = observations.get("native", {})
    if native.get("snapshot_expected"):
        add("NativeStore.SnapshotPresent", native.get("present") is True, "native-copy-receipt.json")
    if native.get("present"):
        add("NativeStore.AuthorityPresent", native.get("authority") is True, "session/native_history/authority.json")
        add("NativeStore.CopyFidelity", True if native.get("copy_fidelity") else None, "native-copy-receipt.json")
        if "checkpoint_expected" in native:
            add("NativeStore.AuthorityCheckpoint", native["checkpoint_expected"] == native.get("checkpoint_actual"), "current.json")
    for blob in observations.get("blobs", []):
        add("NativeStore.ReferencedBlob", blob["present"] is True and blob["actual"] == blob["expected"]
            and blob["actual_bytes"] == blob["byte_len"], blob["file"])
    for wire in observations.get("wire", []):
        if wire.get("attribution") != "matched":
            add("CapturedWire.Attribution", None, wire)
            continue
        add("CapturedWire.redacted.invalid", wire.get("redacted.invalid") is True, wire["request"])
        add("CapturedWire.HTTP200", wire.get("status") == 200, wire["request"])
        add("CapturedWire.Complete", True if wire.get("complete") is True else None, wire["request"])
        add("CapturedWire.ResponseFidelity", wire["actual"] == wire["expected"] if not wire.get("redacted") else None, wire["request"])
    return {"checks": checks, "violations": [item for item in checks if item["verdict"] == "FAIL"],
            "inconclusive": [item for item in checks if item["verdict"] == UNKNOWN]}
