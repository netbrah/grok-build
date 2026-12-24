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
           C, [C EXCEPT !.provider_id = "proxy"], [C EXCEPT !.wire = "Chat"],
           [C EXCEPT !.endpoint_origin = "alternate"], [C EXCEPT !.wire_model_id = "other"],
           [C EXCEPT !.account_scope = "other"], [C EXCEPT !.enc_affinity_pin = "key2"],
           [C EXCEPT !.responses_framing = "lite"], [C EXCEPT !.thinking_enabled = FALSE],
           [C EXCEPT !.replay_affecting_betas = {"beta"}]}

\* Ordered, immutable canonical blocks. A hash names one sidecar, never
\* the whole turn. Position 3 is a tool pair in the prefix of a2 only.
Block(text, hash, affinity) ==
    [text |-> text, block_hash |-> hash, binding |-> affinity, prefixBinding |-> 1]
Plain(text) == Block(text, "", A)
History == <<Plain("user"), Block("reason 1", "a1", A), Plain("tool pair"),
             Block("reason 2", "a2", A), Plain("api refusal"),
             Plain("synthetic error with refusal"), Block("reason 3", "g", G),
             Plain("SKIP_THOUGHT_SIGNATURE_VALIDATOR"), Block("reason 4", "enc", C)>>
Suffix == Plain("new user")
AHashes == {"a1", "a2"}
RejectedSignature(h, t) == [block_hash |-> h, target_affinity |-> t]

VARIABLES target, rewrites, phase, pending, committed, http, login, wire
Mask == IF phase = "retry" THEN committed \cup {pending} ELSE committed
EarlierChange(b, i, edits) ==
    \E j \in DOMAIN edits : j < i /\ edits[j] > b.prefixBinding
SameDeployment(t) ==
    [t EXCEPT !.wire_model_id = A.wire_model_id] = A
gc_sig_compat(source, t) ==
    /\ source.wire_model_id = t.wire_model_id
    /\ source.endpoint_origin = t.endpoint_origin \/ Mutant = "M_BR_IgnoreGeminiEndpoint"
    /\ source.provider_id = t.provider_id /\ source.wire = t.wire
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
    /\ target = G /\ rewrites = <<1, 0, 0, 0, 0>>
    /\ phase = "start" /\ pending = RejectedSignature("", target)
    /\ committed = {} /\ http = 0 /\ login = FALSE
    /\ wire = <<>>

Switch ==
    /\ phase # "retry" /\ target' \in Routes
    /\ phase' = IF phase = "start" THEN "ready" ELSE phase
    /\ wire' = Project(History, target', rewrites, committed)
    /\ UNCHANGED <<rewrites, pending, committed, http, login>>

\* A prefix rewrite can precede both signatures, just a2, or neither.
Rewrite ==
    /\ phase \in {"ready", "finished"}
    /\ \E j \in {1, 3, 5} :
         /\ rewrites[j] < 2
         /\ rewrites' = [rewrites EXCEPT ![j] = 2]
    /\ wire' = Project(History, target, rewrites', committed)
    /\ UNCHANGED <<target, phase, pending, committed, http, login>>

\* HTTP 400 bad signature or 401 encrypted_content. The single retry is
\* projected in memory. A 401 on the retry can then request a fresh login.
Reject ==
    /\ phase = "ready"
    /\ \E h \in Visible :
         /\ pending' = RejectedSignature(h, target)
         /\ http' = IF h = "enc" THEN 401 ELSE 400
    /\ phase' = "retry"
    /\ wire' = Project(History, target, rewrites, {pending'})
    /\ login' = (http' = 401 /\ Mutant = "M_BR_LoginBeforeStrip")
    /\ UNCHANGED <<target, rewrites, committed>>

Retry ==
    /\ phase = "retry" /\ phase' = "finished"
    /\ http' \in {200, 400, 401, 503}
    /\ committed' = IF http' = 200 \/ Mutant = "M_SC_PersistOverlayOnFailedRetry"
                    THEN {pending} ELSE committed
    /\ wire' = Project(History, target, rewrites, committed')
    /\ login' = (http' = 401)
    /\ UNCHANGED <<target, rewrites, pending>>
Next == Switch \/ Rewrite \/ Reject \/ Retry

NoRefusalPoisoningReplayed == phase # "start" =>
    /\ Texts \cap {"api refusal", "synthetic error with refusal"} = {}
    /\ "error" \in Texts
AnthropicPrefixBindingInvalidatedOnPriorRewrite ==
    /\ rewrites[1] > 1 => "a1" \notin Visible
    /\ rewrites[1] > 1 \/ rewrites[3] > 1 => "a2" \notin Visible
CrossDeploymentAnthropicSigStripped ==
    target.endpoint_origin # A.endpoint_origin \/ target.provider_id # A.provider_id \/
    target.account_scope # A.account_scope => Visible \cap AHashes = {}
SameDeploymentAnthropicSigPreserved ==
    SameDeployment(target) =>
        \A i \in {2, 4} :
            LET b == History[i]
            IN ~EarlierChange(b, i, rewrites) /\ RejectedSignature(b.block_hash, target) \notin Mask
               => b.block_hash \in Visible
GeminiSignatureCompatible == phase # "start" =>
    /\ "g" \in Visible => target = G
    /\ "SKIP_THOUGHT_SIGNATURE_VALIDATOR" \in Texts
NativeBlobRequiresReplayAffinity ==
    /\ "enc" \in Visible => target = C
    /\ target = C /\ RejectedSignature("enc", C) \notin Mask => "enc" \in Visible
SurgicalSigSuppressKeepsOtherTurns == phase # "start" =>
    LET accepted == Native(Project(History, target, rewrites, {}))
        rejected == {r.block_hash : r \in {s \in Mask : s.target_affinity = target}}
    IN /\ Visible = accepted \ rejected
       /\ {"user", "tool pair", "reason 1", "reason 2", "reason 3", "reason 4"} \subseteq Texts
NoOverlayOnFailedRetry ==
    IF phase = "finished" /\ http = 200 THEN committed = {pending} ELSE committed = {}
StripEncryptedContentBeforeLogin ==
    /\ login => phase = "finished" /\ http = 401
    /\ phase = "retry" /\ http = 401 => "enc" \notin Visible
ProjectionPrefixStable == phase # "start" =>
    LET longer == Project(Append(History, Suffix), target, rewrites, Mask)
    IN wire = SubSeq(longer, 1, Len(longer) - 1)
=============================================================================
