# NiuMaDev Bash shell integration: FinalTerm OSC 133 + OSC 7 + ;K marks.
# Compatible with macOS bash 3.2 and modern GNU bash.

# Clear the echoed bootstrap line before running user startup files.
printf '\033[H\033[2J\033[3J'

if [ -n "${NMT_SAVED_HISTCONTROL+x}" ]; then
  HISTCONTROL=$NMT_SAVED_HISTCONTROL
  export HISTCONTROL
else
  unset HISTCONTROL
fi
unset NMT_SAVED_HISTCONTROL

if shopt -q login_shell; then
  [ -r /etc/profile ] && . /etc/profile
  for __nmt_profile in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
    if [ -r "$__nmt_profile" ]; then
      . "$__nmt_profile"
      break
    fi
  done
  unset __nmt_profile
else
  [ -r /etc/bash.bashrc ] && . /etc/bash.bashrc
  [ -r "$HOME/.bashrc" ] && . "$HOME/.bashrc"
fi

__nmt_in_prompt=1

__nmt_report_cwd() {
  case "${OSTYPE:-}" in
    msys*|cygwin*)
      local __nmt_win_pwd
      __nmt_win_pwd=$(pwd -W 2>/dev/null || cygpath -m "$PWD" 2>/dev/null || printf '%s' "$PWD")
      printf '\033]7;file:///%s\007' "$__nmt_win_pwd"
      ;;
    *)
      printf '\033]7;file://%s%s\007' "$HOSTNAME" "$PWD"
      ;;
  esac
}

__nmt_precmd() {
  local exit_code=$?

  __nmt_in_prompt=1
  __nmt_hist_next=$HISTCMD

  if [ -z "$__nmt_primed" ]; then
    __nmt_primed=1
    printf '\033]133;A\007\033]133;B\007\033]133;C\007'
  fi

  printf '\033]133;D;%s\007' "$exit_code"
  __nmt_report_cwd
  printf '\033]133;A\007'
}

__nmt_prompt_end_mark='\[\033]133;B\007\]'

__nmt_prompt_ready() {
  PS1="${PS1//"$__nmt_prompt_end_mark"/}$__nmt_prompt_end_mark"
  __nmt_in_prompt=
}

__nmt_previous_debug_trap=$(trap -p DEBUG)
__nmt_previous_debug_trap=${__nmt_previous_debug_trap#trap -- \'}
__nmt_previous_debug_trap=${__nmt_previous_debug_trap%\' DEBUG}

__nmt_preexec() {
  if [ -n "$__nmt_previous_debug_trap" ]; then
    eval "$__nmt_previous_debug_trap"
  fi

  if [ -n "$__nmt_in_prompt" ]; then
    return
  fi
  __nmt_in_prompt=1

  if [ "$BASH_COMMAND" = __nmt_precmd ]; then
    printf '\033]133;C;cmdline=\007'
    return
  fi

  local cmdline=
  if [ "$HISTCMD" = "$__nmt_hist_next" ]; then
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

__nmt_announce_clear() {
  printf '\033]133;K\007'
}

clear() {
  __nmt_announce_clear
  command clear "$@"
}

PROMPT_COMMAND="__nmt_precmd${PROMPT_COMMAND:+; $PROMPT_COMMAND}; __nmt_prompt_ready"

trap '__nmt_preexec' DEBUG
