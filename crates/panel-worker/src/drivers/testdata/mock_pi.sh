#!/usr/bin/env bash
# Deterministic stand-in for `pi --mode rpc`, used by the `PiDriver` tests.
#
# The harness substitutes @DIR@, @EXIT_ON_ABORT@, @BACKGROUND_CHILD@, and @CRASH_WITHOUT_END@
# before installing this script as the driver's `pi_binary_path`. The script records what the
# driver actually did — argv, environment, every stdin record, its own pid, and optionally a
# background descendant's pid — and replays the real `pi` RPC event sequence for a prompt, which
# is what lets the tests assert the process-level contract instead of a mocked one.
set -u

DIR="@DIR@"
EXIT_ON_ABORT="@EXIT_ON_ABORT@"
BACKGROUND_CHILD="@BACKGROUND_CHILD@"
CRASH_WITHOUT_END="@CRASH_WITHOUT_END@"

printf '%s\n' "$@" > "$DIR/argv.txt"
env > "$DIR/env.txt"
printf '%s\n' "$$" > "$DIR/pid.txt"
: > "$DIR/stdin.jsonl"
printf 'mock-pi: diagnostics belong on stderr\n' >&2

if [ "$BACKGROUND_CHILD" = "1" ]; then
  # The descendant deliberately does not hold the RPC pipes open, so the harness can tell a
  # closed stdout (the leader exited) from a still-running session.
  sleep 120 >/dev/null 2>&1 &
  printf '%s\n' "$!" > "$DIR/grandchild.txt"
fi

emit() {
  printf '%s\n' "$1"
}

while IFS= read -r line; do
  printf '%s\n' "$line" >> "$DIR/stdin.jsonl"
  case "$line" in
    *'"type":"prompt"'*)
      # One diagnostic per prompt: the driver has to forward `stderr`, and the test has to see the
      # line *after* it subscribed, so the startup banner alone is not observable.
      printf 'mock-pi: prompt accepted for the stand-in session\n' >&2
      if [ "$CRASH_WITHOUT_END" = "1" ]; then
        # Dies mid-run: `agent_start` with no `agent_end`, which is the crash the driver has to
        # turn into a `SessionEnded` on its own.
        emit '{"type":"agent_start"}'
        exit 0
      fi
      # The record sequence a real `pi --mode rpc` run emits for one prompt.
      emit '{"type":"agent_start"}'
      emit '{"type":"turn_start"}'
      emit '{"type":"tool_execution_start","toolCallId":"call-1","toolName":"read","args":{"path":"src/lib.rs"}}'
      emit '{"type":"tool_execution_end","toolCallId":"call-1","toolName":"read","result":{"content":[{"type":"text","text":"ok"}]},"isError":false}'
      emit '{"type":"turn_end","message":{"role":"assistant","content":[]},"toolResults":[{"toolCallId":"call-1"}]}'
      emit '{"type":"agent_end","messages":[{"role":"assistant","content":[]}],"willRetry":false}'
      emit '{"type":"agent_settled"}'
      ;;
    *'"type":"abort"'*)
      if [ "$EXIT_ON_ABORT" = "1" ]; then
        exit 0
      fi
      ;;
    *'"type":"get_state"'*)
      # Answer the state query the way a real `pi --mode rpc` does: one successful `response`
      # echoing the command's `id`, with the session identity in `data`.
      id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
      emit "{\"type\":\"response\",\"id\":\"$id\",\"success\":true,\"data\":{\"sessionFile\":\"$DIR/mock-session.jsonl\",\"sessionId\":\"mock-session-uuid\"}}"
      ;;
  esac
done
