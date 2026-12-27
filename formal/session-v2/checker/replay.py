from common import Violation, affinity, fields, numbers, strings


def check_overlays(overlays, accepted):
    if not isinstance(overlays, list):
        raise ValueError("expected a list of overlays")
    observed = set()
    for pair in overlays:
        if not isinstance(pair, list) or len(pair) != 2:
            raise ValueError("invalid overlay")
        block, binding = pair
        strings(block)
        observed.add((block, affinity(binding)))
    if len(observed) != len(overlays):
        raise ValueError("duplicate overlay")
    if observed - accepted:
        raise Violation("NoOverlayOnFailedRetry")
    if accepted - observed:
        raise Violation("AcceptedSuppressionsRetained")


def replay(events):
    accepted = set()
    attempts = set()
    last_projected = {}
    phase = "ready"
    checked_gemini = False
    for event in events:
        op = event["op"]
        if phase == "ready" and op == "reject":
            _, block, attempt, head, target = fields(
                event, "op", "block_hash", "attempt", "head", "target_affinity")
            strings(block)
            numbers(attempt, head)
            if attempt in attempts:
                raise ValueError("reused retry attempt")
            attempts.add(attempt)
            binding = affinity(target)
            pending = (block, binding)
            if pending in accepted:
                raise Violation("AcceptedSuppressionsRetained")
            if binding in last_projected and block not in last_projected[binding]:
                raise Violation("AcceptedSuppressionsRetained")
            expected = (attempt, head, binding)
            phase = "retry"
        elif phase == "retry" and op == "retry":
            _, http, overlays = fields(event, "op", "http", "overlays")
            if type(http) is not int or not 100 <= http <= 599:
                raise ValueError("invalid HTTP status")
            check_overlays(overlays, accepted)
            phase = "stream" if http == 200 else "ready"
        elif phase == "stream" and op == "terminal":
            _, outcome, attempt, head, target, overlays = fields(
                event, "op", "outcome", "attempt", "head", "target_affinity", "overlays")
            if outcome not in ("response.completed", "response.failed", "eof", "cancelled"):
                raise ValueError("unknown terminal outcome")
            numbers(attempt, head)
            identity = (attempt, head, affinity(target))
            if outcome == "response.completed" and identity == expected:
                accepted.add(pending)
            check_overlays(overlays, accepted)
            phase = "ready"
        elif phase == "ready" and op == "project":
            _, target, original, sent = fields(event, "op", "target_affinity", "original", "sent")
            if not isinstance(original, list) or not isinstance(sent, list):
                raise ValueError("expected lists of block hashes")
            strings(*original, *sent)
            binding = affinity(target)
            if sent != [h for h in original if (h, binding) not in accepted]:
                raise Violation("SurgicalSigSuppressKeepsOtherTurns")
            last_projected[binding] = set(sent)
        elif phase == "ready" and op == "gemini":
            _, block, source, target, sent = fields(
                event, "op", "block_hash", "source_affinity", "target_affinity", "sent")
            strings(block)
            origin, binding = affinity(source), affinity(target)
            if source["wire"] not in ("GenerateContent", "Interactions") or type(sent) is not bool:
                raise ValueError("expected a Gemini signature observation")
            if sent != (origin == binding and (block, binding) not in accepted):
                raise Violation("GeminiSignatureCompatible")
            checked_gemini = True
        else:
            raise ValueError("invalid retry sequence")
    if phase != "ready" or not (attempts or checked_gemini):
        raise ValueError("missing retry, terminal or Gemini observation")
