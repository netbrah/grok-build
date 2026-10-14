# zellij on the SCS boxes

zellij is a terminal multiplexer. A zellij session keeps running on the server after your ssh connection drops (Zscaler, laptop sleep, closed lid). You ssh back in and reattach, and everything is where you left it, including a running ApexAI.

Everything runs on the Linux box. **Nothing to install on your Mac.**

This directory is shared over NFS. The `zellij` binary here is a static build (zellij 0.44.3), so it runs on any of the SCS hosts with no `dnf` and no sudo. It is not in the RHEL 9 repos.

## Quick start

Just run `apexai`. The shared launcher now starts every interactive run inside its own persistent zellij session named `apex-<date>-<time>`. There is nothing to install for this.

To get the `zellij` command on your PATH (for `zellij ls` and `zellij attach`), run once, in bash or csh:

```
/x/eng/apex/apexai/zellij/install-zellij.sh
```

Then open a new ssh session, or run `source ~/.bashrc` (bash) or `source ~/.cshrc` (csh). The installer reuses the same PATH setup as the ApexAI installer, so if `apexai` works for you, so will this.

`apexai` does not start a session for headless or informational use: no terminal (pipes, scripts), `-p`, `--help`, `--version`, or subcommands such as `models` and `mcp`. Those run exactly as before. If zellij cannot start, you get plain apex.

To turn it off: `APEXAI_NO_ZELLIJ=1 apexai`, or `touch ~/.no-zellij` to disable it for good (`rm` the file to turn it back on). `apexai-zj` still works as an explicit command, with the same behavior.

Already inside zellij? It opens a new nested session; you do not need to leave your current one.

## Using it

| You want to | Do this |
| --- | --- |
| Leave apex running and log out | `Ctrl-o` then `d` (detach). Closing the terminal or losing ssh does the same. |
| Come back later | `zellij ls`, then `zellij attach apex-20261012-143000` |
| See what is running | `zellij ls` |
| End a session for good | `zellij kill-session NAME` (or exit the shell in the pane) |
| Clean up dead sessions | `zellij delete-all-sessions` |

Sessions live on the host you started them on. `zellij ls` only shows that host's sessions, so note which box you were on. Your home is shared over NFS, but the running processes are not.

When ApexAI exits you land in a normal shell in the same pane, so the session stays open. Exit that shell to end the session.

## Optional: attach on every ssh login

If you want every ssh login to drop you into a persistent session (not just when you run `apexai-zj`):

```
/x/eng/apex/apexai/zellij/install-zellij.sh --login-attach
```

This adds a clearly marked block to `~/.bashrc` (and `~/.cshrc` / `~/.tcshrc` if you have them). It attaches to a session called `main`, creating it the first time. Details:

- Only interactive ssh logins with a real terminal are affected. `scp`, `rsync`, `ssh host cmd` and scripts are not.
- If zellij fails to start you get your normal shell.
- `touch ~/.no-zellij` turns it off without editing anything. `rm ~/.no-zellij` turns it back on.
- To remove it: `install-zellij.sh --remove-login-attach`.
- Set `APEXAI_ZJ_SESSION=work` in your environment to use a different session name.

If you already have your own zellij block in `~/.bashrc`, remove it before using `--login-attach`, or you will have two.

## csh / tcsh

Both work. The installer writes the csh form of the block when `~/.cshrc` or `~/.tcshrc` exists. The scripts themselves are bash, so nothing about your login shell has to change. `apexai-zj` works from csh as is.

## Your Mac

Nothing required. Optional: if your ssh connection drops often, add this to `~/.ssh/config` on your Mac so it notices a dead link sooner and gives you your prompt back:

```
Host scs scs2 scs3
    ServerAliveInterval 30
    ServerAliveCountMax 4
```

## Troubleshooting

**`zellij ls` shows nothing after I reconnected.** You are probably on a different SCS host than before. Try the other one.

**The session died when I logged out.** zellij needs user lingering so systemd does not clean up after you. `zellij-session` turns it on for you. Check with `loginctl show-user $USER -p Linger`. It should say `Linger=yes`. If not, run `loginctl enable-linger $USER`.

**Keys do not work (Alt-arrows, etc.).** zellij uses `Ctrl-o` for session commands, `Ctrl-p` for panes, `Ctrl-t` for tabs. The status bar at the bottom shows what is available. Your own settings go in `~/.config/zellij/config.kdl`.

**I want to undo everything.** `install-zellij.sh --remove-login-attach`, then `rm ~/.apexai/bin/zellij ~/.apexai/bin/apexai-zj`. Kill your sessions with `zellij kill-session NAME`.

## What is in this directory

| File | Purpose |
| --- | --- |
| `zellij` | the static binary |
| `install-zellij.sh` | per-user setup (links, optional login block) |
| `apexai-zj` | runs ApexAI in its own persistent session; `apexai.sh` calls it on every launch |
| `zellij-session` | attach-or-create helper used by the login block |
