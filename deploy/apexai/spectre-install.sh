#!/usr/bin/env bash
# Install ApexAI and retain the old Spectre command locations.
[[ $- == *x* ]] && set +x
set -euo pipefail

apexai_installer=/x/eng/apex/apexai/install.sh
spectre_launcher=/u/redacted.invalid/tools/spectre/spectre
if [[ ! -r "$apexai_installer" || ! -x "$spectre_launcher" ]]; then
    printf 'spectre: ApexAI installation requires the shared NFS launchers\n' >&2
    exit 1
fi

printf 'Spectre is retired; installing ApexAI and compatibility commands.\n' >&2
bash "$apexai_installer"

spectre_home=${SPECTRE_HOME:-$HOME/.spectre}
for install_dir in "$HOME/.apexai/bin" "$spectre_home/bin"; do
    mkdir -p "$install_dir"
    command_link=$install_dir/spectre
    if [[ -L "$command_link" && "$command_link" -ef "$spectre_launcher" ]]; then
        continue
    fi
    if [[ -e "$command_link" || -L "$command_link" ]]; then
        printf 'spectre: ApexAI installed; preserving existing command at %s\n' "$command_link" >&2
        exit 1
    fi
    # Never replace a personal command or a path created by another installer.
    if ! ln -sT -- "$spectre_launcher" "$command_link" \
        && [[ ! -L "$command_link" || ! "$command_link" -ef "$spectre_launcher" ]]; then
        printf 'spectre: could not create compatibility command at %s\n' "$command_link" >&2
        exit 1
    fi
done
printf 'Use apexai. Existing spectre commands now launch ApexAI.\n' >&2
