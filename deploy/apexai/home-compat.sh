#!/usr/bin/env bash
# Shared by the fleet launcher and installer. All mutation runs in one locked
# subshell, so locks, traps, and temporary variables cannot reach the harness.

# Also used by install.sh for login profiles that do not source .bashrc.
_apx_bashrc_block() {
    cat <<'APEXAI_BASHRC'
# >>> APEXAI grok compatibility >>>
_apexai_compat_path="$HOME/.apexai/bin"
_apexai_compat_remaining=${PATH-}
while :; do
    case $_apexai_compat_remaining in
        *:*) _apexai_compat_entry=${_apexai_compat_remaining%%:*}
             _apexai_compat_remaining=${_apexai_compat_remaining#*:}; _apexai_compat_more=1 ;;
        *)   _apexai_compat_entry=$_apexai_compat_remaining; _apexai_compat_more=0 ;;
    esac
    if [ "$_apexai_compat_entry" != "$HOME/.apexai/bin" ]; then
        _apexai_compat_path="$_apexai_compat_path:$_apexai_compat_entry"
    fi
    [ "$_apexai_compat_more" = 1 ] || break
done
export PATH=$_apexai_compat_path
unset _apexai_compat_path _apexai_compat_remaining _apexai_compat_entry _apexai_compat_more
alias grok='"$HOME/.apexai/bin/apexai"'
# <<< APEXAI grok compatibility <<<
APEXAI_BASHRC
}

_apx_prepare_home_compat() (
    umask 077
    local canonical=$1 launcher=$2 legacy="$HOME/.grok"
    local canonical_real legacy_real backup='' source_id='' rc_tmp='' links_tmp=''
    local rc_saved='' rc_target=''
    local rc_record_tmp='' rc_record_created=''

    _apx_compat_note() { printf 'apexai: %s\n' "$*" >&2; }

    _apx_backup_name() {
        local base candidate
        base="${1}.bk.$(date -u +%Y%m%dT%H%M%S%NZ)" || return 1
        candidate=$base
        while [[ -e "$candidate" || -L "$candidate" ]]; do
            candidate="$base.$BASHPID.$RANDOM"
        done
        printf '%s' "$candidate"
    }

    _apx_restore_legacy() {
        [[ -n "$backup" && -d "$backup" && ! -L "$backup" ]] || return 0
        if [[ ! -e "$legacy" && ! -L "$legacy" ]] \
            && [[ "$(stat -c '%d:%i' -- "$backup" 2>/dev/null)" == "$source_id" ]]; then
            if mv -T -n -- "$backup" "$legacy" \
                && [[ -d "$legacy" && ! -L "$legacy" && ! -e "$backup" ]] \
                && [[ "$(stat -c '%d:%i' -- "$legacy" 2>/dev/null)" == "$source_id" ]]; then
                _apx_compat_note "restored $legacy after interrupted compatibility setup"
                backup=''
                return 0
            fi
        fi
        _apx_compat_note "previous Grok home remains saved at $backup"
    }

    # Invoked indirectly by the EXIT trap below.
    # shellcheck disable=SC2317
    _apx_compat_cleanup() {
        [[ -z "$rc_tmp" ]] || rm -f -- "$rc_tmp"
        [[ -z "$links_tmp" ]] || rm -f -- "$links_tmp"
        # A provisional shell backup is a hard link. If activation was skipped
        # and that inode is still live, release our extra link so retries do
        # not mistake the user's file for a shared shell configuration.
        if [[ -n "$rc_saved" && ! -L "$rc_target" && -f "$rc_target" \
            && "$rc_saved" -ef "$rc_target" ]]; then
            rm -f -- "$rc_saved"
        fi
        [[ -z "$rc_record_tmp" ]] || rm -f -- "$rc_record_tmp"
        if [[ -n "$rc_record_created" ]]; then
            _apx_recover_rc_transaction || true
        fi
        _apx_restore_legacy
    }
    trap _apx_compat_cleanup EXIT
    trap 'exit 129' HUP
    trap 'exit 130' INT
    trap 'exit 143' TERM

    if ! canonical_real=$(readlink -f -- "$canonical") || [[ ! -d "$canonical_real" ]]; then
        _apx_compat_note "canonical APEX home is unavailable at $canonical; preserving existing paths"
        return 1
    fi
    if ! command -v flock >/dev/null 2>&1; then
        _apx_compat_note 'home compatibility setup skipped; flock is unavailable'
        return 0
    fi
    if [[ -L "$canonical/.home-compat.lock" \
        || ( -e "$canonical/.home-compat.lock" && ! -f "$canonical/.home-compat.lock" ) ]]; then
        _apx_compat_note "preserving unexpected lock path at $canonical/.home-compat.lock; compatibility setup skipped"
        return 0
    fi
    if ! { exec 9<>"$canonical/.home-compat.lock"; } || ! flock -w 5 9; then
        _apx_compat_note 'home compatibility setup skipped; lock unavailable or another launch is updating it'
        return 0
    fi
    _apx_path_uses_legacy() {
        # Follow path components in order, checking before each symlink hop.
        # A final realpath alone misses .grok links that redirect back into
        # .apexai: replacing .grok would turn those links into cycles.
        local remaining=$1 resolved='' component target hops=0
        while [[ -n "$remaining" ]]; do
            component=${remaining%%/*}
            if [[ "$remaining" == */* ]]; then
                remaining=${remaining#*/}
            else
                remaining=''
            fi
            case "$component" in
                ''|.) continue ;;
                ..) resolved=${resolved%/*}; continue ;;
            esac
            resolved="$resolved/$component"
            if [[ "$resolved" == "$legacy_real" || "$resolved" == "$legacy_real/"* ]]; then
                return 0
            fi
            if [[ -L "$resolved" ]]; then
                # Keep trailing newlines without requiring newer readlink -z.
                if ! target=$(readlink -- "$resolved" 2>/dev/null && printf '.'); then
                    return 2
                fi
                target=${target%.}
                target=${target%$'\n'}
                (( hops += 1 ))
                (( hops <= 40 )) || return 2
                case "$target" in
                    /*) resolved='' ;;
                    *) resolved=${resolved%/*} ;;
                esac
                remaining="$target${remaining:+/$remaining}"
            fi
        done
        return 1
    }

    # Check every root-link hop under the lock, including redirects that
    # currently resolve outside .grok but would become cyclic after migration.
    if [[ -d "$legacy" && ! -L "$legacy" ]]; then
        legacy_real=$(readlink -f -- "$legacy") || return 1
        if _apx_path_uses_legacy "$canonical"; then
            _apx_compat_note "preserving $legacy: canonical $canonical depends on it; home migration requires repairing that reverse link"
            return 1
        elif [[ $? != 1 ]]; then
            _apx_compat_note "cannot resolve canonical $canonical safely; preserving $legacy"
            return 1
        fi
    fi

    _apx_check_legacy_dependencies() {
        local path status
        # Run only for the first migration. Follow directory links to check
        # their descendants too; an unreadable tree, cycle, or timeout means
        # preserving the old home. Normal subsequent launches do no scan.
        if ! command -v timeout >/dev/null 2>&1; then
            _apx_compat_note "cannot check home-link dependencies; preserving $legacy"
            return 1
        fi
        links_tmp=$(mktemp "$canonical/.home-compat-links.XXXXXXXX") || return 1
        if ! timeout 5 find -L "$canonical_real" -xtype l -print0 > "$links_tmp" 2>/dev/null; then
            _apx_compat_note "cannot check home-link dependencies; preserving $legacy"
            return 1
        fi
        while IFS= read -r -d '' path; do
            if _apx_path_uses_legacy "$path"; then
                _apx_compat_note "preserving $legacy: $path depends on that home; repair the link before migration"
                return 1
            else
                status=$?
                if [[ $status != 1 ]]; then
                    _apx_compat_note "cannot resolve $path safely; preserving $legacy"
                    return 1
                fi
            fi
        done < "$links_tmp"
        rm -f -- "$links_tmp"
        links_tmp=''
    }

    _apx_link_home() {
        if [[ -L "$legacy" ]]; then
            [[ "$legacy" -ef "$canonical" ]] && return 0
            _apx_compat_note "preserving existing Grok home link at $legacy; expected a link to $canonical"
            return 0
        fi
        if [[ -e "$legacy" && ! -d "$legacy" ]]; then
            _apx_compat_note "preserving existing Grok home file at $legacy; home alias skipped"
            return 0
        fi
        if [[ -d "$legacy" ]]; then
            _apx_check_legacy_dependencies || return 0
            source_id=$(stat -c '%d:%i' -- "$legacy") || return 0
            backup=$(_apx_backup_name "$legacy") || return 0
            # GNU mv -n can return success without moving anything. Verify both
            # paths and the directory inode before treating a rename as success.
            if ! mv -T -n -- "$legacy" "$backup" \
                || [[ -e "$legacy" || -L "$legacy" || ! -d "$backup" || -L "$backup" ]] \
                || [[ "$(stat -c '%d:%i' -- "$backup" 2>/dev/null)" != "$source_id" ]]; then
                _apx_compat_note "cannot preserve $legacy as $backup; home alias skipped"
                _apx_restore_legacy
                backup=''
                return 0
            fi
        fi
        # -T prevents a link being placed inside a directory created by a
        # process outside our lock. Never replace an unexpected concurrent path.
        if ! ln -sT -- "$canonical" "$legacy" \
            || [[ ! -L "$legacy" || ! "$legacy" -ef "$canonical" ]]; then
            _apx_compat_note "could not create $legacy -> $canonical"
            _apx_restore_legacy
            backup=''
            return 0
        fi
        if [[ -n "$backup" ]]; then
            _apx_compat_note "saved previous Grok home at $backup; $legacy now points to $canonical"
            backup=''
        fi
    }

    _apx_command_link() {
        local target=$1 path=$2
        if [[ -L "$path" ]]; then
            [[ "$path" -ef "$launcher" ]] && return 0
            _apx_compat_note "preserving existing command link at $path; expected the APEXAI fleet launcher"
            return 1
        fi
        if [[ -e "$path" ]]; then
            _apx_compat_note "preserving existing command file at $path; command compatibility setup skipped"
            return 1
        fi
        if ! ln -sT -- "$target" "$path" || [[ ! -L "$path" || ! "$path" -ef "$launcher" ]]; then
            _apx_compat_note "could not create command link at $path"
            return 1
        fi
    }

    _apx_recover_rc_transaction() {
        local record="$canonical/.home-compat-bashrc.pending"
        local version target saved staged original_inode staged_inode extra='' record_inode
        [[ -e "$record" || -L "$record" ]] || return 0
        # Never source recovery metadata or treat an arbitrary backup as ours.
        if [[ -L "$record" || ! -f "$record" || ! -O "$record" \
            || "$(stat -c '%h:%a' -- "$record" 2>/dev/null)" != 1:600 ]]; then
            _apx_compat_note "preserving unexpected Bash recovery record at $record; Bash setup skipped"
            return 1
        fi
        record_inode=$(stat -c '%d:%i' -- "$record") || return 1
        if ! {
            IFS= read -r -d '' version && IFS= read -r -d '' target \
                && IFS= read -r -d '' saved && IFS= read -r -d '' staged \
                && IFS= read -r -d '' original_inode && IFS= read -r -d '' staged_inode \
                && ! IFS= read -r -d '' extra && [[ -z "$extra" ]]
        } < "$record" \
            || [[ "$version" != APEXAI_BASHRC_V1 || "$target" != /* \
                || "${staged%/*}" != "${target%/*}" || "${staged##*/}" != .apexai-bashrc.* \
                || ! "$staged_inode" =~ ^[0-9]+:[0-9]+$ ]] \
            || { [[ -n "$saved" ]] \
                && [[ "${saved%/*}" != "${target%/*}" || "$saved" != "$target".bk.* \
                    || ! "$original_inode" =~ ^[0-9]+:[0-9]+$ ]]; } \
            || { [[ -z "$saved" && -n "$original_inode" ]]; }; then
            _apx_compat_note "preserving invalid Bash recovery record at $record; Bash setup skipped"
            return 1
        fi
        # A crash before activation leaves two names for the live source inode.
        # After activation (or a user replacement), the backup is the surviving
        # original and must be kept. A new symlink to that backup is kept too.
        if [[ -n "$saved" && ! -L "$saved" && -f "$saved" && -O "$saved" \
            && ! -L "$target" && "$saved" -ef "$target" \
            && "$(stat -c '%d:%i' -- "$saved" 2>/dev/null)" == "$original_inode" ]]; then
            rm -f -- "$saved" || return 1
        fi
        if [[ ! -L "$staged" && -f "$staged" && -O "$staged" \
            && "$(stat -c '%d:%i' -- "$staged" 2>/dev/null)" == "$staged_inode" ]]; then
            rm -f -- "$staged" || return 1
        fi
        [[ ! -L "$record" && "$(stat -c '%d:%i' -- "$record" 2>/dev/null)" == "$record_inode" ]] || return 1
        rm -f -- "$record" || return 1
        [[ -z "${1:-}" ]] || _apx_compat_note 'recovered interrupted Bash compatibility setup; checking current shell configuration'
    }

    _apx_record_rc_transaction() {
        local target=$1 saved=$2 original_inode=$3 record_inode staged_inode
        local record="$canonical/.home-compat-bashrc.pending"
        staged_inode=$(stat -c '%d:%i' -- "$rc_tmp") || return 1
        rc_record_tmp=$(mktemp "$canonical/.home-compat-record.XXXXXXXX") || return 1
        if ! printf '%s\0' APEXAI_BASHRC_V1 "$target" "$saved" "$rc_tmp" \
            "$original_inode" "$staged_inode" > "$rc_record_tmp"; then
            return 1
        fi
        record_inode=$(stat -c '%d:%i' -- "$rc_record_tmp") || return 1
        if ! mv -T -n -- "$rc_record_tmp" "$record" \
            || [[ -e "$rc_record_tmp" || -L "$rc_record_tmp" || -L "$record" ]] \
            || [[ "$(stat -c '%d:%i' -- "$record" 2>/dev/null)" != "$record_inode" ]]; then
            _apx_compat_note "cannot record Bash recovery state at $record; Bash setup skipped"
            return 1
        fi
        rc_record_tmp=''
        rc_record_created=1
    }

    _apx_update_bashrc() {
        local rc="$HOME/.bashrc" target="$HOME/.bashrc" saved='' original_id='' staged_id=''
        local original_data_id='' original_inode=''
        local begin='# >>> APEXAI grok compatibility >>>' end='# <<< APEXAI grok compatibility <<<'
        _apx_recover_rc_transaction report || return 0
        if [[ -L "$rc" ]]; then
            target=$(readlink -f -- "$rc") || target=''
            if [[ -z "$target" || ! -f "$target" ]]; then
                _apx_compat_note "preserving dangling or non-file shell link at $rc; Bash setup skipped"
                return 0
            fi
        fi
        if [[ -e "$target" ]]; then
            if [[ ! -f "$target" || ! -O "$target" || ! -w "$target" \
                || "$(stat -c '%h' -- "$target" 2>/dev/null)" != 1 ]]; then
                _apx_compat_note "preserving read-only, shared, or non-file shell configuration at $rc; Bash setup skipped"
                return 0
            fi
            # A partial/duplicated managed block is reported rather than hidden
            # behind an append that could alter user shell parsing.
            if grep -Fq "$begin" "$target" || grep -Fq "$end" "$target"; then
                if [[ "$(grep -Fxc "$begin" "$target")" != 1 \
                    || "$(grep -Fxc "$end" "$target" || true)" != 1 ]] \
                    || [[ "$(sed -n '/^# >>> APEXAI grok compatibility >>>$/,/^# <<< APEXAI grok compatibility <<<$/{p;}' "$target")" != "$(_apx_bashrc_block)" ]]; then
                    _apx_compat_note "preserving altered, incomplete, or repeated compatibility block in $rc"
                fi
                return 0
            fi
            saved=$(_apx_backup_name "$target") || return 0
        elif [[ ! -w "$(dirname "$target")" ]]; then
            _apx_compat_note "cannot create $rc; Bash setup skipped"
            return 0
        fi
        rc_tmp=$(mktemp "$(dirname "$target")/.apexai-bashrc.XXXXXXXX") || return 0
        if [[ -n "$saved" ]]; then
            original_inode=$(stat -c '%d:%i' -- "$target") || return 0
        fi
        # Publish the owned paths and inode identities before adding a hard
        # link. SIGKILL cannot run EXIT traps; the next locked launch can.
        _apx_record_rc_transaction "$target" "$saved" "$original_inode" || return 0
        if [[ -n "$saved" ]]; then
            # Retain the original inode: an editor writing through an open FD
            # during activation must leave its bytes in the shell backup.
            if ! ln -T -- "$target" "$saved" || [[ ! "$target" -ef "$saved" ]]; then
                _apx_compat_note "cannot back up $rc; Bash setup skipped"
                return 0
            fi
            rc_saved=$saved
            rc_target=$target
            original_id=$(stat -c '%d:%i:%s:%y:%z:%a:%u:%g:%h' -- "$target") || return 0
            original_data_id=$(stat -c '%d:%i:%s:%y:%a:%u:%g' -- "$target") || return 0
            if ! cp -p -- "$saved" "$rc_tmp"; then
                _apx_compat_note "cannot stage $rc; Bash setup skipped"
                return 0
            fi
            # Retire only the exact PATH line owned by the existing installer.
            # GNU sed preserves a missing final newline in all unrelated bytes.
            # shellcheck disable=SC2016
            if ! sed '/^# ApexAI CLI$/{n; /^export PATH="\$HOME\/\.apexai\/bin:\$PATH"$/d;}' \
                "$saved" > "$rc_tmp"; then
                return 0
            fi
        fi
        if ! { printf '\n'; _apx_bashrc_block; } >> "$rc_tmp"; then
            _apx_compat_note "cannot write Bash compatibility setup; original $rc is preserved"
            return 0
        fi
        if ! bash -n "$rc_tmp" 2>/dev/null; then
            _apx_compat_note "preserving $rc: updated Bash configuration did not pass syntax validation"
            return 0
        fi
        if [[ -n "$saved" ]]; then
            if [[ "$(readlink -f -- "$rc" 2>/dev/null)" != "$target" \
                || "$(stat -c '%d:%i:%s:%y:%z:%a:%u:%g:%h' -- "$target" 2>/dev/null)" != "$original_id" ]] \
                || [[ ! "$target" -ef "$saved" ]]; then
                _apx_compat_note "preserving concurrent edits to $rc; Bash setup will retry next launch"
                return 0
            fi
        elif [[ -e "$rc" || -L "$rc" ]]; then
            _apx_compat_note "preserving concurrently created $rc; Bash setup will retry next launch"
            return 0
        fi
        staged_id=$(stat -c '%d:%i' -- "$rc_tmp") || return 0
        local -a move_options=(-T)
        [[ -n "$saved" ]] || move_options+=(-n)
        if ! mv "${move_options[@]}" -- "$rc_tmp" "$target" \
            || [[ -e "$rc_tmp" || -L "$rc_tmp" ]] \
            || [[ "$(stat -c '%d:%i' -- "$target" 2>/dev/null)" != "$staged_id" ]]; then
            _apx_compat_note "could not activate Bash compatibility setup; original $rc is preserved"
            return 0
        fi
        rc_tmp=''
        rc_saved=''
        if [[ -n "$saved" && "$(stat -c '%d:%i:%s:%y:%a:%u:%g' -- "$saved" 2>/dev/null)" != "$original_data_id" ]]; then
            _apx_compat_note "late in-place edits or permission changes to $rc remain saved at $saved; review that backup"
        fi
    }

    _apx_link_home
    if [[ -L "$canonical/bin" || ( -e "$canonical/bin" && ! -d "$canonical/bin" ) ]]; then
        _apx_compat_note "preserving unexpected command directory at $canonical/bin; Bash setup skipped"
        return 0
    fi
    if ! mkdir -p -- "$canonical/bin"; then
        _apx_compat_note "cannot create command directory at $canonical/bin; Bash setup skipped"
        return 0
    fi
    _apx_command_link "$launcher" "$canonical/bin/apexai" || return 0
    _apx_command_link apexai "$canonical/bin/grok" || return 0
    _apx_update_bashrc
)
