---- MODULE SpawnPrefixZ ----
\* #51 78146120c, ruling B recheck. SpawnPrefix with the one head replacer an interactive
\* session/load really has. Path (78146120c): load_session acp_agent.rs:1002 -> attach_session
\* (mvp_agent/session_setup.rs:925-931, cold path -> spawn_and_register_session :1241) ->
\* agent_ops.rs:4155, hints = startup_hints_from_meta (mvp_agent/mod.rs:951-963: _meta.startupHints
\* or default, is_subagent = false) -> spawn_session_actor: spawn.rs:1538 is_subagent_spawn =
\* hints.is_subagent; install_system_prompt (prompt_build.rs:315-331) KEEPS a leading System on
\* an interactive init; then reconcile_resumed_memory_section (spawn.rs:1547, prompt_build.rs:
\* 337-364) REPLACES the head with the fresh prompt iff the head's "\n<memory>\n" section and the
\* fresh prompt's disagree. The subagent prompt renders <memory> when memory_enabled and the
\* memory tools are on (subagent_prompt.md:74-79); the interactive prompt when memory_v2_enabled
\* (prompt.md:21-23). MEMX: the stored subagent head and the fresh interactive prompt disagree.
\* The AGENTS.md reminder is inserted only when absent (spawn.rs:1552-1562), never refreshed.
\* noReplay is read after the spawn (session_setup.rs:1500-1512), so it does not reach this.
\* The old SpawnPrefix Build kept the head on every interactive init: right for MEMX = FALSE,
\* wrong for MEMX = TRUE (the case a memory-enabled child fixture exercises).
EXTENDS Naturals
CONSTANTS LEGACY, KIND, DRIFT, LANDED, MEMX
VARIABLES e, ch, pc, seen
vars == <<e, ch, pc, seen>>
NONE == <<"none", 0>>
Build(h, n, kind) ==
  [sys |-> IF kind = "sub" THEN <<"sub", n>>
           ELSE IF h.sys = NONE THEN <<"int", n>>
           ELSE IF h.sys[1] = "sub" /\ MEMX THEN <<"int", n>>
           ELSE h.sys,
   rem |-> IF h.rem = NONE THEN <<"r", n>> ELSE h.rem]
PV == IF LEGACY THEN [sys |-> NONE, rem |-> NONE] ELSE [sys |-> <<"sub", 0>>, rem |-> <<"r", 0>>]
Init == e = 0 /\ ch = PV /\ pc = "start" /\ seen = PV
Wake == pc = "start" /\ LANDED /\ pc' = "aborted" /\ ch' = Build(PV, e, "sub") /\ UNCHANGED <<e, seen>>
NoWake == pc = "start" /\ ~LANDED /\ pc' = "aborted" /\ UNCHANGED <<e, ch, seen>>
Tick == DRIFT /\ pc # "reopened" /\ e < 1 /\ e' = e + 1 /\ UNCHANGED <<ch, pc, seen>>
Reopen == pc = "aborted" /\ pc' = "reopened" /\ seen' = Build(ch, e, KIND) /\ UNCHANGED <<e, ch>>
Next == Wake \/ NoWake \/ Tick \/ Reopen \/ (pc = "reopened" /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Wake \/ NoWake \/ Reopen)
TypeOK == pc \in {"start", "aborted", "reopened"} /\ e \in 0..1
ObsEquiv == pc = "reopened" => seen = Build(PV, e, KIND)
NoForeignPrefix == pc = "reopened" => \E n \in 0..e : seen = Build(PV, n, KIND)
NoForeignPrefixAny == pc = "reopened" => \E k \in {"sub", "inter"} : \E n \in 0..e : seen = Build(PV, n, k)
AnyInitNow == pc = "reopened" => \E k \in {"sub", "inter"} : seen = Build(PV, e, k)
NoUnpublishedPrefix == pc = "reopened" => ch = PV
\* B's observable split: the system head the reopen sees vs the one an init builds from P now
SysObsEquiv == pc = "reopened" => seen.sys = Build(PV, e, KIND).sys
RemObsEquiv == pc = "reopened" => seen.rem = Build(PV, e, KIND).rem
====
