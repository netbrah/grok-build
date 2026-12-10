------------------------------ MODULE R23Turn ------------------------------
(* R2-3 at prompt-turn granularity, with FILTER as an EVENT (apex ruling 3,  *)
(* HANDOFF-apex-harness.md:68-79@b8c2d84) instead of SiteAgreement's static *)
(* row property. Code facts @5b1fcd2d:                                      *)
(*  snapshot   : sampling_config read once per prompt, turn.rs:2720         *)
(*  tool list  : prepared once per prompt, turn.rs:2730-2735 (before the    *)
(*               loop at :2822); per iteration only re-projected, :2973-2985*)
(*  stored mode: set on the first iteration, reused on every later one,     *)
(*               turn.rs:2773,2990-3011                                     *)
(*  strip      : snapshot Messages /\ sst drops search_tool/use_tool,       *)
(*               turn.rs:3042-3048                                          *)
(*  bound build: LIVE actor config (actor/mod.rs:99-105); drops MCP specs   *)
(*               unless live Messages /\ sst (native_tool_candidates.rs:    *)
(*               164-176); owner target refuses a Selected build on a model *)
(*               /backend change (actor/mod.rs:83-91 -> turn.rs:3083-3088)  *)
(*  admission  : live sst /\ non-empty bound list, request_builder.rs:      *)
(*               123-126, responses.rs:1188-1196,1249-1251                  *)
(*  site 3     : sampler_turn.rs:497-523 (keep = admitted /\ msgs|resp)     *)
(*  seal       : post-seal rewrite -> Race (persistence.rs:1199-1201),      *)
(*               retried 2x (turn.rs:3220-3231)                             *)
(* SITE3 (all modelled, none picked):                                       *)
(*  "own"        code: pre-strip stored; site 3 recomputes from live config *)
(*               + request.tools                                            *)
(*  "poststrip"  stored from the post-strip list; site 3 = stored; no step 3*)
(*  "apex"       ruling 1 as at 1e74f81: poststrip + step 3; site 3 reads   *)
(*               request.search_admission                                   *)
(*  "storedPost" ruling 1 + ruling 4 (b8c2d84:81-89): poststrip + step 3;   *)
(*               site 3 reads the stored (post-strip, demoted) mode         *)
(* FILTERMODE: "none" | "midturn" (ruling 3: a live-config event inside a   *)
(*   prompt) | "static" (the old SiteAgreement FILTER: bound list narrower  *)
(*   on any prompt, the over-count apex objected to)                        *)
(* DEMOTE: kp-u4 selector input (client-kind discovery retained -> Inactive)*)
(* "storedU4" (re-review @5585a859): storedPost + the merged kp-u4 settle.  *)
(*   settle_native_mode (switch_projection.rs:879-890) returns Inactive when *)
(*   the ruling-8 latch is set, else demotes on has_non_raw_messages_discovery *)
(*   (messages.rs:1049-1086: client kind OR server kind that fails raw      *)
(*   round-trip / join). Both extra causes are folded into xd, chosen       *)
(*   freely per prompt (over-approximation; FormLatch owns the latch).      *)
(* "storedU4RawMut": PLANTED MUTANT of storedU4 (not code): the encoder    *)
(*   keys raw emission off the pre-settle vote instead of the stored mode  *)
(*   (messages.rs:1104-1110 reads the captured context). Expected: F2Safe V.*)
EXTENDS Naturals

CONSTANTS SITE3, R22, FILTERMODE, DEMOTE, MaxPrompts, MaxIters, MaxEvents
ASSUME SITE3 \in {"own", "poststrip", "apex", "storedPost", "storedU4", "storedU4RawMut"}
ASSUME R22 \in {"race", "defect"} /\ FILTERMODE \in {"none", "midturn", "static"}
ASSUME DEMOTE \in BOOLEAN

Backends == {"msgs", "resp"}
Rows == [b : Backends, sst : BOOLEAN]
Refusals == {"refused_fast", "retry_loop", "build_refused"}

VARIABLES cfg, snap, inTurn, iters, tools, narrow, stored, m3, s3reached, reqAdm,
          rewrite, out, hist, sent, prompts, events, refusals, eventInPrompt,
          refusedInPrompt, recovered, everRefused, xd
vars == <<cfg, snap, inTurn, iters, tools, narrow, stored, m3, s3reached, reqAdm,
          rewrite, out, hist, sent, prompts, events, refusals, eventInPrompt,
          refusedInPrompt, recovered, everRefused, xd>>

NoSent == [raw |-> FALSE, d2 |-> FALSE, mode |-> "none", b |-> "none"]

Sel(b, sst, x) == b = "msgs" /\ sst /\ x
Md(p) == IF p THEN "Selected" ELSE "Inactive"
Live(c) == c.b = "msgs" /\ c.sst

Init ==
  /\ cfg \in Rows /\ snap = cfg /\ inTurn = FALSE /\ iters = 0
  /\ tools = [nonMcp |-> FALSE, mcp |-> FALSE, pair |-> FALSE] /\ narrow = FALSE
  /\ stored = "none" /\ m3 = "none" /\ s3reached = FALSE /\ reqAdm = FALSE
  /\ rewrite = FALSE /\ out = "none" /\ hist \in SUBSET {"srv", "cli"} /\ sent = NoSent
  /\ prompts = 0 /\ events = 0 /\ refusals = 0 /\ eventInPrompt = FALSE
  /\ refusedInPrompt = FALSE /\ recovered = FALSE /\ everRefused = FALSE /\ xd = FALSE

\* a prompt starts: snapshot the live config, prepare the tool list
Begin ==
  /\ ~inTurn /\ prompts < MaxPrompts
  /\ \E nm, mc, pr, nw \in BOOLEAN :
       /\ tools' = [nonMcp |-> nm, mcp |-> mc, pair |-> pr]
       /\ narrow' = (FILTERMODE = "static" /\ nw)
  /\ inTurn' = TRUE /\ snap' = cfg /\ iters' = 0 /\ stored' = "none"
  /\ prompts' = prompts + 1 /\ eventInPrompt' = FALSE /\ refusedInPrompt' = FALSE
  /\ m3' = "none" /\ s3reached' = FALSE /\ reqAdm' = FALSE /\ rewrite' = FALSE
  /\ out' = "none" /\ sent' = NoSent
  /\ xd' \in (IF SITE3 \in {"storedU4", "storedU4RawMut"} THEN BOOLEAN ELSE {FALSE})
  /\ UNCHANGED <<cfg, hist, events, refusals, recovered, everRefused>>

\* between prompts: any config (model switch); no event counted
Switch ==
  /\ ~inTurn /\ \E r \in Rows : r # cfg /\ cfg' = r
  /\ UNCHANGED <<snap, inTurn, iters, tools, narrow, stored, m3, s3reached, reqAdm, rewrite,
                 out, hist, sent, prompts, events, refusals, eventInPrompt, refusedInPrompt,
                 recovered, everRefused, xd>>

\* inside a prompt: a live-config write lands (ruling 3). sst flip on the same
\* model, or a model/backend change.
MidEvent ==
  /\ FILTERMODE = "midturn" /\ inTurn /\ events < MaxEvents
  /\ \E r \in Rows : r # cfg /\ cfg' = r
  /\ events' = events + 1 /\ eventInPrompt' = TRUE
  /\ UNCHANGED <<snap, inTurn, iters, tools, narrow, stored, m3, s3reached, reqAdm, rewrite,
                 out, hist, sent, prompts, refusals, refusedInPrompt, recovered, everRefused, xd>>

\* compaction between prompts drops client-kind items
Compact ==
  /\ ~inTurn /\ "cli" \in hist /\ hist' = hist \ {"cli"}
  /\ UNCHANGED <<cfg, snap, inTurn, iters, tools, narrow, stored, m3, s3reached, reqAdm,
                 rewrite, out, sent, prompts, events, refusals, eventInPrompt, refusedInPrompt,
                 recovered, everRefused, xd>>

\* one loop iteration: one bound build and (maybe) one send
Iter ==
  /\ inTurn /\ iters < MaxIters
  /\ \E searched \in BOOLEAN :
     LET snapMS == Live(snap)
         x1 == tools.nonMcp \/ tools.mcp \/ tools.pair           \* site 1, pre-strip
         x3 == IF snapMS THEN tools.nonMcp \/ tools.mcp ELSE x1  \* post-strip
         xa0 == tools.nonMcp \/ (tools.mcp /\ Live(cfg)) \/ (tools.pair /\ ~snapMS)
         xa == xa0 /\ ~narrow                                    \* "static": narrower on any prompt
         adm == cfg.sst /\ xa
         dem == (DEMOTE /\ "cli" \in hist) \/ xd
         s1 == IF SITE3 = "own" THEN Sel(snap.b, snap.sst, x1) /\ ~dem
                                ELSE Sel(snap.b, snap.sst, x3) /\ ~dem
         st == IF stored = "none" THEN Md(s1) ELSE stored        \* sticky for the prompt
         ownerBad == st = "Selected" /\ cfg.b # snap.b           \* model/backend moved
         enforce == SITE3 \in {"apex", "storedPost", "storedU4", "storedU4RawMut"} /\ st = "Selected" /\ ~adm
         s3 == CASE SITE3 = "own" -> Md(Sel(cfg.b, cfg.sst, xa))
                 [] SITE3 = "apex" -> Md(cfg.b = "msgs" /\ adm)
                 [] OTHER -> st
         reach == ~ownerBad /\ ~enforce
         keep == adm /\ cfg.b \in {"msgs", "resp"}
         rw == reach /\ s3 = "Selected" /\ ~keep /\ hist # {}
         o == IF ownerBad THEN "build_refused"
              ELSE IF enforce THEN "refused_fast"
              ELSE IF ~rw THEN "ok"
              ELSE IF R22 = "race" THEN "retry_loop" ELSE "refused_fast"
         \* encoder reads the captured entry (stored mode), messages.rs:897-903
         vote == IF stored = "none" THEN Md(Sel(snap.b, snap.sst, x3)) ELSE stored
         selMsgs == (IF SITE3 = "storedU4RawMut" THEN vote ELSE st) = "Selected" /\ cfg.b = "msgs"
         snd == [raw |-> selMsgs /\ "srv" \in hist,
                 d2 |-> ("cli" \in hist) \/ ("srv" \in hist /\ ~selMsgs),
                 mode |-> st, b |-> cfg.b]
         grow == IF searched /\ adm /\ cfg.b = "msgs" THEN {"srv"}
                 ELSE IF searched /\ adm /\ cfg.b = "resp" THEN {"cli"} ELSE {}
         refused == o \in Refusals
     IN /\ stored' = st /\ m3' = (IF reach THEN s3 ELSE st) /\ s3reached' = reach
        /\ reqAdm' = adm /\ rewrite' = rw /\ out' = o
        /\ sent' = IF o = "ok" THEN snd ELSE NoSent
        /\ hist' = IF o = "ok" THEN hist \cup grow ELSE hist
        /\ iters' = iters + 1
        /\ inTurn' = (~refused /\ iters + 1 < MaxIters)
        /\ refusals' = refusals + (IF refused THEN 1 ELSE 0)
        /\ refusedInPrompt' = (refusedInPrompt \/ refused)
        /\ everRefused' = (everRefused \/ refused)
        /\ recovered' = (recovered \/ (everRefused /\ ~refusedInPrompt /\ o = "ok"
                                      /\ st = "Selected"))
  /\ UNCHANGED <<cfg, snap, tools, narrow, prompts, events, eventInPrompt, xd>>

EndTurn ==
  /\ inTurn /\ iters > 0 /\ inTurn' = FALSE
  /\ UNCHANGED <<cfg, snap, iters, tools, narrow, stored, m3, s3reached, reqAdm, rewrite, out,
                 hist, sent, prompts, events, refusals, eventInPrompt, refusedInPrompt,
                 recovered, everRefused, xd>>

Next == Begin \/ Switch \/ MidEvent \/ Compact \/ Iter \/ EndTurn
Spec == Init /\ [][Next]_vars

Built == out # "none"
\* ---- merge-blocking (same definitions as SiteAgreement) ---------------------
SentSelectedImpliesAdmitted == (out = "ok" /\ stored = "Selected") => reqAdm
NoRewriteAfterSeal == ~rewrite
MB_R23 == SentSelectedImpliesAdmitted /\ NoRewriteAfterSeal
MB_R22 == out # "retry_loop"
\* ---- availability ----------------------------------------------------------
NoNormalFlowRefusal == out \notin Refusals
\* the property that separates "one refusal per event" from "every prompt":
\* a refusal needs a mid-turn event in that prompt, and refusals never outnumber events
RefusalNeedsEvent == (out \in Refusals) => eventInPrompt
RefusalsBoundedByEvents == refusals <= events
BoundedRefusal == RefusalNeedsEvent /\ RefusalsBoundedByEvents
\* ---- site agreement (ruling 4, kp-u3 t5) -----------------------------------
Site3Agree == (Built /\ s3reached) => m3 = stored
\* ---- F2 projection on this model (NativePlayback has the full F2Safe) -----
NoMixedSend == ~(sent.mode = "Selected" /\ sent.raw /\ sent.d2)
NoD2UnderSelected == ~(sent.mode = "Selected" /\ sent.b = "msgs" /\ sent.d2)
NoRawOnInactive == ~(sent.mode = "Inactive" /\ sent.raw)
F2Safe == NoMixedSend /\ NoD2UnderSelected /\ NoRawOnInactive /\ NoRewriteAfterSeal
\* ---- witnesses (expected VIOLATED) -----------------------------------------
W_NoRefusal == out \notin Refusals            \* a refusal is reachable
W_NoEvent == events = 0                       \* the mid-turn event fires
W_NoRecovery == ~recovered                    \* Selected and ok on a later prompt after a refusal
W_NoSelectedSend == ~(out = "ok" /\ stored = "Selected")
W_NoDemote == ~(Built /\ stored = "Inactive" /\ reqAdm /\ cfg.b = "msgs" /\ "cli" \in hist)
W_NoMultiIter == iters < 2
\* storedU4: the extra demote (latch / unroundtrippable server kind) fires with no client kind
W_NoXDemote == ~(Built /\ xd /\ stored = "Inactive" /\ reqAdm /\ cfg.b = "msgs" /\ "cli" \notin hist)
=============================================================================
