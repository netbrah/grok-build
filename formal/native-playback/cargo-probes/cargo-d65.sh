#!/bin/bash
set -u
export PATH=${TOOLCHAIN_BIN:?}:${PROTOC_DIR:?}/bin:$PATH
export PROTOC=${PROTOC_DIR:?}/bin/protoc CARGO_TARGET_DIR=${CARGO_TARGET_DIR:?} RUST_MIN_STACK=16777216
C=${OUT:?}; P=${PROBES:?}; W=${WT:?}
SKIP=(--skip actor::tests::native_history_retention_and_reader_limits)
CFG=(--config 'profile.dev.package.xai-grok-shell.debug=0' --config 'profile.dev.package.xai-grok-shell.codegen-units=8' --config 'profile.dev.package.xai-grok-shell.incremental=false')
DT=crates/codegen/xai-grok-shell/src/session/storage/jsonl/durable_tests.rs
SHELLF=(add30b_inactive_manual_compact c1_accepted_5_5_retained_allows_compaction c2b_pending_then_admitted c3_auto_compact_after_accepted_not_refused native_history_pending_input_and_compaction_respect_lifecycle context_full_native_primary_compaction_fails_closed_without_stale_links native_history_affinity_pin_preserves_views_until_rewrite native_history_compaction_reopens_ordinary_history native_history_ordinary_turn_matrix native_history_response_rewrite_invalidates_item_digest native_history_rewind_reopens_ordinary_history native_history_response_strip_invalidates_live_and_disk_views native_wedge_ native_projection_corrupt_head_or_image_never_uses_backup n15w_ n15x_ kpw_ subagent::tests::wake:: strip_rewrite_)
cd $W
stage() { local name=$1 sha=$2; git checkout -q -- . && git checkout -q --detach $sha; echo "== stage $name sha $(git rev-parse --short=9 HEAD) start $(date '+%H:%M %Z')"; }
run() { local log=$1; shift; local s=$(date +%s); "$@" > $C/$log 2>&1; echo "-- $log exit=$? wall=$(( $(date +%s)-s ))s $(grep -E '^test result' $C/$log | tr '\n' ' ')"; }
{
echo "runner: box Linux x86_64 $(nproc) cores; RUST_MIN_STACK=$RUST_MIN_STACK; toolchain 1.94.0 offline"
stage head d65fb1fd1
run cs-head.log cargo test --offline -j 3 -p xai-chat-state --lib -- "${SKIP[@]}"
run sh-head.log cargo test --offline -j 2 -p xai-grok-shell --lib "${CFG[@]}" -- "${SHELLF[@]}" "${SKIP[@]}"
cat $P/probe_m50.rs $P/probe_q.rs >> $DT
run sh-probes.log cargo test --offline -j 2 -p xai-grok-shell --lib "${CFG[@]}" -- formal_probe_ "${SKIP[@]}"
python3 $C/m50b.py arm
run sh-m50-arm.log cargo test --offline -j 2 -p xai-grok-shell --lib "${CFG[@]}" -- formal_probe_m50 native_wedge_compound_rewrite_after_a_foreign_write_is_refused "${SKIP[@]}"
git checkout -q -- . ; python3 $C/m50b.py all
run sh-m50-all.log cargo test --offline -j 2 -p xai-grok-shell --lib "${CFG[@]}" -- native_wedge_ n15w_ "${SKIP[@]}"
stage red-ruleA 8ed4f6283
run cs-8ed4f628.log cargo test --offline -j 3 -p xai-chat-state --lib -- kpw6b "${SKIP[@]}"
run sh-8ed4f628.log cargo test --offline -j 2 -p xai-grok-shell --lib "${CFG[@]}" -- native_wedge_strip_rewrite_ "${SKIP[@]}"
stage wake-ef8 ef8ae584a
run sh-wake-ef8.log cargo test --offline -j 2 -p xai-grok-shell --lib "${CFG[@]}" -- unacked_wake_start_and_abort_fail_closed_without_parking_runner "${SKIP[@]}"
stage wake-base 94e53f7fc
run sh-wake-94e.log cargo test --offline -j 2 -p xai-grok-shell --lib "${CFG[@]}" -- unacked_wake_start_and_abort_fail_closed_without_parking_runner "${SKIP[@]}"
git checkout -q -- . ; git checkout -q --detach d65fb1fd1
echo "== done $(date '+%H:%M %Z')"
} > $C/cargo.out 2>&1
echo DONE > $C/cargo.done
