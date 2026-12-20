# `type`, `command -v`, `alias` and the options of builtins.
shopt -s expand_aliases
exec 2>&1
alias "q=it's"; type q; command -v q; command -V q; alias; alias nope; unalias nope; alias -z
type -t nope; echo $?; type /bin/sh; type -a echo "]]"; unalias; unalias -a x; echo $?
alias "a/b=1"; alias =x; alias "-x=1"; alias -- "-x=1"; alias -- -x
command -v nope sh; echo $?; command -V nope; type nope; echo $?
f() { echo hi; }
type f; type -t f; type -f f; command -V f; command -v f; type -a f; declare -F f
x=$(type f); echo "$x"
for name in print whence autoload zstyle stat rehash emulate setopt; do type -t "$name"; done
for b in alias caller command declare enable export hash jobs kill let local mapfile pwd read readonly set shopt trap type typeset ulimit unalias unset; do
  "$b" --zz; echo $?; "$b" -\!; echo $?
done
echo ${(M)x}; echo $?
