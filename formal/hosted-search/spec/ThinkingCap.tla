------------------------------ MODULE ThinkingCap ------------------------------
(* Messages thinking replay cap (apex ruling 13 @04ae062:241-260; ant-harness  *)
(* @f0ee384 citing prefix-checks.md:118, change-tools-or-instructions.md:      *)
(* 117,119, thinking.md:944,974,981,983). Standalone: gates hs-fix-thinking-run *)
(* on the f8d726aa lineage.                                                    *)
(* One request = a sequence of assistant messages 1..N (user messages between  *)
(* them implicit). Per message: sig (carries a signed thinking pair), non       *)
(* (has a non-thinking block), over (item_token_estimate > N3 cap). open =     *)
(* message index from which the open turn starts (at/after the last REAL user  *)
(* message; a D2 tool_result half is not one, ruling 7).                       *)
(* CAP:                                                                        *)
(*  "f8"       strip_thinking_blocks, messages.rs:313-400@f8d726aa: last_idx = *)
(*             last assistant (:319-324); older replay iff verbatim_pairs /\   *)
(*             has_non_thinking /\ within_cap (:332-333,356-366); else drop    *)
(*             (:381); latest keeps signed pairs (:384-399). Same at 5b1fcd2d  *)
(*             (:333,368,383).                                                 *)
(*  "fix"      ruling 13: k = newest message before the open turn that would   *)
(*             be dropped; drop thinking at every message <= k; never drop at  *)
(*             or after the open turn.                                         *)
(*  "fixLastIdx" mutant: the fix, but only last_idx exempt (not the open turn) *)
(*  "fixPerMsg"  mutant: open-turn exemption, but per-message drop (no prefix) *)
EXTENDS Naturals, FiniteSets

CONSTANTS CAP, MaxN
ASSUME CAP \in {"f8", "fix", "fixLastIdx", "fixPerMsg"}

VARIABLES n, sig, non, over, open, dropped
vars == <<n, sig, non, over, open, dropped>>

Bad(i) == ~non[i] \/ over[i]                       \* would be dropped as an older message

Dropped(N, S, O, V, op) ==
  LET last == N
      older(i) == i < last
      exempt(i) == IF CAP \in {"fix", "fixPerMsg"} THEN i >= op ELSE ~older(i)
      cand == {i \in 1..N : S[i] /\ ~exempt(i) /\ (~O[i] \/ V[i])}
      k == IF cand = {} THEN 0 ELSE CHOOSE i \in cand : \A j \in cand : j <= i
  IN CASE CAP \in {"f8", "fixPerMsg"} -> cand
       [] OTHER -> {i \in 1..N : S[i] /\ i <= k /\ ~exempt(i)}

Init ==
  /\ n \in 1..MaxN
  /\ sig \in [1..MaxN -> BOOLEAN] /\ non \in [1..MaxN -> BOOLEAN] /\ over \in [1..MaxN -> BOOLEAN]
  /\ open \in 1..n
  /\ dropped = Dropped(n, sig, non, over, open)

Next == UNCHANGED vars
Spec == Init /\ [][Next]_vars

Thinking == {i \in 1..n : sig[i]}
\* the dropped set is a prefix of the thinking sequence: every dropped block precedes every kept one
CapDropIsPrefix == \A d \in dropped, kk \in Thinking \ dropped : d < kk
\* nothing dropped at or after the start of the open turn
CapNeverDropsOpenTurn == \A d \in dropped : d < open
\* ruling 13 tests
\* t1: A, B(oversize), C older with signed thinking -> A and B dropped, C kept
T1 == (n = 4 /\ open = 4 /\ (\A i \in 1..3 : sig[i] /\ non[i]) /\ ~over[1] /\ over[2] /\ ~over[3])
        => dropped = {1, 2}
\* t2: open D2 search turn, A[T0, tool_use] oversize, then A[T1, ...] -> both kept
T2 == (open = n - 1 /\ n >= 2 /\ sig[n - 1] /\ sig[n] /\ over[n - 1]) => ({n - 1, n} \cap dropped = {})
\* witnesses (expected VIOLATED)
W_NoDrop == dropped = {}
W_NoKeptAfterDrop == ~(\E d \in dropped : \E kk \in Thinking \ dropped : d < kk)
=============================================================================
