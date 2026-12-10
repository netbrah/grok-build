---------------------------- MODULE BudgetSample ----------------------------
(* n15 split (PR #48 head 9f421bc2, split d43b3e20): a deferred compaction vs the context window.
   Code map (turn.rs = xai-grok-shell/src/session/acp_session_impl/turn.rs, same at 58dc9ba7 and 9f421bc2):
   - prompt push                         turn.rs:1308-1312 (push_user_messages_batch_and_ack)
   - pre-sampling auto-compaction        turn.rs:3113-3123 (check_auto_compact_needed -> run_compact_only)
   - Selected registration (reconcile)   turn.rs:3258 -> actor/mod.rs:1257 (reconcile_native_projection)
   - compaction install, no ack          session/compaction.rs:2886-2887 -> handle.rs:488-496 (send_replace)
   - split: compaction becomes an intent mutations.rs:1626-1636; settled after the command, mod.rs:321-323
     CAS on the authority memory knows   mutations.rs:261-267; read 5 s :245-258; dropped on any failure (:231 take)
   - preflight after a tool loop          turn.rs:4623-4633 (check_preflight_overflow -> run_compact_only; continue)
   - ContextWindowExceeded arms force_compact for the next turn  turn.rs:4026, :4103, :4456
   DESIGN: "prod" | "i" (reconcile before the prompt push) | "ii" (re-check after registration; compact
   synchronously; refuse if still over) | "ii_sample" (ii without the refuse) | "iii" (reconcile before
   every compaction on any turn + acked compaction + a gate before every sample, refuse if over) *)
EXTENDS Naturals

CONSTANTS DESIGN, W, THR, MaxTurn, MaxTool, MaxSlow, PMAX

VARIABLES tok, ph, sel, run, stale, slow, turns, tools, overS, okS, refused, fc, needless, s0

vars == <<tok, ph, sel, run, stale, slow, turns, tools, overS, okS, refused, fc, needless, s0>>

\* a landed-pending projection (stale) or one still in flight (run) from a refused Selected turn
Init == /\ tok \in 1..W /\ ph = "idle" /\ sel = FALSE
        /\ \E r \in BOOLEAN : run = r /\ stale = ~r
        /\ slow = 0 /\ turns = 0 /\ tools = 0 /\ overS = FALSE /\ okS = 0 /\ refused = 0
        /\ fc = FALSE /\ needless = FALSE /\ s0 = FALSE

U(vs) == UNCHANGED vs

\* the compound settle: commits only if the authority is the one memory knows and the disk answers
CanCommit == ~run /\ ~stale
\* one compaction attempt; slow disk (5 s read or write limit) may defer it once per MaxSlow
CompactTry == \/ /\ CanCommit /\ tok' = 1 /\ U(slow)
              \/ /\ CanCommit /\ slow < MaxSlow /\ slow' = slow + 1 /\ U(tok)
              \/ /\ ~CanCommit /\ U(<<tok, slow>>)
\* reconcile (registration or the earlier designs): rebase clears a landed projection; one in flight times out
ReconcileTry == IF run THEN U(stale) ELSE stale' = FALSE

Land == /\ run /\ run' = FALSE /\ stale' = TRUE
        /\ U(<<tok, ph, sel, slow, turns, tools, overS, okS, refused, fc>>)

Start == /\ ph = "idle" /\ turns < MaxTurn /\ turns' = turns + 1 /\ tools' = 0
         /\ \E s \in BOOLEAN : sel' = s
         /\ ph' = IF DESIGN \in {"i", "iii"} THEN "prerec" ELSE "push"
         /\ U(<<tok, run, stale, slow, overS, okS, refused, fc>>)

PreRec == /\ ph = "prerec" /\ ReconcileTry /\ ph' = "push"
          /\ U(<<tok, sel, run, slow, turns, tools, overS, okS, refused, fc>>)

Push == /\ ph = "push" /\ \E p \in 1..PMAX : tok' = tok + p
        /\ ph' = "compact" /\ U(<<sel, run, stale, slow, turns, tools, overS, okS, refused, fc>>)

\* turn.rs:3113-3123: compaction if over the threshold (or forced by an earlier ContextWindowExceeded)
AutoCompact == /\ ph = "compact"
               /\ IF tok >= THR \/ fc
                  THEN IF DESIGN = "iii" THEN /\ ReconcileTry /\ ph' = "compact2"
                                             /\ U(<<tok, slow>>)
                       ELSE CompactTry /\ U(stale) /\ ph' = "reg"
                  ELSE U(<<tok, slow, stale>>) /\ ph' = "reg"
               /\ fc' = FALSE /\ U(<<sel, run, turns, tools, overS, okS, refused>>)
Compact2 == /\ ph = "compact2" /\ CompactTry /\ ph' = "reg"
            /\ U(<<sel, run, stale, turns, tools, overS, okS, refused, fc>>)

\* turn.rs:3258: Selected registration; an in-flight projection makes it refuse the turn
Reg == /\ ph = "reg"
       /\ IF ~sel THEN ph' = "check" /\ U(<<stale, refused>>)
          ELSE IF run THEN ph' = "idle" /\ refused' = refused + 1 /\ U(stale)
          ELSE stale' = FALSE /\ ph' = "check" /\ U(refused)
       /\ U(<<tok, sel, run, slow, turns, tools, overS, okS, fc>>)

\* the budget re-check before sampling (designs ii, ii_sample, iii)
Check == /\ ph = "check"
         /\ IF DESIGN \in {"ii", "ii_sample", "iii"} /\ tok > W
            THEN /\ (IF DESIGN = "iii" THEN ReconcileTry ELSE U(stale))
                 /\ ph' = "check2" /\ U(<<tok, slow>>)
            ELSE ph' = "sample" /\ U(<<tok, slow, stale>>)
         /\ U(<<sel, run, turns, tools, overS, okS, refused, fc>>)
Check2 == /\ ph = "check2" /\ CompactTry /\ ph' = "gate"
          /\ U(<<sel, run, stale, turns, tools, overS, okS, refused, fc>>)
Gate == /\ ph = "gate"
        /\ IF tok > W /\ DESIGN \in {"ii", "iii"}
           THEN ph' = "idle" /\ refused' = refused + 1 /\ needless' = (needless \/ (s0 /\ slow = 0))
           ELSE ph' = "sample" /\ U(<<refused, needless>>)
        /\ U(<<tok, sel, run, stale, slow, turns, tools, overS, okS, fc>>)

\* one sample; over the window -> ContextWindowExceeded, force_compact armed for the next turn
Sample == /\ ph = "sample"
          /\ IF tok > W THEN overS' = TRUE /\ fc' = TRUE /\ ph' = "idle" /\ U(okS)
             ELSE okS' = okS + 1 /\ ph' = "tool" /\ U(<<overS, fc>>)
          /\ U(<<tok, sel, run, stale, slow, turns, tools, refused>>)

\* a tool loop adds a result, then turn.rs:4623-4633 preflight compacts if over and samples again
Tool == /\ ph = "tool"
        /\ IF tools < MaxTool
           THEN /\ tools' = tools + 1 /\ tok' = tok + 1 /\ ph' = "pre"
           ELSE /\ ph' = "idle" /\ U(<<tools, tok>>)
        /\ U(<<sel, run, stale, slow, turns, overS, okS, refused, fc>>)
Pre == /\ ph = "pre"
       /\ IF tok > W
          THEN IF DESIGN = "iii" THEN ReconcileTry /\ ph' = "check2" /\ U(<<tok, slow>>)
               ELSE CompactTry /\ U(stale) /\ ph' = "sample"
          ELSE ph' = "sample" /\ U(<<tok, slow, stale>>)
       /\ U(<<sel, run, turns, tools, overS, okS, refused, fc>>)

Next == (Gate /\ UNCHANGED s0) \/ (Start /\ s0' = (stale /\ ~run) /\ UNCHANGED needless)
        \/ ((Land \/ PreRec \/ Push \/ AutoCompact \/ Compact2 \/ Reg \/ Check
                 \/ Check2 \/ Sample \/ Tool \/ Pre) /\ UNCHANGED <<needless, s0>>)
Spec == Init /\ [][Next]_vars
FairSpec == Spec /\ WF_vars(Next)

TypeOK == tok \in 0..(W + MaxTurn * (PMAX + MaxTool))
NoOverBudgetSample == ~overS
\* liveness: once nothing is in flight, a turn eventually samples inside the window (no wedge)
\* no budget refusal in a turn that began with the projection already landed and the disk answering
\* (such a refusal repeats every turn until a Selected registration reconciles)
NoNeedlessRefuse == ~needless
SamplesEventually == <>(okS > 0 \/ turns = MaxTurn)
W_OverBudget == ~overS
W_Refused == refused = 0
=============================================================================
