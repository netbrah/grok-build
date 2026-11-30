------------------------- MODULE StaleHistoryRetry -------------------------
(* Bound snapshot vs commit for a Selected Messages primary on grok-build    *)
(* k5-s6 @61fcf79(+dirty). Abstracts one turn's sampling loop:              *)
(*   build  = ChatStateActor::bound_build      (xai-chat-state actor/mod.rs:61-247)  *)
(*   commit = commit_native_history_projection (actor/mod.rs:1150-1248)     *)
(*            + prepare_projection             (persistence.rs:1174-1201)   *)
(*            + disk CAS in persist_native_projection_and_ack                *)
(*              (xai-grok-shell storage/jsonl/mod.rs:1987-2029)             *)
(*   retry  = turn.rs:3175-3189 (dirty): <= 2 rebuilds on "StaleHistory"     *)
(* The chat-state actor handles one command at a time (&mut self, inline    *)
(* await, actor/mod.rs:368-377), so other writers can only interleave        *)
(* between the Build command and the Commit command.                         *)
EXTENDS Naturals

CONSTANTS
  VARIANT,      \* "c61": rewrite rule at 61fcf79 (sampler_turn.rs:481-483)
                \* "dirty": rewrite rule in the worktree (sampler_turn.rs:504-512)
                \* "fixspec": REFERENCE for the required fix (not transcribed code):
                \*   project before the seal (no post-seal rewrite) and, on the
                \*   durable class, re-read disk into memory before rebuilding
  ADMITTED,     \* row's SearchAdmission is admitted
  MaxDiverge,   \* late-landing native writes allowed (0 or 1)
  MaxLand,      \* concurrent history appends allowed in the whole run
  MaxIter,      \* successful samples (loop iterations) explored
  MaxRetry,     \* 2, per turn.rs:3179 (`stale_history_retries < 2`); r2: turn.rs:3225,3235@5b1fcd2d
  MaxNative,    \* r2: successful native append/resolve writes (memory+disk, digest cleared) allowed
  SKEW          \* r2: binding sst / request.tools differ between build and sampler_turn.rs:503-520
                \* pr3: no such skew exists; SKEW = TRUE injects a hypothetical post-seal rewrite
                \*     (hypothetical; FALSE = both read the same request, the normal flow)

NONE == "none"

VARIABLES
  pc,        \* "build" | "commit" | "failed" | "done"
  hist,      \* in-memory history revision (history_boundary of conversation)
  disc,      \* history contains a ConversationItem::Discovery
  mg, dg,    \* native checkpoint generation: in memory / on disk
  prep,      \* bound snapshot taken at the last build
  landed,    \* some other writer appended since the last build
  lands, divs, iters,
  retries,   \* stale_history_retries
  quiet,     \* stale failures in the current retry chain with no landing
  last,      \* reason of the last stale refusal, or NONE
  md,        \* r2: memory checkpoint has authority_digest (Some) -- actor/mod.rs:1334@5b1fcd2d
  refs,      \* r2: refusals in the current retry chain
  dretries,  \* r2fix: separate durable budget
  nats       \* r2: native writes so far

vars == <<pc, hist, disc, mg, dg, prep, landed, lands, divs, iters, retries, quiet, last, md, refs, dretries, nats>>
\* native-playback (formal/native-playback): the kp-u1..u3 unit ladder on top of r2 (= port tip
\* 5b1fcd2d). C1 has two allowed shapes (directive E.1 item 1): "a" ungate the pre-CAS disk check
\* (actor/mod.rs:1333-1334@5b1fcd2d), "b" class the jsonl CAS mismatch as StaleHistoryDurable
\* (storage/jsonl/mod.rs:1988-2001@5b1fcd2d). u2 adds C2 (own durable budget, turn.rs:3225,3235).
\* u3 adds R2-2 (post-seal rewrite = plain refusal, never retried; persistence.rs:1199-1201).
\*   u1a u1b | u2a u2b | u3a u3b.  r2fix / pr3 kept as the earlier reference shapes (pr3 == u3a).
KP == {"u1a", "u1b", "u2a", "u2b", "u3a", "u3b"}
R2 == VARIANT \in {"r2", "r2fix", "pr3"} \cup KP
UNGATED   == VARIANT \in {"r2fix", "pr3", "u1a", "u2a", "u3a"}        \* C1 shape a
CASDURABLE == VARIANT \in {"u1b", "u2b", "u3b"}                      \* C1 shape b
OWNBUDGET == VARIANT \in {"r2fix", "pr3", "u2a", "u2b", "u3a", "u3b"} \* C2
DEFECT    == VARIANT \in {"pr3", "u3a", "u3b"}                       \* R2-2
FIX == UNGATED
X == <<md, refs, dretries, nats>>

\* Does the request get rewritten AFTER bound_build sealed mapping.send?
RewriteAfterSeal(d) ==
  IF VARIANT = "fixspec" THEN FALSE
  ELSE IF VARIANT = "c61" THEN d                 \* Messages is never bridge_present
  ELSE IF VARIANT \in {"pr3"} \cup KP THEN d /\ ~ADMITTED /\ SKEW  \* pr3: site 3 derives Selected from
                                                 \* request.search_admission (sampler_turn.rs:494-530@2d6c15b8), so Selected@3 => admitted
                                                 \* => keep: unreachable in code; pr3 SKEW = TRUE injects a hypothetical post-seal rewrite
  ELSE IF R2 THEN d /\ ~ADMITTED /\ SKEW        \* sampler_turn.rs:503-520@5b1fcd2d: rewrite only if
                                                 \* site-3 Selected (request.tools) and request not admitted
  ELSE d /\ ~ADMITTED                        \* dirty keeps discovery when admitted

TypeOK ==
  /\ pc \in {"build", "commit", "failed", "done"}
  /\ hist \in Nat /\ mg \in Nat /\ dg \in Nat /\ disc \in BOOLEAN
  /\ landed \in BOOLEAN /\ retries \in 0..MaxRetry /\ quiet \in 0..(MaxRetry + 1)
  /\ last \in {NONE, "snapshot", "mapping", "durable", "race", "rewrite", "plain", "defect"}
  /\ md \in BOOLEAN /\ refs \in Nat /\ dretries \in 0..MaxRetry
  /\ DOMAIN prep = {"h", "g", "sendOk"}
  /\ prep.h \in Nat /\ prep.g \in Nat /\ prep.sendOk \in BOOLEAN

Init ==
  /\ pc = "build" /\ hist = 0 /\ disc \in BOOLEAN
  \* r2: start after a committed generation; md free (last native op was a projection
  \* commit -> Some, persistence.rs:1365; or an append/resolve -> None, :3059,:5383)
  /\ IF R2 THEN mg = 1 /\ dg = 1 /\ md \in BOOLEAN ELSE mg = 0 /\ dg = 0 /\ md = FALSE
  /\ refs = 0 /\ dretries = 0 /\ nats = 0
  /\ prep = [h |-> 0, g |-> 0, sendOk |-> TRUE]   \* not read before Build
  /\ landed = FALSE /\ lands = 0 /\ divs = 0 /\ iters = 0
  /\ retries = 0 /\ quiet = 0 /\ last = NONE

\* bound_build: capture history_revision / boundary (actor/mod.rs:157-160,190),
\* checkpoint generation (mod.rs:192), and mapping.send over request.items
\* (request_builder.rs:180-182). The post-build rewrite happens in turn.rs:3115
\* -> sampler_turn.rs:project_bridge_declarations, so sendOk is false iff the
\* rewrite changes request.items.
Build ==
  /\ pc = "build"
  /\ prep' = [h |-> hist, g |-> mg, sendOk |-> ~RewriteAfterSeal(disc)]
  /\ landed' = FALSE /\ pc' = "commit"
  /\ UNCHANGED <<hist, disc, mg, dg, lands, divs, iters, retries, quiet, last>> /\ UNCHANGED X

\* A tool result or discovery item lands between build and commit (the race
\* the turn.rs:3180-3182 comment names). Persistence is FIFO with
\* flush_and_sync before the projection write (session/persistence.rs:2105-2108),
\* so disk chat follows memory.
Land ==
  /\ pc = "commit" /\ lands < MaxLand
  /\ hist' = hist + 1 /\ disc' \in {disc, TRUE}
  /\ landed' = TRUE /\ lands' = lands + 1
  /\ UNCHANGED <<pc, mg, dg, prep, divs, iters, retries, quiet, last>> /\ UNCHANGED X

\* A native append/resolve write times out in the actor (mutations.rs:488 30s,
\* :601 5s) but the queued write still lands: disk advances, memory does not
\* (mutations.rs:528-531, 638-642). Only register_native_history_owner re-reads
\* disk (mod.rs:1044-1059), and turn.rs:2994 calls it once per turn.
LateAck ==
  /\ pc \in {"build", "commit"} /\ divs < MaxDiverge
  /\ dg' = dg + 1 /\ divs' = divs + 1
  /\ UNCHANGED <<pc, hist, disc, mg, prep, landed, lands, iters, retries, quiet, last>> /\ UNCHANGED X

Refuse(r) ==
  /\ last' = r
  /\ quiet' = IF landed THEN quiet ELSE quiet + 1
  /\ IF retries < MaxRetry
       THEN retries' = retries + 1 /\ pc' = "build"
       ELSE UNCHANGED retries /\ pc' = "failed"
  /\ UNCHANGED <<hist, disc, mg, dg, prep, landed, lands, divs, iters>> /\ UNCHANGED X

\* fixspec: the durable class re-reads disk (as register_native_history_owner
\* does, mod.rs:1044-1059) before the rebuild, so memory catches up with disk.
RefuseReload ==
  /\ last' = "durable" /\ mg' = dg
  /\ quiet' = IF landed THEN quiet ELSE quiet + 1
  /\ IF retries < MaxRetry
       THEN retries' = retries + 1 /\ pc' = "build"
       ELSE UNCHANGED retries /\ pc' = "failed"
  /\ UNCHANGED <<hist, disc, dg, prep, landed, lands, divs, iters>> /\ UNCHANGED X

Commit ==
  /\ pc = "commit" /\ ~R2
  /\ IF prep.h # hist \/ prep.g # mg
       THEN Refuse("snapshot")          \* mod.rs:1172,1187,1193,1243
     ELSE IF ~prep.sendOk
       THEN Refuse("mapping")           \* persistence.rs:1198-1201
     ELSE IF mg # dg
       THEN IF VARIANT = "fixspec" THEN RefuseReload ELSE Refuse("durable")           \* mod.rs:1217,1225; jsonl/mod.rs:1991,1997,2028
     ELSE
       /\ hist' = hist + 1 /\ mg' = mg + 1 /\ dg' = dg + 1   \* mod.rs:1310-1320
       /\ retries' = 0 /\ quiet' = 0                          \* turn.rs:3189
       /\ iters' = iters + 1
       /\ pc' = IF iters + 1 < MaxIter THEN "build" ELSE "done"
       \* the sample may answer with server_tool_use + tool_search_tool_result
       /\ disc' \in {disc, TRUE}
       /\ UNCHANGED <<prep, landed, lands, divs, last>> /\ UNCHANGED X

\* ---------------- r2: k5-s6-directive-r2 @5b1fcd2d "typed stale retry" ----------------
\* A native append/resolve that lands normally: memory and disk advance together and the
\* new memory checkpoint has no authority digest (persistence.rs:3059,5383@5b1fcd2d;
\* memory adopts the candidate only on ack, actor/mutations.rs:507-520,617-622).
NativeOK ==
  /\ R2 /\ pc \in {"build", "commit"} /\ nats < MaxNative
  /\ mg' = mg + 1 /\ dg' = dg + 1 /\ md' = FALSE /\ nats' = nats + 1
  /\ UNCHANGED <<pc, hist, disc, prep, landed, lands, divs, iters, retries, quiet, last, refs, dretries>>

\* step-2 side effect: a digest-less memory checkpoint whose bytes match disk is replaced
\* by the persisted one (actor/mod.rs:1356-1357), so md becomes TRUE
MdAfter == IF mg # 0 /\ ~md /\ mg = dg THEN TRUE ELSE md
Budget(cls) == IF OWNBUDGET /\ cls = "durable" THEN dretries < MaxRetry ELSE retries < MaxRetry

\* race class: rebuild from memory (turn.rs:3220-3229@5b1fcd2d)
RRace(lbl) ==
  /\ last' = lbl /\ refs' = refs + 1 /\ quiet' = IF landed THEN quiet ELSE quiet + 1
  /\ IF retries < MaxRetry THEN retries' = retries + 1 /\ pc' = "build"
                           ELSE UNCHANGED retries /\ pc' = "failed"
  /\ md' = MdAfter
  /\ UNCHANGED <<hist, disc, mg, dg, prep, landed, lands, divs, iters, dretries, nats>>

\* durable class: reload disk then rebuild (turn.rs:3230-3245; actor/mod.rs:1121-1144@5b1fcd2d).
\* r2: shared counter. r2fix: own counter.
RDurable ==
  /\ last' = "durable" /\ refs' = refs + 1 /\ quiet' = IF landed THEN quiet ELSE quiet + 1
  /\ IF Budget("durable")
       THEN /\ mg' = dg /\ md' = TRUE /\ pc' = "build"
            /\ IF OWNBUDGET THEN dretries' = dretries + 1 /\ UNCHANGED retries
                                    ELSE retries' = retries + 1 /\ UNCHANGED dretries
       ELSE /\ pc' = "failed" /\ UNCHANGED <<mg, md, retries, dretries>>
  /\ UNCHANGED <<hist, disc, dg, prep, landed, lands, divs, iters, nats>>

\* plain StaleHistory: not retried, the turn returns the error (turn.rs:3246@5b1fcd2d)
RPlain ==
  /\ last' = "plain" /\ refs' = refs + 1 /\ quiet' = IF landed THEN quiet ELSE quiet + 1
  /\ pc' = "failed" /\ md' = MdAfter
  /\ UNCHANGED <<hist, disc, mg, dg, prep, landed, lands, divs, iters, retries, dretries, nats>>

\* pr3: post-seal rewrite = "native history defect": plain StaleHistory, never retried
\* (persistence.rs:1202-1208@2d6c15b8 -> turn.rs `Err(error) => return Err(error)`)
RDefect ==
  /\ last' = "defect" /\ refs' = refs + 1 /\ quiet' = IF landed THEN quiet ELSE quiet + 1
  /\ pc' = "failed" /\ md' = MdAfter
  /\ UNCHANGED <<hist, disc, mg, dg, prep, landed, lands, divs, iters, retries, dretries, nats>>

DiskChecked == mg # 0 /\ (~md \/ UNGATED)     \* actor/mod.rs:1333-1334@5b1fcd2d (C1 shape a: ungated)

CommitR2 ==
  /\ pc = "commit" /\ R2
  /\ IF prep.h # hist THEN RRace("race")                      \* actor/mod.rs:1309-1323 (revision, boundary)
     ELSE IF DiskChecked /\ mg # dg THEN RDurable              \* (ii) mod.rs:1335-1355 persisted mismatch
     ELSE IF prep.g # mg THEN RDurable                         \* (iii) mod.rs:1362-1372 generation vs capture
     ELSE IF ~prep.sendOk THEN IF DEFECT THEN RDefect  \* pr3: persistence.rs:1202-1208@2d6c15b8 plain, fatal
                               ELSE RRace("rewrite")           \* (i) persistence.rs:1199-1201 -> Race
     ELSE IF mg # dg THEN IF CASDURABLE THEN RDurable ELSE RPlain \* disk CAS: jsonl/mod.rs:1988-2001 plain StaleHistory
                                                                \* (turn.rs:5064 -> "compound_refused", fatal at :3248)
     ELSE
       /\ hist' = hist + 1 /\ mg' = mg + 1 /\ dg' = dg + 1 /\ md' = TRUE   \* mod.rs:1440-1452, persistence.rs:1365
       /\ retries' = 0 /\ dretries' = 0 /\ quiet' = 0 /\ refs' = 0            \* turn.rs:3250
       /\ iters' = iters + 1
       /\ pc' = IF iters + 1 < MaxIter THEN "build" ELSE "done"
       /\ disc' \in {disc, TRUE}
       /\ UNCHANGED <<prep, landed, lands, divs, last, nats>>

Next == Build \/ Land \/ LateAck \/ Commit \/ NativeOK \/ CommitR2

Spec == Init /\ [][Next]_vars

\* Claim A (the turn.rs:3180 comment): every StaleHistory is a race, i.e. some
\* writer landed between this build and this commit.
StaleIsTransient == quiet = 0

\* Claim B (soundness of the 2x retry): the retry budget is never exhausted by
\* refusals that saw no race at all. A violation is a deterministic failure:
\* three builds from the same state, three identical refusals.
RetrySound == ~(pc = "failed" /\ quiet = MaxRetry + 1)
\* Witness (expected VIOLATED): a race refusal is reachable, so a pass of
\* StaleIsTransient/RetrySound is not vacuous.
NoSnapshotRefusal == last # "snapshot"
\* Witness (expected VIOLATED): a race-only run can still exhaust the budget.
NeverFails == pc # "failed"
\* fixspec structural obligation: the mapping class is unreachable.
NoMappingRefusal == last # "mapping"
\* Witness (expected VIOLATED under fixspec + late ack): the reload path runs.
NoDurableRefusal == last # "durable"
\* r2 additions
\* generalised RetrySound: the turn never fails on a chain in which no writer landed
\* (covers a non-retried plain refusal, which RetrySound's quiet = MaxRetry+1 misses)
RetrySoundG == ~(pc = "failed" /\ refs > 0 /\ quiet = refs)
NoPlainStale == last # "plain"
\* starvation: the turn fails on a durable refusal (which one reload would repair)
NoDurableStarve == ~(pc = "failed" /\ last = "durable")
W_NoRace == last # "race"
W_NoRewrite == last # "rewrite"
W_NoDone == pc # "done"
\* pr3: R2-2 obligation, a post-seal rewrite is never retried; witness that the defect path runs
NoRetriedRewrite == last # "rewrite"
W_NoDefect == last # "defect"
\* ---- native-playback merge-blocking properties (directive :97-98,105; E.1/E.2) ----
\* C1: durable divergence at the disk CAS is reloaded, never a plain fatal StaleHistory.
MB_C1 == RetrySoundG /\ NoPlainStale
\* C2: race retries never consume the durable reload.
MB_C2 == NoDurableStarve
\* R2-2: a post-seal rewrite is never classed race and retried (check with SKEW = TRUE).
MB_R22 == NoRetriedRewrite
=============================================================================
