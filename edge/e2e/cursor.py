"""A stand-in for Cursor's agent on RunInference (Connect bidi, protobuf).

`cursor.py request text|tool|result|guard` writes a whole client stream (run_request,
one invoke_model, finish_run) to stdout. `cursor.py decode` reads the server's
stream on stdin and prints one line per message."""
import json, struct, sys


def varint(n):
    out = b""
    while True:
        b = n & 0x7F
        n >>= 7
        if n:
            out += bytes([b | 0x80])
        else:
            return out + bytes([b])


def field(no, wire, payload):
    return varint(no << 3 | wire) + payload


def ld(no, b):
    if isinstance(b, str):
        b = b.encode()
    return field(no, 2, varint(len(b)) + b)


def vi(no, n):
    return field(no, 0, varint(n))


def value(v):
    """google.protobuf.Value"""
    if isinstance(v, str):
        return ld(3, v)
    if isinstance(v, bool):
        return vi(4, int(v))
    if isinstance(v, (int, float)):
        return field(2, 1, struct.pack("<d", float(v)))
    if isinstance(v, dict):
        return ld(5, struct_(v))
    if isinstance(v, list):
        return ld(6, b"".join(ld(1, value(x)) for x in v))
    return vi(1, 0)


def struct_(d):
    return b"".join(ld(1, ld(1, k) + ld(2, value(v))) for k, v in d.items())


def frame(b, flags=0):
    return bytes([flags]) + len(b).to_bytes(4, "big") + b


SHELL = ld(1, "Shell") + ld(2, "Run a shell command") + ld(3, struct_(
    {"jsonSchema": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}}))


def request(kind):
    msgs = [vi(1, 4) + ld(2, "You are an AI coding assistant. You operate in Cursor."),
            vi(1, 1) + ld(2, "<user_query>" + {"text": "hello there", "guard": "mail me at a@b.co"}.get(kind, "please RUN-LS now") + "</user_query>")]
    if kind == "result":
        msgs.append(vi(1, 2) + ld(4, ld(1, "call_7") + ld(2, "Shell") + ld(3, struct_({"command": "ls"}))))
        msgs.append(vi(1, 3) + ld(6, ld(1, ld(1, "call_7") + ld(2, "Shell") + ld(3, value("Exit code: 0\nTOOL-OUTPUT-a.txt")))))
    req = b"".join(ld(1, m) for m in msgs) + ld(2, SHELL)
    run = ld(1, "conv-1") + ld(3, ld(1, "grok-4.7")) + ld(5, "agent") + ld(11, ld(6, "latest"))
    out = frame(ld(1, run))
    out += frame(ld(5, b""))  # a client heartbeat: ignored
    out += frame(ld(2, ld(1, "req-0-abcd") + ld(2, req)))
    out += frame(ld(4, vi(2, 1)))  # finish_run{turn_completed}
    sys.stdout.buffer.write(out)


def fields(b):
    i, out = 0, []
    while i < len(b):
        k, s = 0, 0
        while True:
            c = b[i]; i += 1; k |= (c & 0x7F) << s; s += 7
            if c < 0x80:
                break
        no, wt = k >> 3, k & 7
        if wt == 0:
            v, s = 0, 0
            while True:
                c = b[i]; i += 1; v |= (c & 0x7F) << s; s += 7
                if c < 0x80:
                    break
        elif wt == 2:
            n, s = 0, 0
            while True:
                c = b[i]; i += 1; n |= (c & 0x7F) << s; s += 7
                if c < 0x80:
                    break
            v = b[i:i + n]; i += n
        elif wt == 1:
            v = b[i:i + 8]; i += 8
        else:
            v = b[i:i + 4]; i += 4
        out.append((no, v))
    return out


def get(fs, no, default=b""):
    for n, v in reversed(fs):
        if n == no:
            return v
    return default


def s(b):
    return b.decode(errors="replace") if isinstance(b, bytes) else str(b)


def decode():
    data = sys.stdin.buffer.read()
    i = 0
    while i + 5 <= len(data):
        flags, n = data[i], int.from_bytes(data[i + 1:i + 5], "big")
        body = data[i + 5:i + 5 + n]
        i += 5 + n
        if flags & 2:
            print("stream-end", s(body))
            continue
        (case, inner), = [(n, v) for n, v in fields(body) if n < 100][:1]
        f = fields(inner)
        if case == 1:
            print("heartbeat")
        elif case == 2:
            meta = fields(get(f, 4))
            print("run_ready model=%s identity=%s deltas=%s" % (
                s(get(fields(get(f, 1)), 1)), s(get(meta, 44)), "yes" if get(f, 18, None) is not None else "no"))
        elif case == 4:
            err = get(f, 2, None)
            print("invocation_end %s%s" % (s(get(f, 1)), "" if err is None else " error=" + s(get(fields(err), 2))))
        elif case == 3:
            inv = s(get(f, 1))
            (rc, rv), = fields(get(f, 2))[:1]
            r = fields(rv)
            if rc == 1:
                print("text", inv, s(get(r, 1)))
            elif rc == 9:
                print("thinking", inv, s(get(r, 1)))
            elif rc == 2:
                print("tool_call", inv, s(get(r, 1)), s(get(r, 2)), s(get(r, 3)), "complete" if get(r, 4, 0) else "")
            elif rc == 3:
                print("usage", inv, get(r, 1, 0), get(r, 2, 0))
            elif rc == 4:
                m = fields(get(r, 4))
                print("response_info", inv, "model=" + s(get(r, 2)), "content=" + s(get(m, 3)))
            elif rc == 7:
                print("invocation_id", inv)
            else:
                print("response", rc, inv)


if sys.argv[1] == "request":
    request(sys.argv[2])
else:
    decode()
