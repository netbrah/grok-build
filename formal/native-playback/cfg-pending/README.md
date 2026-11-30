# pending: kp-u3 re-check (not run; waiting for the kp-u3 sha)

Before running, re-read the kp-u3 diff and confirm each `SiteAgreement.tla` arm still transcribes it
(edit the arm, not the cfg, if the code differs). Run: `./run-all.sh` does not look here; use
`cd spec && java -cp $TLA2TOOLS tlc2.TLC -deadlock -workers 4 -config ../cfg-pending/<cfg> <Module>.tla`.

| cfg | module | code sites it checks (re-find by symbol on feat/native-playback) |
|---|---|---|
| SA_kpu3__NoRewriteAfterSeal (MS_code_site3stored successor) | SiteAgreement, SITE3 "apex", FILTER TRUE | site 3 in `sampler_turn.rs` `project_bridge_declarations` (was :497-523@5b1fcd2d) reads `request.search_admission`, no `for_row(.., &request.tools)` vote; `project_absent_bridge_group` (was :603) unreachable on Selected; seal check `persistence.rs` (was :1199-1201) |
| SA_kpu3__SelectedImpliesAdmitted | same | selector `turn.rs` (was :2990-3012) runs AFTER the Messages strip (was :3042-3048); admission `request_builder.rs:123-126`; the new Selected-unadmitted check after the preparation adapter (was `turn.rs:3089-3101`) returns a code the retry arms (was :3222-3247) do not match |
| SA_kpu3__SentSelectedImpliesAdmitted, SA_kpu3__MB_R23, SA_kpu3__MB_R22 | same | as above; MB_R22 also needs `persistence.rs` post-seal rewrite = `StaleHistory` (not `StaleHistoryRace`) |
| SA_kpu3__NoNormalFlowRefusal | same | expected VIOLATED iff FILTER is reachable in code (bound list drops every searchable tool that site 1 saw); reachability is apex's open item |
| SHR_kpu3_unadmitted_skew__MB_R22, SHR_kpu3_unadmitted_skew__W_NoDefect | StaleHistoryRetry | set VARIANT to "u3a" or "u3b" to match the C1 shape kp-u1 landed; `turn.rs` retry arms + `persistence.rs` defect classification |
