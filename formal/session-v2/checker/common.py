class Violation(Exception):
    """Only a well-formed observation can witness a named violation."""


def fields(event, *keys):
    if not isinstance(event, dict) or set(event) != set(keys):
        raise ValueError(f"expected fields {keys}")
    return tuple(event[key] for key in keys)


def numbers(*values):
    if any(type(value) is not int or value < 0 for value in values):
        raise ValueError("expected nonnegative integers")


def strings(*values):
    if any(not isinstance(value, str) or not value for value in values):
        raise ValueError("expected nonempty strings")


def affinity(record):
    """Return the full replay identity, treating the beta flags as a set."""
    *labels, thinking, betas = fields(
        record, "provider_id", "wire", "endpoint_origin", "wire_model_id",
        "account_scope", "enc_affinity_pin", "responses_framing",
        "thinking_enabled", "replay_affecting_betas")
    strings(*labels)
    if type(thinking) is not bool or not isinstance(betas, list):
        raise ValueError("invalid replay flags")
    strings(*betas)
    if len(set(betas)) != len(betas):
        raise ValueError("duplicate replay beta")
    return (*labels, thinking, frozenset(betas))
