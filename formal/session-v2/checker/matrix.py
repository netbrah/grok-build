"""Shared inventory for TLC configurations and observable trace fixtures."""

import csv
from dataclasses import dataclass
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parents[1]
MODELS = {
    "JournalAtomicity",
    "CompactionV2",
    "BindingReplay",
    "ToolSchemaPairing",
    "StepExecution",
    "SubagentTopology",
}


@dataclass(frozen=True)
class Case:
    model: str
    case: str
    expect: str
    invariant: str
    distinct: str


def read_matrix(root=ROOT):
    checker = root / "checker"
    with (checker / "verdicts.tsv").open(newline="") as source:
        rows = csv.reader(source, delimiter="\t")
        if next(rows, None) != ["model", "case", "expect", "invariant", "distinct"]:
            raise ValueError("bad verdict matrix header")
        cases = []
        for line, fields in enumerate(rows, 2):
            if len(fields) != 5:
                raise ValueError(f"bad verdict row {line}")
            cases.append(Case(*fields))

    specs = {path.stem for path in (root / "spec").glob("*.tla")}
    if specs != MODELS:
        raise ValueError(f"unexpected model inventory {specs ^ MODELS}")
    expected = {path.name for path in (root / "cfg").glob("*.cfg")}
    expected.update(path.name for path in (checker / "traces").glob("*.json"))
    names = {row.case for row in cases}
    if not names or len(names) != len(cases) or names != expected:
        raise ValueError(f"missing, duplicate or extra verdicts {names ^ expected}")

    for model in sorted(MODELS):
        group = [row for row in cases if row.model == model]
        base = model + ".cfg"
        if base not in {row.case for row in group}:
            raise ValueError(f"missing base config for {model}")
        config = (root / "cfg" / base).read_text().split()
        if config[:8] != ["INIT", "Init", "NEXT", "Next", "CONSTANT", "Mutant", "=", '"None"']:
            raise ValueError(f"bad base config {base}")
        invariants = set(config[9:])
        if config[8:9] != ["INVARIANT"] or not invariants:
            raise ValueError(f"no invariants in {base}")
        targets = set()
        mutants = set()
        for row in group:
            if row.expect not in {"PASS", "VIOLATION"}:
                raise ValueError(f"unknown verdict for {row.case}")
            if row.expect == "PASS" and row.invariant != "-":
                raise ValueError(f"unexpected target for {row.case}")
            if row.expect == "VIOLATION" and row.invariant not in invariants:
                raise ValueError(f"unknown invariant for {row.case}")
            if row.case == base:
                if row.expect != "PASS" or int(row.distinct) <= 0:
                    raise ValueError(f"bad base verdict for {model}")
                continue
            if row.distinct != "-":
                raise ValueError(f"unexpected state count for {row.case}")
            if row.case.endswith(".cfg"):
                mutant = Path(row.case).stem
                config = (root / "cfg" / row.case).read_text().split()
                if (not mutant.startswith("M_") or row.expect != "VIOLATION" or
                        config != ["INIT", "Init", "NEXT", "Next", "CONSTANT", "Mutant",
                                   "=", f'"{mutant}"', "INVARIANT", row.invariant]):
                    raise ValueError(f"mutant config disagrees with matrix for {row.case}")
                targets.add(row.invariant)
                mutants.add(mutant)
        source = (root / "spec" / f"{model}.tla").read_text()
        named = set(re.findall(r'"(M_\w+)"', source))
        if named != mutants:
            raise ValueError(f"mutant inventory disagrees with {model} {named ^ mutants}")
        if targets != invariants:
            raise ValueError(f"missing mutant coverage for {model} {invariants - targets}")
        if {r.expect for r in group if r.case.endswith(".json")} != {"PASS", "VIOLATION"}:
            raise ValueError(f"missing positive or negative trace for {model}")
    if any(row.model not in MODELS for row in cases):
        raise ValueError("unknown model in verdict matrix")
    return cases
