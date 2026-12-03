# hotl completion for bash — the ':' prefix plugin is zsh-only today (hotl init zsh)
# Subcommands: watch fleet doctor config resume acp bg attach approve serve setup sessions gc mcp plugins skills workflows update init export stats schema features help version
_hotl_sessions() {
  hotl __sessions 2>/dev/null | cut -f1
}

_hotl() {
  local cur prev
  COMPREPLY=()
  cur="${COMP_WORDS[COMP_CWORD]}"
  prev="${COMP_WORDS[COMP_CWORD-1]}"
  local subcommands="watch doctor config resume acp bg attach approve setup sessions gc mcp plugins skills workflows update init export stats schema features help version"
  local globals="-p --print --json --json-schema --goal --plan --ephemeral --shell-trace --sandbox -w --worktree --no-worktree --search -r --resume --fork-from --keep --keep-turns -n --name --version --help"
  case "$prev" in
    -r|--resume|--fork-from|resume|export|rm)
      COMPREPLY=( $(compgen -W "$(_hotl_sessions)" -- "$cur") ); return ;;
    attach)
      COMPREPLY=( $(compgen -W "--json $(_hotl_sessions)" -- "$cur") ); return ;;
    --json-schema|--shell-trace)
      COMPREPLY=( $(compgen -f -- "$cur") ); return ;;
    --sandbox)
      COMPREPLY=( $(compgen -W "container-sandbox" -- "$cur") ); return ;;
    init) COMPREPLY=( $(compgen -W "zsh bash fish" -- "$cur") ); return ;;
    config) COMPREPLY=( $(compgen -W "show path" -- "$cur") ); return ;;
    mcp) COMPREPLY=( $(compgen -W "list show add untrust test" -- "$cur") ); return ;;
    skills|plugins) COMPREPLY=( $(compgen -W "list add update remove" -- "$cur") ); return ;;
    workflows) COMPREPLY=( $(compgen -W "list show check" -- "$cur") ); return ;;
  esac
  local sub="${COMP_WORDS[1]}"
  case "$sub" in
    bg) COMPREPLY=( $(compgen -W "--resume -n --name -w --worktree" -- "$cur") ); return ;;
    sessions) COMPREPLY=( $(compgen -W "rm --json --here -n --all --yes --dry-run --with-descendants" -- "$cur") ); return ;;
    gc) COMPREPLY=( $(compgen -W "--dry-run --days --keep -y --yes" -- "$cur") ); return ;;
    export) COMPREPLY=( $(compgen -W "--md --html $(_hotl_sessions)" -- "$cur") ); return ;;
    stats) COMPREPLY=( $(compgen -W "--days --json" -- "$cur") ); return ;;
    config) COMPREPLY=( $(compgen -W "--json" -- "$cur") ); return ;;
    schema) COMPREPLY=( $(compgen -W "json-stream acp" -- "$cur") ); return ;;
    features) COMPREPLY=( $(compgen -W "--md" -- "$cur") ); return ;;
    update) COMPREPLY=( $(compgen -W "--check -y --yes --version" -- "$cur") ); return ;;
    workflows) COMPREPLY=( $(compgen -W "--mermaid" -- "$cur") ); return ;;
  esac
  if [[ $COMP_CWORD -eq 1 ]]; then
    COMPREPLY=( $(compgen -W "$subcommands $globals" -- "$cur") )
  else
    COMPREPLY=( $(compgen -W "$globals" -- "$cur") )
  fi
}
complete -F _hotl hotl
