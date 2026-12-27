import re

from common import Violation, fields, numbers, strings


PROFILES = {"codex": ["apply_patch"], "grok-build": ["Create", "Edit"]}
LIMITS = {"Chat": 40, "Messages": 64, "GenerateContent": 64, "Interactions": 64}
WIRES = set(LIMITS) | {"Responses"}


def call_half(value):
    call, separator, item = value.partition("|")
    if not call or not separator or not item or "|" in item:
        raise ValueError("invalid Responses composite")
    return call


def completion(event, completion_order):
    (_, entry, ordinal, profile, name, source, composite, call, result, provider_id) = fields(
        event, "op", "entry", "ordinal", "profile", "name", "source", "composite",
        "call", "result", "provider_id")
    numbers(entry, ordinal)
    strings(profile, name, source, call, result, provider_id)
    if (entry, ordinal) in completion_order:
        raise ValueError("duplicate call instance")
    if source not in WIRES or name not in PROFILES.get(profile, ()):
        raise ValueError("unknown source wire or tool profile")
    if type(composite) is not bool or (composite and source != "Responses"):
        raise ValueError("invalid ID encoding for source wire")
    if composite:
        call, result = call_half(call), call_half(result)
    if call != result:
        raise ValueError("invalid canonical pair")
    if provider_id != call:
        raise Violation("ToolCallIdSourceProvenance")
    return (entry, ordinal), name


def pairing(events):
    completion_order = {}
    aliases = {}
    op = None
    for event in events:
        op = event["op"]
        if op == "complete":
            instance, name = completion(event, completion_order)
            completion_order[instance] = name
            continue

        _, profile, target, live, pairs = fields(event, "op", "profile", "target", "live", "pairs")
        if op != "switch" or not completion_order:
            raise ValueError("expected switch after completion")
        if not isinstance(live, list) or not isinstance(pairs, list):
            raise ValueError("expected lists of tools and pairs")
        strings(profile, target, *live)
        if target not in WIRES or profile not in PROFILES:
            raise ValueError("unknown wire or profile")
        for pair in pairs:
            entry, ordinal, name, call, result = fields(
                pair, "entry", "ordinal", "name", "call", "result")
            numbers(entry, ordinal)
            strings(name)
            if not isinstance(call, str) or not isinstance(result, str):
                raise ValueError("expected string wire IDs")
            if target == "Responses":
                strings(call, result)
        if sorted(live) != PROFILES[profile]:
            raise Violation("LiveToolProfileIndependentOfHistory")
        expected_pairs = [
            (entry, ordinal, name)
            for (entry, ordinal), name in completion_order.items()
        ]
        observed_pairs = [
            (pair["entry"], pair["ordinal"], pair["name"]) for pair in pairs
        ]
        if observed_pairs != expected_pairs:
            raise Violation("HistoricalForeignToolProfileReplaysCleanly")

        used = set()
        for instance, pair in zip(completion_order, pairs):
            call, result = pair["call"], pair["result"]
            if target in LIMITS and any(
                    len(value) > LIMITS[target] or not re.fullmatch(r"[A-Za-z0-9_-]+", value)
                    for value in (call, result)):
                raise Violation("ToolCallIdConformsToTargetRegex")
            if call != result or call in used:
                raise Violation("ToolCallResultBijection")
            if aliases.setdefault((target, instance), call) != call:
                raise Violation("ToolCallAliasPrefixStable")
            used.add(call)
    if op != "switch":
        raise ValueError("missing final switch")
