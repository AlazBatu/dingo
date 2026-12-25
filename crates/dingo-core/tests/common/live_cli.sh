# The conversation of a CLI that answers every prompt with "done", in the protocol of $1:
# `claude` for the one of Claude Code, else the Agent Client Protocol. What it hears goes to
# $STUB_LOG.
converse() {
  while IFS= read -r line; do
    [ -z "${STUB_LOG:-}" ] || printf 'heard %s\n' "$line" >> "$STUB_LOG"
    case "$1$line" in
      claude*'"type":"user"'*)
        echo '{"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}'
        echo '{"type":"result","subtype":"success","result":"APPROVED"}'
        return ;;
      claude*) ;;
      *'"method":"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{}}' ;;
      *'"method":"session/new"'* | *'"method":"session/resume"'*)
        echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1"}}' ;;
      *'"method":"session/prompt"'*)
        echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}'
        echo '{"jsonrpc":"2.0","id":5,"result":{"stopReason":"end_turn"}}'
        return ;;
    esac
  done
}
