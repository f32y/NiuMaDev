# NiuMaDev Bash shell integration: FinalTerm OSC 133 + OSC 7 + ;K marks.
# Compatible with macOS bash 3.2 and modern GNU bash.

# Clear the echoed bootstrap line before running user startup files.
printf '\033[H\033[2J\033[3J'

if [ -n "${NMD_SAVED_HISTCONTROL+x}" ]; then
  HISTCONTROL=$NMD_SAVED_HISTCONTROL
  export HISTCONTROL
else
  unset HISTCONTROL
fi
unset NMD_SAVED_HISTCONTROL

if shopt -q login_shell; then
  [ -r /etc/profile ] && . /etc/profile
  for __nmd_profile in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
    if [ -r "$__nmd_profile" ]; then
      . "$__nmd_profile"
      break
    fi
  done
  unset __nmd_profile
else
  [ -r /etc/bash.bashrc ] && . /etc/bash.bashrc
  [ -r "$HOME/.bashrc" ] && . "$HOME/.bashrc"
fi

__nmd_in_prompt=1

__nmd_report_cwd() {
  case "${OSTYPE:-}" in
    msys*|cygwin*)
      local __nmd_win_pwd
      __nmd_win_pwd=$(pwd -W 2>/dev/null || cygpath -m "$PWD" 2>/dev/null || printf '%s' "$PWD")
      printf '\033]7;file:///%s\007' "$__nmd_win_pwd"
      ;;
    *)
      printf '\033]7;file://%s%s\007' "$HOSTNAME" "$PWD"
      ;;
  esac
}

__nmd_precmd() {
  local exit_code=$?

  __nmd_in_prompt=1
  __nmd_hist_next=$HISTCMD

  if [ -z "$__nmd_primed" ]; then
    __nmd_primed=1
    printf '\033]133;A\007\033]133;B\007\033]133;C\007'
  fi

  printf '\033]133;D;%s\007' "$exit_code"
  __nmd_report_cwd
  printf '\033]133;A\007'
}

__nmd_prompt_end_mark='\[\033]133;B\007\]'

__nmd_prompt_ready() {
  PS1="${PS1//"$__nmd_prompt_end_mark"/}$__nmd_prompt_end_mark"
  __nmd_in_prompt=
}

__nmd_previous_debug_trap=$(trap -p DEBUG)
__nmd_previous_debug_trap=${__nmd_previous_debug_trap#trap -- \'}
__nmd_previous_debug_trap=${__nmd_previous_debug_trap%\' DEBUG}

__nmd_preexec() {
  if [ -n "$__nmd_previous_debug_trap" ]; then
    eval "$__nmd_previous_debug_trap"
  fi

  if [ -n "$__nmd_in_prompt" ]; then
    return
  fi
  __nmd_in_prompt=1

  if [ "$BASH_COMMAND" = __nmd_precmd ]; then
    printf '\033]133;C;cmdline=\007'
    return
  fi

  local cmdline=
  if [ "$HISTCMD" = "$__nmd_hist_next" ]; then
    cmdline=$(HISTTIMEFORMAT= builtin history 1)
    cmdline=${cmdline#*$HISTCMD}
    cmdline=$(printf '%s' "${cmdline:2}" | base64 | tr -d '\n')
  fi

  if [ -n "$cmdline" ] && [ "${#cmdline}" -le 16000 ]; then
    printf '\033]133;C;cmdline=%s\007' "$cmdline"
  else
    printf '\033]133;C\007'
  fi
}

__nmd_announce_clear() {
  printf '\033]133;K\007'
}

clear() {
  __nmd_announce_clear
  command clear "$@"
}

PROMPT_COMMAND="__nmd_precmd${PROMPT_COMMAND:+; $PROMPT_COMMAND}; __nmd_prompt_ready"

trap '__nmd_preexec' DEBUG
