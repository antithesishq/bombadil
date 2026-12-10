#!/bin/sh
# A fake external driver for a counter app. It speaks protocol version 0
# (or the version in $PROTOCOL) and has a bug: nothing caps the count.
# With $STALL_MS set, it declares that stall timeout and then hangs (after
# the initial state and first action if $STALL_AFTER_ACTION is set).
# With $INIT_ERROR set, it sends that error instead of `initialized`.
# With $CHILD_PIDFILE set, it starts a long-running child and writes its pid
# there, without ever stopping it.
# With $SCREENSHOT_FILE set, it sends that file as the screenshot of every
# state with a count of zero, declaring a PNG blob of its length. It
# declares $SCREENSHOT_BYTES or $SCREENSHOT_TYPE instead if they are set,
# and declares the blob twice with $SCREENSHOT_TWICE.
# With $EXTRAS set, it timestamps each state itself (one millisecond apart,
# from $EXTRAS microseconds), reports states after an increment as not
# settled, and doesn't apply a reset of a count that is already zero.
# With $COVERAGE set, it attaches `"coverage":$COVERAGE` to each state (or
# per-step incrementing edges/blocks when $COVERAGE=dynamic).
count=0
step=0
if [ -n "$CHILD_PIDFILE" ]; then
  sleep 1000 &
  echo $! >"$CHILD_PIDFILE"
fi
state() {
  screenshot=
  if [ -n "$SCREENSHOT_FILE" ] && [ "$count" -eq 0 ]; then
    bytes=${SCREENSHOT_BYTES:-$(($(wc -c <"$SCREENSHOT_FILE")))}
    blob="{\"name\":\"screenshot\",\"media_type\":\"${SCREENSHOT_TYPE:-image/png}\",\"bytes\":$bytes}"
    screenshot=",\"blobs\":[$blob${SCREENSHOT_TWICE:+,$blob}]"
  fi
  coverage=
  if [ "$COVERAGE" = "dynamic" ]; then
    coverage=$(printf ',"coverage":{"edges":[%d,%d],"blocks":[%d]}' \
      $((12345 + step)) $((67890 + count)) $((111 + step)))
  elif [ -n "$COVERAGE" ]; then
    coverage=",\"coverage\":$COVERAGE"
  fi
  if [ -n "$EXTRAS" ]; then
    printf '{"type":"state","state":{"count":%d},"timestamp_us":%d%s%s%s}\n' \
      "$count" $((EXTRAS + step * 1000)) "$1" "$screenshot" "$coverage"
    step=$((step + 1))
  else
    printf '{"type":"state","state":{"count":%d}%s%s}\n' "$count" "$screenshot" "$coverage"
    step=$((step + 1))
  fi
  if [ -n "$screenshot" ]; then cat "$SCREENSHOT_FILE"; fi
}
if [ -n "$INIT_ERROR" ]; then
  printf '{"type":"error","message":"%s"}\n' "$INIT_ERROR"
  exit 1
fi
if [ -n "$STALL_MS" ]; then
  printf '{"type":"initialized","protocol":0,"name":"counter","stall_timeout_ms":%d}\n' "$STALL_MS"
  if [ -n "$STALL_AFTER_ACTION" ]; then
    state
    read -r _
  fi
  read -r _
  exit 0
fi
printf '{"type":"initialized","protocol":%d,"name":"counter"}\n' "${PROTOCOL:-0}"
state
while read -r line; do
  extra=
  case "$line" in
    *'"terminate"'*) exit 0 ;;
    *Increment*)
      by=$(printf '%s' "$line" | sed -n 's/.*"by":\([0-9]*\).*/\1/p')
      count=$((count + by))
      extra=',"settled":false'
      ;;
    *Reset*)
      if [ "$count" -eq 0 ]; then extra=',"not_applied":"already zero"'; fi
      count=0
      ;;
    *)
      printf '{"type":"error","message":"unknown action"}\n'
      exit 1
      ;;
  esac
  state "$extra"
done
