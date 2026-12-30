#!/bin/sh
# Stands in for `hc` and `herdr-app`, told apart by the name it is installed
# under. Every call is recorded, and answered from the files beside it that
# are named after the program and its first argument (say `hc.run`):
#   .reply .err .code   what it prints and exits with
#   .N.reply .N.code    the same for the Nth such call only
#   .hold               it waits to answer until this file is removed
#   .hang               it starts a child in its own group and never finishes
#   .N.hold .N.hang     the same two, for the Nth such call only (.N.hang
#                       needs .N.code)
# `hc get` of one address also has `hc.get.@ADDRESS.reply .code .hold` of its
# own, so that calls which overlap cannot take each other's reply.
# Its `HOME` is its own directory, never the one the tests were run with.
dir=${0%/*}
export HOME="$dir"
[ "$1" = --choco-warm-up ] && exit 0
call=${0##*/}.$1
at=
[ "$1" = get ] && at="$call.@$4"
# Calls can overlap, so one at a time records itself and takes its numbers.
until mkdir "$dir/lock" 2>/dev/null; do sleep 0.01; done
# All arguments of all calls, NUL-terminated.
for arg in "$@"; do printf '%s\000' "$arg"; done >> "$dir/${0##*/}.log"
# One file for each call, in call order.
seq=0
[ -f "$dir/seq" ] && read -r seq < "$dir/seq"
seq=$((seq + 1))
echo "$seq" > "$dir/seq"
for arg in "${0##*/}" "$@"; do printf '%s\000' "$arg"; done > "$dir/tmp.$$"
mv "$dir/tmp.$$" "$dir/call.$seq"
nth=0
[ -f "$dir/$call.n" ] && read -r nth < "$dir/$call.n"
nth=$((nth + 1))
echo "$nth" > "$dir/$call.n"
pwd -P > "$dir/$call.pwd"
rmdir "$dir/lock"
while [ -f "$dir/$call.hold" ] || [ -f "$dir/$call.$nth.hold" ] || [ -f "$dir/$at.hold" ]; do
    sleep 0.02
done
answer=$call
[ -f "$dir/$call.$nth.code" ] && answer=$call.$nth
[ -f "$dir/$at.code" ] && answer=$at
[ -f "$dir/$answer.reply" ] && cat "$dir/$answer.reply"
[ -f "$dir/$call.err" ] && cat "$dir/$call.err" >&2
if [ -f "$dir/$call.hang" ] || [ -f "$dir/$answer.hang" ]; then
    sleep 600 &
    echo "$$" > "$dir/self.pid"
    echo $! > "$dir/pid"
    wait
fi
code=0
[ -f "$dir/$answer.code" ] && read -r code < "$dir/$answer.code"
[ "$code" = signal ] && kill -TERM $$
exit "$code"
