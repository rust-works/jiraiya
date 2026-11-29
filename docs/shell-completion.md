# Shell completion

`jiraiya completions <shell>` prints a completion script for `bash`, `zsh`,
`fish`, `powershell` or `elvish`. The script is generated from the commands and
flags of the binary that runs it. The command is left out of `jiraiya --help`
and listed by `jiraiya help-all`.

Scripts installed as files do not change when jiraiya is upgraded: generate them
again. The recipes that run `jiraiya completions` at shell start stay current.

## Bash

For your user, in `~/.bashrc`:

```bash
eval "$(jiraiya completions bash)"
```

For every user, with the `bash-completion` package installed:

```bash
jiraiya completions bash | sudo tee /etc/bash_completion.d/jiraiya > /dev/null
```

## Zsh

Zsh loads completion functions from the directories in `$fpath`, from files
named after the command with a leading underscore. Use a directory you own:

```bash
mkdir -p ~/.zsh/completions
jiraiya completions zsh > ~/.zsh/completions/_jiraiya
```

Then, in `~/.zshrc`, add the directory **before** `compinit` runs:

```zsh
fpath=(~/.zsh/completions $fpath)
autoload -Uz compinit && compinit
```

Open a new shell, or run `exec zsh`.

With Oh My Zsh, whose `~/.oh-my-zsh/completions` is already on `$fpath`:

```bash
mkdir -p ~/.oh-my-zsh/completions
jiraiya completions zsh > ~/.oh-my-zsh/completions/_jiraiya
```

If nothing completes:

- Run `echo $fpath` and check that the directory is listed and that the
  `fpath=` line comes before `compinit`.
- Clear the completion cache and start again: `rm -f ~/.zcompdump*; exec zsh`.

## Fish

Fish loads `~/.config/fish/completions/<command>.fish` by itself:

```fish
jiraiya completions fish > ~/.config/fish/completions/jiraiya.fish
```

## PowerShell

For the current session:

```powershell
jiraiya completions powershell | Out-String | Invoke-Expression
```

For every session, add that line to your profile, then open a new shell:

```powershell
Add-Content $PROFILE 'jiraiya completions powershell | Out-String | Invoke-Expression'
```

## Elvish

Save the script as a module:

```bash
mkdir -p ~/.config/elvish/lib
jiraiya completions elvish > ~/.config/elvish/lib/jiraiya.elv
```

and load it in `~/.config/elvish/rc.elv`:

```text
use jiraiya
```
