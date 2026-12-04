---- MODULE DeclPair ----
\* FOR-8 L: grok-build #36 @4cadb13c, validate_declarations first-turn exemption
\* (ST/conversation/native_search_history.rs:4791@4cadb13c, `if !self.core.loaded.definitions.is_empty()`).
\* One Selected plan with one typed (paired) declaration plus a chosen set of unpaired extras:
\*   deferred    = deferred MCP declaration the filler could not pair (defer_loading: true on the wire)
\*   placeholder = DeferredToolPlaceholder whose schema is the live one (filler pairs it only for the empty schema, :5643)
\*   plain       = immediate declaration with a schema and no typed entry (test A S3F_UNTYPED_LATE; test B alpha__lookup with identities cleared)
\* auth: OwningPrimary (checked_bound :5534-5556, the only production Selected plan, shell turn.rs:5368)
\*       or SendOnly (test fixture only, :7131; no production producer of a Selected SendOnly plan).
\* validate_declarations is a check, not a transform: Ok sends the carrier bytes unchanged, Err sends nothing.
EXTENDS Naturals, FiniteSets
CONSTANTS SHAPE   \* "current" | "narrowed" | "disc"
Extras == {"deferred", "placeholder", "plain"}
VARIABLES phase, auth, loaded, extra, res, called, recorded, res2
vars == <<phase, auth, loaded, extra, res, called, recorded, res2>>

\* is an unpaired extra of class c exempt from pairing?
Exempt(c, a, l) ==
  CASE SHAPE = "current"  -> ~l
    [] SHAPE = "narrowed" -> ~l /\ c \in {"deferred", "placeholder"}
    [] SHAPE = "disc"     -> ~l /\ (a = "sendonly" \/ c \in {"deferred", "placeholder"})
Validate(a, l, ex) == IF \A c \in ex : Exempt(c, a, l) THEN "ok" ELSE "err"

Init == /\ phase = "build" /\ auth \in {"owning", "sendonly"} /\ loaded \in BOOLEAN
        /\ extra \in SUBSET Extras /\ res = "none" /\ called = {} /\ recorded = FALSE /\ res2 = "none"

Check == phase = "build" /\ phase' = "checked" /\ res' = Validate(auth, loaded, extra)
         /\ UNCHANGED <<auth, loaded, extra, called, recorded, res2>>
\* Ok: carrier goes on the wire; the model may call any immediately callable extra
\* (deferred is not callable until a tool_reference loads it on a later turn).
Send == phase = "checked" /\ res = "ok" /\ phase' = "sent"
        /\ called' \in SUBSET (extra \cap {"plain", "placeholder"})
        /\ UNCHANGED <<auth, loaded, extra, res, recorded, res2>>
\* OwningPrimary commits the projection; identities exist only for paired declarations.
Commit == phase = "sent" /\ auth = "owning" /\ phase' = "committed" /\ recorded' = TRUE
          /\ UNCHANGED <<auth, loaded, extra, res, called, res2>>
\* Next turn after a committed call to an unidentified plain declaration: a definition is now
\* loaded, so every schema declaration must pair; the plain one still cannot.
Turn2 == phase = "committed" /\ "plain" \in called /\ phase' = "turn2"
         /\ res2' = Validate(auth, TRUE, {"plain"})
         /\ UNCHANGED <<auth, loaded, extra, res, called, recorded>>
Next == Check \/ Send \/ Commit \/ Turn2
Spec == Init /\ [][Next]_vars

TypeOK == phase \in {"build", "checked", "sent", "committed", "turn2"} /\ res \in {"none", "ok", "err"}
          /\ res2 \in {"none", "ok", "err"} /\ called \subseteq Extras

\* safety
NoUnservableToolOnWire == ~(phase \in {"sent", "committed", "turn2"} /\ auth = "owning" /\ "plain" \in extra)
NoUnrecordedCall       == ~(recorded /\ "plain" \in called)
NoPostCallRefusal      == res2 # "err"
NoSpuriousRefusal      == (phase # "build" /\ ~loaded /\ "plain" \notin extra) => res # "err"
LoadedStrict           == (phase # "build" /\ loaded /\ extra # {}) => res = "err"
\* the two tests and the case 55933c0d protects, as invariants
TestA       == (phase # "build" /\ auth = "owning" /\ ~loaded /\ extra = {"plain"}) => res = "err"
TestB       == (phase # "build" /\ auth = "sendonly" /\ ~loaded /\ extra = {"plain"}) => res = "ok"
Protected   == (phase # "build" /\ auth = "owning" /\ ~loaded /\ extra # {} /\ "plain" \notin extra) => res = "ok"
\* witness: an unpaired plain declaration reaches the wire under SendOnly and is called
W_SendOnlyPlainCall == ~(auth = "sendonly" /\ "plain" \in called)
====
