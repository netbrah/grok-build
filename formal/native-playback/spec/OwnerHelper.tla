----------------------------- MODULE OwnerHelper -----------------------------
(* apex r15 addendum 5 (harness-lab swarm/native-playback/HANDOFF-apex-harness.md *)
(* :618-711@b032844): t4'' owner direction and the optional narrowing, as unit    *)
(* cases over positional histories (one entry per stored item):                  *)
(*   U user, TR tool_result, S system, A assistant (m = Some model | "none"),     *)
(*   R reasoning (sig = signed), D discovery.                                     *)
(* RULE (the owner the encoder reads; projection reads the same helper except    *)
(* for the encoder-only mutants):                                                *)
(*   "fwd"      t4'' as ruled: next A with Some model, None skipped, unbounded    *)
(*              (projection.rs:264,358-363; add.5 (a) :638-642)                   *)
(*   "narrow"   add.5 (b) :648: stop the forward scan at the next U, TR or S;     *)
(*              unresolved -> fail closed (signed -> suppressed on Messages;      *)
(*              projection None = foreign, projection.rs:353-356)                 *)
(*   "prevbuf"  n4 mutant: the encoder's buffered-previous branch                 *)
(*              (messages.rs:1202,1321,1585-1588@0937e96b), else fwd              *)
(*   "stalebuf" n6 mutant: buffer_assistant_model survives the D2 flush           *)
(*              (messages.rs:1531@0937e96b): last Some A earlier in the buffer    *)
(*   "today"    encoder at 0937e96b: buffered-previous, else nearest forward A    *)
(*              stopping at None (:1188-1196)                                     *)
(* SLUG (the item-3 non-Claude test on a Messages row with request slug s):       *)
(*   "bug0937"  suppress iff owner not is_anthropic_model (messages.rs:1589-1592  *)
(*              @0937e96b; messages_model.rs:65-67: slug contains "claude")       *)
(*   "t5b"      add.5 :658 fix: Some(m), m != slug, and not both Claude           *)
(*   "f8"       f8d726aa: m != slug                                               *)
EXTENDS Naturals, Sequences
CONSTANTS RULE, SLUG
VARIABLE x
OP == "claude-opus-9"   \* is_anthropic_model TRUE
SN == "sonnet-5-5"      \* Claude family, is_anthropic_model FALSE (add.5 :658 probe slug)
GP == "gpt"
IsAnth(m) == m = OP
E(k, m, s) == [k |-> k, m |-> m, sig |-> s]
U == E("U", "none", FALSE)  TR == E("TR", "none", FALSE)  D == E("D", "none", FALSE)
A(m) == E("A", m, FALSE)    R == E("R", "none", TRUE)
Bound(e) == e.k \in {"U", "TR", "S"}
\* the assistant-side buffer of i: indices j < i with no boundary in j..i
Buf(h, i) == {j \in 1..(i-1) : \A k \in j..i : ~Bound(h[k])}
Fwd(h, i, narrow) ==
  LET c == {j \in (i+1)..Len(h) : h[j].k = "A" /\ h[j].m # "none" /\
                                  (narrow => \A k \in (i+1)..j : ~Bound(h[k]))} IN
  IF c = {} THEN "none" ELSE h[CHOOSE j \in c : \A k \in c : j <= k].m
NearestStop(h, i) ==
  LET c == {j \in (i+1)..Len(h) : h[j].k = "A"} IN
  IF c = {} THEN "none" ELSE h[CHOOSE j \in c : \A k \in c : j <= k].m
PrevA(h, i, someOnly) ==
  LET c == {j \in Buf(h, i) : h[j].k = "A" /\ (someOnly => h[j].m # "none")} IN
  IF c = {} THEN "?" ELSE h[CHOOSE j \in c : \A k \in c : j >= k].m
EncOwner(h, i) ==
  CASE RULE = "fwd" -> Fwd(h, i, FALSE)
    [] RULE = "narrow" -> Fwd(h, i, TRUE)
    [] RULE = "prevbuf" -> IF PrevA(h, i, FALSE) # "?" THEN PrevA(h, i, FALSE) ELSE Fwd(h, i, FALSE)
    [] RULE = "stalebuf" -> IF PrevA(h, i, TRUE) # "?" THEN PrevA(h, i, TRUE) ELSE Fwd(h, i, FALSE)
    [] RULE = "today" -> IF PrevA(h, i, FALSE) # "?" THEN PrevA(h, i, FALSE) ELSE NearestStop(h, i)
ProjOwner(h, i) == Fwd(h, i, RULE = "narrow")
NC(o, s) == CASE SLUG = "bug0937" -> ~IsAnth(o)
              [] SLUG = "t5b" -> o # s /\ ~(IsAnth(o) /\ IsAnth(s))
              [] SLUG = "f8" -> o # s
\* fail-closed on an unresolved signed block is part of t4'' (add.3); "today" forwards owner-None
Supp(h, i, s) == LET o == EncOwner(h, i) IN (o # "none" /\ NC(o, s)) \/ (o = "none" /\ h[i].sig /\ RULE # "today")
Fwds(h, i, s) == ~Supp(h, i, s)
KeptT0(h, i, t) == ProjOwner(h, i) = t
\* ---- cases (index of the reasoning under test) -------------------------------------
N1h == <<R, A("none"), A(GP)>>                       \* add.3 n1: g1 reasoning, neutral None, Some(g1)
N2h == <<R, A("none"), A(OP)>>                       \* add.3 n2: same with a Claude owner
N3h == <<U, A(OP), U, R>>                            \* add.3 n3: trailing signed, no Some owner
N4ah == <<U, A(OP), R, TR, U, A(GP), U>>             \* add.5 :650 prev opus / next gpt
N4bh == <<U, A(GP), R, TR, U, A(SN), U>>             \* add.5 :650 prev gpt / next sonnet
N5h == <<R, TR, U, A(OP)>>                           \* add.5 :651 R(signed), tool_result, user, A(Some(target))
N6h == <<U, A(OP), A("none"), D, R, A(GP)>>          \* add.5 :652 A(None), Discovery, R2, A(gpt); A(opus) prefix = stale buffer value (formal's addition)
T5h == <<U, R, A(SN)>>                               \* add.5 :658 t5b: sonnet-5-5 row, own thinking
\* ---- expectations as written in addenda 3 and 5 -----------------------------------
N1 == Supp(N1h, 1, OP)
N2 == Fwds(N2h, 1, OP)
N3 == Supp(N3h, 4, OP)
N4a == Supp(N4ah, 3, OP) /\ ~KeptT0(N4ah, 3, OP)
N4b == Fwds(N4bh, 3, SN) /\ KeptT0(N4bh, 3, SN)
N5 == Supp(N5h, 1, OP) /\ ~KeptT0(N5h, 1, OP)
N6 == Supp(N6h, 5, OP)
T5b == Fwds(T5h, 2, SN)
O2 == KeptT0(N2h, 1, OP)
\* observation only (no expectation in add.5): Claude-family thinking from a slug that
\* is_anthropic_model misses, on a claude-opus row
T5bCross == Fwds(T5h, 2, OP)
Init == x = 0
Next == UNCHANGED x
=============================================================================
