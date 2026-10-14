#!/bin/sh
# Fleet clangd launcher for APEXAI. Started by the harness with cwd = session directory.
# Inside an ONTAP workspace: uses the workspace compile database and the shared remote index.
# Elsewhere: plain clangd with its normal compile-database discovery.

CLANGD=${APEXAI_CLANGD_BIN:-/x/eng/rlse/DOT/devN/third_party/open_source/clangd/bedrock/export/common/btool/clangd}
REMOTE_INDEX=${APEXAI_CLANGD_REMOTE_INDEX:-clangd.rtp.eng.redacted.invalid.com:50051}

log() { printf 'apexai-clangd: %s\n' "$*" >&2; }

if [ ! -x "$CLANGD" ]; then
    log "clangd binary not found at $CLANGD"
    exit 1
fi

# ONTAP workspace root: nearest ancestor holding both .git and the compile_commands component.
ws=
dir=$PWD
while [ -n "$dir" ]; do
    if [ -e "$dir/.git" ] && [ -d "$dir/tools/compile_commands" ]; then
        ws=$dir
        break
    fi
    [ "$dir" = / ] && break
    dir=$(dirname "$dir")
done

if [ -z "$ws" ]; then
    exec "$CLANGD" --background-index=false --header-insertion=never
fi

cdb_dir=$ws
if [ ! -f "$ws/compile_commands.json" ]; then
    # wsget normally creates the root file via tools/compile_commands/setup.py, which gates on a
    # root P4SYNC file that DOT/dev workspaces lose after 10/1. Apply the same path rewrite to the
    # component export into a per-user cache so the workspace itself is never modified.
    src=$ws/tools/compile_commands/bedrock/export/x86_64.debug/json/compile_commands.json
    if [ ! -f "$src" ]; then
        log "no compile database in $ws; build it with: (cd $ws && gr make json@compile_commands.x86_64.debug)"
        exit 1
    fi
    key=$(printf '%s' "$ws" | cksum | cut -d' ' -f1)
    cdb_dir=${XDG_CACHE_HOME:-$HOME/.cache}/apexai/clangd/$key
    cdb=$cdb_dir/compile_commands.json
    if [ ! -f "$cdb" ] || [ "$src" -nt "$cdb" ]; then
        tmp=$cdb.$$
        if mkdir -p "$cdb_dir" && sed -E \
            -e "s#/x/eng/bbrtp[0-9][0-9]/daemon/DOT/(dev|dev_bisect|dev_split)/daemon_base#$ws#g" \
            -e "s#/x/eng/bbrtp-nightly[0-9]+/builds/DOT/devNightly/devN_[0-9]+_[0-9]+#$ws#g" \
            "$src" > "$tmp" 2>/dev/null && mv -f "$tmp" "$cdb"; then
            log "generated $cdb from $src"
        else
            rm -f "$tmp"
            log "could not write $cdb"
            exit 1
        fi
    fi
fi

exec "$CLANGD" \
    --project-root="$ws" \
    --compile-commands-dir="$cdb_dir" \
    --background-index=false \
    --header-insertion=never \
    --clang-tidy \
    --remote-index-address="$REMOTE_INDEX"
