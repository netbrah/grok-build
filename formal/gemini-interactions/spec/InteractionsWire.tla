--------------------------- MODULE InteractionsWire ---------------------------
(* Model-first TLA+ spec for Gemini Interactions API (/v1beta/interactions)   *)
(* stateless Step[] replay on netbrah/grok-build (ApiBackend::Interactions).  *)
(*                                                                            *)
(* Covers post-2026-06-08 Interactions Step[] wire rules, thinking bounds,    *)
(* signatures, server-tool replay, SSE step folding, and client tool_search.  *)
(*                                                                            *)
(* Wave 1b empirical updates (V01-V15, 2026-12-19):                           *)
(*   - V03 (200) + V07 (400): CROSS_MODEL_SIG flipped to "passthrough" for    *)
(*     Google-to-Google Interactions switches; "strip_omit" on a turn with    *)
(*     function_call fails HTTP 400 (caught by I15 NoUnsignedFunctionCall).   *)
(*   - V05 (200): STRIP_SUMMARY = TRUE empirically valid (preferred default); *)
(*     FALSE also valid (both checked; enforced by I17).                      *)
(*   - V13 (400): TS_COUNTS_NON_FUNC = TRUE empirically confirmed mandatory.  *)
(*   - V01 (200): function_call streams arguments_delta unconditionally even  *)
(*     when stream_function_call_arguments is false/omitted, and SSE ends     *)
(*     with non-JSON event: done / data: [DONE] (enforced by I16).            *)
(*   - V11 (200): live code_execution_* and function_call carry no per-step   *)
(*     signature; signature lives on the preceding Step::Thought.             *)
(*                                                                            *)
(* Parameterized knobs (remaining unverified behind V04/V06/V10/V12/V14/V15): *)
(*   GC_SIG_COMPAT      : BOOLEAN  (FALSE = conservative: do not forward GC   *)
(*                                  sig verbatim onto Interactions)           *)
(*   FOREIGN_FC_POLICY  : {"skip_sentinel", "drop_or_compact", "strip_omit"}  *)
(*                        ("strip_omit" is illegal on function_call turns!)   *)
(*   STRIP_SUMMARY      : BOOLEAN  (TRUE = default per V05 + owner pref)      *)
(*   SERVER_TOOL_REPLAY : {"verbatim_with_sig", "strip_sig", "omit_steps"}    *)
(*   TURN3_PROMOTE      : {"history_only", "promote_top_level"}               *)
(*   TS_COUNTS_NON_FUNC : BOOLEAN  (TRUE mandatory per V13)                   *)
(*   CROSS_MODEL_SIG    : {"passthrough", "skip_sentinel", "strip_omit"}      *)
(*                        ("passthrough" default per V03/V07; "strip_omit"    *)
(*                         violates I15 on function_call turns!)              *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
  GC_SIG_COMPAT,
  FOREIGN_FC_POLICY,
  STRIP_SUMMARY,
  SERVER_TOOL_REPLAY,
  TURN3_PROMOTE,
  TS_COUNTS_NON_FUNC,
  CROSS_MODEL_SIG,
  MUT,
  MaxTurns

Mutants == {
  "none",
  "send_store_true",
  "send_prev_id",
  "send_legacy_rev",
  "stream_args_with_builtin",
  "stream_args_with_client_ts",
  "stream_args_with_none",
  "stream_args_non_stream",
  "auto_choice_with_builtin_and_fn",
  "defer_loading_with_client_ts",
  "dual_tool_search_modes",
  "carbon_sends_minimal",
  "helium_clamps_out_xhigh",
  "argon_unaliased",
  "sse_drop_start_payload",
  "sse_gate_on_status_only",
  "sse_gate_args_on_flag",
  "sse_fail_on_done",
  "gc_sig_leaks_to_interactions",
  "cross_model_empty_sig",
  "keep_summary_when_strip",
  "drop_server_tool_sig",
  "turn3_unbacked_call",
  "turn3_dup_top_level_tool"
}

ASSUME
  /\ GC_SIG_COMPAT \in BOOLEAN
  /\ FOREIGN_FC_POLICY \in {"skip_sentinel", "drop_or_compact", "strip_omit"}
  /\ STRIP_SUMMARY \in BOOLEAN
  /\ SERVER_TOOL_REPLAY \in {"verbatim_with_sig", "strip_sig", "omit_steps"}
  /\ TURN3_PROMOTE \in {"history_only", "promote_top_level"}
  /\ TS_COUNTS_NON_FUNC \in BOOLEAN
  /\ CROSS_MODEL_SIG \in {"passthrough", "skip_sentinel", "strip_omit"}
  /\ MUT \in Mutants
  /\ MaxTurns \in 1..4

Models == {"helium", "carbon", "flash38", "neon", "argon"}
LiveModels == {"helium", "carbon", "flash38", "neon"}
ReplayModels == {"helium", "carbon"}
Backends == {"I", "GC"}

AllLevels == {"minimal", "low", "medium", "high", "xhigh"}
ModelLevels(m) ==
  CASE m = "helium"  -> {"minimal", "low", "medium", "high", "xhigh"}
    [] m = "neon"    -> {"low", "medium", "high", "xhigh"}
    [] m = "carbon"  -> {"low", "medium", "high"}
    [] m = "flash38" -> {"low", "medium", "high"}
    [] OTHER         -> {"low", "medium", "high"}

\* Pure decision function 1: thinking-level clamping per model
ClampThinking(m, reqLvl) ==
  IF MUT = "carbon_sends_minimal" /\ m \in {"carbon", "flash38"} /\ reqLvl = "minimal"
    THEN "minimal"
  ELSE IF MUT = "helium_clamps_out_xhigh" /\ m = "helium" /\ reqLvl = "xhigh"
    THEN "high"
  ELSE IF reqLvl \in ModelLevels(m) THEN reqLvl
  ELSE IF reqLvl = "minimal" THEN "low"
  ELSE "high"

\* Pure decision function 2: deprecated model aliasing (R01 404 on gemini-4-argon)
ResolveModel(m) ==
  IF m = "argon" THEN
    IF MUT = "argon_unaliased" THEN "argon" ELSE "carbon"
  ELSE m

HasNonFunction(tset) ==
  \/ "builtin" \in tset
  \/ "mcp" \in tset
  \/ "ts_server" \in tset
  \/ (TS_COUNTS_NON_FUNC /\ "ts_client" \in tset)

\* Pure decision function 3: stream_function_call_arguments legality (V13 confirms TS_COUNTS_NON_FUNC=TRUE)
LegalStreamArgs(stream, tset, choice, hasFileRef, wantStreamArgs) ==
  IF ~wantStreamArgs THEN FALSE
  ELSE IF MUT = "stream_args_with_builtin" /\ "builtin" \in tset THEN TRUE
  ELSE IF MUT = "stream_args_with_client_ts" /\ "ts_client" \in tset THEN TRUE
  ELSE IF MUT = "stream_args_with_none" /\ choice = "none" THEN TRUE
  ELSE IF MUT = "stream_args_non_stream" /\ ~stream THEN TRUE
  ELSE stream /\ choice # "none" /\ ~HasNonFunction(tset) /\ ~hasFileRef

\* Pure decision function 4: tool_choice legality when built-in + function combine
LegalToolChoice(tset, wantChoice) ==
  IF "builtin" \in tset /\ "fn" \in tset /\ wantChoice = "auto" THEN
    IF MUT = "auto_choice_with_builtin_and_fn" THEN "auto" ELSE "validated"
  ELSE wantChoice

\* Variables:
\*   mode       : "shape" | "sse" | "replay"
\*   backend    : current backend ("I" or "GC")
\*   model      : current live model id
\*   turn       : completed turns
\*   hist       : sequence of stored neutral items
\*   discovered : set of tool ids discovered via Turn-2 client tool_search
\*   req        : last emitted Interactions HTTP request record
\*   sse        : last folded SSE response record
\*   heliumSawXhigh : witness flag
\*   sawCrossModelPass : witness flag (V03 carbon <-> helium passthrough reached)
VARIABLES mode, backend, model, turn, hist, discovered, req, sse, heliumSawXhigh, sawCrossModelPass

vars == <<mode, backend, model, turn, hist, discovered, req, sse, heliumSawXhigh, sawCrossModelPass>>

NoReq == [sent |-> FALSE, kind |-> "none"]
NoSse == [seen |-> FALSE]

Init ==
  /\ mode \in {"shape", "sse", "replay"}
  /\ backend \in {"I", "GC"}
  /\ model \in ReplayModels
  /\ turn = 0
  /\ hist = << >>
  /\ discovered = {}
  /\ req = NoReq
  /\ sse = NoSse
  /\ heliumSawXhigh = FALSE
  /\ sawCrossModelPass = FALSE

\* Stored history items:
\*   - "turn_fc": bundled atomic turn record (thought + optional function_call) so
\*     V07's invariant ("function_call must be preceded by a valid/sentinel thought")
\*     is directly checkable in req.steps.
\*   - "srv_tool": code_execution / google_search / url_context step pair; per V11,
\*     per-step sig is optional ("none" observed live in V11; "valid" if present)
\*     and relies on preceding thought signature (thoughtSig = "valid").
\*   - "ts_out": Turn-2 client tool_search function_result carrying discovered schema.
\*   - "fc_disc": Turn-2/3+ call to discovered tool.
ThoughtItem(m, b, sig, hasSum, hasFc) ==
  [kind |-> "thought", owner |-> m, srcBackend |-> b, sig |-> sig,
   hasSummary |-> hasSum, hasFc |-> hasFc, toolId |-> 0, thoughtSig |-> sig]
SrvToolItem(m, b, stepSig, tSig) ==
  [kind |-> "srv_tool", owner |-> m, srcBackend |-> b, sig |-> stepSig,
   hasSummary |-> FALSE, hasFc |-> FALSE, toolId |-> 0, thoughtSig |-> tSig]
TsOutItem(tid) ==
  [kind |-> "ts_out", owner |-> "none", srcBackend |-> "I", sig |-> "valid",
   hasSummary |-> FALSE, hasFc |-> FALSE, toolId |-> tid, thoughtSig |-> "valid"]
DiscCallItem(tid) ==
  [kind |-> "fc_disc", owner |-> "none", srcBackend |-> "I", sig |-> "valid",
   hasSummary |-> FALSE, hasFc |-> FALSE, toolId |-> tid, thoughtSig |-> "valid"]

FcStep(m, b) ==
  [kind |-> "fc", srcBackend |-> b, owner |-> m, sig |-> "none",
   hasSummary |-> FALSE, hasFc |-> TRUE, toolId |-> 0, thoughtSig |-> "none"]

SummaryOut(hasSum) ==
  IF ~STRIP_SUMMARY THEN hasSum
  ELSE IF MUT = "keep_summary_when_strip" /\ hasSum THEN TRUE
  ELSE FALSE

\* Pure decision function 5: thought + coupled function_call projection on Interactions send.
\* Reflects V03 (Google-to-Google passthrough 200), V05 (summary strip 200), and
\* V07 (omitting thought before function_call -> 400).
ProjectThoughtTurn(it, targetM) ==
  LET sameModel   == (it.owner = targetM)
      sameBackend == (it.srcBackend = "I")
      backendOk   == sameBackend \/ GC_SIG_COMPAT
      keepSum     == SummaryOut(it.hasSummary)
      fcTail      == IF it.hasFc THEN << FcStep(it.owner, it.srcBackend) >> ELSE << >>
  IN
    IF sameModel /\ backendOk THEN
      << [kind |-> "thought", srcBackend |-> it.srcBackend, owner |-> it.owner,
          sig |-> it.sig, hasSummary |-> keepSum, hasFc |-> it.hasFc,
          toolId |-> 0, thoughtSig |-> it.sig] >> \o fcTail
    ELSE IF ~sameBackend /\ sameModel /\ MUT = "gc_sig_leaks_to_interactions" THEN
      << [kind |-> "thought", srcBackend |-> it.srcBackend, owner |-> it.owner,
          sig |-> it.sig, hasSummary |-> keepSum, hasFc |-> it.hasFc,
          toolId |-> 0, thoughtSig |-> it.sig] >> \o fcTail
    ELSE IF MUT = "cross_model_empty_sig" THEN
      << [kind |-> "thought", srcBackend |-> it.srcBackend, owner |-> it.owner,
          sig |-> "empty", hasSummary |-> keepSum, hasFc |-> it.hasFc,
          toolId |-> 0, thoughtSig |-> "empty"] >> \o fcTail
    ELSE IF ~backendOk THEN
      \* Foreign backend (e.g. GC -> I with GC_SIG_COMPAT = FALSE):
      CASE FOREIGN_FC_POLICY = "skip_sentinel" ->
             IF it.hasFc THEN
               << [kind |-> "thought", srcBackend |-> "I", owner |-> targetM,
                   sig |-> "sentinel", hasSummary |-> keepSum, hasFc |-> TRUE,
                   toolId |-> 0, thoughtSig |-> "sentinel"] >> \o fcTail
             ELSE << >>
        [] FOREIGN_FC_POLICY = "drop_or_compact" ->
             \* Entire foreign-backend tool turn dropped/compacted cleanly (no orphan fc)
             << >>
        [] FOREIGN_FC_POLICY = "strip_omit" ->
             \* Drops thought while leaving fcTail -> V07 HTTP 400 (caught by I15!)
             fcTail
    ELSE
      \* Same backend (Interactions), cross-model Google-to-Google (e.g. carbon <-> helium):
      CASE CROSS_MODEL_SIG = "passthrough" ->
             << [kind |-> "thought", srcBackend |-> it.srcBackend, owner |-> it.owner,
                 sig |-> it.sig, hasSummary |-> keepSum, hasFc |-> it.hasFc,
                 toolId |-> 0, thoughtSig |-> it.sig] >> \o fcTail
        [] CROSS_MODEL_SIG = "skip_sentinel" ->
             << [kind |-> "thought", srcBackend |-> "I", owner |-> targetM,
                 sig |-> "sentinel", hasSummary |-> keepSum, hasFc |-> it.hasFc,
                 toolId |-> 0, thoughtSig |-> "sentinel"] >> \o fcTail
        [] CROSS_MODEL_SIG = "strip_omit" ->
             \* Drops thought while leaving fcTail -> V07 HTTP 400 (caught by I15!)
             fcTail

\* Pure decision function 6: server-tool replay projection on Interactions send.
\* Per V11: live code_execution_* steps carry no per-step signature ("none");
\* signature lives on the preceding Step::Thought (thoughtSig = "valid").
ProjectSrvTool(it, targetM) ==
  IF it.srcBackend # "I" \/ it.owner # targetM THEN << >>
  ELSE IF MUT = "drop_server_tool_sig" THEN
    << [kind |-> "srv_tool", srcBackend |-> "I", owner |-> it.owner,
        sig |-> "none", hasSummary |-> FALSE, hasFc |-> FALSE,
        toolId |-> 0, thoughtSig |-> "none"] >>
  ELSE CASE SERVER_TOOL_REPLAY = "verbatim_with_sig" ->
              << [kind |-> "srv_tool", srcBackend |-> "I", owner |-> it.owner,
                  sig |-> it.sig, hasSummary |-> FALSE, hasFc |-> FALSE,
                  toolId |-> 0, thoughtSig |-> it.thoughtSig] >>
         [] SERVER_TOOL_REPLAY = "strip_sig" ->
              << [kind |-> "srv_tool", srcBackend |-> "I", owner |-> it.owner,
                  sig |-> "none", hasSummary |-> FALSE, hasFc |-> FALSE,
                  toolId |-> 0, thoughtSig |-> "none"] >>
         [] SERVER_TOOL_REPLAY = "omit_steps" -> << >>

RECURSIVE ProjectSteps(_, _)
ProjectSteps(s, targetM) ==
  IF Len(s) = 0 THEN << >>
  ELSE LET h == Head(s)
           rest == ProjectSteps(Tail(s), targetM)
       IN CASE h.kind = "thought"  -> ProjectThoughtTurn(h, targetM) \o rest
            [] h.kind = "srv_tool" -> ProjectSrvTool(h, targetM) \o rest
            [] OTHER               -> << h >> \o rest

\* ---- Plane 1: exhaustive single-step request-shape legality -----------------
ShapeCheck ==
  /\ mode = "shape"
  /\ turn = 0
  /\ \E reqModel \in Models,
        reqLvl \in AllLevels,
        stream \in BOOLEAN,
        wantStreamArgs \in BOOLEAN,
        hasFileRef \in BOOLEAN,
        wantChoice \in {"auto", "validated", "none"},
        hasFn \in BOOLEAN,
        hasBuiltin \in BOOLEAN,
        hasClientTs \in BOOLEAN :
       LET m      == ResolveModel(reqModel)
           lvl    == ClampThinking(m, reqLvl)
           tset   == (IF hasFn THEN {"fn"} ELSE {})
                     \cup (IF hasBuiltin THEN {"builtin"} ELSE {})
                     \cup (IF hasClientTs THEN {"ts_client"} ELSE {})
                     \cup (IF hasClientTs /\ MUT = "dual_tool_search_modes" THEN {"ts_server"} ELSE {})
           defer  == (hasClientTs /\ MUT = "defer_loading_with_client_ts")
           choice == LegalToolChoice(tset, wantChoice)
           sargs  == LegalStreamArgs(stream, tset, choice, hasFileRef, wantStreamArgs)
           store  == (MUT = "send_store_true")
           prevId == (MUT = "send_prev_id")
           apiRev == IF MUT = "send_legacy_rev" THEN "2026-05-07" ELSE "none"
       IN /\ turn' = 1
          /\ req' = [sent |-> TRUE, kind |-> "shape",
                     model |-> m, reqLvl |-> reqLvl, thinkingLvl |-> lvl,
                     stream |-> stream, streamArgs |-> sargs, hasFileRef |-> hasFileRef,
                     choice |-> choice, tset |-> tset, deferLoading |-> defer,
                     store |-> store, prevId |-> prevId, apiRev |-> apiRev,
                     steps |-> << >>, inHistDisc |-> FALSE, topPromoted |-> {},
                     dupTopTool |-> FALSE, callsDisc |-> FALSE]
          /\ heliumSawXhigh' = (heliumSawXhigh \/ (m = "helium" /\ reqLvl = "xhigh" /\ lvl = "xhigh"))
  /\ UNCHANGED <<mode, backend, model, hist, discovered, sse, sawCrossModelPass>>

\* ---- Plane 2: exhaustive SSE step.start + unconditional arguments_delta + [DONE] ----
SseCheck ==
  /\ mode = "sse"
  /\ turn = 0
  /\ \E startHasPayload, sigInStart, statusRequiresAction, emitsFc,
        streamArgsRequested, fcArgsInDelta, doneSentinelFrame \in BOOLEAN :
       LET foldedStart    == IF startHasPayload THEN (MUT # "sse_drop_start_payload") ELSE TRUE
           foldedSig      == IF sigInStart THEN (MUT # "sse_drop_start_payload") ELSE TRUE
           detectedAction == IF MUT = "sse_gate_on_status_only" THEN statusRequiresAction ELSE emitsFc
           \* V01: arguments_delta arrives unconditionally even when streamArgsRequested = FALSE
           foldedFcArgs   == IF emitsFc /\ fcArgsInDelta THEN
                               IF MUT = "sse_gate_args_on_flag" THEN streamArgsRequested ELSE TRUE
                             ELSE TRUE
           \* V01: terminal event: done / data: [DONE] must be accepted cleanly without JSON error
           handledDone    == IF doneSentinelFrame THEN (MUT # "sse_fail_on_done") ELSE TRUE
       IN /\ turn' = 1
          /\ sse' = [seen |-> TRUE,
                     startHasPayload |-> startHasPayload,
                     foldedStart |-> foldedStart,
                     foldedSig |-> foldedSig,
                     emitsFc |-> emitsFc,
                     statusRequiresAction |-> statusRequiresAction,
                     detectedAction |-> detectedAction,
                     streamArgsRequested |-> streamArgsRequested,
                     fcArgsInDelta |-> fcArgsInDelta,
                     foldedFcArgs |-> foldedFcArgs,
                     doneSentinelFrame |-> doneSentinelFrame,
                     handledDone |-> handledDone]
  /\ UNCHANGED <<mode, backend, model, hist, discovered, req, heliumSawXhigh, sawCrossModelPass>>

\* ---- Plane 3: multi-turn stateless replay, cross-model/backend switch, T3 ---
GcTurn ==
  /\ mode = "replay"
  /\ backend = "GC"
  /\ turn < MaxTurns
  /\ \E hasFc \in BOOLEAN :
       /\ turn' = turn + 1
       /\ hist' = hist \o << ThoughtItem(model, "GC", "valid", TRUE, hasFc),
                             SrvToolItem(model, "GC", "none", "valid") >>
  /\ UNCHANGED <<mode, backend, model, discovered, req, sse, heliumSawXhigh, sawCrossModelPass>>

Switch ==
  /\ mode = "replay"
  /\ turn < MaxTurns
  /\ \E nb \in Backends, nm \in ReplayModels :
       /\ (nb # backend \/ nm # model)
       /\ backend' = nb
       /\ model' = nm
  /\ UNCHANGED <<mode, turn, hist, discovered, req, sse, heliumSawXhigh, sawCrossModelPass>>

ReplayTurn ==
  /\ mode = "replay"
  /\ backend = "I"
  /\ turn < MaxTurns
  /\ \E hasFc, hasBuiltin, hasClientTs, discoversNow, callsDiscovered \in BOOLEAN :
       LET steps      == ProjectSteps(hist, model)
           inHistDisc == (\E i \in 1..Len(steps) : steps[i].kind = "ts_out")
           topProm    == IF TURN3_PROMOTE = "promote_top_level" THEN discovered ELSE {}
           dupTop     == (MUT = "turn3_dup_top_level_tool" /\ topProm # {})
           wantCall   == callsDiscovered /\ (1 \in discovered \/ MUT = "turn3_unbacked_call")
           newDisc    == IF hasClientTs /\ discoversNow /\ 1 \notin discovered THEN {1} ELSE {}
           \* Per V11: live code_execution_* has no per-step signature ("none"); sig on preceding thought
           appended   ==
             << ThoughtItem(model, "I", "valid", TRUE, hasFc) >>
             \o (IF hasBuiltin THEN << SrvToolItem(model, "I", "none", "valid") >> ELSE << >>)
             \o (IF newDisc # {} THEN << TsOutItem(1) >> ELSE << >>)
             \o (IF wantCall THEN << DiscCallItem(1) >> ELSE << >>)
           cmPass     == \E i \in 1..Len(steps) :
                           steps[i].kind = "thought" /\ steps[i].srcBackend = "I"
                           /\ steps[i].owner # model /\ steps[i].sig = "valid"
       IN /\ turn' = turn + 1
          /\ discovered' = discovered \cup newDisc
          /\ hist' = hist \o appended
          /\ req' = [sent |-> TRUE, kind |-> "replay",
                     model |-> model, reqLvl |-> "medium", thinkingLvl |-> "medium",
                     stream |-> TRUE, streamArgs |-> FALSE, hasFileRef |-> FALSE,
                     choice |-> "validated", tset |-> {}, deferLoading |-> FALSE,
                     store |-> FALSE, prevId |-> FALSE, apiRev |-> "none",
                     steps |-> steps, inHistDisc |-> inHistDisc, topPromoted |-> topProm,
                     dupTopTool |-> dupTop, callsDisc |-> wantCall]
          /\ sawCrossModelPass' = (sawCrossModelPass \/ cmPass)
  /\ UNCHANGED <<mode, backend, model, sse, heliumSawXhigh>>

StutterDone ==
  /\ ((mode \in {"shape", "sse"} /\ turn = 1) \/ (mode = "replay" /\ turn = MaxTurns))
  /\ UNCHANGED vars

Next == ShapeCheck \/ SseCheck \/ GcTurn \/ Switch \/ ReplayTurn \/ StutterDone
Spec == Init /\ [][Next]_vars

\* ======================= INVARIANTS (Wave 3 done-when) ======================

\* I1: Stateless mode strictly enforced (store: false, no previous_interaction_id)
StatelessOnly ==
  req.sent => (~req.store /\ ~req.prevId)

\* I2: Never send deprecated legacy Api-Revision: 2026-05-07 (R10 verified 400)
NoLegacyRevision ==
  req.sent => req.apiRev # "2026-05-07"

\* I3: Never send unaliased deprecated gemini-4-argon (R01 verified 404)
NoDeprecatedArgon ==
  req.sent => req.model \in LiveModels

\* I4: Thinking level inside target model vocabulary; helium preserves xhigh
ThinkingLevelInBounds ==
  req.sent =>
    /\ req.thinkingLvl \in ModelLevels(req.model)
    /\ (req.model = "helium" /\ req.reqLvl = "xhigh") => req.thinkingLvl = "xhigh"

\* I5: stream_function_call_arguments: true legality (function-calling.md:4944-4948; V13 400)
StreamArgsLegality ==
  req.sent =>
    (req.streamArgs => (req.stream /\ req.choice # "none" /\ ~HasNonFunction(req.tset) /\ ~req.hasFileRef))

\* I6: Built-in + custom function tools require tool_choice != "auto" ("validated")
CombinedToolsValidated ==
  req.sent => (("builtin" \in req.tset /\ "fn" \in req.tset) => req.choice # "auto")

\* I7: Client tool_search never sets defer_loading: true or coexists with server tool_search
ToolSearchDeclLegal ==
  req.sent =>
    /\ ~("ts_client" \in req.tset /\ req.deferLoading)
    /\ ~("ts_client" \in req.tset /\ "ts_server" \in req.tset)

\* I8: SSE step reassembly preserves initial step.start payload & signature
SseStepStartPreserved ==
  sse.seen => (sse.foldedStart /\ sse.foldedSig)

\* I9: Client function_call action detection scans steps, not interaction.status alone
ActionDetectedFromSteps ==
  sse.seen => (sse.emitsFc => sse.detectedAction)

\* I10: When GC_SIG_COMPAT = FALSE, no GenerateContent-minted thought signature rides on Interactions
NoForeignBackendSig ==
  (req.sent /\ ~GC_SIG_COMPAT) =>
    \A i \in 1..Len(req.steps) :
      req.steps[i].kind = "thought" => req.steps[i].srcBackend = "I"

\* I11: No emitted thought step carries an empty signature string
NoEmptySignature ==
  req.sent =>
    \A i \in 1..Len(req.steps) :
      req.steps[i].kind = "thought" => req.steps[i].sig # "empty"

\* I12: Server-tool replay conforms to parameterized regime SERVER_TOOL_REPLAY
\*      (V11: signature lives on preceding Step::Thought; per-step sig optional)
ServerToolReplayConforms ==
  req.sent =>
    \A i \in 1..Len(req.steps) :
      req.steps[i].kind = "srv_tool" =>
        /\ req.steps[i].srcBackend = "I"
        /\ req.steps[i].owner = req.model
        /\ (SERVER_TOOL_REPLAY = "verbatim_with_sig" => req.steps[i].thoughtSig = "valid")
        /\ (SERVER_TOOL_REPLAY = "strip_sig" => req.steps[i].thoughtSig = "none")
        /\ SERVER_TOOL_REPLAY # "omit_steps"

\* I13: Turn-3 stateless replay: every call to a discovered tool is backed per TURN3_PROMOTE
Turn3DiscoveredToolBacked ==
  (req.sent /\ req.callsDisc) =>
    CASE TURN3_PROMOTE = "history_only"      -> req.inHistDisc
      [] TURN3_PROMOTE = "promote_top_level" -> (1 \in req.topPromoted)

\* I14: Promoting discovered tools never duplicates an existing top-level tool declaration
NoDuplicateToolDecl ==
  req.sent => ~req.dupTopTool

\* I15 (Wave 1b V03/V07): Every replayed function_call step must be immediately
\*     preceded by a Step::Thought with a non-empty valid/sentinel signature
\*     (V07 proved omitting Step::Thought before function_call fails HTTP 400).
NoUnsignedFunctionCall ==
  req.sent =>
    \A i \in 1..Len(req.steps) :
      req.steps[i].kind = "fc" =>
        (i > 1 /\ req.steps[i - 1].kind = "thought" /\ req.steps[i - 1].sig \in {"valid", "sentinel"})

\* I16 (Wave 1b V01): SSE parser accumulates arguments_delta unconditionally on
\*     streamed function_call (even when stream_function_call_arguments is false)
\*     and cleanly terminates on non-JSON event: done / data: [DONE].
SseUnconditionalArgsDeltaAndDone ==
  sse.seen => (sse.foldedFcArgs /\ sse.handledDone)

\* I17 (Wave 1b V05): When STRIP_SUMMARY = TRUE, emitted thought steps omit
\*     human-readable summary while preserving signature.
ThoughtSummaryPolicyConforms ==
  (req.sent /\ STRIP_SUMMARY) =>
    \A i \in 1..Len(req.steps) :
      req.steps[i].kind = "thought" => ~req.steps[i].hasSummary

AllSafe ==
  /\ StatelessOnly
  /\ NoLegacyRevision
  /\ NoDeprecatedArgon
  /\ ThinkingLevelInBounds
  /\ StreamArgsLegality
  /\ CombinedToolsValidated
  /\ ToolSearchDeclLegal
  /\ SseStepStartPreserved
  /\ ActionDetectedFromSteps
  /\ NoForeignBackendSig
  /\ NoEmptySignature
  /\ ServerToolReplayConforms
  /\ Turn3DiscoveredToolBacked
  /\ NoDuplicateToolDecl
  /\ NoUnsignedFunctionCall
  /\ SseUnconditionalArgsDeltaAndDone
  /\ ThoughtSummaryPolicyConforms

\* ======================= WITNESSES (expected V on MUT="none") ================
W_ReachHeliumXhigh == ~heliumSawXhigh
W_ReachGcToInteractions == ~(req.sent /\ req.kind = "replay" /\ \E i \in 1..Len(hist) : hist[i].srcBackend = "GC")
W_ReachTurn3DiscCall == ~(req.sent /\ req.callsDisc)
W_ReachFcStatusMismatch == ~(sse.seen /\ sse.emitsFc /\ ~sse.statusRequiresAction /\ sse.detectedAction)
W_ReachUncondArgsDelta == ~(sse.seen /\ sse.emitsFc /\ sse.fcArgsInDelta /\ ~sse.streamArgsRequested /\ sse.foldedFcArgs)
W_ReachCrossModelPassthrough == ~sawCrossModelPass
===============================================================================
