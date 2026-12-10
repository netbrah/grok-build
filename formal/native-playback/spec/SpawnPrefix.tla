---- MODULE SpawnPrefix ----
\* #51 85afa10b8, ruling B (NoUnpublishedPrefix). What does a later init see of the spawn prefix
\* R an aborted wake left in the chat file, compared with what that same init would have built
\* from the pre-wake file P? Code: the prefix build runs on every init over the loaded file
\* (acp_session_impl/spawn.rs:1531-1566): install_system_prompt (prompt_build.rs:315-331: a
\* subagent init OVERWRITES a leading System with the fresh prompt, an interactive init KEEPS it
\* and inserts only when none is there), the project-instructions reminder inserted only when
\* absent (spawn.rs:1552-1562, prompt_build.rs:292-294: never refreshed), the system prompt
\* rendered from time/config/filesystem inputs (xai-grok-agent prompt/context.rs:236-246:
\* current_date, memory_v2_enabled, os_name; AGENTS.md files read at agent build).
\* Epochs e = 0.. model those inputs changing (DRIFT). Text values are tagged with the epoch they
\* were built at. LEGACY: P has no System and no reminder (a child an older binary wrote);
\* otherwise P already holds the prefix its ordinary spawn persisted at epoch 0.
\* KIND of the later init: "sub" (subagent / resume_from) | "inter" (session/load attach).
EXTENDS Naturals
CONSTANTS LEGACY, KIND, DRIFT, LANDED
VARIABLES e, ch, pc, seen
vars == <<e, ch, pc, seen>>
NONE == <<"none", 0>>
\* the prefix build over h at epoch n (names carry the epoch)
Build(h, n, kind) ==
  [sys |-> IF kind = "sub" THEN <<"sub", n>>
           ELSE IF h.sys = NONE THEN <<"int", n>> ELSE h.sys,
   rem |-> IF h.rem = NONE THEN <<"r", n>> ELSE h.rem]
\* P in the same vocabulary
PV == IF LEGACY THEN [sys |-> NONE, rem |-> NONE] ELSE [sys |-> <<"sub", 0>>, rem |-> <<"r", 0>>]
Init == e = 0 /\ ch = PV /\ pc = "start" /\ seen = PV
\* the wake's deferred install lands (a prefix build at the current epoch), then the wake aborts
Wake == pc = "start" /\ LANDED /\ pc' = "aborted" /\ ch' = Build(PV, e, "sub") /\ UNCHANGED <<e, seen>>
NoWake == pc = "start" /\ ~LANDED /\ pc' = "aborted" /\ UNCHANGED <<e, ch, seen>>
Tick == DRIFT /\ pc # "reopened" /\ e < 1 /\ e' = e + 1 /\ UNCHANGED <<ch, pc, seen>>
Reopen == pc = "aborted" /\ pc' = "reopened" /\ seen' = Build(ch, e, KIND) /\ UNCHANGED <<e, ch>>
Next == Wake \/ NoWake \/ Tick \/ Reopen \/ (pc = "reopened" /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Wake \/ NoWake \/ Reopen)
TypeOK == pc \in {"start", "aborted", "reopened"} /\ e \in 0..1
\* strict: the prefix the reopen sees is exactly what the same init builds from P now
ObsEquiv == pc = "reopened" => seen = Build(PV, e, KIND)
\* HL/EL relaxed: it is a prefix some init (at some epoch up to now) would have built from P
NoForeignPrefix == pc = "reopened" => \E n \in 0..e : seen = Build(PV, n, KIND)
\* any-init wording: the prefix the reopen sees is one that some init (subagent or
\* interactive, at some epoch up to now) would have built from P
NoForeignPrefixAny == pc = "reopened" => \E k \in {"sub", "inter"} : \E n \in 0..e : seen = Build(PV, n, k)
\* any init of either kind, at the current epoch (what an init would rebuild now)
AnyInitNow == pc = "reopened" => \E k \in {"sub", "inter"} : seen = Build(PV, e, k)
\* the original strict wording: the chat file after the abort is the pre-wake file
NoUnpublishedPrefix == pc = "reopened" => ch = PV
====
