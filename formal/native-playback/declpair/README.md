# declpair (FOR-8 L)

DeclPair.tla: the first-turn pairing exemption in `validate_declarations` on grok-build #36 @4cadb13c, with SHAPE in {current, narrowed, disc}.
`python3 gen-cfgs.py` writes 30 cfgs (3 shapes x 10 invariants). Run per lab `knowledge/formal/run-tlc-on-the-mac.md`:
`JOBS=14 ... ./run.sh DeclPair r3L 'DP_L_*'`. Receipt: `logs/summary-r3L.tsv`. Write-up: lab `swarm/kp-port-b/HANDOFF-formal-kpportb-decl-exemption.md`.
