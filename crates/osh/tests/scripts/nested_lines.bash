# `LINENO` in code that is inside of a word.
echo "$(
echo $LINENO)" `echo $LINENO`
f() {
 echo $LINENO
 (echo $LINENO
 echo $LINENO)
 { echo $LINENO
 echo $LINENO; } | cat
 cat <(echo $LINENO
 echo $LINENO)
 echo $(echo $LINENO
 echo $LINENO)
 echo ${x+$(echo $LINENO)}
}
f
cat <<A
$LINENO $(echo $LINENO)
A
