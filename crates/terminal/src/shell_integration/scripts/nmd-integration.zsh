# NiuMaDev Zsh shell integration: FinalTerm OSC 133 + OSC 7 + ;K marks.
# Started with NO_RCS, ZLE disabled, and HIST_IGNORE_SPACE, then sourced via a
# leading-space line placed in the PTY input queue with ECHO disabled.

unsetopt histignorespace
setopt zle

# Replay user startup files in zsh's normal order at top level so local
# declarations and prompt frameworks apply directly to the session.
__nmd_zdotdir=${ZDOTDIR:-$HOME}
[[ -r $__nmd_zdotdir/.zshenv ]] && source $__nmd_zdotdir/.zshenv

__nmd_zdotdir=${ZDOTDIR:-$HOME}
if [[ -o login ]]; then
  [[ -r /etc/zprofile ]] && source /etc/zprofile
  [[ -r $__nmd_zdotdir/.zprofile ]] && source $__nmd_zdotdir/.zprofile
  __nmd_zdotdir=${ZDOTDIR:-$HOME}
fi

[[ -r /etc/zshrc ]] && source /etc/zshrc
[[ -r $__nmd_zdotdir/.zshrc ]] && source $__nmd_zdotdir/.zshrc

__nmd_zdotdir=${ZDOTDIR:-$HOME}
if [[ -o login ]]; then
  [[ -r /etc/zlogin ]] && source /etc/zlogin
  [[ -r $__nmd_zdotdir/.zlogin ]] && source $__nmd_zdotdir/.zlogin
fi
unset __nmd_zdotdir

autoload -Uz add-zsh-hook

__nmd_report_cwd() {
  printf '\033]7;file://%s%s\007' "$HOST" "$PWD"
}

__nmd_prompt_end_mark=$'%{\033]133;B\007%}'

__nmd_precmd() {
  local exit_code=$?

  if [[ -z "$__nmd_primed" ]]; then
    __nmd_primed=1
    printf '\033]133;A\007\033]133;B\007\033]133;C\007'
  elif [[ -z "$__nmd_command_started" ]]; then
    printf '\033]133;C;cmdline=\007'
  fi
  __nmd_command_started=

  printf '\033]133;D;%s\007' "$exit_code"
  __nmd_report_cwd
  printf '\033]133;A\007'

  PS1="${PS1//"$__nmd_prompt_end_mark"/}$__nmd_prompt_end_mark"

  if [[ -n "${RPROMPT-}" ]]; then
    RPROMPT="${RPROMPT//"$__nmd_prompt_end_mark"/}$__nmd_prompt_end_mark"
  fi
}

__nmd_preexec() {
  __nmd_command_started=1
  local cmdline
  cmdline=$(printf '%s' "$1" | base64 | tr -d '\n')
  if (( ${#cmdline} > 16000 )); then
    printf '\033]133;C\007'
  else
    printf '\033]133;C;cmdline=%s\007' "$cmdline"
  fi
}

add-zsh-hook precmd __nmd_precmd
add-zsh-hook preexec __nmd_preexec

__nmd_announce_clear() {
  printf '\033]133;K\007'
}

clear() {
  __nmd_announce_clear
  command clear "$@"
}

__nmd_clear_screen() {
  __nmd_announce_clear
  zle .clear-screen
}

zle -N clear-screen __nmd_clear_screen
