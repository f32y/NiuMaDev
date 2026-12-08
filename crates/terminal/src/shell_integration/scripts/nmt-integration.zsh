# NiumaTerm Zsh shell integration: FinalTerm OSC 133 + OSC 7 + ;K marks.
# Started with NO_RCS, ZLE disabled, and HIST_IGNORE_SPACE, then sourced via a
# leading-space line placed in the PTY input queue with ECHO disabled.

unsetopt histignorespace
setopt zle

# Replay user startup files in zsh's normal order at top level so local
# declarations and prompt frameworks apply directly to the session.
__nmt_zdotdir=${ZDOTDIR:-$HOME}
[[ -r $__nmt_zdotdir/.zshenv ]] && source $__nmt_zdotdir/.zshenv

__nmt_zdotdir=${ZDOTDIR:-$HOME}
if [[ -o login ]]; then
  [[ -r /etc/zprofile ]] && source /etc/zprofile
  [[ -r $__nmt_zdotdir/.zprofile ]] && source $__nmt_zdotdir/.zprofile
  __nmt_zdotdir=${ZDOTDIR:-$HOME}
fi

[[ -r /etc/zshrc ]] && source /etc/zshrc
[[ -r $__nmt_zdotdir/.zshrc ]] && source $__nmt_zdotdir/.zshrc

__nmt_zdotdir=${ZDOTDIR:-$HOME}
if [[ -o login ]]; then
  [[ -r /etc/zlogin ]] && source /etc/zlogin
  [[ -r $__nmt_zdotdir/.zlogin ]] && source $__nmt_zdotdir/.zlogin
fi
unset __nmt_zdotdir

autoload -Uz add-zsh-hook

__nmt_report_cwd() {
  printf '\033]7;file://%s%s\007' "$HOST" "$PWD"
}

__nmt_prompt_end_mark=$'%{\033]133;B\007%}'

__nmt_precmd() {
  local exit_code=$?

  if [[ -z "$__nmt_primed" ]]; then
    __nmt_primed=1
    printf '\033]133;A\007\033]133;B\007\033]133;C\007'
  elif [[ -z "$__nmt_command_started" ]]; then
    printf '\033]133;C;cmdline=\007'
  fi
  __nmt_command_started=

  printf '\033]133;D;%s\007' "$exit_code"
  __nmt_report_cwd
  printf '\033]133;A\007'

  PS1="${PS1//"$__nmt_prompt_end_mark"/}$__nmt_prompt_end_mark"

  if [[ -n "${RPROMPT-}" ]]; then
    RPROMPT="${RPROMPT//"$__nmt_prompt_end_mark"/}$__nmt_prompt_end_mark"
  fi
}

__nmt_preexec() {
  __nmt_command_started=1
  local cmdline
  cmdline=$(printf '%s' "$1" | base64 | tr -d '\n')
  if (( ${#cmdline} > 16000 )); then
    printf '\033]133;C\007'
  else
    printf '\033]133;C;cmdline=%s\007' "$cmdline"
  fi
}

add-zsh-hook precmd __nmt_precmd
add-zsh-hook preexec __nmt_preexec

__nmt_announce_clear() {
  printf '\033]133;K\007'
}

clear() {
  __nmt_announce_clear
  command clear "$@"
}

__nmt_clear_screen() {
  __nmt_announce_clear
  zle .clear-screen
}

zle -N clear-screen __nmt_clear_screen
