# The parameters that Bash starts with, and names that are only special in Zsh.
path=(a b); unset path; declare -A path; unset path; path=/x; unset path
type -t ls
for name in path status argv fpath HOST GID EGID USERNAME options commands aliases functions \
  pipestatus ZSH_VERSION cdpath TTY VENDOR ZSH_NAME parameters modules history funcstack match; do
  echo "$name [${!name-unset}]"
  printf -v "$name" %s value; echo "${!name}"; unset "$name"; echo "${!name-unset}"
done
for name in OPTIND OPTERR IFS PS4 SHLVL TERM OSTYPE; do declare -p $name; done
declare -p PPID UID EUID BASH_VERSINFO | sed 's/=.*//'
(UID=5) 2>&1; unset HOSTNAME OPTIND; echo "[$HOSTNAME$OPTIND]"
(echo $BASH_SUBSHELL $((BASH_SUBSHELL + 1)))
[[ -v BASHPID ]] && echo set; [[ -v FUNCNAME ]] || echo unset
echo ${SRANDOM:+s} ${GROUPS:+g} ${EPOCHSECONDS:+e} $((EPOCHSECONDS > 5)) $SHELLOPTS
alias a=b; echo "${!BASH_ALIASES[@]} ${BASH_ALIASES[a]}"
f() { echo "${FUNCNAME[0]} ${#FUNCNAME[@]}"; }; f
for ((i = 0; i < 300; i++)); do x=$((BASH_SUBSHELL + i)); done; echo $x
printf '%q ' "$IFS" 'a,b c' '#x#' 'x=~' $'\001' "it's" '' '[a]{b}' '!=@%+'; echo
v=$'a\001\x7f'; echo "${v@Q}"; declare -p v; set -x; : "$v" "a b" '#'
