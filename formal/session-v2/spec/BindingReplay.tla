---------------------------- MODULE BindingReplay ----------------------------
EXTENDS Naturals, Sequences
CONSTANT Mutant

ReplayAffinity(provider, protocol, origin, model) ==
    [provider_id |-> provider, wire |-> protocol, endpoint_origin |-> origin,
     wire_model_id |-> model, account_scope |-> "team", enc_affinity_pin |-> "key1",
     responses_framing |-> "standard", thinking_enabled |-> TRUE,
     replay_affecting_betas |-> {}]
A == ReplayAffinity("Anthropic", "Messages", "direct", "Sonnet")
G == ReplayAffinity("Google", "GenerateContent", "public", "Pro")
C == ReplayAffinity("OpenAI", "Responses", "public", "Codex")

\* Vary every component in isolation. Only signed thinking on the same
\* Anthropic deployment may survive a change of model.
Routes == {A, [A EXCEPT !.endpoint_origin = "Bedrock"],
           [A EXCEPT !.account_scope = "other"], [A EXCEPT !.wire_model_id = "Opus"],
           [A EXCEPT !.thinking_enabled = FALSE], G,
           [G EXCEPT !.endpoint_origin = "Vertex"], [G EXCEPT !.wire_model_id = "Flash"],
           [G EXCEPT !.account_scope = "other"], [G EXCEPT !.enc_affinity_pin = "key2"],
           C, [C EXCEPT !.provider_id = "proxy"], [C EXCEPT !.wire = "Chat"],
           [C EXCEPT !.endpoint_origin = "alternate"], [C EXCEPT !.wire_model_id = "other"],
           [C EXCEPT !.account_scope = "other"], [C EXCEPT !.enc_affinity_pin = "key2"],
           [C EXCEPT !.responses_framing = "lite"], [C EXCEPT !.thinking_enabled = FALSE],
           [C EXCEPT !.replay_affecting_betas = {"beta"}]}

\* Ordered, immutable canonical blocks. A hash names one sidecar, never
\* the whole turn. The tool pair at position 3 precedes a2 and a3.
Block(text, hash, affinity) ==
    [text |-> text, block_hash |-> hash, binding |-> affinity, prefixBinding |-> 1]
Plain(text) == Block(text, "", A)
History == <<Plain("user"), Block("reason 1", "a1", A), Plain("tool pair"),
             Block("reason 2", "a2", A), Block("reason 5", "a3", A), Plain("api refusal"),
             Plain("synthetic error with refusal"), Block("reason 3", "g", G),
             Plain("SKIP_THOUGHT_SIGNATURE_VALIDATOR"), Block("reason 4", "enc", C)>>
Suffix == Plain("new user")
AHashes == {"a1", "a2", "a3"}
RejectedSignature(h, t) == [block_hash |-> h, target_affinity |-> t]

MaxAttempts == 3
VARIABLES target, rewrites, phase, pending, committed, http, login, wire,
          attempt, head, terminal, accepted
Mask == IF phase \in {"retry", "stream"} THEN committed \cup {pending} ELSE committed
EarlierChange(b, i, edits) ==
    \E j \in DOMAIN edits : j < i /\ edits[j] > b.prefixBinding
SameDeployment(t) ==
    [t EXCEPT !.wire_model_id = A.wire_model_id] = A
gc_sig_compat(source, t) ==
    CASE Mutant = "M_BR_IgnoreGeminiEndpoint" ->
             [t EXCEPT !.endpoint_origin = source.endpoint_origin] = source
      [] Mutant = "M_BR_IgnoreGeminiAccount" ->
             [t EXCEPT !.account_scope = source.account_scope] = source
      [] Mutant = "M_BR_IgnoreGeminiPin" ->
             [t EXCEPT !.enc_affinity_pin = source.enc_affinity_pin] = source
      [] OTHER -> source = t
Compatible(b, i, t, edits) ==
    CASE b.block_hash = "" -> FALSE
      [] b.binding = A ->
          /\ IF Mutant = "M_BR_StripSiblingModel" THEN t = A
             ELSE SameDeployment(t) \/ (Mutant = "M_BR_TrustForeignDeployment" /\ t.wire = A.wire)
          /\ ~EarlierChange(b, i, edits) \/ Mutant = "M_BR_IgnorePrefixRewrite"
      [] b.binding = G -> gc_sig_compat(G, t)
      [] OTHER -> b.binding = t \/
                  (Mutant = "M_BR_IgnoreAffinityPin" /\ [t EXCEPT !.enc_affinity_pin = "key1"] = C)

Suppressed(h, t, mask) ==
    RejectedSignature(h, t) \in mask \/
    (Mutant = "M_BR_StripAllSignatures" /\ mask # {})

Project(entries, t, edits, mask) ==
    LET item(i) ==
            LET b == entries[i]
                strip == Suppressed(b.block_hash, t, mask) \/
                         (Mutant = "M_BR_SuffixRewritesPrefix" /\ Len(entries) > Len(History))
            IN [text |-> IF b.text = "synthetic error with refusal" /\
                             Mutant # "M_BR_RetainRefusalProse" THEN "error" ELSE b.text,
                native |-> IF Compatible(b, i, t, edits) /\ ~strip
                           THEN b.block_hash ELSE ""]
        items == [i \in DOMAIN entries |-> item(i)]
    IN SelectSeq(items, LAMBDA b : b.text # "api refusal" \/ Mutant = "M_BR_ReplayRefusal")

Native(s) == {s[i].native : i \in DOMAIN s} \ {""}
Visible == Native(wire)
Texts == {wire[i].text : i \in DOMAIN wire}

Init ==
    \* A signature minted at watermark 1 already covers the first rewrite.
    /\ target = G /\ rewrites = <<1, 0, 0, 0, 0, 0>>
    /\ phase = "start" /\ pending = RejectedSignature("", target)
    /\ committed = {} /\ http = 0 /\ login = FALSE
    /\ attempt = 0 /\ head = 0 /\ terminal = "none" /\ accepted = {}
    /\ wire = <<>>

Switch ==
    /\ phase \in {"start", "ready"} /\ target' \in Routes
    /\ phase' = "ready"
    /\ wire' = Project(History, target', rewrites, committed)
    /\ UNCHANGED <<rewrites, pending, committed, http, login, attempt, head, terminal, accepted>>

\* A prefix rewrite can precede all signatures, a2 and a3, or none.
Rewrite ==
    /\ phase = "ready"
    /\ \E j \in {1, 3, 6} :
         /\ rewrites[j] < 2
         /\ rewrites' = [rewrites EXCEPT ![j] = 2]
    /\ wire' = Project(History, target, rewrites', committed)
    /\ UNCHANGED <<target, phase, pending, committed, http, login, attempt, head, terminal, accepted>>

\* The two symbolic heads share this history. Capture the retry's identity
\* and suppress only the rejected sidecar in addition to prior commitments.
Reject ==
    /\ phase = "ready" /\ attempt < MaxAttempts
    /\ attempt' = attempt + 1 /\ head' \in {1, 2}
    /\ \E h \in Visible :
         /\ pending' = RejectedSignature(h, target)
         /\ http' = IF h = "enc" THEN 401 ELSE 400
    /\ phase' = "retry"
    /\ wire' = Project(History, target, rewrites, committed \cup {pending'})
    /\ login' = (http' = 401 /\ Mutant = "M_BR_LoginBeforeStrip")
    /\ UNCHANGED <<target, rewrites, committed, terminal, accepted>>

\* A 401 on the stripped retry can request a fresh login. HTTP 200
\* opens a stream and leaves the suppression request-local.
RetryHeaders ==
    /\ phase = "retry"
    /\ http' \in {200, 400, 401, 503}
    /\ phase' = IF http' = 200 THEN "stream" ELSE "finished"
    /\ committed' = IF (http' = 200 /\ Mutant = "M_BR_CommitOnHeaders") \/
                        (http' # 200 /\ Mutant = "M_SC_PersistOverlayOnFailedRetry")
                    THEN committed \cup {pending} ELSE committed
    /\ wire' = IF http' = 200 THEN wire ELSE Project(History, target, rewrites, committed')
    /\ login' = (http' = 401)
    /\ UNCHANGED <<target, rewrites, pending, attempt, head, terminal, accepted>>

Event(outcome) ==
    [outcome |-> outcome, attempt |-> attempt, head |-> head, binding |-> target]
Success == Event("response.completed")
Terminals ==
    {Success, Event("response.failed"), Event("eof"), Event("cancelled"),
     [Success EXCEPT !.attempt = @ - 1], [Success EXCEPT !.head = 3 - @],
     [Success EXCEPT !.binding.account_scope = "other"],
     [Success EXCEPT !.binding.enc_affinity_pin = "key2"]}
CanCommit(e) ==
    /\ e.attempt = attempt \/ Mutant = "M_BR_IgnoreAttempt"
    /\ e.head = head \/ Mutant = "M_BR_IgnoreHead"
    /\ e.binding = pending.target_affinity \/ Mutant = "M_BR_IgnoreBinding"
    /\ \/ e.outcome = "response.completed"
       \/ (Mutant = "M_BR_CommitOnFailedStream" /\ e.outcome = "response.failed")
       \/ (Mutant = "M_BR_CommitOnEOF" /\ e.outcome = "eof")
       \/ (Mutant = "M_BR_CommitOnCancel" /\ e.outcome = "cancelled")

FinishStream ==
    /\ phase = "stream" /\ phase' = "finished"
    /\ terminal' \in Terminals
    /\ committed' = IF ~CanCommit(terminal') THEN committed
                    ELSE IF Mutant = "M_BR_ReplaceSuppressions" THEN {pending}
                    ELSE committed \cup {pending}
    \* The oracle matches the whole terminal independently of CanCommit.
    /\ accepted' = IF terminal' = Success THEN accepted \cup {pending} ELSE accepted
    /\ wire' = Project(History, target, rewrites, committed')
    /\ UNCHANGED <<target, rewrites, pending, http, login, attempt, head>>

Resume ==
    /\ phase = "finished" /\ phase' = "ready"
    /\ pending' = RejectedSignature("", G)
    /\ head' = 0 /\ terminal' = "none" /\ http' = 0 /\ login' = FALSE
    /\ UNCHANGED <<target, rewrites, wire, attempt, committed, accepted>>

Next == Switch \/ Rewrite \/ Reject \/ RetryHeaders \/ FinishStream \/ Resume

NoRefusalPoisoningReplayed == phase # "start" =>
    /\ Texts \cap {"api refusal", "synthetic error with refusal"} = {}
    /\ "error" \in Texts
AnthropicPrefixBindingInvalidatedOnPriorRewrite ==
    /\ rewrites[1] > 1 => "a1" \notin Visible
    /\ rewrites[1] > 1 \/ rewrites[3] > 1 => Visible \cap {"a2", "a3"} = {}
CrossDeploymentAnthropicSigStripped ==
    target.endpoint_origin # A.endpoint_origin \/ target.provider_id # A.provider_id \/
    target.account_scope # A.account_scope => Visible \cap AHashes = {}
SameDeploymentAnthropicSigPreserved ==
    SameDeployment(target) =>
        \A i \in {2, 4, 5} :
            LET b == History[i]
            IN ~EarlierChange(b, i, rewrites) /\ RejectedSignature(b.block_hash, target) \notin Mask
               => b.block_hash \in Visible
GeminiSignatureCompatible == phase # "start" =>
    /\ ("g" \in Visible) = (target = G /\ RejectedSignature("g", G) \notin Mask)
    /\ "SKIP_THOUGHT_SIGNATURE_VALIDATOR" \in Texts
NativeBlobRequiresReplayAffinity ==
    /\ "enc" \in Visible => target = C
    /\ target = C /\ RejectedSignature("enc", C) \notin Mask => "enc" \in Visible
SurgicalSigSuppressKeepsOtherTurns == phase # "start" =>
    LET eligible == Native(Project(History, target, rewrites, {}))
        rejected == {r.block_hash : r \in {s \in Mask : s.target_affinity = target}}
    IN /\ Visible = eligible \ rejected
       /\ {"user", "tool pair", "reason 1", "reason 2", "reason 3", "reason 4",
           "reason 5"} \subseteq Texts
NoOverlayOnFailedRetry == committed \subseteq accepted
AcceptedSuppressionsRetained == accepted \subseteq committed
StripEncryptedContentBeforeLogin ==
    /\ login => phase = "finished" /\ http = 401
    /\ phase = "retry" /\ http = 401 => "enc" \notin Visible
ProjectionPrefixStable == phase # "start" =>
    LET longer == Project(Append(History, Suffix), target, rewrites, Mask)
    IN wire = SubSeq(longer, 1, Len(longer) - 1)
=============================================================================
