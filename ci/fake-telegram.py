#!/usr/bin/env python3
"""A fake Telegram Bot API for the end-to-end tests (the tests never talk to the real Telegram).

Usage: ci/fake-telegram.py PORT
Bot API:   POST /bot<token>/<method>   (getMe, getUpdates, sendMessage)
Test API:  GET  /__sent                -> messages sent so far, plus every token+method seen
           POST /__control {"updates": [...], "send_status": 500|null}
           POST /__reset
Only the token below is accepted; any other gets 401, like the real service.
"""
import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

TOKEN = "123456789:AAH-e2e-fake-token-0123456789abcdefgh"
state = {"sent": [], "seen": [], "updates": [], "send_status": None}


def reset():
    state.update(sent=[], seen=[], updates=[], send_status=None)


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):  # quiet
        pass

    def reply(self, status, obj):
        data = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def body(self):
        n = int(self.headers.get("content-length") or 0)
        return json.loads(self.rfile.read(n) or b"{}") if n else {}

    def do_GET(self):
        if self.path == "/__sent":
            return self.reply(200, {"sent": state["sent"], "seen": state["seen"]})
        self.reply(404, {"ok": False})

    def do_POST(self):
        b = self.body()
        if self.path == "/__reset":
            reset()
            return self.reply(200, {"ok": True})
        if self.path == "/__control":
            for k in ("updates", "send_status"):
                if k in b:
                    state[k] = b[k]
            return self.reply(200, {"ok": True})
        parts = self.path.strip("/").split("/")
        if len(parts) != 2 or not parts[0].startswith("bot"):
            return self.reply(404, {"ok": False, "description": "Not Found"})
        token, method = parts[0][3:], parts[1]
        state["seen"].append({"token": token, "method": method})
        if token != TOKEN:
            return self.reply(401, {"ok": False, "error_code": 401, "description": "Unauthorized"})
        if method == "getMe":
            return self.reply(200, {"ok": True, "result": {"id": 123456789, "is_bot": True, "username": "hearth_e2e_bot"}})
        if method == "getUpdates":
            return self.reply(200, {"ok": True, "result": state["updates"]})
        if method == "sendMessage":
            if state["send_status"]:
                s = state["send_status"]
                return self.reply(s, {"ok": False, "error_code": s, "description": "fake failure"})
            state["sent"].append(b)
            return self.reply(200, {"ok": True, "result": {"message_id": len(state["sent"])}})
        self.reply(404, {"ok": False, "description": "unknown method"})


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
