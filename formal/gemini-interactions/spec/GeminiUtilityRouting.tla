------------------------- MODULE GeminiUtilityRouting -------------------------
(* Model-first TLA+ spec for utility side-call routing in grok-build:         *)
(*   1. web_search migration (WebSearchClient / web_search/gemini.rs ->       *)
(*      /v1beta/interactions with api_backend & auth_scheme propagation)      *)
(*   2. web_fetch wiring (url_context on /v1beta/interactions alongside       *)
(*      mandatory local reqwest+htmd fallback + pre-call SSRF /               *)
(*      allowed_domains / proxy / localhost gates + WebFetchParams            *)
(*      credential isolation + 401 ToolConsumer::WebFetch attribution).       *)
(*                                                                            *)
(* Spec covers:                                                               *)
(*   - web_search routing across Gemini Interactions, GenerateContent & legacy*)
(*   - web_fetch url_context gating, fallback, and 401 attribution            *)
EXTENDS Naturals

CONSTANTS MUT

Mutants == {
  "none",
  "ws_non_gemini_to_interactions",
  "ws_force_bearer_on_xgoog",
  "ws_hidden_default_responses",
  "ws_gc_forced_to_interactions",
  "ws_ungrounded_false_green",
  "wf_cred_in_params",
  "wf_ssrf_forwarded_to_google",
  "wf_localhost_to_google",
  "wf_proxy_bypassed_to_google",
  "wf_disallowed_domain_fetched",
  "wf_no_fallback_on_paywall_binary",
  "wf_swallow_401_no_attr"
}
ASSUME MUT \in Mutants

\* Variables capturing one complete utility call (web_search or web_fetch)
VARIABLES
  op,            \* "none" | "web_search" | "web_fetch"
  \* web_search state
  wsModelClass,  \* "gemini" | "non_gemini"
  wsCfgBackend,  \* "auto" | "interactions" | "generate_content" | "responses"
  wsAuthScheme,  \* "x_goog" | "bearer"
  wsWire,        \* "none" | "legacy_responses" | "interactions" | "generate_content"
  wsAuthHeader,  \* "none" | "x_goog" | "bearer"
  wsGrounded1,   \* BOOLEAN (attempt 1 grounded)
  wsGrounded2,   \* BOOLEAN (attempt 2 grounded)
  wsOutcome,     \* "none" | "results" | "no_results" | "auth_401"
  wsAttr,        \* "none" | "WebSearch"
  \* web_fetch state
  wfHasRemote,   \* BOOLEAN (Gemini remote_route configured with creds)
  wfRemoteBackend, \* "interactions" | "generate_content"
  wfDomainAllowed, \* BOOLEAN (permission-layer allowed_domains gate)
  wfUrlClass,    \* "public" | "localhost" | "private_ssrf"
  wfAllowLocal,  \* BOOLEAN (params.allow_local)
  wfHasProxy,    \* BOOLEAN (params.proxy_endpoint.is_some())
  wfRemoteStatus,\* "ok" | "paywall_or_binary" | "err_401" | "not_called"
  wfParamsHasCred, \* BOOLEAN (credential leaked into persisted WebFetchParams)
  wfSentToGoogle,\* BOOLEAN
  wfSentLocal,   \* BOOLEAN
  wfOutcome,     \* "none" | "content" | "denied" | "ssrf_err" | "auth_401" | "remote_err"
  wfAttr         \* "none" | "WebFetch"

vars == <<op, wsModelClass, wsCfgBackend, wsAuthScheme, wsWire, wsAuthHeader,
          wsGrounded1, wsGrounded2, wsOutcome, wsAttr,
          wfHasRemote, wfRemoteBackend, wfDomainAllowed, wfUrlClass,
          wfAllowLocal, wfHasProxy, wfRemoteStatus, wfParamsHasCred,
          wfSentToGoogle, wfSentLocal, wfOutcome, wfAttr>>

Init ==
  /\ op = "none"
  /\ wsModelClass = "gemini"
  /\ wsCfgBackend = "auto"
  /\ wsAuthScheme = "x_goog"
  /\ wsWire = "none"
  /\ wsAuthHeader = "none"
  /\ wsGrounded1 = FALSE
  /\ wsGrounded2 = FALSE
  /\ wsOutcome = "none"
  /\ wsAttr = "none"
  /\ wfHasRemote = FALSE
  /\ wfRemoteBackend = "interactions"
  /\ wfDomainAllowed = FALSE
  /\ wfUrlClass = "public"
  /\ wfAllowLocal = FALSE
  /\ wfHasProxy = FALSE
  /\ wfRemoteStatus = "not_called"
  /\ wfParamsHasCred = FALSE
  /\ wfSentToGoogle = FALSE
  /\ wfSentLocal = FALSE
  /\ wfOutcome = "none"
  /\ wfAttr = "none"

\* ---- Pure decision functions (Wave 3 kernels) -------------------------------
ResolveWsWire(mclass, cfgB) ==
  IF mclass = "non_gemini" THEN
    IF MUT = "ws_non_gemini_to_interactions" THEN "interactions" ELSE "legacy_responses"
  ELSE IF MUT = "ws_hidden_default_responses" /\ cfgB = "auto" THEN "legacy_responses"
  ELSE IF cfgB = "generate_content" THEN
    IF MUT = "ws_gc_forced_to_interactions" THEN "interactions" ELSE "generate_content"
  ELSE "interactions"

ResolveAuthHeader(scheme) ==
  IF MUT = "ws_force_bearer_on_xgoog" /\ scheme = "x_goog" THEN "bearer"
  ELSE scheme

WebSearchCall ==
  /\ op = "none"
  /\ \E mclass \in {"gemini", "non_gemini"},
        cfgB \in {"auto", "interactions", "generate_content"},
        scheme \in {"x_goog", "bearer"},
        g1, g2, is401 \in BOOLEAN :
       LET w   == ResolveWsWire(mclass, cfgB)
           hdr == ResolveAuthHeader(scheme)
           out == IF is401 THEN "auth_401"
                  ELSE IF g1 \/ g2 THEN "results"
                  ELSE IF MUT = "ws_ungrounded_false_green" THEN "results"
                  ELSE "no_results"
           att == IF is401 THEN "WebSearch" ELSE "none"
       IN /\ op' = "web_search"
          /\ wsModelClass' = mclass
          /\ wsCfgBackend' = cfgB
          /\ wsAuthScheme' = scheme
          /\ wsWire' = w
          /\ wsAuthHeader' = hdr
          /\ wsGrounded1' = g1
          /\ wsGrounded2' = g2
          /\ wsOutcome' = out
          /\ wsAttr' = att
  /\ UNCHANGED <<wfHasRemote, wfRemoteBackend, wfDomainAllowed, wfUrlClass,
                 wfAllowLocal, wfHasProxy, wfRemoteStatus, wfParamsHasCred,
                 wfSentToGoogle, wfSentLocal, wfOutcome, wfAttr>>

WebFetchCall ==
  /\ op = "none"
  /\ \E hasRem \in BOOLEAN,
        remB \in {"interactions", "generate_content"},
        domOk \in BOOLEAN,
        uclass \in {"public", "localhost", "private_ssrf"},
        allowLoc \in BOOLEAN,
        hasProxy \in BOOLEAN,
        remStat \in {"ok", "paywall_or_binary", "err_401"} :
       LET credLeak == (hasRem /\ MUT = "wf_cred_in_params")
           \* Gate 1: permission-layer allowed_domains
           passDom == domOk \/ (MUT = "wf_disallowed_domain_fetched")
           \* Gate 2: SSRF check before any remote/local egress
           ssrfBlocked ==
             /\ (uclass = "private_ssrf" \/ (uclass = "localhost" /\ ~allowLoc))
             /\ ~(MUT = "wf_ssrf_forwarded_to_google" /\ uclass = "private_ssrf" /\ hasRem)
           \* Mandatory local bypass conditions
           mustBypassGoogle ==
             \/ ~hasRem
             \/ (uclass = "localhost" /\ allowLoc /\ MUT # "wf_localhost_to_google")
             \/ (hasProxy /\ MUT # "wf_proxy_bypassed_to_google")
           useGoogle == passDom /\ ~ssrfBlocked /\ hasRem /\ ~mustBypassGoogle
           \* Fallback to local reqwest+htmd on paywall/binary/unsupported (NOT 401/SSRF/denied)
           fallbackLocal ==
             useGoogle /\ remStat = "paywall_or_binary" /\ MUT # "wf_no_fallback_on_paywall_binary"
           useLocal ==
             passDom /\ ~ssrfBlocked /\ ((~useGoogle) \/ fallbackLocal)
           out ==
             IF ~passDom THEN "denied"
             ELSE IF ssrfBlocked THEN "ssrf_err"
             ELSE IF useGoogle /\ remStat = "err_401" THEN "auth_401"
             ELSE IF useGoogle /\ remStat = "paywall_or_binary" /\ ~fallbackLocal THEN "remote_err"
             ELSE "content"
           att ==
             IF useGoogle /\ remStat = "err_401" /\ MUT # "wf_swallow_401_no_attr"
               THEN "WebFetch"
               ELSE "none"
       IN /\ op' = "web_fetch"
          /\ wfHasRemote' = hasRem
          /\ wfRemoteBackend' = remB
          /\ wfDomainAllowed' = domOk
          /\ wfUrlClass' = uclass
          /\ wfAllowLocal' = allowLoc
          /\ wfHasProxy' = hasProxy
          /\ wfRemoteStatus' = IF useGoogle THEN remStat ELSE "not_called"
          /\ wfParamsHasCred' = credLeak
          /\ wfSentToGoogle' = useGoogle
          /\ wfSentLocal' = useLocal
          /\ wfOutcome' = out
          /\ wfAttr' = att
  /\ UNCHANGED <<wsModelClass, wsCfgBackend, wsAuthScheme, wsWire, wsAuthHeader,
                 wsGrounded1, wsGrounded2, wsOutcome, wsAttr>>

StutterDone ==
  /\ op # "none"
  /\ UNCHANGED vars

Next == WebSearchCall \/ WebFetchCall \/ StutterDone
Spec == Init /\ [][Next]_vars

\* ======================= INVARIANTS ==========================================

\* U1: Non-Gemini web_search keeps legacy /responses wire byte-identical
NonGeminiKeepsLegacyResponses ==
  (op = "web_search" /\ wsModelClass = "non_gemini") => wsWire = "legacy_responses"

\* U2: Gemini web_search never falls into hidden-default legacy /responses
GeminiWireRoutingLegal ==
  (op = "web_search" /\ wsModelClass = "gemini") => wsWire \in {"interactions", "generate_content"}

\* U3: Explicit api_backend = generate_content is preserved for Gemini web_search
ExplicitGenerateContentPreserved ==
  (op = "web_search" /\ wsModelClass = "gemini" /\ wsCfgBackend = "generate_content") =>
    wsWire = "generate_content"

\* U4: auth_scheme is strictly honored (x_goog -> x-goog-api-key, never forced Bearer)
AuthSchemeHonored ==
  (op = "web_search") => wsAuthHeader = wsAuthScheme

\* U5: Ungrounded web_search after retry never returns false-green results
NoUngroundedFalseGreen ==
  (op = "web_search" /\ ~wsGrounded1 /\ ~wsGrounded2) => wsOutcome # "results"

\* U6: WebFetchParams (persisted ToolServerConfig) NEVER carries credentials
NoCredentialsInWebFetchParams ==
  (op = "web_fetch") => ~wfParamsHasCred

\* U7: Disallowed domains never reach Google url_context OR local reqwest
NoDisallowedDomainEgress ==
  (op = "web_fetch" /\ ~wfDomainAllowed) => (~wfSentToGoogle /\ ~wfSentLocal)

\* U8: Private/SSRF URLs are NEVER forwarded to Google url_context
NoSsrfToGoogle ==
  (op = "web_fetch" /\ wfUrlClass = "private_ssrf") => ~wfSentToGoogle

\* U9: Localhost URLs (even with allow_local=true) are NEVER sent to Google url_context
NoLocalhostToGoogle ==
  (op = "web_fetch" /\ wfUrlClass = "localhost") => ~wfSentToGoogle

\* U10: Configured egress proxy MUST bypass Google url_context and use local path
NoProxyBypass ==
  (op = "web_fetch" /\ wfHasProxy) => ~wfSentToGoogle

\* U11: url_context paywall/binary/unsupported falls back cleanly to local reqwest+htmd
UrlContextFallbackPreservesLocal ==
  (op = "web_fetch" /\ wfSentToGoogle /\ wfRemoteStatus = "paywall_or_binary") =>
    (wfSentLocal /\ wfOutcome = "content")

\* U12: 401 on Google url_context emits ToolConsumer::WebFetch attribution
Auth401Attributed ==
  (op = "web_fetch" /\ wfSentToGoogle /\ wfRemoteStatus = "err_401") =>
    (wfOutcome = "auth_401" /\ wfAttr = "WebFetch")

AllSafe ==
  /\ NonGeminiKeepsLegacyResponses
  /\ GeminiWireRoutingLegal
  /\ ExplicitGenerateContentPreserved
  /\ AuthSchemeHonored
  /\ NoUngroundedFalseGreen
  /\ NoCredentialsInWebFetchParams
  /\ NoDisallowedDomainEgress
  /\ NoSsrfToGoogle
  /\ NoLocalhostToGoogle
  /\ NoProxyBypass
  /\ UrlContextFallbackPreservesLocal
  /\ Auth401Attributed

\* ======================= WITNESSES (expected V on MUT="none") ================
W_ReachGoogleUrlContext == ~(op = "web_fetch" /\ wfSentToGoogle /\ wfOutcome = "content")
W_ReachPaywallFallback == ~(op = "web_fetch" /\ wfSentToGoogle /\ wfRemoteStatus = "paywall_or_binary" /\ wfSentLocal)
W_ReachWsInteractionsXGoog == ~(op = "web_search" /\ wsWire = "interactions" /\ wsAuthHeader = "x_goog" /\ wsOutcome = "results")
===============================================================================
