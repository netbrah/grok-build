#!/usr/bin/env bash
# Regenerates spec/MC_*.cfg and spec/expect.tsv (cfg, module, expected).
# expected = "ok" or the invariant that must be violated.
set -eu
cd "$(dirname "$0")"
rm -f MC_*.cfg; : > expect.tsv
e() { printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> expect.tsv; }
u3() { # name turns resp mutant invariants deadlock expected
  printf 'CONSTANTS\n  MaxTurns = %s\n  MaxResp = %s\n  MUTANT = "%s"\nINIT Init\nNEXT Next\nINVARIANTS %s\nCHECK_DEADLOCK %s\n' "$2" "$3" "$4" "$5" "$6" > "$1.cfg"
  e "$1" HostedReplay "$7"; }
u4() { # name turns switch compact mutant invariants expected
  printf 'CONSTANTS\n  MaxTurns = %s\n  MaxSwitch = %s\n  MaxCompact = %s\n  MUTANT = "%s"\nINIT Init\nNEXT Next\nINVARIANTS %s\nCHECK_DEADLOCK FALSE\n' "$2" "$3" "$4" "$5" "$6" > "$1.cfg"
  e "$1" HostedCompactSwitch "$7"; }
U3ALL="TypeOK ReplayStripsResponseOnly NamespaceKept PairingKept StorageOrderKept NoClientAnswerForServer NoLive400"
u3 MC_u3_hold 3 4 none "$U3ALL" TRUE ok
u3 MC_u3_full 4 5 none "$U3ALL" TRUE ok
u3 MC_u3_b_replay_created_by 3 4 replay_created_by ReplayStripsResponseOnly FALSE ReplayStripsResponseOnly
u3 MC_u3_b_replay_created_by_400 3 4 replay_created_by NoLive400 FALSE NoLive400
u3 MC_u3_b_strip_discovery_only 3 4 strip_discovery_only ReplayStripsResponseOnly FALSE ReplayStripsResponseOnly
u3 MC_u3_b_drop_namespace_ingest 3 4 drop_namespace_ingest NamespaceKept FALSE NamespaceKept
u3 MC_u3_b_drop_namespace_ingest_400 3 4 drop_namespace_ingest NoLive400 FALSE NoLive400
u3 MC_u3_b_drop_namespace_replay 3 4 drop_namespace_replay NamespaceKept FALSE NamespaceKept
u3 MC_u3_b_drop_output_ingest 3 4 drop_output_ingest PairingKept FALSE PairingKept
u3 MC_u3_b_drop_output_ingest_400 3 4 drop_output_ingest NoLive400 FALSE ok
u3 MC_u3_b_skip_server_replay 3 4 skip_server_replay PairingKept FALSE PairingKept
u3 MC_u3_b_reorder_replay 3 4 reorder_replay StorageOrderKept FALSE StorageOrderKept
u3 MC_u3_b_misorder_replay 3 4 misorder_replay StorageOrderKept FALSE StorageOrderKept
u3 MC_u3_b_misorder_replay_wire 3 4 misorder_replay PairingKept FALSE ok
u3 MC_u3_b_client_answer 3 4 client_answer NoClientAnswerForServer FALSE NoClientAnswerForServer
u3 MC_u3_q_WireAdjacent 3 4 none WireAdjacent FALSE WireAdjacent
u3 MC_u3_q_NamespaceKeptUnscoped 3 4 none NamespaceKeptUnscoped FALSE NamespaceKeptUnscoped
for w in W_NoServerReplay200 W_NoDoublePairReplay200 W_NoNamespacedReplay200 W_NoMultiTurnReplay200 W_NoInjectedPairReplay200 W_NoEagerAfterServer200; do
  u3 MC_u3_wit_$w 3 4 none $w FALSE $w; done
U4ALL="NoMixedSend SurvivesCompaction NoRawAfterRemote PairingKept"
u4 MC_u4_hold 3 2 2 none "$U4ALL" ok
u4 MC_u4_full 4 3 1 none "$U4ALL" ok
u4 MC_u4_b_compact_drops_hosted 3 2 2 compact_drops_hosted SurvivesCompaction SurvivesCompaction
u4 MC_u4_b_cut_anywhere 3 2 2 cut_anywhere PairingKept PairingKept
u4 MC_u4_b_project_one_direction 3 2 2 project_one_direction NoMixedSend NoMixedSend
u4 MC_u4_b_project_m_to_r_only 3 2 2 project_m_to_r_only NoMixedSend NoMixedSend
u4 MC_u4_b_project_half_pair 3 2 2 project_half_pair PairingKept PairingKept
u4 MC_u4_b_project_drops_call_keeps_output 3 2 2 project_drops_call_keeps_output PairingKept PairingKept
u4 MC_u4_b_remote_keeps_hosted 3 2 2 remote_keeps_hosted NoRawAfterRemote NoRawAfterRemote
u4 MC_u4_b_today_no_arm 3 2 2 today_no_arm NoMixedSend NoMixedSend
for w in W_NoSwitchOverHosted W_NoUnbackedNamespacedSend W_NoMtoRDrop W_NoCompactOverHosted W_NoHostedTailAfterCompact W_NoRemoteCompact W_NoInjectedSplitAvoided W_NoHostedSendBothWires; do
  u4 MC_u4_wit_$w 3 2 2 none $w $w; done
