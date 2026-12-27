from common import Violation, fields, numbers, strings


VALID_STATES = {"Intended", "Running", "Parked", "Completing", "Settled"}
VALID_LEASES = {"None", "Active", "Released", "Charged"}
VALID_OUTCOMES = {
    "Succeeded",
    "Failed",
    "Interrupted",
    "RestartLimitExceeded",
    "Denied",
    "Cancelled",
}
VALID_PARK_REASONS = {
    "HumanInteraction",
    "Signal",
    "ChildSteps",
    "Timer",
    "WorkflowPause",
}
VALID_WAKES = {"Signal", "HumanResponse", "ChildSettled", "Interrupted", "Timer"}


def _has_live_child(steps, parent_id):
    return any(
        step["parent"] == parent_id
        and not step["detached"]
        and step["state"] != "Settled"
        for step in steps.values()
    )


def _check_bool(value, name):
    if type(value) is not bool:
        raise ValueError(f"expected boolean {name}")


def step_execution(events):
    active_gen = 1
    max_crash_restarts = 2
    steps = {}
    signals = {}
    workflows = {}
    observed_any = False

    for event in events:
        if not isinstance(event, dict) or "op" not in event:
            raise ValueError("missing op")
        op = event["op"]
        observed_any = True

        if op == "config":
            _, gen, max_restarts = fields(event, "op", "gen", "max_crash_restarts")
            numbers(gen, max_restarts)
            if gen == 0 or steps:
                raise ValueError("config must appear before steps with gen >= 1")
            active_gen = gen
            max_crash_restarts = max_restarts

        elif op == "intend":
            (
                _,
                gen,
                step_id,
                parent,
                detached,
                tool_safe,
                caller_safe,
                lease_id,
                workflow,
            ) = fields(
                event,
                "op",
                "gen",
                "step_id",
                "parent",
                "detached",
                "tool_safe",
                "caller_safe",
                "lease_id",
                "workflow",
            )
            numbers(gen)
            strings(step_id)
            _check_bool(detached, "detached")
            _check_bool(tool_safe, "tool_safe")
            _check_bool(caller_safe, "caller_safe")
            if gen != active_gen:
                raise ValueError("intend generation mismatch")
            if step_id in steps:
                raise ValueError("duplicate step_id")
            if lease_id is not None:
                strings(lease_id)
            if parent is not None:
                strings(parent)
                if parent not in steps:
                    raise ValueError("unknown parent step")
                p = steps[parent]
                if p["state"] in ("Completing", "Settled") or p["cancel_requested"]:
                    raise Violation("NoChildSpawnUnderDrainingOrSettledParent")
            elif detached:
                raise ValueError("detached requires parent")

            if workflow is not None:
                run_id, seq, call_kind, req_hash, prev_key, lane_key = fields(
                    workflow,
                    "run_id",
                    "seq",
                    "call_kind",
                    "request_hash",
                    "prev_lane_key",
                    "lane_key",
                )
                numbers(seq)
                strings(run_id, call_kind, req_hash, prev_key, lane_key)
                wf = workflows.setdefault(
                    run_id, {"next_seq": 0, "lane_key": "root", "calls": {}}
                )
                if seq != wf["next_seq"] or prev_key != wf["lane_key"]:
                    raise Violation("WorkflowSeqDeterministicReplay")
                wf["next_seq"] = seq + 1
                wf["lane_key"] = lane_key
                wf["calls"][seq] = (call_kind, req_hash, lane_key)

            steps[step_id] = {
                "state": "Intended",
                "parent": parent,
                "detached": detached,
                "replay": "Safe" if (tool_safe and caller_safe) else "Never",
                "attempts": 0,
                "crash_restarts": 0,
                "side_effects": 0,
                "last_effect_attempt": 0,
                "lease": "Active" if lease_id is not None else "None",
                "cancel_requested": False,
                "park_reason": None,
                "park_payload": None,
                "pending_outcome": None,
                "outcome": None,
            }

        elif op == "attempt":
            _, gen, step_id, attempt_no = fields(event, "op", "gen", "step_id", "attempt_no")
            numbers(gen, attempt_no)
            strings(step_id)
            if gen != active_gen or step_id not in steps or attempt_no == 0:
                raise ValueError("invalid attempt")
            step = steps[step_id]
            if step["cancel_requested"]:
                raise Violation("NeverStepAtMostOnce")
            if step["replay"] == "Never" and step["attempts"] >= 1:
                raise Violation("NeverStepAtMostOnce")
            if step["crash_restarts"] > max_crash_restarts:
                raise Violation("SafeStepBoundedCrashRetries")
            if step["state"] != "Intended" and not (
                step["replay"] == "Safe" and step["state"] == "Running"
            ):
                raise ValueError("attempt requires Intended step")
            if attempt_no != step["attempts"] + 1:
                raise ValueError("non-monotonic attempt_no")
            step["attempts"] = attempt_no
            step["state"] = "Running"

        elif op == "effect":
            _, gen, step_id = fields(event, "op", "gen", "step_id")
            numbers(gen)
            strings(step_id)
            if gen != active_gen:
                raise ValueError("effect generation mismatch")
            step = steps.get(step_id)
            if (
                step is None
                or step["state"] != "Running"
                or step["attempts"] < 1
                or step["last_effect_attempt"] >= step["attempts"]
            ):
                raise Violation("IntentAndAttemptBeforeEffect")
            step["side_effects"] += 1
            step["last_effect_attempt"] = step["attempts"]

        elif op == "checkpoint":
            _, gen, step_id = fields(event, "op", "gen", "step_id")
            numbers(gen)
            strings(step_id)
            if gen != active_gen or step_id not in steps:
                raise ValueError("invalid checkpoint")
            step = steps[step_id]
            if step["state"] != "Running":
                raise ValueError("checkpoint requires Running step")
            step["crash_restarts"] = 0

        elif op == "park":
            _, gen, step_id, reason, payload_blob = fields(
                event, "op", "gen", "step_id", "reason", "prompt_payload_blob"
            )
            numbers(gen)
            strings(step_id, reason)
            if gen != active_gen or step_id not in steps or reason not in VALID_PARK_REASONS:
                raise ValueError("invalid park")
            step = steps[step_id]
            if step["state"] != "Running":
                raise ValueError("park requires Running step")
            if reason == "HumanInteraction":
                if (
                    not isinstance(payload_blob, str)
                    or not payload_blob
                    or set(payload_blob) == {"0"}
                ):
                    raise Violation("ParkedHumanInteractionHasPayload")
            elif payload_blob is not None:
                strings(payload_blob)
            step["state"] = "Parked"
            step["crash_restarts"] = 0
            step["park_reason"] = reason
            step["park_payload"] = payload_blob

        elif op == "signal":
            _, gen, step_id, key, delivery_id, out_of_band = fields(
                event, "op", "gen", "step_id", "key", "delivery_id", "out_of_band"
            )
            numbers(gen)
            strings(step_id, key, delivery_id)
            _check_bool(out_of_band, "out_of_band")
            if gen != active_gen or step_id not in steps:
                raise ValueError("invalid signal")
            step = steps[step_id]
            if step["state"] in ("Completing", "Settled"):
                raise ValueError("cannot signal draining or settled step")
            slot_key = (step_id, key)
            if signals.get(slot_key, "None") == "None":
                signals[slot_key] = "Buffered"

        elif op == "resume":
            _, gen, step_id, wake, signal_key = fields(
                event, "op", "gen", "step_id", "wake", "signal_key"
            )
            numbers(gen)
            strings(step_id, wake)
            if gen != active_gen or step_id not in steps or wake not in VALID_WAKES:
                raise ValueError("invalid resume")
            step = steps[step_id]
            if step["state"] != "Parked":
                raise ValueError("resume requires Parked step")
            if wake == "Signal":
                if step["park_reason"] not in ("Signal", "HumanInteraction"):
                    raise Violation("SignalSingleUsePerStepKey")
                strings(signal_key)
                slot_key = (step_id, signal_key)
                slot = signals.get(slot_key, "None")
                if slot == "Consumed":
                    raise Violation("SignalSingleUsePerStepKey")
                if slot != "Buffered":
                    raise ValueError("signal resume without buffered signal")
                signals[slot_key] = "Consumed"
            elif signal_key is not None:
                raise ValueError("unexpected signal_key on non-signal wake")
            elif wake == "HumanResponse":
                if step["park_reason"] != "HumanInteraction":
                    raise Violation("ParkedHumanInteractionHasPayload")
            elif wake == "ChildSettled":
                if step["park_reason"] != "ChildSteps" or _has_live_child(steps, step_id):
                    raise Violation("ChildCancellationBottomUp")
            elif wake == "Timer":
                if step["park_reason"] != "Timer":
                    raise ValueError("Timer wake requires Timer park_reason")
            step["state"] = "Running"
            step["park_reason"] = None
            step["park_payload"] = None

        elif op == "cancel":
            _, gen, step_id, out_of_band = fields(
                event, "op", "gen", "step_id", "out_of_band"
            )
            numbers(gen)
            strings(step_id)
            _check_bool(out_of_band, "out_of_band")
            if gen != active_gen or step_id not in steps:
                raise ValueError("invalid cancel")
            step = steps[step_id]
            if step["state"] == "Settled":
                raise ValueError("cannot cancel settled step")
            step["cancel_requested"] = True
            if _has_live_child(steps, step_id) and step["state"] != "Completing":
                step["state"] = "Completing"
                step["park_reason"] = None
                step["park_payload"] = None
                if step["pending_outcome"] is None:
                    step["pending_outcome"] = "Cancelled"

        elif op == "drain":
            if "pending_outcome" in event:
                _, gen, step_id, pending_outcome = fields(
                    event, "op", "gen", "step_id", "pending_outcome"
                )
                strings(pending_outcome)
                if pending_outcome not in VALID_OUTCOMES:
                    raise ValueError("invalid pending_outcome on drain")
            else:
                _, gen, step_id = fields(event, "op", "gen", "step_id")
                pending_outcome = None
            numbers(gen)
            strings(step_id)
            if gen != active_gen or step_id not in steps:
                raise ValueError("invalid drain")
            step = steps[step_id]
            if step["state"] in ("Completing", "Settled"):
                raise ValueError("cannot drain already draining or settled step")
            step["state"] = "Completing"
            step["park_reason"] = None
            step["park_payload"] = None
            step["pending_outcome"] = (
                pending_outcome
                if pending_outcome is not None
                else ("Cancelled" if step["cancel_requested"] else "Succeeded")
            )

        elif op == "settle":
            _, gen, step_id, outcome = fields(event, "op", "gen", "step_id", "outcome")
            numbers(gen)
            strings(step_id, outcome)
            if step_id not in steps or outcome not in VALID_OUTCOMES:
                raise ValueError("invalid settle")
            step = steps[step_id]
            if gen < active_gen or step["state"] == "Settled":
                raise Violation("MemoizedResultStable")
            if step["pending_outcome"] is not None and outcome != step["pending_outcome"]:
                raise Violation("MemoizedResultStable")
            if gen != active_gen:
                raise ValueError("future settle generation")
            if _has_live_child(steps, step_id):
                raise Violation("ChildCancellationBottomUp")
            step["state"] = "Settled"
            step["pending_outcome"] = None
            step["outcome"] = outcome
            step["park_reason"] = None
            step["park_payload"] = None
            if step["lease"] == "Active":
                step["lease"] = "Released"

        elif op == "recover":
            _, gen, observed = fields(event, "op", "gen", "observed")
            numbers(gen)
            if gen <= active_gen or not isinstance(observed, dict):
                raise ValueError("invalid recover")
            if set(observed) != set(steps):
                raise ValueError("recover observation must cover all known steps")
            active_gen = gen
            prior = {sid: dict(step) for sid, step in steps.items()}
            for sid, obs in observed.items():
                obs_state, obs_outcome, obs_lease, obs_restarts = fields(
                    obs, "state", "outcome", "lease", "crash_restarts"
                )
                numbers(obs_restarts)
                if obs_state not in VALID_STATES or obs_lease not in VALID_LEASES:
                    raise ValueError("invalid recovered step observation")
                if obs_outcome is not None and obs_outcome not in VALID_OUTCOMES:
                    raise ValueError("invalid recovered outcome")
                prev = prior[sid]
                has_surviving_child = any(
                    other["parent"] == sid
                    and not other["detached"]
                    and observed[cid]["state"] != "Settled"
                    for cid, other in prior.items()
                )
                if prev["state"] == "Parked":
                    if (
                        obs_state != "Parked"
                        or obs_outcome is not None
                        or obs_restarts != prev["crash_restarts"]
                    ):
                        raise Violation("ParkedStepSurvivesCrashUninterrupted")
                    if obs_lease != prev["lease"]:
                        raise ValueError("Parked step lease mutated on recover")
                elif prev["state"] == "Running":
                    if prev["lease"] == "Active" and obs_lease != "Charged":
                        raise Violation("UnresolvedLeaseChargedOnRecover")
                    if prev["lease"] != "Active" and obs_lease != prev["lease"]:
                        raise ValueError("Running step lease mutated unexpectedly on recover")
                    if prev["cancel_requested"]:
                        if obs_state in ("Intended", "Running"):
                            raise Violation("MemoizedResultStable")
                        if obs_state == "Settled" and has_surviving_child:
                            raise Violation("ChildCancellationBottomUp")
                        expected_state = "Completing" if has_surviving_child else "Settled"
                        if obs_state != expected_state:
                            raise ValueError("invalid cancelled recovery state")
                        if obs_state == "Settled" and obs_outcome != "Cancelled":
                            raise ValueError("cancelled crash settlement must be Cancelled")
                        if obs_state == "Completing":
                            if obs_outcome is not None:
                                raise ValueError("Completing step must not have final outcome")
                            steps[sid]["pending_outcome"] = "Cancelled"
                        if obs_restarts != prev["crash_restarts"]:
                            raise ValueError("cancelled crash_restarts mutated on recover")
                    elif prev["replay"] == "Never":
                        if obs_state in ("Intended", "Running"):
                            raise Violation("NeverStepAtMostOnce")
                        if obs_state == "Settled" and has_surviving_child:
                            raise Violation("ChildCancellationBottomUp")
                        expected_state = "Completing" if has_surviving_child else "Settled"
                        if obs_state != expected_state:
                            raise ValueError("invalid Never recovery state")
                        if obs_state == "Settled" and obs_outcome != "Interrupted":
                            raise ValueError("Never crash settlement must be Interrupted")
                        if obs_state == "Completing":
                            if obs_outcome is not None:
                                raise ValueError("Completing step must not have final outcome")
                            steps[sid]["pending_outcome"] = "Interrupted"
                        if obs_restarts != prev["crash_restarts"]:
                            raise ValueError("Never crash_restarts mutated on recover")
                    else:
                        expected_restarts = prev["crash_restarts"] + 1
                        if expected_restarts > max_crash_restarts:
                            if (
                                obs_state in ("Intended", "Running")
                                or obs_restarts > max_crash_restarts
                            ):
                                raise Violation("SafeStepBoundedCrashRetries")
                            if obs_state == "Settled" and has_surviving_child:
                                raise Violation("ChildCancellationBottomUp")
                            expected_state = "Completing" if has_surviving_child else "Settled"
                            if obs_state != expected_state:
                                raise ValueError("invalid Safe overflow recovery state")
                            if (
                                obs_state == "Settled"
                                and obs_outcome != "RestartLimitExceeded"
                            ):
                                raise ValueError(
                                    "Safe overflow settlement must be RestartLimitExceeded"
                                )
                            if obs_state == "Completing":
                                if obs_outcome is not None:
                                    raise ValueError("Completing step must not have final outcome")
                                steps[sid]["pending_outcome"] = "RestartLimitExceeded"
                            if obs_restarts != prev["crash_restarts"]:
                                raise ValueError("Safe overflow crash_restarts mutated on recover")
                        else:
                            if (
                                obs_state != "Intended"
                                or obs_restarts != expected_restarts
                                or obs_outcome is not None
                            ):
                                raise ValueError("Safe crash must schedule bounded retry")
                elif prev["state"] == "Settled":
                    if obs_state != "Settled" or obs_outcome != prev["outcome"]:
                        raise Violation("MemoizedResultStable")
                    if obs_lease != prev["lease"] or obs_restarts != prev["crash_restarts"]:
                        raise ValueError("Settled step mutated on recover")
                else:
                    if prev["state"] == "Completing" and obs_state in ("Intended", "Running"):
                        raise Violation("MemoizedResultStable")
                    if obs_state == "Settled" and has_surviving_child:
                        raise Violation("ChildCancellationBottomUp")
                    if (
                        obs_state != prev["state"]
                        or obs_outcome != prev["outcome"]
                        or obs_lease != prev["lease"]
                        or obs_restarts != prev["crash_restarts"]
                    ):
                        raise ValueError("Intended or Completing step mutated on recover")

                steps[sid]["state"] = obs_state
                steps[sid]["outcome"] = obs_outcome
                steps[sid]["lease"] = obs_lease
                steps[sid]["crash_restarts"] = obs_restarts

        elif op == "replay_workflow":
            _, run_id, seq, call_kind, req_hash, lane_key = fields(
                event, "op", "run_id", "seq", "call_kind", "request_hash", "lane_key"
            )
            numbers(seq)
            strings(run_id, call_kind, req_hash, lane_key)
            wf = workflows.get(run_id)
            if wf is None or wf["calls"].get(seq) != (call_kind, req_hash, lane_key):
                raise Violation("WorkflowSeqDeterministicReplay")

        else:
            raise ValueError(f"unknown op {op}")

    if not observed_any or not steps:
        raise ValueError("empty StepExecution trace")
