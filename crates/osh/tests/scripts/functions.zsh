# How `functions` prints conditions, redirections and alias words.
alias ll='ls -l' -g G='| cat'
f() {
  [[ ( -n $x || $y == a* ) && ! ( -z $z ) ]] && a &> f <<< w 2>> g
  [[ $x -nt $y ]] || { ll a; ll b G; }
  x=$(a  b; c) `d  e` "$(f
  g)"
  cat <<A | tr a b
$x
A
  for i in 1 2; do (( i++ )); done; case $x in (a|b) c;; *) d;| esac
}
functions f
