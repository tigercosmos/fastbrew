#!/bin/sh
# A stand-in for launchctl. Its state is in $FAKE_LAUNCHD: `loaded/<label>`
# holds the pid of a loaded service (0: not running), `plists/<label>` the
# file it was loaded from and `log` every call that changes something. While
# `slow` exists, one `bootout` reports that the service is still stopping.
state=${FAKE_LAUNCHD:?}
mkdir -p "$state/loaded" "$state/plists"
label=${2##*/}
case $1 in
list | print) ;;
*) echo "$@" | sed 's|/[^ ]*/||' >>"$state/log" ;;
esac
case $1 in
list)
  if [ $# = 1 ]; then
    printf 'PID\tStatus\tLabel\n-\t0\tcom.example.other\n'
    for file in "$state"/loaded/*; do
      [ -e "$file" ] && printf '%s\t0\t%s\n' "$(cat "$file")" "${file##*/}"
    done
  fi
  [ $# = 1 ]
  ;;
print)
  case $2 in gui/*) ;; *) exit 113 ;; esac
  [ -e "$state/loaded/$label" ] || exit 113
  pid=$(cat "$state/loaded/$label")
  echo "$2 = {"
  if [ "$pid" = 0 ]; then
    printf '\tstate = not running\n\tlast exit code = 0\n}\n'
  else
    printf '\tstate = running\n\tpid = %s\n\tlast exit code = (never exited)\n}\n' "$pid"
  fi
  ;;
enable) ;;
bootstrap)
  label=$(sed -n '/<key>Label</{n;s|.*<string>\(.*\)</string>|\1|p;}' "$3")
  echo 4242 >"$state/loaded/$label"
  cp "$3" "$state/plists/$label"
  ;;
bootout)
  [ -e "$state/loaded/$label" ] || exit 3
  if [ -e "$state/slow" ]; then
    rm "$state/slow"
    exit 36
  fi
  rm "$state/loaded/$label"
  ;;
stop) echo 0 >"$state/loaded/$2" ;;
*) exit 64 ;;
esac
