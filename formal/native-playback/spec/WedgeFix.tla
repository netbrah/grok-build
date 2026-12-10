---------------------------- MODULE WedgeFix ----------------------------
(* PR #48 fix-2 residual at 631c0580: a prefix rewrite (compaction, retained prune, stranded
   reminder pop, cancel stamping) on a session whose native checkpoint is not a compound lineage.
   Standalone: the disk layout of one session's native_history directory, the chat file, memory,
   a Selected registration and commit, process crash and reopen, and two environment faults.
   Cites @631c0580 under crates/codegen/ (jsonl = xai-grok-shell/src/session/storage/jsonl/mod.rs,
   persistence.rs = xai-chat-state/src/persistence.rs, mutations.rs / mod.rs = xai-chat-state/src/
   actor/):
   - the non-compound session has authority.json = NativeGenerationAuthority (no record_kind),
     written by the ordinary commit (jsonl:2797-2808), high_water >= 1 (jsonl:3369-3371); memory's
     checkpoint carries no authority digest (persistence.rs:2005-2006, :3122-3123, :4769-4773);
     only a compound proof sets one (:820-821, :1472-1473, :1684-1685)
   - prepare_rewrite needs that digest (persistence.rs:1787-1794 -> Incomplete); the compound
     commit's chain rule (native_search_history.rs:5886, :5890-5891)
   - the storage CAS reads authority.json's digest, absent = None (jsonl:2336-2346, again
     :2438-2446), then the generation (:2348-2352), the authority rename is the commit point
     (:2451-2453), recovery materializes the chat file (s3_recover_selected :3994-4075, :2458)
   - plain path: the guarded replace rewrites the chat file only, native files untouched
     (jsonl:2308-2333); memory installs on the ack (mutations.rs:1683-1699, settle :253-254)
   - registration: checkpoint.matches_history(memory) (mod.rs:1277-1279); refused ->
     native_history_owner_refused (turn.rs:3274@cbbccb60); the vote does not read
     native.unavailable (switch_projection.rs:880-887), so every Selected turn is refused
   - bootstrap: a checkpoint that does not match the chat file marks native unavailable
     (mutations.rs:354-357); native_generation_sync: authority.json missing while
     authority.required/current.json/backup.json exist -> InvalidReference (jsonl:3351-3358);
     directory missing -> no checkpoint (:3341-3342)
   OPT: "C" (as is) | "A_pre" (retire the native directory by one atomic rename, durable, before
     the guarded replace) | "A_post" (retire after the replace) | "A_post_openfix" (A_post + a
     bootstrap that retires a non-compound checkpoint which does not match the chat file) |
     "A_pre_partial" (retire deletes authority.json only, the other published files stay) |
     "B_anchor" (the non-compound checkpoint records digest(authority.json) at load; the rewrite
     is a compound Rewrite at generation g+1 whose previous_authority_digest is that digest: no
     chain rule change) | "B_naive" (the chain rule accepts previous_authority_digest = None at
     g > 0, the storage CAS unchanged) | "B_naive_nocas" (B_naive and the CAS skipped when None) *)
EXTENDS Naturals

CONSTANTS OPT, G, MaxCrash, MaxRW, MaxCommit, RESURRECT, LOSE, NEWER, LIVE, MaxReopen

VARIABLES
  ch,     \* chat file: "h" (the history the checkpoint describes) | "c" (rewritten)
  mem,    \* memory history
  ck,     \* disk checkpoint boundary: "none" | "h" | "c"
  ak,     \* authority.json: "none" | "head" (NativeGenerationAuthority) | "cmp" (compound commit)
  g,      \* its generation (high_water)
  brk,    \* authority.json missing while other published native files exist
  mak,    \* memory's view of the authority: <<kind, generation>>
  unav,   \* native unavailable (sticky in process)
  ph,     \* rewrite phase: "none" | "ret" | "rep" | "ret2" | "cas" | "mat" | "inst"
  rwn,    \* rewrites started
  regok,  \* a Selected registration holds
  nc,     \* Selected commits
  crash,  \* crashes (anywhere)
  ro,     \* reopens taken while native is unavailable (LIVE)
  stale,  \* a stale copy (retired directory, backup) exists that could reappear
  res,    \* resurrected once
  lost,   \* authority lost once
  nw,     \* another writer advanced the head once
  lu      \* ghost: a commit replaced a head memory had not seen (lost update)

vars == <<ch, mem, ck, ak, g, brk, mak, unav, ph, rwn, regok, nc, crash, ro, stale, res, lost, nw, lu>>

Init == /\ ch = "h" /\ mem = "h" /\ ck = "h" /\ ak = "head" /\ g = 1 /\ brk = FALSE
        /\ mak = <<"head", 1>> /\ unav = FALSE /\ ph = "none" /\ rwn = 0 /\ regok = FALSE
        /\ nc = 0 /\ crash = 0 /\ ro = 0 /\ stale = FALSE /\ res = FALSE /\ lost = FALSE /\ nw = FALSE
        /\ lu = FALSE

APRE == OPT \in {"A_pre", "A_pre_partial"}
APOST == OPT \in {"A_post", "A_post_openfix"}
BOPT == OPT \in {"B_anchor", "B_naive", "B_naive_nocas"}
Disk == <<ak, g>>

\* a rewrite starts (actor serial: not while a registration holds)
Start ==
  /\ ph = "none" /\ ~regok /\ rwn < MaxRW /\ mem = "h"
  /\ rwn' = rwn + 1
  /\ ph' = IF APRE THEN "ret" ELSE IF BOPT THEN "cas" ELSE "rep"
  /\ UNCHANGED <<ch, mem, ck, ak, g, brk, mak, unav, regok, nc, crash, ro, stale, res, lost, nw, lu>>

\* A: retire the native directory (one rename) or, partial, authority.json only
Retire(next) ==
  /\ ck' = "none" /\ stale' = (stale \/ ck # "none")
  /\ IF OPT = "A_pre_partial" THEN ak' = "none" /\ brk' = (ck # "none") /\ UNCHANGED g
     ELSE ak' = "none" /\ g' = 0 /\ UNCHANGED brk
  /\ mak' = <<"none", 0>> /\ ph' = next
  /\ UNCHANGED <<ch, mem, unav, rwn, regok, nc, crash, ro, res, lost, nw, lu>>
RetirePre == ph = "ret" /\ Retire("rep")
RetirePost == ph = "ret2" /\ Retire("inst")

\* the guarded replace: refused unless the chat file is `before`
Replace ==
  /\ ph = "rep"
  /\ IF ch = "h" THEN ch' = "c" /\ ph' = (IF APOST THEN "ret2" ELSE "inst")
     ELSE ph' = "none" /\ UNCHANGED ch
  /\ UNCHANGED <<mem, ck, ak, g, brk, mak, unav, rwn, regok, nc, crash, ro, stale, res, lost, nw, lu>>

\* B: prepare_rewrite + the storage CAS + the authority rename (commit point)
CasOK == CASE OPT = "B_anchor" -> Disk = mak /\ ak # "none" /\ ~brk
           [] OPT = "B_naive" -> ak = "none" /\ ~brk /\ ck # "none"
           [] OTHER -> ~brk /\ ck # "none"
Cas ==
  /\ ph = "cas"
  /\ IF CasOK /\ g < G
       THEN /\ ak' = "cmp" /\ g' = g + 1 /\ ck' = "c" /\ ph' = "mat"
            /\ lu' = (lu \/ Disk # mak) /\ stale' = TRUE  \* backup.json keeps the previous checkpoint (jsonl:2381-2384)
       ELSE ph' = "none" /\ UNCHANGED <<ak, g, ck, lu, stale>>
  /\ UNCHANGED <<ch, mem, brk, mak, unav, rwn, regok, nc, crash, ro, res, lost, nw>>
Mat ==
  /\ ph = "mat" /\ ch' = ck /\ ph' = "inst"
  /\ UNCHANGED <<mem, ck, ak, g, brk, mak, unav, rwn, regok, nc, crash, ro, stale, res, lost, nw, lu>>

\* the ack: memory installs the rewritten history and the disk's authority
Inst ==
  /\ ph = "inst" /\ mem' = ch /\ mak' = Disk /\ ph' = "none"
  /\ UNCHANGED <<ch, ck, ak, g, brk, unav, rwn, regok, nc, crash, ro, stale, res, lost, nw, lu>>

\* Selected registration: disk checkpoint must describe memory (and the chat file)
Matches == ck = "none" \/ (ck = mem /\ ck = ch)
Reg ==
  /\ ph = "none" /\ ~regok /\ ~unav /\ ~brk /\ Matches
  /\ regok' = TRUE /\ mak' = Disk
  /\ UNCHANGED <<ch, mem, ck, ak, g, brk, unav, ph, rwn, nc, crash, ro, stale, res, lost, nw, lu>>
\* the Selected turn commits a new checkpoint for the current history (ordinary commit)
Commit ==
  /\ regok /\ nc < MaxCommit /\ g < G /\ Disk = mak
  /\ ck' = ch /\ ak' = (IF ak = "cmp" THEN "cmp" ELSE "head") /\ g' = g + 1
  /\ mak' = <<IF ak = "cmp" THEN "cmp" ELSE "head", g + 1>>
  /\ regok' = FALSE /\ nc' = nc + 1
  /\ UNCHANGED <<ch, mem, brk, unav, ph, rwn, crash, ro, stale, res, lost, nw, lu>>
EndTurn == regok /\ regok' = FALSE
           /\ UNCHANGED <<ch, mem, ck, ak, g, brk, mak, unav, ph, rwn, nc, crash, ro, stale, res, lost, nw, lu>>

\* crash or reopen: recovery materializes a compound's after image, memory := chat file,
\* bootstrap checks the checkpoint against it
Reload ==
  /\ ph' = "none" /\ regok' = FALSE
  /\ LET ch1 == IF ak = "cmp" /\ ~brk THEN ck ELSE ch
         fix == OPT = "A_post_openfix" /\ ak = "head" /\ ck # "none" /\ ck # ch1
     IN /\ ch' = ch1 /\ mem' = ch1
        /\ ck' = IF fix THEN "none" ELSE ck
        /\ ak' = IF fix THEN "none" ELSE ak
        /\ g' = IF fix THEN 0 ELSE g
        /\ stale' = (stale \/ fix)
        /\ mak' = IF fix THEN <<"none", 0>> ELSE Disk
        /\ unav' = (brk \/ (~fix /\ ck # "none" /\ ck # ch1))
  /\ UNCHANGED <<brk, rwn, nc, res, lost, nw, lu>>
Crash == crash < MaxCrash /\ crash' = crash + 1 /\ UNCHANGED ro /\ Reload
ReopenWhenUnav == LIVE /\ unav /\ ro < MaxReopen /\ ro' = ro + 1 /\ UNCHANGED crash /\ Reload

\* environment: the stale copy reappears as the current native directory
Resurrect ==
  /\ RESURRECT /\ stale /\ ~res /\ ph = "none"
  /\ res' = TRUE /\ ck' = "h" /\ ak' = "head" /\ g' = 1 /\ brk' = FALSE
  /\ UNCHANGED <<ch, mem, mak, unav, ph, rwn, regok, nc, crash, ro, stale, lost, nw, lu>>
\* environment: authority.json is lost, the other published files stay
Lose ==
  /\ LOSE /\ ~lost /\ ak # "none"
  /\ lost' = TRUE /\ ak' = "none" /\ brk' = TRUE
  /\ UNCHANGED <<ch, mem, ck, g, mak, unav, ph, rwn, regok, nc, crash, ro, stale, res, nw, lu>>
\* environment: another writer (a second process) commits a newer head memory has not seen
Newer ==
  /\ NEWER /\ ~nw /\ ak # "none" /\ ~brk /\ g < G /\ ck = ch
  /\ nw' = TRUE /\ g' = g + 1
  /\ UNCHANGED <<ch, mem, ck, ak, brk, mak, unav, ph, rwn, regok, nc, crash, ro, stale, res, lost, lu>>

Sys == Start \/ RetirePre \/ RetirePost \/ Replace \/ Cas \/ Mat \/ Inst \/ Reg \/ Commit \/ EndTurn
Env == Crash \/ ReopenWhenUnav \/ Resurrect \/ Lose \/ Newer
Next == Sys \/ Env
\* LIVE: a reopen is eventually taken while native is unavailable
Fair == /\ SF_vars(Start) /\ WF_vars(RetirePre) /\ WF_vars(RetirePost) /\ WF_vars(Replace)
        /\ WF_vars(Cas) /\ WF_vars(Mat) /\ WF_vars(Inst) /\ WF_vars(Reg) /\ WF_vars(EndTurn)
Spec == Init /\ [][Next]_vars /\ Fair /\ WF_vars(ReopenWhenUnav)

TypeOK == ch \in {"h", "c"} /\ mem \in {"h", "c"} /\ ck \in {"none", "h", "c"} /\ g \in 0..G
\* a registration succeeds only on a checkpoint that describes memory and the chat file
RegSoundW == [][(~regok /\ regok') => Matches']_vars
\* memory agrees with the chat file outside a rewrite in flight
MemChatAgreeW == ph = "none" => mem = ch
\* fail closed: unavailable -> no registration
FailClosedW == unav => ~regok
\* no commit replaced a head memory had not seen (rollback / lost update)
NoLostUpdate == ~lu
\* liveness: once rewritten, a Selected registration eventually succeeds (no wedge)
RegistrationLiveW == (mem = "c" /\ ph = "none") ~> regok
\* liveness: the rewrite eventually commits
RewriteCommits == <>(mem = "c")
W_Rewritten == mem # "c"
W_Unav == ~unav
W_Reg == ~regok
=============================================================================
