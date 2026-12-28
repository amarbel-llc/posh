//! Embedded shell completion scripts (ported from zmx's completions.zig,
//! adapted to posh's command set including the remote commands).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
}

impl Shell {
    pub fn from_str(s: &str) -> Option<Shell> {
        match s {
            "bash" => Some(Shell::Bash),
            "zsh" => Some(Shell::Zsh),
            "fish" => Some(Shell::Fish),
            _ => None,
        }
    }

    pub fn script(self) -> &'static str {
        match self {
            Shell::Bash => BASH_COMPLETIONS,
            Shell::Zsh => ZSH_COMPLETIONS,
            Shell::Fish => FISH_COMPLETIONS,
        }
    }
}

const BASH_COMPLETIONS: &str = r#"_posh_cmdline_group() {
  # The effective group for a remote query: -g/--group on the command line,
  # else $POSH_GROUP, else "default" (mirrors posh's own resolution).
  local i=1
  while [[ $i -lt ${#COMP_WORDS[@]} ]]; do
    if [[ "${COMP_WORDS[$i]}" == "-g" || "${COMP_WORDS[$i]}" == "--group" ]]; then
      echo "${COMP_WORDS[$((i+1))]}"
      return
    fi
    ((i++))
  done
  echo "${POSH_GROUP:-default}"
}

_posh_remote_sessions() {
  # Remote session names for host:<Tab>, via a short-TTL cache so repeated
  # tabs are instant and a dead host stalls at most once per window. The
  # 2s connect timeout and ~30s TTL are tuning levers (FDR 0001). A
  # non-default group (#98) is scoped with -g and keyed into the cache, so
  # `posh -g G host:` and `posh host:G/` list G's sessions, not the default.
  local host=$1 group=$2
  local cache_dir=${XDG_CACHE_HOME:-$HOME/.cache}/posh
  local cache=$cache_dir/sessions-$host
  local gflag=""
  if [[ -n "$group" && "$group" != "default" ]]; then
    gflag="-g $group"
    cache=$cache-$group
  fi
  if [ -z "$(find "$cache" -newermt '-30 seconds' 2>/dev/null)" ]; then
    mkdir -p "$cache_dir"
    ssh -o BatchMode=yes -o ConnectTimeout=2 "$host" posh $gflag list --short \
      >"$cache.new" 2>/dev/null && mv "$cache.new" "$cache"
  fi
  cat "$cache" 2>/dev/null
}

_posh_ssh_hosts() {
  # ssh config Host aliases (wildcard patterns dropped). Reads the user
  # config plus the common config.d/conf.d include layouts.
  command sed -n 's/^[[:space:]]*[Hh]ost[[:space:]]\{1,\}//p' \
    ~/.ssh/config ~/.ssh/config.d/* ~/.ssh/conf.d/* 2>/dev/null \
    | tr ' \t' '\n\n' | command grep -v '[*?!]' | sort -u
}

_posh_completions() {
  local cur prev words cword
  COMPREPLY=()
  cur="${COMP_WORDS[COMP_CWORD]}"
  prev="${COMP_WORDS[COMP_CWORD-1]}"

  local commands="attach start run detach detach-all groups tailnet list completions kill history server client mux agent version help"

  # Handle -g/--group flag
  if [[ "$prev" == "-g" || "$prev" == "--group" ]]; then
    local groups=$(posh groups 2>/dev/null | tr '\n' ' ')
    COMPREPLY=($(compgen -W "$groups" -- "$cur"))
    return 0
  fi

  # Find the subcommand (skip -g <group>)
  local subcmd=""
  local i=1
  while [[ $i -lt $COMP_CWORD ]]; do
    local word="${COMP_WORDS[$i]}"
    if [[ "$word" == "-g" || "$word" == "--group" ]]; then
      ((i+=2))
      continue
    fi
    if [[ "$word" != -* ]]; then
      subcmd="$word"
      break
    fi
    ((i++))
  done

  if [[ "$cur" == -* ]]; then
    local flags="-g --group"
    case "$subcmd" in
      attach|a) flags="$flags --detach" ;;
      start|s) flags="$flags --detach --ephemeral" ;;
      list|ls|l) flags="--short --json -j --include-system-sessions" ;;
      history|hi) flags="--vt" ;;
      server) flags="-p -4 -6" ;;
      client) flags="-4 -6" ;;
      # host:[group/]session namespace form (#67): detached remote spawn.
      *:*) flags="$flags --detach" ;;
    esac
    COMPREPLY=($(compgen -W "$flags" -- "$cur"))
    return 0
  fi

  if [[ -z "$subcmd" ]]; then
    # host:<Tab> — complete the host's session names (RFC 0001 namespace).
    # The group is taken from an embedded host:group/ segment, else the
    # command-line -g/$POSH_GROUP (#98), and names paste back accordingly.
    if [[ "$cur" == ?*:* && "$cur" != \[* ]]; then
      local rhost="${cur%%:*}"
      local rrest="${cur#*:}"
      local rgroup rprefix
      if [[ "$rrest" == */* ]]; then
        rgroup="${rrest%%/*}"
        rprefix="$rhost:$rgroup/"
      else
        rgroup="$(_posh_cmdline_group)"
        rprefix="$rhost:"
      fi
      local rsessions=$(_posh_remote_sessions "$rhost" "$rgroup" | sed "s|^|$rprefix|" | tr '\n' ' ')
      COMPREPLY=($(compgen -W "$rsessions" -- "$cur"))
      return 0
    fi
    # The bare first argument is also the attach shorthand (session name)
    # and the mosh-style remote form (ssh config alias).
    local sessions=$(posh list --short 2>/dev/null | tr '\n' ' ')
    local hosts=$(_posh_ssh_hosts | tr '\n' ' ')
    local tailnet=$(posh tailnet 2>/dev/null | tr '\n' ' ')
    COMPREPLY=($(compgen -W "$commands $sessions $hosts $tailnet" -- "$cur"))
    return 0
  fi

  case "$subcmd" in
    attach|a|run|r|detach|d|kill|k|history|hi)
      local sessions=$(posh list --short 2>/dev/null | tr '\n' ' ')
      COMPREPLY=($(compgen -W "$sessions" -- "$cur"))
      ;;
    start|s)
      # Strict create (FDR 0015): the session NAME is usually new, so
      # existing local names are deliberately not offered — hosts (as
      # `host:` targets) and the `:+` auto-id sigil are.
      local hosts=$(_posh_ssh_hosts | sed 's/$/:/' | tr '\n' ' ')
      local tailnet=$(posh tailnet 2>/dev/null | sed 's/$/:/' | tr '\n' ' ')
      COMPREPLY=($(compgen -W "$hosts $tailnet :+" -- "$cur"))
      ;;
    completions|c)
      COMPREPLY=($(compgen -W "bash zsh fish" -- "$cur"))
      ;;
    list|ls|l)
      COMPREPLY=($(compgen -W "--short --json -j --include-system-sessions" -- "$cur"))
      ;;
    server)
      # Server verbs: new (default, mosh-server parity), relay (RFC 0008
      # single-model relay), agent (FDR 0014 agent-only mux remote).
      COMPREPLY=($(compgen -W "new relay agent" -- "$cur"))
      ;;
    mux)
      COMPREPLY=($(compgen -W "ls" -- "$cur"))
      ;;
    agent)
      COMPREPLY=($(compgen -W "status keep" -- "$cur"))
      ;;
    *)
      ;;
  esac
}

complete -o bashdefault -o default -F _posh_completions posh
"#;

const ZSH_COMPLETIONS: &str = r#"_posh() {
  local context state state_descr line
  typeset -A opt_args

  _arguments -C \
    '(-g --group)'{-g,--group}'[Session group]:group:_posh_groups' \
    '1: :->commands' \
    '2: :->args' \
    '*: :->trailing' \
    && return 0

  case $state in
    commands)
      # host:<Tab> / host:group/<Tab> — remote session names over the
      # namespace (#98; bash/fish had this, zsh did not). Handle it first
      # and stop, so the colon word isn't also offered as a local name.
      if [[ $words[CURRENT] == ?*:* && $words[CURRENT] != \[* ]]; then
        _posh_remote_sessions
        return 0
      fi
      # The bare first argument is also the attach shorthand (session
      # name) and the mosh-style remote form (ssh config alias or tailnet peer).
      _posh_sessions
      _posh_ssh_hosts
      _posh_tailnet_hosts
      local -a commands
      commands=(
        'attach:Attach to session, creating if needed'
        'start:Create a durable session and attach'
        'run:Send command without attaching'
        'detach:Detach all clients from current or named session'
        'detach-all:Detach all clients from all sessions in the group'
        'groups:List active session groups'
        'tailnet:List reachable Tailscale peer names'
        'list:List active sessions in group'
        'completions:Shell completion scripts'
        'kill:Kill a session'
        'history:Output session scrollback'
        'mux:Per-destination mux endpoint status'
        'agent:The forwarded agent: whether it works here (status), or keep it served on a host (keep)'
        'server:Start a roaming remote server'
        'client:Connect to a posh server over UDP'
        'version:Show version'
        'help:Show help message'
      )
      _describe 'command' commands
      ;;
    args)
      case $words[2] in
        attach|a)
          if [[ $words[CURRENT] == -* ]]; then
            _values 'options' '--detach[Create session without attaching]'
          else
            _posh_sessions
          fi
          ;;
        detach|d|kill|k|run|r|history|hi)
          _posh_sessions
          ;;
        completions|c)
          _values 'shell' 'bash' 'zsh' 'fish'
          ;;
        list|ls|l)
          _values 'options' '--short' '--json' '-j' '--include-system-sessions'
          ;;
        server)
          # Server verbs: new (default), relay (RFC 0008), agent (FDR 0014
          # agent-only mux remote).
          _values 'server verb' 'new' 'relay' 'agent'
          ;;
        mux)
          _values 'mux verb' 'ls'
          ;;
        agent)
          _values 'agent verb' 'status' 'keep'
          ;;
        start|s)
          # Strict create: hosts (typed on toward `host:session`) and the
          # `:+` auto-id sigil; existing local names deliberately omitted.
          _posh_ssh_hosts
          _posh_tailnet_hosts
          compadd -- ':+'
          ;;
      esac
      ;;
    trailing)
      # host:[group/]session namespace form (#67): --detach after the target
      # requests a detached remote spawn.
      if [[ $words[2] == *:* ]]; then
        _values 'options' '--detach[Create the remote session without attaching]'
      fi
      ;;
  esac
}

_posh_groups() {
  local -a groups
  local output=$(posh groups 2>/dev/null)
  if [[ -n "$output" ]]; then
    groups+=(${(f)output})
  fi
  _describe 'group' groups
}

_posh_sessions() {
  local -a sessions

  local local_sessions=$(posh list --short 2>/dev/null)
  if [[ -n "$local_sessions" ]]; then
    sessions+=(${(f)local_sessions})
  fi

  _describe 'local session' sessions
}

_posh_cmdline_group() {
  # The effective group for a remote query: -g/--group on the command line,
  # else $POSH_GROUP, else "default" (mirrors posh's resolution).
  local i=1
  while (( i < CURRENT )); do
    if [[ $words[i] == "-g" || $words[i] == "--group" ]]; then
      echo ${words[i+1]}
      return
    fi
    (( i++ ))
  done
  echo ${POSH_GROUP:-default}
}

_posh_remote_sessions() {
  # host:<Tab> / host:group/<Tab> -> host:[group/]session names over a
  # BatchMode ssh, short-TTL cached (FDR 0001 levers). Group from an
  # embedded host:group/ segment, else the command-line -g/$POSH_GROUP
  # (#98); a non-default group is scoped with -g and keyed into the cache.
  local cur=$words[CURRENT]
  local host=${cur%%:*}
  local rest=${cur#*:}
  local group prefix
  if [[ $rest == */* ]]; then
    group=${rest%%/*}
    prefix="$host:$group/"
  else
    group=$(_posh_cmdline_group)
    prefix="$host:"
  fi
  local cache_dir=${XDG_CACHE_HOME:-$HOME/.cache}/posh
  local cache=$cache_dir/sessions-$host
  local -a gflag
  if [[ -n $group && $group != default ]]; then
    gflag=(-g $group)
    cache=$cache-$group
  fi
  if [[ -z $(find $cache -newermt '-30 seconds' 2>/dev/null) ]]; then
    mkdir -p $cache_dir
    ssh -o BatchMode=yes -o ConnectTimeout=2 $host posh $gflag list --short \
      >$cache.new 2>/dev/null && mv $cache.new $cache
  fi
  local -a names
  names=(${(f)"$(cat $cache 2>/dev/null)"})
  local -a targets
  local n
  for n in $names; do targets+=("$prefix$n"); done
  compadd -- $targets
}

_posh_ssh_hosts() {
  # ssh config Host aliases (wildcard patterns dropped). Reads the user
  # config plus the common config.d/conf.d include layouts.
  local -a hosts
  hosts=(${(f)"$(command sed -n 's/^[[:space:]]*[Hh]ost[[:space:]]\{1,\}//p' \
    ~/.ssh/config ~/.ssh/config.d/*(N) ~/.ssh/conf.d/*(N) 2>/dev/null \
    | tr ' \t' '\n\n' | command grep -v '[*?!]' | sort -u)"})
  _describe 'ssh host' hosts
}

_posh_tailnet_hosts() {
  # Tailscale peer names (MagicDNS), via `posh tailnet`. Empty without tailscale.
  local -a hosts
  local output=$(posh tailnet 2>/dev/null)
  if [[ -n "$output" ]]; then
    hosts=(${(f)output})
  fi
  _describe 'tailnet peer' hosts
}

compdef _posh posh
"#;

const FISH_COMPLETIONS: &str = r#"function __posh_subcommand
    # Print the active subcommand (first non-switch arg after `posh`,
    # skipping the global `-g <group>` / `--group <group>` pair).
    # Returns 1 if no subcommand has been typed yet.
    set -l tokens (commandline -opc)
    set -l i 2
    set -l n (count $tokens)
    while test $i -le $n
        switch $tokens[$i]
            case -g --group
                set i (math $i + 2)
            case '-*'
                set i (math $i + 1)
            case '*'
                echo $tokens[$i]
                return 0
        end
    end
    return 1
end

function __posh_subcommand_is
    contains -- (__posh_subcommand) $argv
end

function __posh_ssh_config_hosts
    # ssh config Host aliases (wildcard patterns dropped). Reads the user
    # config plus the common config.d/conf.d include layouts.
    for file in ~/.ssh/config ~/.ssh/config.d/* ~/.ssh/conf.d/*
        test -r $file; or continue
        string replace -rf '^\s*[Hh]ost\s+' '' <$file | string split ' ' | string match -rv '[*?!]'
    end | sort -u
end

function __posh_cmdline_group
    # The effective group for a remote query: -g/--group on the command
    # line, else $POSH_GROUP, else "default" (mirrors posh's resolution).
    set -l tokens (commandline -opc)
    set -l i 1
    set -l n (count $tokens)
    while test $i -le $n
        switch $tokens[$i]
            case -g --group
                test (math $i + 1) -le $n; and echo $tokens[(math $i + 1)]; and return
            end
        set i (math $i + 1)
    end
    if set -q POSH_GROUP
        echo $POSH_GROUP
    else
        echo default
    end
end

function __posh_remote_sessions
    # Remote session names for host:<Tab>, via a short-TTL cache so
    # repeated tabs are instant and a dead host stalls at most once per
    # window. The 2s connect timeout and ~30s TTL are tuning levers
    # (FDR 0001). A non-default group (#98) is scoped with -g and keyed
    # into the cache, so the right group's sessions are listed.
    set -l host $argv[1]
    set -l group $argv[2]
    set -l cache_dir $HOME/.cache/posh
    set -q XDG_CACHE_HOME; and set cache_dir $XDG_CACHE_HOME/posh
    set -l cache $cache_dir/sessions-$host
    set -l gflag
    if test -n "$group" -a "$group" != default
        set gflag -g $group
        set cache $cache-$group
    end
    if test -z "$(find $cache -newermt '-30 seconds' 2>/dev/null)"
        mkdir -p $cache_dir
        ssh -o BatchMode=yes -o ConnectTimeout=2 $host posh $gflag list --short >$cache.new 2>/dev/null
        and mv $cache.new $cache
    end
    cat $cache 2>/dev/null
end

function __posh_complete_remote_target
    # host:<Tab> / host:group/<Tab> -> host:[group/]session candidates
    # (RFC 0001 namespace). Group from an embedded host:group/ segment,
    # else the command-line -g/$POSH_GROUP (#98).
    set -l m (string match -r '^([^:\[]+):(.*)$' -- (commandline -ct)); or return
    set -l host $m[2]
    set -l rest $m[3]
    if string match -q '*/*' -- $rest
        set -l group (string split -m1 / $rest)[1]
        __posh_remote_sessions $host $group | string replace -r '^' "$host:$group/"
    else
        __posh_remote_sessions $host (__posh_cmdline_group) | string replace -r '^' "$host:"
    end
end

function __posh_start_hosts
    # Hosts for `posh start`, suffixed `:` so a completed host is typed on
    # toward `host:session` / `host:+` (mirrors the ph completion).
    begin
        __posh_ssh_config_hosts
        posh tailnet 2>/dev/null
    end | sort -u | string replace -r '$' ':'
end

complete -c posh -f

set -l subcommands attach start run detach detach-all groups tailnet list completions kill history server client mux agent version help
set -l no_subcmd "not __fish_seen_subcommand_from $subcommands"

complete -c posh -n $no_subcmd -s g -l group -d 'Session group' -r -a '(posh groups 2>/dev/null)'

complete -c posh -n $no_subcmd -a attach -d 'Attach to session, creating if needed'
complete -c posh -n $no_subcmd -a start -d 'Create a durable session and attach'
complete -c posh -n $no_subcmd -a run -d 'Send command without attaching'
complete -c posh -n $no_subcmd -a detach -d 'Detach all clients from current or named session'
complete -c posh -n $no_subcmd -a detach-all -d 'Detach all clients from all sessions in the group'
complete -c posh -n $no_subcmd -a groups -d 'List active session groups'
complete -c posh -n $no_subcmd -a tailnet -d 'List reachable Tailscale peer names'
complete -c posh -n $no_subcmd -a list -d 'List active sessions in group'
complete -c posh -n $no_subcmd -a completions -d 'Shell completion scripts'
complete -c posh -n $no_subcmd -a kill -d 'Kill a session'
complete -c posh -n $no_subcmd -a history -d 'Output session scrollback'
complete -c posh -n $no_subcmd -a mux -d 'Per-destination mux endpoint status'
complete -c posh -n $no_subcmd -a agent -d 'The forwarded agent: whether it works here (status), or keep it served on a host (keep)'
complete -c posh -n $no_subcmd -a server -d 'Start a roaming remote server'
complete -c posh -n $no_subcmd -a client -d 'Connect to a posh server over UDP'
complete -c posh -n $no_subcmd -a version -d 'Show version'
complete -c posh -n $no_subcmd -a help -d 'Show help message'

# The bare first argument is also the attach shorthand (session name) and
# the mosh-style remote form (ssh config alias); host:<Tab> completes the
# host's session names (RFC 0001 namespace).
complete -c posh -n $no_subcmd -a '(posh list --short 2>/dev/null)' -d 'Session'
complete -c posh -n $no_subcmd -a '(__posh_ssh_config_hosts)' -d 'ssh host'
complete -c posh -n $no_subcmd -a '(posh tailnet 2>/dev/null)' -d 'Tailnet peer'
complete -c posh -n $no_subcmd -a '(__posh_complete_remote_target)' -d 'Remote session'

complete -c posh -n "__fish_seen_subcommand_from attach run detach kill history" -a '(posh list --short 2>/dev/null)' -d 'Session name'

complete -c posh -n "__posh_subcommand_is attach a" -l detach -d 'Create session without attaching'

# Strict create (FDR 0015): flags, hosts (as `host:` targets), and the `:+`
# auto-id sigil; existing local names deliberately omitted — the name is new.
complete -c posh -n "__posh_subcommand_is start s" -l detach -d 'Create without attaching'
complete -c posh -n "__posh_subcommand_is start s" -l ephemeral -d 'Throwaway roaming shell (no daemon)'
complete -c posh -n "__posh_subcommand_is start s" -a '(__posh_start_hosts)' -d 'Host'
complete -c posh -n "__posh_subcommand_is start s" -a ':+' -d 'New auto-id session'

# host:[group/]session namespace form (#67): --detach requests a detached
# remote spawn after the target.
complete -c posh -n 'string match -q "*:*" -- (__posh_subcommand)' -l detach -d 'Create the remote session without attaching'

complete -c posh -n "__fish_seen_subcommand_from completions" -a 'bash zsh fish' -d 'Shell'

# Server verbs: new (default, mosh-server parity), relay (RFC 0008
# single-model relay), agent (FDR 0014 agent-only mux remote).
complete -c posh -n "__fish_seen_subcommand_from server" -a 'new relay agent' -d 'Server verb'

complete -c posh -n "__fish_seen_subcommand_from mux" -a ls -d 'Mux endpoint table (--raw: status lines)'
complete -c posh -n "__posh_subcommand_is agent" -a status -d 'One line: does the forwarded agent work here, and if not, why'
complete -c posh -n "__posh_subcommand_is agent" -a keep -d 'Keep the agent served on a host with no window open, for a time'
complete -c posh -n "__fish_seen_subcommand_from list" -l short -d 'Short output'
complete -c posh -n "__fish_seen_subcommand_from list" -l json -s j -d 'JSON output'
complete -c posh -n "__fish_seen_subcommand_from list" -l watch -s w -d 'Live-refresh the session table'
complete -c posh -n "__fish_seen_subcommand_from list" -l interval -d 'Watch refresh seconds' -r
complete -c posh -n "__fish_seen_subcommand_from list" -l include-system-sessions -d 'Show system sessions in the table'
complete -c posh -n "__fish_seen_subcommand_from history" -l vt -d 'VT escape stream output'
"#;

/// The `ph` front-door completion (FDR 0015). fish only for now (the prioritized
/// shell); bash is a follow-up. `None` for a shell without a ph script yet.
pub fn ph_script(shell: Shell) -> Option<&'static str> {
    match shell {
        Shell::Fish => Some(PH_FISH_COMPLETIONS),
        Shell::Bash => Some(PH_BASH_COMPLETIONS),
        Shell::Zsh => None,
    }
}

const PH_FISH_COMPLETIONS: &str = r#"function __ph_ssh_config_hosts
    for file in ~/.ssh/config ~/.ssh/config.d/* ~/.ssh/conf.d/*
        test -r $file; or continue
        string replace -rf '^\s*[Hh]ost\s+' '' <$file | string split ' ' | string match -rv '[*?!]'
    end | sort -u
end

function __ph_cmdline_group
    set -l tokens (commandline -opc)
    set -l i 1
    set -l n (count $tokens)
    while test $i -le $n
        switch $tokens[$i]
            case -g --group
                test (math $i + 1) -le $n; and echo $tokens[(math $i + 1)]; and return
        end
        set i (math $i + 1)
    end
    if set -q POSH_GROUP
        echo $POSH_GROUP
    else
        echo default
    end
end

function __ph_hosts
    # ssh config aliases + tailnet peers, each suffixed `:` so a completed host
    # becomes the `host:` form the ph grammar expects.
    begin
        __ph_ssh_config_hosts
        posh tailnet 2>/dev/null
    end | sort -u | string replace -r '$' ':'
end

function __ph_remote_sessions
    set -l host $argv[1]
    set -l group $argv[2]
    set -l cache_dir $HOME/.cache/posh
    set -q XDG_CACHE_HOME; and set cache_dir $XDG_CACHE_HOME/posh
    set -l cache $cache_dir/sessions-$host
    set -l gflag
    if test -n "$group" -a "$group" != default
        set gflag -g $group
        set cache $cache-$group
    end
    if test -z "$(find $cache -newermt '-30 seconds' 2>/dev/null)"
        mkdir -p $cache_dir
        # --complete: `name<TAB>summary` so the remote candidates carry their
        # activity as the description; the host: prefix (below) prepends to
        # the whole line, leaving the tab-summary intact.
        ssh -o BatchMode=yes -o ConnectTimeout=2 $host posh $gflag list --complete >$cache.new 2>/dev/null
        and mv $cache.new $cache
    end
    cat $cache 2>/dev/null
end

function __ph_complete_remote_target
    # host:<Tab> -> host:session candidates plus the host:+ new-session sigil.
    set -l m (string match -r '^([^:\[]+):(.*)$' -- (commandline -ct)); or return
    set -l host $m[2]
    set -l rest $m[3]
    if string match -q '*/*' -- $rest
        set -l group (string split -m1 / $rest)[1]
        __ph_remote_sessions $host $group | string replace -r '^' "$host:$group/"
    else
        __ph_remote_sessions $host (__ph_cmdline_group) | string replace -r '^' "$host:"
        echo "$host:+"
    end
end

# ph takes a single target token (no subcommands). Complete local session
# names, ssh/tailnet hosts (as `host:`), the remote session names after a
# `host:`, and the `:+` new-local-session sigil.
# `posh list --complete` emits `name<TAB>summary` (the RFC 0013 §5 activity
# label, else the launch command); fish renders the tab-separated summary as
# the candidate's description column. `-d` is a fallback for entries whose
# summary is empty (a live session running nothing notable).
complete -c ph -f
complete -c ph -s g -l group -d 'Session group' -r -a '(posh groups 2>/dev/null)'
complete -c ph -a '(posh list --complete 2>/dev/null)' -d 'Local session'
complete -c ph -a '(__ph_hosts)' -d 'Host'
complete -c ph -a '(__ph_complete_remote_target)' -d 'Remote session'
complete -c ph -a ':+' -d 'New local auto-id session'
"#;

const PH_BASH_COMPLETIONS: &str = r#"_ph_cmdline_group() {
  local i=1
  while [[ $i -lt ${#COMP_WORDS[@]} ]]; do
    if [[ "${COMP_WORDS[$i]}" == "-g" || "${COMP_WORDS[$i]}" == "--group" ]]; then
      echo "${COMP_WORDS[$((i+1))]}"
      return
    fi
    ((i++))
  done
  echo "${POSH_GROUP:-default}"
}

_ph_remote_sessions() {
  local host=$1 group=$2
  local cache_dir=${XDG_CACHE_HOME:-$HOME/.cache}/posh
  local cache=$cache_dir/sessions-$host
  local gflag=""
  if [[ -n "$group" && "$group" != "default" ]]; then
    gflag="-g $group"
    cache=$cache-$group
  fi
  if [ -z "$(find "$cache" -newermt '-30 seconds' 2>/dev/null)" ]; then
    mkdir -p "$cache_dir"
    ssh -o BatchMode=yes -o ConnectTimeout=2 "$host" posh $gflag list --short \
      >"$cache.new" 2>/dev/null && mv "$cache.new" "$cache"
  fi
  cat "$cache" 2>/dev/null
}

_ph_ssh_hosts() {
  command sed -n 's/^[[:space:]]*[Hh]ost[[:space:]]\{1,\}//p' \
    ~/.ssh/config ~/.ssh/config.d/* ~/.ssh/conf.d/* 2>/dev/null \
    | tr ' \t' '\n\n' | command grep -v '[*?!]' | sort -u
}

_ph_completions() {
  # ph takes a single target token (no subcommands): local session names, ssh
  # and tailnet hosts (offered as `host:`), the remote sessions after a `host:`,
  # and the `:+` new-local-session sigil.
  local cur prev
  COMPREPLY=()
  cur="${COMP_WORDS[COMP_CWORD]}"
  prev="${COMP_WORDS[COMP_CWORD-1]}"

  if [[ "$prev" == "-g" || "$prev" == "--group" ]]; then
    COMPREPLY=($(compgen -W "$(posh groups 2>/dev/null | tr '\n' ' ')" -- "$cur"))
    return 0
  fi
  if [[ "$cur" == -* ]]; then
    COMPREPLY=($(compgen -W "-g --group" -- "$cur"))
    return 0
  fi
  if [[ "$cur" == ?*:* && "$cur" != \[* ]]; then
    local rhost="${cur%%:*}"
    local rrest="${cur#*:}"
    local rgroup rprefix
    if [[ "$rrest" == */* ]]; then
      rgroup="${rrest%%/*}"
      rprefix="$rhost:$rgroup/"
    else
      rgroup="$(_ph_cmdline_group)"
      rprefix="$rhost:"
    fi
    local rsessions=$(_ph_remote_sessions "$rhost" "$rgroup" | sed "s|^|$rprefix|" | tr '\n' ' ')
    COMPREPLY=($(compgen -W "$rsessions $rhost:+" -- "$cur"))
    return 0
  fi
  local sessions=$(posh list --short 2>/dev/null | tr '\n' ' ')
  local hosts=$(_ph_ssh_hosts | sed 's/$/:/' | tr '\n' ' ')
  local tailnet=$(posh tailnet 2>/dev/null | sed 's/$/:/' | tr '\n' ' ')
  COMPREPLY=($(compgen -W "$sessions $hosts $tailnet :+" -- "$cur"))
  return 0
}

complete -o bashdefault -o default -F _ph_completions ph
"#;

#[cfg(test)]
mod tests {
    use super::*;

    const COMMANDS: &[&str] = &[
        "attach",
        "run",
        "detach",
        "detach-all",
        "groups",
        "tailnet",
        "list",
        "start",
        "completions",
        "kill",
        "history",
        "mux",
        "agent",
        "server",
        "client",
        "version",
        "help",
    ];

    #[test]
    fn shell_parsing() {
        assert_eq!(Shell::from_str("bash"), Some(Shell::Bash));
        assert_eq!(Shell::from_str("zsh"), Some(Shell::Zsh));
        assert_eq!(Shell::from_str("fish"), Some(Shell::Fish));
        assert_eq!(Shell::from_str("powershell"), None);
        assert_eq!(Shell::from_str(""), None);
    }

    #[test]
    fn bash_script_covers_all_subcommands() {
        let script = Shell::Bash.script();
        for cmd in COMMANDS {
            assert!(script.contains(cmd), "bash completions missing {cmd}");
        }
        assert!(script.contains("complete -o bashdefault -o default -F _posh_completions posh"));
        assert!(!script.contains("zmx"));
    }

    #[test]
    fn zsh_script_covers_all_subcommands() {
        let script = Shell::Zsh.script();
        for cmd in COMMANDS {
            assert!(
                script.contains(&format!("{cmd}:")) || script.contains(cmd),
                "zsh completions missing {cmd}"
            );
        }
        assert!(script.contains("compdef _posh posh"));
        assert!(!script.contains("zmx"));
    }

    #[test]
    fn fish_script_covers_all_subcommands() {
        let script = Shell::Fish.script();
        for cmd in COMMANDS {
            assert!(
                script.contains(&format!("-a {cmd} ")),
                "fish completions missing {cmd}"
            );
        }
        assert!(script.contains("complete -c posh"));
        assert!(!script.contains("zmx"));
    }

    #[test]
    fn server_verbs_are_completed_including_the_agent_mux_remote() {
        // The server verbs main.rs's cmd_server accepts — new (default),
        // relay (RFC 0008), agent (the FDR 0014 agent-only mux remote,
        // mux M1 Task 5) — are offered after `posh server` in every shell.
        assert!(
            Shell::Bash.script().contains(r#"compgen -W "new relay agent""#),
            "bash must complete the server verbs"
        );
        assert!(
            Shell::Zsh.script().contains("_values 'server verb' 'new' 'relay' 'agent'"),
            "zsh must complete the server verbs"
        );
        assert!(
            Shell::Fish
                .script()
                .contains(r#"__fish_seen_subcommand_from server" -a 'new relay agent'"#),
            "fish must complete the server verbs"
        );
    }

    #[test]
    fn scripts_reference_dynamic_session_and_group_lookup() {
        for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
            let script = shell.script();
            assert!(
                script.contains("posh list --short"),
                "{shell:?} should complete session names"
            );
            assert!(
                script.contains("posh groups"),
                "{shell:?} should complete group names"
            );
        }
    }

    #[test]
    fn bash_script_parses() {
        // bash -n syntax-checks without executing. Skip quietly where
        // bash is unavailable (it exists in the devShell and sandbox).
        use std::io::Write;
        use std::process::{Command, Stdio};
        let Ok(mut child) = Command::new("bash")
            .arg("-n")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            return;
        };
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(Shell::Bash.script().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "bash -n rejected the completion script: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn zsh_script_parses() {
        // zsh -n syntax-checks without executing. Skip quietly where zsh is
        // unavailable (it is absent from the build sandbox). Guards the
        // hand-written zsh remote-completion path added in #98.
        use std::io::Write;
        use std::process::{Command, Stdio};
        let Ok(mut child) = Command::new("zsh")
            .arg("-n")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            return;
        };
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(Shell::Zsh.script().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "zsh -n rejected the completion script: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn fish_script_parses() {
        // `fish --no-execute` syntax-checks a file. Skip quietly where fish
        // is unavailable. Guards the hand-written fish remote-completion
        // path (group resolution + embedded-group parsing, #98).
        use std::process::Command;
        let path = std::env::temp_dir().join("posh-completions-parse-check.fish");
        if std::fs::write(&path, Shell::Fish.script()).is_err() {
            return;
        }
        let Ok(out) = Command::new("fish")
            .arg("--no-execute")
            .arg(&path)
            .output()
        else {
            let _ = std::fs::remove_file(&path);
            return;
        };
        let _ = std::fs::remove_file(&path);
        assert!(
            out.status.success(),
            "fish --no-execute rejected the completion script: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn ph_fish_script_covers_targets() {
        let s = ph_script(Shell::Fish).expect("fish ph script");
        for needle in [
            "complete -c ph",
            // fish renders the `name<TAB>summary` from --complete as the
            // candidate description (posh#... session-summary completion).
            "posh list --complete",
            "__ph_ssh_config_hosts",
            "posh tailnet",
            "BatchMode=yes",
            ":+",
        ] {
            assert!(s.contains(needle), "ph fish script missing {needle}");
        }
        // The fish path no longer uses --short (it uses --complete for the
        // summary description); bash stays on --short (no per-candidate
        // descriptions).
        assert!(!s.contains("list --short"), "fish ph should use --complete");
        // bash also ships; zsh is a follow-up.
        assert!(ph_script(Shell::Bash).is_some());
        assert!(ph_script(Shell::Zsh).is_none());
    }

    #[test]
    fn ph_fish_script_parses() {
        use std::process::Command;
        let s = ph_script(Shell::Fish).unwrap();
        let path = std::env::temp_dir().join("posh-ph-completions-parse-check.fish");
        if std::fs::write(&path, s).is_err() {
            return;
        }
        let Ok(out) = Command::new("fish").arg("--no-execute").arg(&path).output() else {
            let _ = std::fs::remove_file(&path);
            return;
        };
        let _ = std::fs::remove_file(&path);
        assert!(
            out.status.success(),
            "fish --no-execute rejected the ph script: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn ph_bash_script_covers_targets() {
        let s = ph_script(Shell::Bash).expect("bash ph script");
        for needle in [
            "complete -o bashdefault -o default -F _ph_completions ph",
            "posh list --short",
            "_ph_ssh_hosts",
            "posh tailnet",
            "BatchMode=yes",
            ":+",
        ] {
            assert!(s.contains(needle), "ph bash script missing {needle}");
        }
    }

    #[test]
    fn ph_bash_script_parses() {
        use std::process::Command;
        let s = ph_script(Shell::Bash).unwrap();
        let path = std::env::temp_dir().join("posh-ph-completions-parse-check.bash");
        if std::fs::write(&path, s).is_err() {
            return;
        }
        let Ok(out) = Command::new("bash").arg("-n").arg(&path).output() else {
            let _ = std::fs::remove_file(&path);
            return;
        };
        let _ = std::fs::remove_file(&path);
        assert!(
            out.status.success(),
            "bash -n rejected the ph script: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn start_completion_offers_sigil_flags_and_hosts() {
        // posh#177: `posh start` completes in every shell — the `:+` auto-id
        // sigil everywhere, and the --ephemeral flag where per-subcommand
        // flag completion exists (bash and fish; zsh completes no flags
        // per-subcommand today).
        for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
            let script = shell.script();
            assert!(
                script.contains(":+"),
                "{shell:?} start completion missing the :+ sigil"
            );
        }
        // bash lists the long flag literally; fish declares it as `-l ephemeral`.
        assert!(
            Shell::Bash.script().contains("--ephemeral"),
            "bash start completion missing --ephemeral"
        );
        assert!(
            Shell::Fish.script().contains("-l ephemeral"),
            "fish start completion missing -l ephemeral"
        );
    }

    #[test]
    fn scripts_complete_ssh_config_aliases() {
        // github #37: the remote forms (bare `posh <host>`, `posh ssh`)
        // complete from ~/.ssh/config Host aliases, wildcards dropped.
        for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
            let script = shell.script();
            assert!(
                script.contains(".ssh/config"),
                "{shell:?} should read ssh config Host aliases"
            );
        }
    }

    #[test]
    fn remote_session_completion_is_cached_and_batchmode() {
        // RFC 0001 namespace: host:<Tab> queries the host's sessions over
        // ssh — BatchMode so a Tab can never hang on auth, a bounded
        // connect timeout, and a short-TTL cache (FDR 0001 tuning levers).
        // All three shells now carry it (#98 added zsh).
        for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
            let script = shell.script();
            for needle in ["BatchMode=yes", "ConnectTimeout=2", "/posh", "sessions-"] {
                assert!(
                    script.contains(needle),
                    "{shell:?} remote completion missing {needle}"
                );
            }
        }
    }

    #[test]
    fn remote_session_completion_is_group_aware() {
        // #98: the remote query threads the effective group (command-line
        // -g/$POSH_GROUP, resolved by *_posh_cmdline_group, or an embedded
        // host:group/ segment) and scopes the ssh query with -g, so
        // `posh -g G host:<Tab>` lists G's sessions — not the default group.
        // All three shells, including zsh, which previously had none.
        for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
            let script = shell.script();
            assert!(
                script.contains("_posh_cmdline_group"),
                "{shell:?} must resolve the command-line group for remote completion"
            );
            assert!(
                script.contains("posh $gflag list --short"),
                "{shell:?} must scope the remote query with -g"
            );
        }
    }

    #[test]
    fn scripts_complete_tailnet_peers() {
        // github #65: bare `posh <peer>` and `posh ssh` complete from Tailscale
        // peers via `posh tailnet` (which shells out to tailscale status --json).
        for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
            let script = shell.script();
            assert!(
                script.contains("posh tailnet"),
                "{shell:?} should complete tailnet peers"
            );
        }
    }

    #[test]
    fn scripts_complete_detach_on_namespace_form() {
        // #67: `posh host:[group/]session --detach` is the detached remote
        // spawn. Each shell must offer --detach on the namespace form, not
        // only after the `attach` subcommand.
        let bash = Shell::Bash.script();
        assert!(
            bash.contains("*:*) flags=\"$flags --detach\""),
            "bash must offer --detach on the host:session namespace form"
        );
        let zsh = Shell::Zsh.script();
        assert!(
            zsh.contains("$words[2] == *:*"),
            "zsh must offer --detach on the host:session namespace form"
        );
        let fish = Shell::Fish.script();
        assert!(
            fish.contains(r#"string match -q "*:*" -- (__posh_subcommand)"#),
            "fish must offer --detach on the host:session namespace form"
        );
    }

    #[test]
    fn bare_position_completes_sessions_and_hosts() {
        // github #37: the first argument is also the attach shorthand and
        // the mosh-style host form, so both complete alongside commands.
        let bash = Shell::Bash.script();
        assert!(
            bash.contains(r#"compgen -W "$commands $sessions $hosts $tailnet""#),
            "bash bare position must offer commands + sessions + hosts + tailnet"
        );
        let fish = Shell::Fish.script();
        assert!(
            fish.contains("$no_subcmd -a '(posh list --short 2>/dev/null)'"),
            "fish bare position must offer sessions"
        );
        assert!(
            fish.contains("$no_subcmd -a '(__posh_ssh_config_hosts)'"),
            "fish bare position must offer ssh hosts"
        );
    }
}
