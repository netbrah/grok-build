#!/usr/bin/env bash
# One-time per-user setup for the shared zellij kit. Safe to re-run.
#
#   install-zellij.sh                       zellij + apexai-zj on your PATH
#   install-zellij.sh --login-attach        also auto-attach a persistent zellij session on ssh login
#   install-zellij.sh --remove-login-attach undo --login-attach
#
# Never uses sudo. Only touches ~/.apexai/bin and (for the login options) your rc files.
set -euo pipefail

kit=$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)
root=$(dirname "$kit")
bindir=$HOME/.apexai/bin
start='# >>> apexai zellij login attach >>>'
end='# <<< apexai zellij login attach <<<'

usage() { sed -n '2,8p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; }

mode=base
case "${1:-}" in
    "") ;;
    --login-attach) mode=login ;;
    --remove-login-attach) mode=remove ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
esac

strip_block() {
    local file=$1
    [[ -f $file ]] && grep -qF "$start" "$file" || return 0
    if [[ ! -w $file ]]; then
        printf '  %s is read-only; remove the apexai zellij block by hand.\n' "$file" >&2
        return 0
    fi
    sed -i "\|$start|,\|$end|d" "$file"
    printf '  removed login block from %s\n' "$file"
}

if [[ $mode == remove ]]; then
    for f in "$HOME/.bashrc" "$HOME/.cshrc" "$HOME/.tcshrc"; do strip_block "$f"; done
    printf 'Done. Running zellij sessions are untouched (zellij ls, zellij kill-session NAME).\n'
    exit 0
fi

# PATH setup for bash/zsh/csh is owned by the main ApexAI installer; reuse it.
if [[ ! -e $bindir/apexai && -x $root/install.sh ]]; then
    "$root/install.sh"
fi
mkdir -p "$bindir"
ln -sfn "$kit/zellij" "$bindir/zellij"
ln -sfn "$kit/apexai-zj" "$bindir/apexai-zj"
printf 'Linked zellij and apexai-zj into %s\n' "$bindir"

if [[ $mode == login ]]; then
    add_block() {
        local file=$1 body=$2
        if [[ ! -f $file ]] && ! : > "$file" 2>/dev/null; then
            printf '  could not create %s; skipped.\n' "$file" >&2
            return 0
        fi
        if [[ ! -w $file ]]; then
            printf '  %s is read-only; skipped. Add the block from the README by hand.\n' "$file" >&2
            return 0
        fi
        strip_block "$file" >/dev/null
        printf '\n%s\n%s\n%s\n' "$start" "$body" "$end" >> "$file"
        printf '  login block written to %s\n' "$file"
    }

    # Interactive ssh logins only. If zellij cannot start, you keep a normal shell.
    # `touch ~/.no-zellij` disables it without editing anything.
    bash_body='case "$-" in
    *i*)
        if [[ -t 0 && -t 1 && -z "${ZELLIJ:-}" && -z "${ZELLIJ_SESSION_NAME:-}" && ! -e "$HOME/.no-zellij" && -x '"$kit"'/zellij-session ]]; then
            '"$kit"'/zellij-session && exit
        fi
        ;;
esac'
    csh_body='if ( $?prompt && $?SSH_TTY && ! $?ZELLIJ && ! $?ZELLIJ_SESSION_NAME && ! -e ~/.no-zellij && -x '"$kit"'/zellij-session ) then
    '"$kit"'/zellij-session
    if ( $status == 0 ) exit
endif'

    add_block "$HOME/.bashrc" "$bash_body"
    for f in "$HOME/.cshrc" "$HOME/.tcshrc"; do
        [[ -f $f ]] && add_block "$f" "$csh_body"
    done

    for f in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
        if [[ -f $f ]]; then
            grep -q 'bashrc' "$f" || printf '  note: %s does not source ~/.bashrc, so bash login shells will skip the zellij block.\n' "$f" >&2
            break
        fi
    done
fi

cat <<'EOF'

Open a NEW ssh session to pick up the changes. Then:
  apexai-zj          apex in its own persistent zellij session
  zellij ls          list sessions on this host
  zellij attach NAME reattach (Ctrl-o d detaches)
EOF
