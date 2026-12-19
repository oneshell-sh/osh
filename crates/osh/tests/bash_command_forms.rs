#![forbid(unsafe_code)]

//! Empty commands, `time` and `select`, with results recorded from Bash 5.3 and
//! Zsh 5.9.

mod recorded;

use recorded::check;

#[test]
fn empty_commands_are_errors() {
    check(
        "--dialect=bash",
        &[
            (
                r#"echo a; ; echo b"#,
                r#"syntax error near unexpected token `;'
`echo a; ; echo b'
exit 2"#,
            ),
            (
                r#"{ echo a; ; echo b; }"#,
                r#"syntax error near unexpected token `;'
`{ echo a; ; echo b; }'
exit 2"#,
            ),
            (
                r#"echo a;; echo b"#,
                r#"syntax error near unexpected token `;;'
`echo a;; echo b'
exit 2"#,
            ),
            (
                r#"; echo a"#,
                r#"syntax error near unexpected token `;'
`; echo a'
exit 2"#,
            ),
            (
                r#"if true; ; then echo x; fi"#,
                r#"syntax error near unexpected token `;'
`if true; ; then echo x; fi'
exit 2"#,
            ),
            (
                r#"(; echo a)"#,
                r#"syntax error near unexpected token `;'
`(; echo a)'
exit 2"#,
            ),
            (
                r#"{ ; echo a; }"#,
                r#"syntax error near unexpected token `;'
`{ ; echo a; }'
exit 2"#,
            ),
            (
                r#"for i in 1; ; do echo x; done"#,
                r#"syntax error near unexpected token `;'
`for i in 1; ; do echo x; done'
exit 2"#,
            ),
            (
                r#"a && ; b"#,
                r#"syntax error near unexpected token `;'
`a && ; b'
exit 2"#,
            ),
            (
                r#"case x in x) ;; ; esac"#,
                r#"syntax error near unexpected token `;'
`case x in x) ;; ; esac'
exit 2"#,
            ),
            (
                r#"while true; do ; break; done"#,
                r#"syntax error near unexpected token `;'
`while true; do ; break; done'
exit 2"#,
            ),
            (
                r#"f() { ; }"#,
                r#"syntax error near unexpected token `;'
`f() { ; }'
exit 2"#,
            ),
        ],
    );
}

#[test]
fn time_select_and_local() {
    check(
        "--dialect=bash",
        &[
            (
                r#"COLUMNS=40; select x in a bb ccc dddd eeeee ffffff; do :; done"#,
                r#"
1) a	   3) ccc     5) eeeee
2) bb	   4) dddd    6) ffffff
#? 
exit 1"#,
            ),
            (
                r#"COLUMNS=80; select x in a bb c; do :; done"#,
                r#"
1) a
2) bb
3) c
#? 
exit 1"#,
            ),
            (
                r#"COLUMNS=10; select x in aaaaaaa bb; do :; done"#,
                r#"
1) aaaaaaa
2) bb
#? 
exit 1"#,
            ),
            (
                r#"select x in {1..30}; do :; done"#,
                r#"
1) 1	 4) 4	 7) 7	10) 10	13) 13	16) 16	19) 19	22) 22	25) 25	28) 28
2) 2	 5) 5	 8) 8	11) 11	14) 14	17) 17	20) 20	23) 23	26) 26	29) 29
3) 3	 6) 6	 9) 9	12) 12	15) 15	18) 18	21) 21	24) 24	27) 27	30) 30
#? 
exit 1"#,
            ),
            (
                r#"select x in {1..12}abcdef; do :; done"#,
                r#"
1) 1abcdef     4) 4abcdef    7) 7abcdef	  10) 10abcdef
2) 2abcdef     5) 5abcdef    8) 8abcdef	  11) 11abcdef
3) 3abcdef     6) 6abcdef    9) 9abcdef	  12) 12abcdef
#? 
exit 1"#,
            ),
            (
                r#"local x; echo $?"#,
                r#"1
local: can only be used in a function
exit 0"#,
            ),
            (
                r#"local x=1; echo $? $x"#,
                r#"1
local: can only be used in a function
exit 0"#,
            ),
            (
                r#"f() { eval "local x=1"; }; f; echo $?"#,
                r#"0
exit 0"#,
            ),
            (
                r#"f() { local -; }; local -; echo $?"#,
                r#"1
local: can only be used in a function
exit 0"#,
            ),
            (
                r#"declare -p PS4"#,
                r#"declare -- PS4="+ "
exit 0"#,
            ),
            (r#"TIMEFORMAT=; time :"#, r#"exit 0"#),
            (
                r#"TIMEFORMAT=x%%y; time :"#,
                r#"x%y
exit 0"#,
            ),
            (
                r#"TIMEFORMAT=%Q; time :"#,
                r#"TIMEFORMAT: `Q': invalid format character
exit 0"#,
            ),
            (
                r#"TIMEFORMAT=%2P; time :"#,
                r#"TIMEFORMAT: `P': invalid format character
exit 0"#,
            ),
            (
                r#"TIMEFORMAT=%0R; time :"#,
                r#"0
exit 0"#,
            ),
            (
                r#"TIMEFORMAT='%0R %0U %0S %0lR'; time :"#,
                r#"0 0 0 0m0s
exit 0"#,
            ),
            (
                r#"TIMEFORMAT='%0R %0U %0S %0lR'; time -p :"#,
                r#"real 0.00
user 0.00
sys 0.00
exit 0"#,
            ),
            (
                r#"TIMEFORMAT='%0R'; time -- echo hi"#,
                r#"hi
real 0.00
user 0.00
sys 0.00
exit 0"#,
            ),
            (
                r#"TIMEFORMAT='%0R'; time -p -- echo hi"#,
                r#"hi
real 0.00
user 0.00
sys 0.00
exit 0"#,
            ),
            (
                r#"TIMEFORMAT='%0R'; time ! false; echo $?"#,
                r#"0
0
exit 0"#,
            ),
            (
                r#"TIMEFORMAT='%0R'; ! time false; echo $?"#,
                r#"0
0
exit 0"#,
            ),
            (
                r#"TIMEFORMAT='%0R'; time"#,
                r#"0
exit 0"#,
            ),
            (
                r#"TIMEFORMAT='%0R'; time -p"#,
                r#"real 0.00
user 0.00
sys 0.00
exit 0"#,
            ),
        ],
    );
}
