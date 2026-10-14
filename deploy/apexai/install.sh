#!/usr/bin/env bash

set -euo pipefail

apexai_home=$HOME/.apexai
if [[ -n "${APEXAI_HOME:-}" && "$APEXAI_HOME" != "$apexai_home" \
    && ! "$APEXAI_HOME" -ef "$apexai_home" ]]; then
    printf 'apexai: APEXAI_HOME must resolve to %s; the fleet launcher uses that canonical home\n' "$apexai_home" >&2
    exit 1
fi
install_dir=$apexai_home/bin
nfs_launcher=${APEXAI_NFS_LAUNCHER:-/x/eng/apex/apexai/apexai.sh}

if [[ ! -x "$nfs_launcher" ]]; then
    printf 'apexai: NFS launcher not found at %s\n' "$nfs_launcher" >&2
    exit 1
fi

# Resolve the shared helper from the NFS launcher, not the downloaded installer.
# Downloading install.sh remains sufficient; the rest of the release is on NFS.
nfs_launcher=$(readlink -f -- "$nfs_launcher")
_apx_compat="$(dirname "$nfs_launcher")/home-compat.sh"
if [[ ! -r "$_apx_compat" ]]; then
    printf 'apexai: home compatibility helper not found at %s\n' "$_apx_compat" >&2
    exit 1
fi
mkdir -p "$apexai_home"
# shellcheck source=deploy/apexai/home-compat.sh
source "$_apx_compat"
_apx_prepare_home_compat "$apexai_home" "$nfs_launcher"
unset -f _apx_prepare_home_compat
if [[ ! -L "$install_dir/apexai" || ! "$install_dir/apexai" -ef "$nfs_launcher" ]]; then
    printf 'apexai: launcher link is unavailable at %s; existing paths were preserved\n' "$install_dir/apexai" >&2
    exit 1
fi

# Reacquire the same lock while wiring other shell surfaces. The helper above
# releases it before returning, and every installer shares this lock.
if ! command -v flock >/dev/null 2>&1 \
    || [[ -L "$apexai_home/.home-compat.lock" \
        || ( -e "$apexai_home/.home-compat.lock" && ! -f "$apexai_home/.home-compat.lock" ) ]] \
    || ! { exec 9<>"$apexai_home/.home-compat.lock"; } || ! flock -w 5 9; then
    printf 'apexai: launcher installed; other shell setup skipped because the home lock is unavailable\n' >&2
    exit 0
fi

# sh-family rc files: PATH must land in every surface the user's shell may
# actually read, and blank baseline accounts have no rc files at all — so
# create the file when absent instead of skipping.
#
# Self-heal is BEST-EFFORT: a read-only rc file (e.g. mode 444) must never
# abort the install. The core install (the symlink above) is the only hard
# requirement; when a rc file can't be written we print the exact manual
# follow-up and continue. Never sudo: user $HOME writes stay user-owned.
_apx_marker='# ApexAI CLI'
# These blocks expand in the user's future shell, not in this installer.
# Reuse the Bash helper's portable PATH block so login profiles promote the
# wrapper even when they do not source .bashrc. The grok command link is enough
# for other shells; the interactive Bash alias belongs in .bashrc only.
_apx_sh_path=$(_apx_bashrc_block | sed '1d;$d;/^alias grok=/d')
unset -f _apx_bashrc_block
# shellcheck disable=SC2016
_apx_csh_block='if ( -d ~/.apexai/bin ) then
    if ( ! $?path ) set path = ()
    set path = ( ~/.apexai/bin $path )
endif'
_apx_rc_skipped=0

_apx_rc_note_skip() {
    local file=$1 mode=$2 hint=$3
    printf '  [apexai] %s (mode %s) is read-only — left untouched.\n' "$file" "$mode" >&2
    printf '           Finish PATH setup: chmod u+w %s and re-run the installer,\n' "$file" >&2
    printf '           or add manually:\n%s\n' "$hint" >&2
    _apx_rc_skipped=1
}

_apx_ensure_sh_rc() {
    local file=$1 mode
    if [[ -e "$file" || -L "$file" ]]; then
        if [[ ! -f "$file" ]]; then
            printf '  [apexai] preserving non-file shell path at %s — PATH setup skipped.\n' "$file" >&2
            _apx_rc_skipped=1
            return 0
        fi
    elif ! { : > "$file"; } 2>/dev/null; then
        printf '  [apexai] could not create %s — PATH line skipped.\n' "$file" >&2
        _apx_rc_skipped=1
        return 0
    fi
    if [[ ! -w "$file" ]]; then
        mode=$(stat -c '%a' "$file" 2>/dev/null || printf '?')
        _apx_rc_note_skip "$file" "$mode" "             $_apx_sh_path"
        return 0
    fi
    grep -q 'ApexAI CLI' "$file" 2>/dev/null && return 0
    if ! { printf '\n%s\n%s\n' "$_apx_marker" "$_apx_sh_path" >> "$file"; }; then
        printf '  [apexai] could not update %s — PATH setup skipped.\n' "$file" >&2
        _apx_rc_skipped=1
    fi
}

_apx_ensure_csh_rc() {
    local file=$1 mode
    if [[ -e "$file" || -L "$file" ]]; then
        if [[ ! -f "$file" ]]; then
            printf '  [apexai] preserving non-file shell path at %s — PATH setup skipped.\n' "$file" >&2
            _apx_rc_skipped=1
            return 0
        fi
    elif ! { : > "$file"; } 2>/dev/null; then
        printf '  [apexai] could not create %s — PATH line skipped.\n' "$file" >&2
        _apx_rc_skipped=1
        return 0
    fi
    if [[ ! -w "$file" ]]; then
        mode=$(stat -c '%a' "$file" 2>/dev/null || printf '?')
        _apx_rc_note_skip "$file" "$mode" '             (add the ApexAI CLI path block shown above)'
        return 0
    fi
    grep -q 'ApexAI CLI' "$file" 2>/dev/null && return 0
    if ! { printf '\n%s\n%s\n' "$_apx_marker" "$_apx_csh_block" >> "$file"; }; then
        printf '  [apexai] could not update %s — PATH setup skipped.\n' "$file" >&2
        _apx_rc_skipped=1
    fi
}

# The shared helper owns .bashrc (including read-only and symlink handling).
_apx_ensure_sh_rc "$HOME/.zshrc"
_apx_ensure_sh_rc "$HOME/.zprofile"

# Login-shell bridge: an existing login rc gets the PATH export directly;
# when none exists, create a minimal .bash_profile that sources .bashrc
# (which carries the export after the calls above) — one source of truth,
# no duplicate PATH entries for login shells.
_apx_login_rc=
for _apx_file in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
    if [[ -f "$_apx_file" ]]; then
        _apx_login_rc=$_apx_file
        break
    fi
done
if [[ -n "$_apx_login_rc" ]]; then
    _apx_ensure_sh_rc "$_apx_login_rc"
elif [[ -e "$HOME/.bash_profile" || -L "$HOME/.bash_profile" ]]; then
    printf '  [apexai] preserving non-file login profile at %s — Bash bridge skipped.\n' "$HOME/.bash_profile" >&2
    _apx_rc_skipped=1
elif [[ -w "$HOME" ]]; then
    if ! ( set -o noclobber
        # shellcheck disable=SC2016
        printf '%s\n[ -f "$HOME/.bashrc" ] && . "$HOME/.bashrc"\n' \
            "$_apx_marker" > "$HOME/.bash_profile"
    ) 2>/dev/null; then
        printf '  [apexai] could not create %s — Bash bridge skipped.\n' "$HOME/.bash_profile" >&2
        _apx_rc_skipped=1
    fi
else
    _apx_rc_skipped=1
fi

# csh/tcsh: the launcher is bash-shebang, so any shell only needs PATH.
# csh reads .cshrc; tcsh prefers .tcshrc when present — cover both.
_apx_ensure_csh_rc "$HOME/.cshrc"
_apx_ensure_csh_rc "$HOME/.tcshrc"

printf 'ApexAI installed: %s -> %s\n' "$install_dir/apexai" "$nfs_launcher"

# Core install succeeded; the notes above (if any) cover rc files we
# could not touch. Exit 0 either way — a read-only rc is not a failure.
if [[ $_apx_rc_skipped -ne 0 ]]; then
    printf '  (PATH self-heal was partially skipped — see notes above. apexai itself is installed.)\n'
fi

# The installer is a child process: it cannot source the caller's rc files
# (a child's environment dies with it). New shells are automatic; for the
# CURRENT shell the caller pastes the one line for their shell.
cat <<'EOF'

To use 'apexai' and 'grok' in THIS shell, run the line for your shell (new shells need nothing):
  csh/tcsh : source ~/.cshrc
  bash     : source ~/.bashrc
  zsh      : source ~/.zshrc
EOF
