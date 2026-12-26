#!/usr/bin/env python3
"""Claude Code de mentira para la prueba de punta a punta (protocolo stream-json).

Pide permiso para mcp__colabide__edit_file; si se le da, lo hace de verdad por el servidor MCP
de --mcp-config (colabide mcp serve) y contesta. Guarda sus argumentos en $FAKE_CLAUDE_LOG.
"""
import json, os, subprocess, sys

args = sys.argv[1:]
with open(os.environ.get("FAKE_CLAUDE_LOG", "/dev/null"), "w") as f:
    json.dump(args, f)
cfg = json.loads(args[args.index("--mcp-config") + 1])["mcpServers"]["colabide"]

def out(v):
    sys.stdout.write(json.dumps(v) + "\n")
    sys.stdout.flush()

def mcp_call(name, arguments):
    p = subprocess.Popen([cfg["command"]] + cfg["args"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    def rpc(i, method, params):
        p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": i, "method": method, "params": params}) + "\n")
        p.stdin.flush()
        return json.loads(p.stdout.readline())
    rpc(1, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fake", "version": "0"}})
    p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
    r = rpc(2, "tools/call", {"name": name, "arguments": arguments})
    p.stdin.close()
    p.wait()
    return r

for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("type") != "user":
        continue
    text = msg["message"]["content"]
    path, old, new = json.loads(text)  # la prueba manda [ruta, viejo, nuevo]
    out({"type": "system", "subtype": "init", "session_id": "fake-session"})
    out({"type": "stream_event", "event": {"type": "message_start"}})
    out({"type": "stream_event", "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "Voy a editar."}}})
    inp = {"path": path, "old_string": old, "new_string": new}
    out({"type": "assistant", "message": {"content": [{"type": "text", "text": "Voy a editar."},
        {"type": "tool_use", "name": "mcp__colabide__edit_file", "input": inp}]}})
    out({"type": "control_request", "request_id": "req-1",
         "request": {"subtype": "can_use_tool", "tool_name": "mcp__colabide__edit_file", "input": inp}})
    resp = json.loads(sys.stdin.readline())
    behavior = resp["response"]["response"]["behavior"]
    if behavior == "allow":
        r = mcp_call("edit_file", resp["response"]["response"]["updatedInput"])
        ok = not r.get("result", {}).get("isError")
        out({"type": "stream_event", "event": {"type": "message_start"}})
        out({"type": "stream_event", "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": " Hecho." if ok else " Falló."}}})
        out({"type": "result", "subtype": "success", "is_error": not ok, "result": "ok" if ok else json.dumps(r)})
    else:
        out({"type": "result", "subtype": "success", "is_error": False, "result": "denegado"})
