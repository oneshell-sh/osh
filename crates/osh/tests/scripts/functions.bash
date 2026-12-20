# How `declare -f` prints every kind of command.
shopt -s extglob
all() {
f() { echo a  b >/dev/null 2>&1 </dev/null; if true; then echo x; elif false; then y; else z; fi
for i in 1 2 "$x"; do echo $i; done; while a; do b; done; until a; do b; done; case $x in a|b) c;; *) d;& e) ;; esac
{ x; y; }; (a; b); a && b || c; a | b |& c; ! a; a & b=1 c=2 d e; [[ -n $x && ( a == b || ! c =~ d ) ]]; ((x+1)); for ((i=0;i<3;i++)); do q; done
cat <<EOF
hi $x
EOF
g() { echo in; }; x=$(echo a; echo b); arr=(1 2 [3]=x); select v in a b; do c; done; time a; a 2>file >>f 3<>g 4>&- <<<word; return 1; }
}
declare -f all
g() ( a; b ) >x
h() { for ((;;)); do a; done; for (( i = 0 ; i < 3 ; i++ )); do b; done; }
i() if a; then b; fi
j() { for x; do a; done; { a & b; c & }; a && { b; c; } || ( d ); function k { x; } 2>&1; }
l() { while read x; do echo $x; done <<E1; cat <<-'E2' <<E3 | tee; a
	1 $x ${y:-z} \$q
E1
	lit 'a'
	E2
 x`y`
E3
}
m() { case a in esac; case "$x" in (a) ;; (esac) x;& *) a; b;;& esac >f; }
n() { coproc a b; coproc { x; }; coproc N { y; }; [[ ! -e x && $y -nt z || a =~ ^(b|c)$ ]]; [[ $x ]]; }
o() { a <&3 4<&5- >&$x >|f <>g &>h &>>i {v}<j >&- 0<&- 2<<<"q r"; declare -a z=(1 "2 3") b=c; local x y=1; export A; a+=(1); b[1]=2 c[x y]+=3; }
p() { time -p a | b; time { a; }; ! a; ! { b; }; a $'x\ny' "a
b"; x="$(a  b;c)"; (( x ++ , 1 )); let y=1; return; }
q() { if a; then if b; then c; fi; elif x; then y; else z; fi; until { a; b; }; do c; done; if a <<E; then b; fi; }
$x
E
s() { a \
  b; c=d e=f g  h; echo a{b,c} * ~ ; eval "x"; a | b && c | d; a &
b; }
t() { echo $( a  b ) "$(a
 b;  c
d)" $((x+$( y ))) ${z:-$(q   "$( r  s )" )} $( (a) ) <( l  m ) `x  y`; x=$(cat <<E1
hi
E1
); y=$(case a in b) c;; d) e;; esac); z=$(<f); a[$( b  c )]=1; w=($( d  e) f); [[ -n $( g  h) ]]; for i in $( j  k); do l; done; echo $(f() { a; b; }; f) $(a &) $(if a; then b; fi
c); }
localized() { echo $"text" `echo a \
  b` "`echo c \
  d`" $(echo e \
  f); }
heredocs() {
  if cat <<A; then
a
A
    while cat <<B
b
B
    do break; done
  fi
}
cut() { echo ${(M)x} "${x:-$(echo  a)}"; }
declare -f g h i j k l m n o p q s t localized heredocs cut
