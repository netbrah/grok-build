---------------------------- MODULE HostedReplay ----------------------------
(* hs-u3: ingest, persist and replay of server-executed tool search items  *)
(* on a Responses row with tool_search = "server" (Codex replay arm).       *)
(* Spec: HOSTED-SEARCH-BRIEF-r1.md Unit 3 (grok-plans@4f9a73d7 :33), live   *)
(* facts :19-21; first-party facts swarm/hosted-search-impl/                *)
(* HANDOFF-oai-harness.md:25-44@0382e12; job-owner answers                  *)
(* campaigns/hosted-search/FORMAL-ANSWERS.md@b0a45ae6 (harness-lab PR #25). *)
(*                                                                          *)
(* Item fields (only what the contracts read):                              *)
(*   k   "user" | "inj" (harness-injected User/System row) | "msg" |        *)
(*       "tsc" | "tso" | "fc" | "fco"                                       *)
(*   ex  "server" | "client" | "na"                                         *)
(*   cb  a response-only key (created_by) is present                        *)
(*   ns  namespace present (fc)                                              *)
(*   ld  fc names a tool loaded by the server tool_search_output of its     *)
(*       response (FALSE = eager function, exempt from the namespace rule)  *)
(*   cid function call_id; 0 = null                                          *)
(*   t   provider response that produced the item                            *)
(*                                                                          *)
(* Pairing of null-call_id items is by ORDER, kind-aware: a server call     *)
(* groups with the next server output later in history, so an injected row  *)
(* may sit between the halves. Tree law:                                     *)
(*   xai-grok-sampling-types/src/conversation/tool_search.rs:2496-2511      *)
(*   test :7602-7628 (all @f8d726a).                                         *)
(* Strict wire adjacency is kept only as the open query WireAdjacent.       *)
(*                                                                          *)
(* Provider acceptance encodes ONLY measured 400s:                          *)
(*   any replayed item carrying created_by -> "400cb" (oai :32-36)          *)
(*   a replayed loaded fc without namespace while its loading output is in  *)
(*   the request -> "400ns" (oai :42-44)                                     *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS MaxTurns, MaxResp, MUTANT

Mutants == {"none",
            "replay_created_by",      \* encoder replays raw bytes unstripped
            "strip_discovery_only",   \* strips created_by on tsc/tso, not on fc
            "drop_namespace_ingest",  \* ingest loses fc.namespace (pre-F7)
            "drop_namespace_replay",  \* encoder drops fc.namespace
            "drop_output_ingest",     \* only the call half is persisted
            "skip_server_replay",     \* encoder omits server tso ("no answer")
            "reorder_replay",         \* encoder emits fc before its loading tso
            "misorder_replay",        \* encoder emits a server output before its call
            "client_answer"}          \* harness answers a server search
ASSUME MUTANT \in Mutants
ASSUME MaxTurns \in 1..4
ASSUME MaxResp \in 1..6

Item(k, ex, cb, ns, ld, cid, t) ==
  [k |-> k, ex |-> ex, cb |-> cb, ns |-> ns, ld |-> ld, cid |-> cid, t |-> t]

VARIABLES hist, phase, turn, sent, last, nreq, resp, ghostPending
vars == <<hist, phase, turn, sent, last, nreq, resp, ghostPending>>

Kinds == {"user", "inj", "msg", "tsc", "tso", "fc", "fco"}
CidMax == 2 * MaxResp
Shapes == {"text", "search", "search2", "search_inj", "search_eager"}

TypeOK ==
  /\ phase \in {"idle", "send", "respond", "answer", "failed"}
  /\ turn \in 0..MaxTurns
  /\ last \in {"none", "200", "400cb", "400ns"}
  /\ \A i \in 1..Len(hist) : hist[i].k \in Kinds /\ hist[i].cid \in 0..CidMax
  /\ \A i \in 1..Len(sent) : sent[i].k \in Kinds

Init ==
  /\ hist = << >>
  /\ phase = "idle"
  /\ turn = 0
  /\ sent = << >>
  /\ last = "none"
  /\ nreq = 0
  /\ resp = 0
  /\ ghostPending = {}

\* ---- provider response shapes (brief :19; oai :25) -----------------------
ServerCall(t)   == Item("tsc", "server", TRUE, FALSE, FALSE, 0, t)
ServerOutput(t) == Item("tso", "server", TRUE, FALSE, FALSE, 0, t)
LoadedCall(c, t) == Item("fc", "na", TRUE, TRUE, TRUE, c, t)   \* created_by possible (oai :35)
EagerCall(c, t)  == Item("fc", "na", FALSE, FALSE, FALSE, c, t) \* non-deferred: no namespace
Injected(t)      == Item("inj", "na", FALSE, FALSE, FALSE, 0, t)

\* search_inj: the F-1 history, a harness row between the halves.
\* search_eager: a loaded call plus an eager call in one response.
Shape(s, t) ==
  CASE s = "text"         -> << Item("msg", "na", FALSE, FALSE, FALSE, 0, t) >>
    [] s = "search"       -> << ServerCall(t), ServerOutput(t), LoadedCall(2*t-1, t) >>
    [] s = "search2"      -> << ServerCall(t), ServerOutput(t), ServerCall(t), ServerOutput(t),
                               LoadedCall(2*t-1, t), LoadedCall(2*t, t) >>
    [] s = "search_inj"   -> << ServerCall(t), Injected(t), ServerOutput(t), LoadedCall(2*t-1, t) >>
    [] s = "search_eager" -> << ServerCall(t), ServerOutput(t), LoadedCall(2*t-1, t), EagerCall(2*t, t) >>

FcCount(s) == IF s \in {"search2", "search_eager"} THEN 2 ELSE IF s = "text" THEN 0 ELSE 1

\* ---- ingest (decode seam + persistence; bytes stored verbatim) -----------
IngestOne(it) ==
  IF MUTANT = "drop_namespace_ingest" /\ it.k = "fc" /\ it.ld THEN [it EXCEPT !.ns = FALSE] ELSE it
Keep(it) == ~(MUTANT = "drop_output_ingest" /\ it.k = "tso")
Ingest(items) == [i \in 1..Len(SelectSeq(items, Keep)) |-> IngestOne(SelectSeq(items, Keep)[i])]

\* ---- replay encoder -------------------------------------------------------
StripOne(it) ==
  LET a == IF MUTANT = "replay_created_by" \/ (MUTANT = "strip_discovery_only" /\ it.k = "fc")
            THEN it ELSE [it EXCEPT !.cb = FALSE]
  IN  IF MUTANT = "drop_namespace_replay" /\ a.k = "fc" THEN [a EXCEPT !.ns = FALSE] ELSE a

ReplayKeep(it) == ~(MUTANT = "skip_server_replay" /\ it.k = "tso" /\ it.ex = "server")

RECURSIVE EncodeSeq(_)
EncodeSeq(s) ==
  IF s = << >> THEN << >>
  ELSE IF MUTANT = "reorder_replay" /\ Len(s) >= 2 /\ Head(s).k = "tso" /\ s[2].k = "fc"
       THEN << StripOne(s[2]), StripOne(Head(s)) >> \o EncodeSeq(Tail(Tail(s)))
  ELSE IF MUTANT = "misorder_replay" /\ Len(s) >= 2 /\ Head(s).k = "tsc" /\ s[2].k = "tso"
       THEN << StripOne(s[2]), StripOne(Head(s)) >> \o EncodeSeq(Tail(Tail(s)))
  ELSE (IF ReplayKeep(Head(s)) THEN << StripOne(Head(s)) >> ELSE << >>) \o EncodeSeq(Tail(s))

Replay(h) == EncodeSeq(h)

Provider(s) ==
  IF \E i \in 1..Len(s) : s[i].cb THEN "400cb"
  ELSE IF \E i \in 1..Len(s) : s[i].k = "fc" /\ s[i].ld /\ ~s[i].ns /\
          \E j \in 1..(i-1) : s[j].k = "tso" /\ s[j].ex = "server" /\ s[j].t = s[i].t
       THEN "400ns"
  ELSE "200"

\* ---- actions --------------------------------------------------------------
UserSays ==
  /\ phase = "idle"
  /\ turn < MaxTurns
  /\ turn' = turn + 1
  /\ hist' = Append(hist, Item("user", "na", FALSE, FALSE, FALSE, 0, turn + 1))
  /\ phase' = "send"
  /\ UNCHANGED <<sent, last, nreq, resp, ghostPending>>

Send ==
  /\ phase = "send"
  /\ sent' = Replay(hist)
  /\ last' = Provider(Replay(hist))
  /\ nreq' = nreq + 1
  /\ phase' = IF Provider(Replay(hist)) = "200" THEN "respond" ELSE "failed"
  /\ UNCHANGED <<hist, turn, resp, ghostPending>>

Respond(s) ==
  /\ phase = "respond"
  /\ resp < MaxResp
  /\ resp' = resp + 1
  /\ hist' = hist \o Ingest(Shape(s, resp + 1))
  /\ phase' = IF s = "text" THEN "idle" ELSE "answer"
  /\ ghostPending' = CASE FcCount(s) = 0 -> {}
                       [] FcCount(s) = 1 -> {2*(resp+1)-1}
                       [] OTHER          -> {2*(resp+1)-1, 2*(resp+1)}
  /\ UNCHANGED <<turn, sent, last, nreq>>

\* The harness answers each pending function. A server discovery item gets no
\* client answer (brief :33), except in the client_answer mutant.
Answer ==
  /\ phase = "answer"
  /\ LET outs == IF Cardinality(ghostPending) = 1
                 THEN << Item("fco", "na", FALSE, FALSE, FALSE, 2*resp-1, resp) >>
                 ELSE << Item("fco", "na", FALSE, FALSE, FALSE, 2*resp-1, resp),
                         Item("fco", "na", FALSE, FALSE, FALSE, 2*resp, resp) >>
         extra == IF MUTANT = "client_answer" THEN << Item("tso", "client", FALSE, FALSE, FALSE, 0, resp) >> ELSE << >>
     IN hist' = hist \o extra \o outs
  /\ phase' = "send"
  /\ ghostPending' = {}
  /\ UNCHANGED <<turn, sent, last, nreq, resp>>

Done ==
  /\ \/ phase = "failed"
     \/ (phase = "idle" /\ turn = MaxTurns)
     \/ (phase = "respond" /\ resp = MaxResp)   \* budget bound, not a product state
  /\ UNCHANGED vars

Next == UserSays \/ Send \/ (\E s \in Shapes : Respond(s)) \/ Answer \/ Done
Spec == Init /\ [][Next]_vars

\* ---- invariants: each one is a brief clause --------------------------------
\* U3-a "replay them verbatim minus created_by" (brief :33, :20; oai :32-36)
ReplayStripsResponseOnly == \A i \in 1..Len(sent) : ~sent[i].cb

\* U3-b "keep namespace on the following function_call" (brief :33, :21),
\* scoped to calls loaded by a tool_search_output; eager calls are exempt.
NamespaceKept == \A i \in 1..Len(sent) : (sent[i].k = "fc" /\ sent[i].ld) => sent[i].ns
\* the pre-r2 rule, kept to show its false positive (expected VIOLATED on "none")
NamespaceKeptUnscoped ==
  \A i \in 1..Len(sent) : (sent[i].k = "fc" /\ \E j \in 1..(i-1) : sent[j].k = "tso" /\ sent[j].ex = "server")
                           => sent[i].ns

\* U3-c "keep pairing intact" (brief :33).
CountIn(s, n, k) == Cardinality({i \in 1..n : s[i].k = k /\ s[i].ex = "server"})
\* Wire rule (Engineering Lead's decision, harness-lab PR #32; first-party probes
\* swarm/hosted-search-impl/HANDOFF-oai-harness-u2u4.md:19-26@b3f06f4, n=1 each,
\* injected user/system row and swapped order both 200): each server call is
\* matched with an unpaired server output anywhere in the request, in either
\* order. Kind and count checked; position is not.
ServerPairMatched(s) == CountIn(s, Len(s), "tso") = CountIn(s, Len(s), "tsc")
FunctionPaired(s) ==
  /\ \A i \in 1..Len(s) : s[i].k = "fc" =>
        Cardinality({j \in 1..Len(s) : j > i /\ s[j].k = "fco" /\ s[j].cid = s[i].cid}) = 1
  /\ \A j \in 1..Len(s) : s[j].k = "fco" =>
        \E i \in 1..(j-1) : s[i].k = "fc" /\ s[i].cid = s[j].cid
PairingKept == ServerPairMatched(sent) /\ FunctionPaired(sent)

\* Code-side storage-order rule (the tree's law, tool_search.rs:2496-2511@f8d726a):
\* a server call groups with the next server output LATER in history, so no
\* prefix has more outputs than calls; and the output that loads a function
\* precedes the call. The provider accepts more (swapped order 200); the code
\* must still produce this.
ServerPairOrdered(s) == \A n \in 1..Len(s) : CountIn(s, n, "tso") <= CountIn(s, n, "tsc")
LoadedBeforeCall(s) ==
  \A i \in 1..Len(s) : (s[i].k = "fc" /\ s[i].ld) =>
     \E j \in 1..(i-1) : s[j].k = "tso" /\ s[j].ex = "server" /\ s[j].t = s[i].t
StorageOrderKept == ServerPairOrdered(sent) /\ LoadedBeforeCall(sent)

\* OPEN query (FORMAL-ANSWERS.md §1): strict wire adjacency. Expected VIOLATED
\* only through the F-1 injected-row history; whether first-party accepts that
\* is unmeasured.
WireAdjacent ==
  /\ \A i \in 1..Len(sent) : (sent[i].k = "tsc" /\ sent[i].ex = "server") =>
        i < Len(sent) /\ sent[i+1].k = "tso" /\ sent[i+1].ex = "server"

\* U3-d "there must be no client answer for server items" (brief :33)
NoClientAnswerForServer == \A i \in 1..Len(hist) : hist[i].k = "tso" => hist[i].ex = "server"

\* Composite: no replay hits a measured 400.
NoLive400 == last \notin {"400cb", "400ns"}

\* ---- witnesses: expected VIOLATED on MUTANT = "none" ----------------------
CountK(s, k) == Cardinality({i \in 1..Len(s) : s[i].k = k})
W_NoServerReplay200 == ~(last = "200" /\ CountK(sent, "tsc") >= 1)
W_NoDoublePairReplay200 == ~(last = "200" /\ \E t \in 1..MaxResp :
                               Cardinality({i \in 1..Len(sent) : sent[i].k = "tsc" /\ sent[i].t = t}) = 2)
W_NoNamespacedReplay200 == ~(last = "200" /\ \E i \in 1..Len(sent) : sent[i].k = "fc" /\ sent[i].ns)
W_NoMultiTurnReplay200 == ~(last = "200" /\ CountK(sent, "tsc") >= 2 /\
                            \E i, j \in 1..Len(sent) : sent[i].k = "tsc" /\ sent[j].k = "tsc" /\ sent[i].t # sent[j].t)
\* the F-1 history (a user/system row injected between the halves) is replayed and accepted
W_NoInjectedPairReplay200 == ~(last = "200" /\ \E i \in 1..Len(sent) : sent[i].k = "inj")
\* an eager call without namespace rides after a server output and is accepted
W_NoEagerAfterServer200 == ~(last = "200" /\ \E i \in 1..Len(sent) : sent[i].k = "fc" /\ ~sent[i].ld /\ ~sent[i].ns)
=============================================================================
